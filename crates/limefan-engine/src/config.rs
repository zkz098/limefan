// SPDX-License-Identifier: GPL-3.0-or-later
//! 配置模型与校验。
//!
//! 格式是 JSON，字段名与主流风扇控制工具的配置文件保持一致（`PascalCase` 的
//! 变体名、字符串化的曲线点等等），这样导入别人的配置几乎不需要映射代码，
//! 用户迁移过来也不会因为"参数名字一样但含义不同"而困惑。

use std::collections::{BTreeMap, BTreeSet};

use limefan_core::{CommandMode, ConfigIssue, ControlConfig, CurveConfig, CustomSensorConfig, SensorId};
use serde::{Deserialize, Serialize};

/// 当前配置格式版本。导入外部配置时用来自动套用迁移规则。
pub const FORMAT_VERSION: u32 = 1;

fn default_format_version() -> u32 {
    FORMAT_VERSION
}

/// 一条曲线。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CurveEntry {
    pub name: String,
    #[serde(default)]
    pub mode: CommandMode,
    pub config: CurveConfig,
}

/// 一个自定义传感器。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomSensorEntry {
    pub name: String,
    pub config: CustomSensorConfig,
}

/// 一个完整配置（= 用户说的"profile"）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LimefanConfig {
    #[serde(default = "default_format_version")]
    pub format_version: u32,
    #[serde(default)]
    pub curves: Vec<CurveEntry>,
    #[serde(default)]
    pub controls: Vec<ControlConfig>,
    #[serde(default)]
    pub custom_sensors: Vec<CustomSensorEntry>,
    /// 用户改过名字或手动隐藏过的传感器。
    #[serde(default)]
    pub sensor_overrides: BTreeMap<SensorId, SensorOverride>,
}

/// 用户对某个传感器的定制。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SensorOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default)]
    pub hidden: bool,
}

impl Default for LimefanConfig {
    fn default() -> Self {
        Self {
            format_version: FORMAT_VERSION,
            curves: Vec::new(),
            controls: Vec::new(),
            custom_sensors: Vec::new(),
            sensor_overrides: BTreeMap::new(),
        }
    }
}

impl LimefanConfig {
    pub fn from_json(text: &str) -> Result<Self, ConfigError> {
        Ok(serde_json::from_str(text)?)
    }

    pub fn to_json_pretty(&self) -> Result<String, ConfigError> {
        Ok(serde_json::to_string_pretty(self)?)
    }

    #[must_use]
    pub fn curve(&self, name: &str) -> Option<&CurveEntry> {
        self.curves.iter().find(|c| c.name == name)
    }

    #[must_use]
    pub fn curve_names(&self) -> BTreeSet<&str> {
        self.curves.iter().map(|c| c.name.as_str()).collect()
    }

    /// 校验配置。返回的问题**不会**阻止程序运行，只是提示用户。
    #[must_use]
    pub fn validate(&self, hardware: &HardwareInventory) -> Vec<ConfigIssue> {
        let mut issues = Vec::new();

        if self.format_version > FORMAT_VERSION {
            issues.push(ConfigIssue::warning(
                "config",
                format!(
                    "配置格式版本 {} 高于本程序支持的 {FORMAT_VERSION}，可能有无法识别的字段",
                    self.format_version
                ),
            ));
        }

        // --- 曲线 ---
        let mut seen = BTreeSet::new();
        for curve in &self.curves {
            if !seen.insert(curve.name.clone()) {
                issues.push(ConfigIssue::error(curve.name.as_str(), "曲线名重复，只有第一个会生效"));
            }
            if curve.name.trim().is_empty() {
                issues.push(ConfigIssue::error("curve", "曲线名不能为空"));
            }
            for source in curve.config.referenced_curves() {
                if !self.curve_names().contains(source.as_str()) {
                    issues.push(ConfigIssue::error(
                        curve.name.as_str(),
                        format!("引用了不存在的曲线 `{source}`"),
                    ));
                }
            }
            if let Some(source) = curve.config.temperature_source()
                && !hardware.temps.contains(source)
                && !self.custom_sensors.iter().any(|c| &c.name == source)
            {
                issues.push(ConfigIssue::warning(
                    curve.name.as_str(),
                    format!("温度源 `{source}` 在当前硬件上不存在"),
                ));
            }
            issues.extend(validate_curve_shape(curve));
        }

        // --- 自定义传感器 ---
        let custom_names: BTreeSet<&str> = self.custom_sensors.iter().map(|c| c.name.as_str()).collect();
        let mut seen_custom = BTreeSet::new();
        for sensor in &self.custom_sensors {
            if !seen_custom.insert(sensor.name.clone()) {
                issues.push(ConfigIssue::error(&sensor.name, "自定义传感器名重复，只有第一个会生效"));
            }
            if !custom_names.contains(sensor.name.as_str()) {
                issues.push(ConfigIssue::error(&sensor.name, "自定义传感器必须有名字"));
            }
            for source in sensor.config.sources() {
                let known = hardware.temps.contains(source) || custom_names.contains(source.as_str());
                if !known {
                    issues
                        .push(ConfigIssue::warning(&sensor.name, format!("引用了不存在的传感器 `{source}`")));
                }
            }
        }
        let (_ordered, cyclic) = topological_order(
            &self.custom_sensors.iter().map(|c| c.name.clone()).collect::<Vec<_>>(),
            &self
                .custom_sensors
                .iter()
                .map(|c| {
                    c.config
                        .sources()
                        .iter()
                        .filter_map(|s| self.custom_sensors.iter().position(|c2| &c2.name == *s))
                        .collect()
                })
                .collect::<Vec<_>>(),
        );
        for index in cyclic {
            issues.push(ConfigIssue::error(
                self.custom_sensors[index].name.as_str(),
                "自定义传感器存在循环引用",
            ));
        }

        // --- 控制点 ---
        let mut seen_controls = BTreeSet::new();
        for control in &self.controls {
            if !seen_controls.insert(control.id.clone()) {
                issues.push(ConfigIssue::error(&control.id, "同一个控制点被配置了多次"));
            }
            if !hardware.controls.contains(&control.id) {
                issues.push(ConfigIssue::warning(control.id.clone(), "当前硬件上找不到这个控制点"));
            }
            match &control.curve {
                Some(name) if !self.curve_names().contains(name.as_str()) => {
                    issues
                        .push(ConfigIssue::error(control.id.clone(), format!("绑定了不存在的曲线 `{name}`")));
                }
                None if control.enabled && !control.manual => {
                    issues.push(ConfigIssue::warning(
                        control.id.clone(),
                        "已启用但没有绑定曲线，且不是手动模式；该控制点不会生效",
                    ));
                }
                _ => {}
            }
            if control.stop_percent > control.start_percent {
                issues.push(ConfigIssue::error(control.id.clone(), "stopPercent 不能大于 startPercent"));
            }
            if control.calibration.len() == 1 {
                issues.push(ConfigIssue::warning(control.id.clone(), "校准至少需要 2 个点才能启用 RPM 模式"));
            }
            if control.minimum_percent > 0.0 && !control.enabled {
                issues.push(ConfigIssue::warning(control.id.clone(), "设置了 minimumPercent 但控制未启用"));
            }
        }

        issues
    }
}

fn validate_curve_shape(curve: &CurveEntry) -> Vec<ConfigIssue> {
    let mut issues = Vec::new();
    match &curve.config {
        CurveConfig::Linear(cfg) => {
            if cfg.max_temp <= cfg.min_temp {
                issues.push(ConfigIssue::error(curve.name.as_str(), "maxTemp 必须大于 minTemp"));
            }
            if let Some(message) = scale_warning(cfg.min_speed, cfg.max_speed) {
                issues.push(ConfigIssue::warning(curve.name.as_str(), message));
            }
        }
        CurveConfig::Graph(cfg) => {
            if cfg.points.len() < 2 {
                issues.push(ConfigIssue::error(curve.name.as_str(), "graph 曲线至少需要 2 个点"));
            }
            if cfg.points.iter().any(|p| !p.temp.is_finite() || !p.speed.is_finite()) {
                issues.push(ConfigIssue::error(curve.name.as_str(), "graph 曲线存在无效点"));
            }
        }
        CurveConfig::Trigger(cfg) => {
            if cfg.load_temp <= cfg.idle_temp {
                issues.push(ConfigIssue::error(curve.name.as_str(), "loadTemp 必须大于 idleTemp"));
            }
            if let Some(message) = scale_warning(cfg.idle_speed, cfg.load_speed) {
                issues.push(ConfigIssue::warning(curve.name.as_str(), message));
            }
        }
        CurveConfig::Auto(cfg) => {
            if cfg.load_temp <= cfg.idle_temp {
                issues.push(ConfigIssue::error(curve.name.as_str(), "loadTemp 必须大于 idleTemp"));
            }
            if cfg.max_speed < cfg.min_speed {
                issues.push(ConfigIssue::error(curve.name.as_str(), "maxFanSpeed 不能小于 minFanSpeed"));
            }
        }
        CurveConfig::Flat(cfg) => {
            if !(0.0..=100.0).contains(&cfg.percent) {
                issues.push(ConfigIssue::warning(curve.name.as_str(), "flat 曲线的百分比应当落在 0..=100"));
            }
        }
        CurveConfig::Mix(cfg) => {
            if cfg.curves.is_empty() {
                issues.push(ConfigIssue::warning(curve.name.as_str(), "mix 曲线没有引用任何曲线"));
            }
        }
        CurveConfig::Sync(cfg) => {
            if cfg.control.is_empty() {
                issues.push(ConfigIssue::warning(curve.name.as_str(), "sync 曲线没有选择控制点"));
            }
        }
    }
    issues
}

/// 曲线速度参数越界时给个提示（RPM 模式允许到 10000）。
fn scale_warning(low: f32, high: f32) -> Option<String> {
    if !low.is_finite() || !high.is_finite() {
        return Some("曲线速度包含非有限值".to_string());
    }
    if low > high {
        return Some("曲线的较低速度大于较高速度，可能会在阈值处跳变".to_string());
    }
    None
}

/// 硬件清单：校验配置时用来判断"这个传感器在这里存在吗"。
#[derive(Debug, Clone, Default)]
pub struct HardwareInventory {
    pub temps: BTreeSet<SensorId>,
    pub rpms: BTreeSet<SensorId>,
    pub controls: BTreeSet<SensorId>,
}

impl HardwareInventory {
    /// 加入一个控制点及其配对转速。
    pub fn add_control(&mut self, id: &str, paired_rpm: Option<&str>) {
        self.controls.insert(id.to_string());
        if let Some(rpm) = paired_rpm {
            self.rpms.insert(rpm.to_string());
        }
    }
}

/// 按依赖关系排序（Kahn）。返回 `(有序下标, 因成环而无法排序的下标)`。
///
/// 曲线可以引用曲线（mix），自定义传感器可以引用自定义传感器，所以两者都需要
/// 拓扑排序。成环时我们把它当作配置错误暴露出来，而不是死循环。
#[must_use]
pub fn topological_order(names: &[String], dependencies: &[Vec<usize>]) -> (Vec<usize>, Vec<usize>) {
    let n = names.len();
    let mut indegree = vec![0usize; n];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (index, deps) in dependencies.iter().enumerate() {
        let mut unique: BTreeSet<usize> = BTreeSet::new();
        for &dep in deps {
            if dep < n && unique.insert(dep) {
                indegree[index] += 1;
                dependents[dep].push(index);
            }
        }
    }
    let mut queue: Vec<usize> = (0..n).filter(|i| indegree[*i] == 0).collect();
    let mut ordered = Vec::with_capacity(n);
    while let Some(index) = queue.pop() {
        ordered.push(index);
        for &next in &dependents[index] {
            indegree[next] -= 1;
            if indegree[next] == 0 {
                queue.push(next);
            }
        }
    }
    let cyclic = (0..n).filter(|i| !ordered.contains(i)).collect();
    (ordered, cyclic)
}

/// 把名字映射成下标（重名时保留第一个）。
#[must_use]
pub fn index_by_name(names: &[String]) -> BTreeMap<String, usize> {
    let mut map = BTreeMap::new();
    for (index, name) in names.iter().enumerate() {
        map.entry(name.clone()).or_insert(index);
    }
    map
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("invalid JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("unsupported config format version {0}")]
    UnsupportedVersion(u32),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inventory() -> HardwareInventory {
        let mut inv = HardwareInventory::default();
        inv.temps.insert("/amdcpu/0/temperature/0".into());
        inv.add_control("/lpc/nct6687d/control/0", Some("/lpc/nct6687d/fan/0"));
        inv
    }

    #[test]
    fn round_trip_json() {
        let config = LimefanConfig {
            curves: vec![CurveEntry {
                name: "cpu".into(),
                mode: CommandMode::Percent,
                config: CurveConfig::Graph(Default::default()),
            }],
            controls: vec![ControlConfig {
                id: "/lpc/nct6687d/control/0".into(),
                name: "CPU Fan".into(),
                curve: Some("cpu".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let json = config.to_json_pretty().unwrap();
        let back = LimefanConfig::from_json(&json).unwrap();
        assert_eq!(config, back);
    }

    #[test]
    fn detects_missing_curve_reference() {
        let config = LimefanConfig {
            controls: vec![ControlConfig {
                id: "/lpc/nct6687d/control/0".into(),
                curve: Some("nope".into()),
                enabled: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let issues = config.validate(&inventory());
        assert!(issues.iter().any(|i| i.message.contains("不存在的曲线")));
    }

    #[test]
    fn detects_duplicate_curve_names() {
        let config = LimefanConfig {
            curves: vec![
                CurveEntry {
                    name: "a".into(),
                    mode: CommandMode::Percent,
                    config: CurveConfig::Graph(Default::default()),
                },
                CurveEntry {
                    name: "a".into(),
                    mode: CommandMode::Percent,
                    config: CurveConfig::Graph(Default::default()),
                },
            ],
            ..Default::default()
        };
        let issues = config.validate(&inventory());
        assert!(issues.iter().any(|i| i.message.contains("曲线名重复")));
    }

    #[test]
    fn warns_about_unknown_temperature_source() {
        let config = LimefanConfig {
            curves: vec![CurveEntry {
                name: "a".into(),
                mode: CommandMode::Percent,
                config: CurveConfig::Graph(limefan_core::curve::GraphConfig {
                    temperature_source: "/does/not/exist".into(),
                    ..Default::default()
                }),
            }],
            ..Default::default()
        };
        let issues = config.validate(&inventory());
        assert!(
            issues
                .iter()
                .any(|i| i.severity == limefan_core::Severity::Warning && i.message.contains("不存在"))
        );
    }

    #[test]
    fn detects_curve_cycle() {
        // custom sensor A 引用 B，B 引用 A
        let config = LimefanConfig {
            custom_sensors: vec![
                CustomSensorEntry {
                    name: "A".into(),
                    config: CustomSensorConfig::Offset {
                        sensor: "B".into(),
                        offset: 1.0,
                        proportional: false,
                    },
                },
                CustomSensorEntry {
                    name: "B".into(),
                    config: CustomSensorConfig::Offset {
                        sensor: "A".into(),
                        offset: 1.0,
                        proportional: false,
                    },
                },
            ],
            ..Default::default()
        };
        let issues = config.validate(&inventory());
        assert!(issues.iter().any(|i| i.message.contains("循环引用")));
    }

    #[test]
    fn topological_order_resolves_dependencies() {
        let names = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        // c 依赖 b，b 依赖 a
        let deps = vec![vec![], vec![0], vec![1]];
        let (ordered, cyclic) = topological_order(&names, &deps);
        assert!(cyclic.is_empty());
        let pos = |name: &str| ordered.iter().position(|i| names[*i] == name).unwrap();
        assert!(pos("a") < pos("b"));
        assert!(pos("b") < pos("c"));
    }

    #[test]
    fn topological_order_reports_cycles() {
        let names = vec!["a".to_string(), "b".to_string()];
        let deps = vec![vec![1], vec![0]];
        let (ordered, cyclic) = topological_order(&names, &deps);
        assert!(ordered.is_empty());
        assert_eq!(cyclic.len(), 2);
    }
}
