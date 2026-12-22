// SPDX-License-Identifier: GPL-3.0-or-later
//! 配置模型。
//!
//! 一个 [`LimefanConfig`] 就是用户说的一个 "profile"：曲线、控制点、自定义传感器，
//! 以及用户对传感器的改名/隐藏。
//!
//! 这个模型**同时就是 TOML 文件的结构**——没有额外的 DTO 层。好处是文件格式和内部
//! 模型永远同步，不会出现"读进来的字段没人用"这种腐烂；代价是字段名一旦发布就不能
//! 自由改动，必须走 [`crate::migrate`] 的版本链。这是刻意的取舍：配置文件是用户资产。

use std::collections::BTreeSet;

use limefan_core::{CommandMode, ConfigIssue, ControlConfig, CurveConfig, CustomSensorConfig, SensorId};
use serde::{Deserialize, Serialize};

/// 当前配置格式版本。
///
/// 每次对文件结构做**不兼容**改动时 +1，并在 [`crate::migrate`] 注册迁移函数。
/// 只新增带默认值的字段不算不兼容，不需要升版本。
pub const FORMAT_VERSION: u32 = 1;

fn default_format_version() -> u32 {
    FORMAT_VERSION
}

/// 一条曲线。
///
/// `config` 用 `#[serde(flatten)]` 展开，因此 TOML 里就是：
///
/// ```toml
/// [[curves]]
/// name = "CPU"
/// mode = "percent"
/// type = "graph"
/// temperature_source = "/amdcpu/0/temperature/0"
/// points = [{ temp = 40.0, speed = 20.0 }]
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct CurveEntry {
    pub name: String,
    #[serde(default)]
    pub mode: CommandMode,
    #[serde(flatten)]
    pub config: CurveConfig,
}

impl CurveEntry {
    #[must_use]
    pub fn new(name: impl Into<String>, config: CurveConfig) -> Self {
        Self { name: name.into(), mode: CommandMode::Percent, config }
    }

    #[must_use]
    pub fn with_mode(mut self, mode: CommandMode) -> Self {
        self.mode = mode;
        self
    }
}

/// 一个自定义传感器。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct CustomSensorEntry {
    pub name: String,
    #[serde(flatten)]
    pub config: CustomSensorConfig,
}

impl CustomSensorEntry {
    #[must_use]
    pub fn new(name: impl Into<String>, config: CustomSensorConfig) -> Self {
        Self { name: name.into(), config }
    }
}

/// 用户对某个传感器的定制（改名 / 隐藏）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct SensorOverride {
    pub id: SensorId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default)]
    pub hidden: bool,
}

/// 安全保护与异常告警阈值。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct SafetyConfig {
    /// 温度告警阈值（°C）；任意传感器达到或超过该值时产生告警。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temp_alarm_c: Option<f32>,
    /// 应急满速触发温度（°C）；任意传感器达到或超过该值时自动进入 100% 满速。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emergency_temp_c: Option<f32>,
    /// 风扇停转检测连续 tick 数（指令 > 起步占空比但读到 0 RPM）。`0` 表示禁用。
    #[serde(default = "default_stall_ticks")]
    pub stall_ticks: u32,
}

const fn default_stall_ticks() -> u32 {
    10
}

impl Default for SafetyConfig {
    fn default() -> Self {
        Self { temp_alarm_c: None, emergency_temp_c: None, stall_ticks: default_stall_ticks() }
    }
}

fn is_default_safety(safety: &SafetyConfig) -> bool {
    *safety == SafetyConfig::default()
}

/// 一个完整配置。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct LimefanConfig {
    #[serde(default = "default_format_version")]
    pub format_version: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub curves: Vec<CurveEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub controls: Vec<ControlConfig>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_sensors: Vec<CustomSensorEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sensor_overrides: Vec<SensorOverride>,
    #[serde(default, skip_serializing_if = "is_default_safety")]
    pub safety: SafetyConfig,
}

impl Default for LimefanConfig {
    fn default() -> Self {
        Self {
            format_version: FORMAT_VERSION,
            curves: Vec::new(),
            controls: Vec::new(),
            custom_sensors: Vec::new(),
            sensor_overrides: Vec::new(),
            safety: SafetyConfig::default(),
        }
    }
}

impl LimefanConfig {
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn curve(&self, name: &str) -> Option<&CurveEntry> {
        self.curves.iter().find(|c| c.name == name)
    }

    #[must_use]
    pub fn curve_names(&self) -> BTreeSet<&str> {
        self.curves.iter().map(|c| c.name.as_str()).collect()
    }

    #[must_use]
    pub fn custom_sensor(&self, name: &str) -> Option<&CustomSensorEntry> {
        self.custom_sensors.iter().find(|c| c.name == name)
    }

    /// 某个传感器的显示名（考虑用户的改名）。
    #[must_use]
    pub fn display_name<'a>(&'a self, id: &'a str, hardware_name: &'a str) -> &'a str {
        self.override_for(id).and_then(|o| o.name.as_deref()).unwrap_or(hardware_name)
    }

    /// 某个传感器是否被用户隐藏。
    #[must_use]
    pub fn is_hidden(&self, id: &str) -> bool {
        self.override_for(id).is_some_and(|o| o.hidden)
    }

    /// 设置或取消隐藏某个传感器（同时清理无改名且未隐藏的空条目）。
    pub fn set_sensor_hidden(&mut self, id: &str, hidden: bool) {
        if let Some(existing) = self.sensor_overrides.iter_mut().find(|o| o.id == id) {
            existing.hidden = hidden;
            if !existing.hidden && existing.name.is_none() {
                self.sensor_overrides.retain(|o| o.id != id);
            }
        } else if hidden {
            self.sensor_overrides.push(SensorOverride { id: id.to_string(), name: None, hidden: true });
        }
    }

    #[must_use]
    pub fn override_for(&self, id: &str) -> Option<&SensorOverride> {
        self.sensor_overrides.iter().find(|o| o.id == id)
    }

    /// 校验配置。
    ///
    /// 返回的问题**不会**阻止程序运行：坏条目只影响自己，其余照常工作。
    /// 这是刻意的——用户改错一个温度源不应该让风扇失去控制。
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
        self.validate_curves(hardware, &mut issues);
        self.validate_custom_sensors(hardware, &mut issues);
        self.validate_controls(hardware, &mut issues);
        self.validate_sensor_overrides(&mut issues);
        issues
    }

    fn validate_curves(&self, hardware: &HardwareInventory, issues: &mut Vec<ConfigIssue>) {
        let curve_names = self.curve_names();
        let mut seen = BTreeSet::new();
        for curve in &self.curves {
            if curve.name.trim().is_empty() {
                issues.push(ConfigIssue::error("curves", "曲线名不能为空"));
                continue;
            }
            if !seen.insert(curve.name.clone()) {
                issues.push(ConfigIssue::error(curve.name.as_str(), "曲线名重复，只有第一个会生效"));
            }
            for source in curve.config.referenced_curves() {
                if !curve_names.contains(source.as_str()) {
                    issues.push(ConfigIssue::error(
                        curve.name.as_str(),
                        format!("引用了不存在的曲线 `{source}`"),
                    ));
                }
            }
            if let Some(source) = curve.config.temperature_source()
                && !hardware.temps.contains(source)
                && self.custom_sensor(source).is_none()
            {
                issues.push(ConfigIssue::warning(
                    curve.name.as_str(),
                    format!("温度源 `{source}` 在当前硬件上不存在"),
                ));
            }
            issues.extend(validate_curve_shape(curve));
        }
        for index in detect_curve_cycle(self) {
            issues.push(ConfigIssue::error(self.curves[index].name.as_str(), "曲线存在循环引用"));
        }
    }

    fn validate_custom_sensors(&self, hardware: &HardwareInventory, issues: &mut Vec<ConfigIssue>) {
        let mut seen = BTreeSet::new();
        for sensor in &self.custom_sensors {
            if sensor.name.trim().is_empty() {
                issues.push(ConfigIssue::error("custom_sensors", "自定义传感器必须有名字"));
                continue;
            }
            if !seen.insert(sensor.name.clone()) {
                issues.push(ConfigIssue::error(sensor.name.as_str(), "自定义传感器名重复，只有第一个会生效"));
            }
            for source in sensor.config.sources() {
                if !hardware.temps.contains(source) && self.custom_sensor(source).is_none() {
                    issues.push(ConfigIssue::warning(
                        sensor.name.as_str(),
                        format!("引用了不存在的传感器 `{source}`"),
                    ));
                }
            }
        }
        for index in detect_custom_sensor_cycle(self) {
            issues.push(ConfigIssue::error(
                self.custom_sensors[index].name.as_str(),
                "自定义传感器存在循环引用",
            ));
        }
    }

    fn validate_controls(&self, hardware: &HardwareInventory, issues: &mut Vec<ConfigIssue>) {
        let curve_names = self.curve_names();
        let mut seen = BTreeSet::new();
        for control in &self.controls {
            if control.id.trim().is_empty() {
                issues.push(ConfigIssue::error("controls", "控制点必须有 id"));
                continue;
            }
            if !seen.insert(control.id.clone()) {
                issues.push(ConfigIssue::error(control.id.clone(), "同一个控制点被配置了多次"));
            }
            self.validate_single_control(control, &curve_names, hardware, issues);
        }
    }

    fn validate_single_control(
        &self,
        control: &limefan_core::ControlConfig,
        curve_names: &BTreeSet<&str>,
        hardware: &HardwareInventory,
        issues: &mut Vec<ConfigIssue>,
    ) {
        if !hardware.controls.contains(&control.id) {
            issues.push(ConfigIssue::warning(control.id.clone(), "当前硬件上找不到这个控制点"));
        }
        match &control.curve {
            Some(name) if !curve_names.contains(name.as_str()) => {
                issues.push(ConfigIssue::error(control.id.clone(), format!("绑定了不存在的曲线 `{name}`")));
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
            issues.push(ConfigIssue::error(control.id.clone(), "stop_percent 不能大于 start_percent"));
        }
        if control.calibration.len() == 1 {
            issues.push(ConfigIssue::warning(control.id.clone(), "校准至少需要 2 个点才能启用 RPM 模式"));
        }
        if let Some(rpm) = &control.paired_rpm
            && !hardware.rpms.contains(rpm)
        {
            issues.push(ConfigIssue::warning(control.id.clone(), format!("配对的转速传感器 `{rpm}` 不存在")));
        }
        if let Some(percent) = control.failsafe_percent
            && !(0.0..=100.0).contains(&percent)
        {
            issues.push(ConfigIssue::error(control.id.clone(), "failsafe_percent 必须落在 0..=100"));
        }
    }

    fn validate_sensor_overrides(&self, issues: &mut Vec<ConfigIssue>) {
        let mut seen = BTreeSet::new();
        for entry in &self.sensor_overrides {
            if !seen.insert(entry.id.clone()) {
                issues.push(ConfigIssue::warning(
                    entry.id.clone(),
                    "同一个传感器的定制出现了多次，只有第一个会生效",
                ));
            }
        }
    }

    #[must_use]
    pub fn errors(&self, hardware: &HardwareInventory) -> Vec<ConfigIssue> {
        self.validate(hardware)
            .into_iter()
            .filter(|issue| issue.severity == limefan_core::Severity::Error)
            .collect()
    }
}

fn validate_curve_shape(curve: &CurveEntry) -> Vec<ConfigIssue> {
    let mut issues = Vec::new();
    let name = curve.name.as_str();
    match &curve.config {
        CurveConfig::Linear(cfg) => validate_temp_speed_range(
            name,
            cfg.min_temp,
            cfg.max_temp,
            "min_temp",
            "max_temp",
            cfg.min_speed,
            cfg.max_speed,
            &mut issues,
        ),
        CurveConfig::Graph(cfg) => {
            if cfg.points.len() < 2 {
                issues.push(ConfigIssue::error(name, "graph 曲线至少需要 2 个点"));
            }
            if cfg.points.iter().any(|p| !p.temp.is_finite() || !p.speed.is_finite()) {
                issues.push(ConfigIssue::error(name, "graph 曲线存在无效点"));
            }
        }
        CurveConfig::Trigger(cfg) => validate_temp_speed_range(
            name,
            cfg.idle_temp,
            cfg.load_temp,
            "idle_temp",
            "load_temp",
            cfg.idle_speed,
            cfg.load_speed,
            &mut issues,
        ),
        CurveConfig::Auto(cfg) => {
            if cfg.load_temp <= cfg.idle_temp {
                issues.push(ConfigIssue::error(name, "load_temp 必须大于 idle_temp"));
            }
            if cfg.max_speed < cfg.min_speed {
                issues.push(ConfigIssue::error(name, "max_speed 不能小于 min_speed"));
            }
            if cfg.step <= 0.0 {
                issues.push(ConfigIssue::error(name, "step 必须大于 0"));
            }
        }
        CurveConfig::Flat(cfg) if !cfg.percent.is_finite() => {
            issues.push(ConfigIssue::error(name, "percent 必须是有限值"));
        }
        CurveConfig::Mix(cfg) if cfg.curves.is_empty() => {
            issues.push(ConfigIssue::warning(name, "mix 曲线没有引用任何曲线"));
        }
        CurveConfig::Sync(cfg) if cfg.control.is_empty() => {
            issues.push(ConfigIssue::warning(name, "sync 曲线没有选择控制点"));
        }
        CurveConfig::Flat(_) | CurveConfig::Mix(_) | CurveConfig::Sync(_) => {}
    }
    issues
}

#[allow(clippy::too_many_arguments)]
fn validate_temp_speed_range(
    name: &str,
    low_temp: f32,
    high_temp: f32,
    low_label: &str,
    high_label: &str,
    low_speed: f32,
    high_speed: f32,
    issues: &mut Vec<ConfigIssue>,
) {
    if high_temp <= low_temp {
        issues.push(ConfigIssue::error(name, format!("{high_label} 必须大于 {low_label}")));
    }
    if let Some(message) = scale_warning(low_speed, high_speed) {
        issues.push(ConfigIssue::warning(name, message));
    }
}

fn scale_warning(low: f32, high: f32) -> Option<String> {
    if !low.is_finite() || !high.is_finite() {
        return Some("曲线速度包含非有限值".to_string());
    }
    if low > high {
        return Some("曲线的较低速度大于较高速度，可能会在阈值处跳变".to_string());
    }
    None
}

/// 曲线依赖成环时返回环上的下标。正常情况返回空。
#[must_use]
pub fn detect_curve_cycle(config: &LimefanConfig) -> Vec<usize> {
    let names: Vec<String> = config.curves.iter().map(|c| c.name.clone()).collect();
    let index = index_by_name(&names);
    let deps: Vec<Vec<usize>> = config
        .curves
        .iter()
        .map(|curve| {
            curve
                .config
                .referenced_curves()
                .iter()
                .filter_map(|name| index.get(name.as_str()).copied())
                .collect()
        })
        .collect();
    topological_order(&names, &deps).1
}

/// 自定义传感器依赖成环时返回环上的下标。
#[must_use]
pub fn detect_custom_sensor_cycle(config: &LimefanConfig) -> Vec<usize> {
    let names: Vec<String> = config.custom_sensors.iter().map(|c| c.name.clone()).collect();
    let index = index_by_name(&names);
    let deps: Vec<Vec<usize>> = config
        .custom_sensors
        .iter()
        .map(|sensor| {
            sensor.config.sources().iter().filter_map(|source| index.get(source.as_str()).copied()).collect()
        })
        .collect();
    topological_order(&names, &deps).1
}

/// 硬件清单：校验配置时用来判断"这个传感器在这里存在吗"。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HardwareInventory {
    pub temps: BTreeSet<SensorId>,
    pub rpms: BTreeSet<SensorId>,
    pub controls: BTreeSet<SensorId>,
}

impl HardwareInventory {
    pub fn add_temperature(&mut self, id: &str) {
        self.temps.insert(id.to_string());
    }

    pub fn add_rpm(&mut self, id: &str) {
        self.rpms.insert(id.to_string());
    }

    /// 加入一个控制点及其配对转速。
    pub fn add_control(&mut self, id: &str, paired_rpm: Option<&str>) {
        self.controls.insert(id.to_string());
        if let Some(rpm) = paired_rpm {
            self.rpms.insert(rpm.to_string());
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.temps.is_empty() && self.rpms.is_empty() && self.controls.is_empty()
    }
}

/// 按依赖关系排序（Kahn）。返回 `(有序下标, 因成环而无法排序的下标)`。
///
/// 曲线可以引用曲线（mix），自定义传感器可以引用自定义传感器，所以两者都需要
/// 拓扑排序。成环时把它当作配置错误暴露出来，而不是死循环。
#[must_use]
pub fn topological_order(names: &[String], dependencies: &[Vec<usize>]) -> (Vec<usize>, Vec<usize>) {
    let n = names.len();
    let mut indegree = vec![0usize; n];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (index, deps) in dependencies.iter().enumerate() {
        let mut unique: BTreeSet<usize> = BTreeSet::new();
        for &dep in deps {
            // 自引用也算环：它是明确的配置错误，早点报出来比默默读上一拍的值好。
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
    let placed: BTreeSet<usize> = ordered.iter().copied().collect();
    let cyclic = (0..n).filter(|i| !placed.contains(i)).collect();
    (ordered, cyclic)
}

/// 把名字映射成下标（重名时保留第一个）。
#[must_use]
pub fn index_by_name(names: &[String]) -> std::collections::BTreeMap<String, usize> {
    let mut map = std::collections::BTreeMap::new();
    for (index, name) in names.iter().enumerate() {
        map.entry(name.clone()).or_insert(index);
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use limefan_core::{CurvePoint, GraphConfig, LinearConfig};

    fn inventory() -> HardwareInventory {
        let mut inv = HardwareInventory::default();
        inv.add_temperature("/amdcpu/0/temperature/0");
        inv.add_control("/lpc/nct6687d/control/0", Some("/lpc/nct6687d/fan/0"));
        inv
    }

    fn graph(source: &str) -> CurveConfig {
        CurveConfig::Graph(GraphConfig { temperature_source: source.into(), ..Default::default() })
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
        assert!(config.validate(&inventory()).iter().any(|i| i.message.contains("不存在的曲线")));
    }

    #[test]
    fn detects_duplicate_curve_names() {
        let config = LimefanConfig {
            curves: vec![
                CurveEntry::new("a", graph("/amdcpu/0/temperature/0")),
                CurveEntry::new("a", graph("/amdcpu/0/temperature/0")),
            ],
            ..Default::default()
        };
        assert!(config.validate(&inventory()).iter().any(|i| i.message.contains("曲线名重复")));
    }

    #[test]
    fn warns_about_unknown_temperature_source() {
        let config =
            LimefanConfig { curves: vec![CurveEntry::new("a", graph("/nope"))], ..Default::default() };
        assert!(config.validate(&inventory()).iter().any(|i| i.message.contains("不存在")));
    }

    #[test]
    fn custom_sensor_counts_as_valid_temperature_source() {
        let config = LimefanConfig {
            curves: vec![CurveEntry::new("a", graph("平滑"))],
            custom_sensors: vec![CustomSensorEntry::new(
                "平滑",
                CustomSensorConfig::TimeAverage { sensor: "/amdcpu/0/temperature/0".into(), window: 5 },
            )],
            ..Default::default()
        };
        let issues = config.validate(&inventory());
        assert!(!issues.iter().any(|i| i.message.contains("不存在")), "{issues:?}");
    }

    #[test]
    fn detects_curve_cycle() {
        let config = LimefanConfig {
            curves: vec![
                CurveEntry::new(
                    "a",
                    CurveConfig::Mix(limefan_core::MixConfig {
                        function: limefan_core::MixFunction::Max,
                        curves: vec!["b".into()],
                    }),
                ),
                CurveEntry::new(
                    "b",
                    CurveConfig::Mix(limefan_core::MixConfig {
                        function: limefan_core::MixFunction::Max,
                        curves: vec!["a".into()],
                    }),
                ),
            ],
            ..Default::default()
        };
        assert_eq!(detect_curve_cycle(&config).len(), 2);
        assert!(config.validate(&inventory()).iter().any(|i| i.message.contains("循环引用")));
    }

    #[test]
    fn detects_custom_sensor_cycle() {
        let config = LimefanConfig {
            custom_sensors: vec![
                CustomSensorEntry::new(
                    "A",
                    CustomSensorConfig::Offset { sensor: "B".into(), offset: 1.0, proportional: false },
                ),
                CustomSensorEntry::new(
                    "B",
                    CustomSensorConfig::Offset { sensor: "A".into(), offset: 1.0, proportional: false },
                ),
            ],
            ..Default::default()
        };
        assert_eq!(detect_custom_sensor_cycle(&config).len(), 2);
    }

    #[test]
    fn self_reference_is_a_cycle_not_a_panic() {
        let config = LimefanConfig {
            custom_sensors: vec![CustomSensorEntry::new(
                "A",
                CustomSensorConfig::Offset { sensor: "A".into(), offset: 1.0, proportional: false },
            )],
            ..Default::default()
        };
        assert_eq!(detect_custom_sensor_cycle(&config), vec![0]);
    }

    #[test]
    fn topological_order_resolves_dependencies() {
        let names = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let deps = vec![vec![], vec![0], vec![1]];
        let (ordered, cyclic) = topological_order(&names, &deps);
        assert!(cyclic.is_empty());
        let pos = |name: &str| ordered.iter().position(|i| names[*i] == name).unwrap();
        assert!(pos("a") < pos("b"));
        assert!(pos("b") < pos("c"));
    }

    #[test]
    fn invalid_curve_shapes_are_reported() {
        let config = LimefanConfig {
            curves: vec![
                CurveEntry::new(
                    "linear",
                    CurveConfig::Linear(LinearConfig {
                        min_temp: 80.0,
                        max_temp: 20.0,
                        temperature_source: "/amdcpu/0/temperature/0".into(),
                        ..Default::default()
                    }),
                ),
                CurveEntry::new(
                    "graph",
                    CurveConfig::Graph(GraphConfig {
                        points: vec![CurvePoint::new(40.0, 20.0)],
                        temperature_source: "/amdcpu/0/temperature/0".into(),
                        ..Default::default()
                    }),
                ),
            ],
            ..Default::default()
        };
        let issues = config.validate(&inventory());
        assert!(issues.iter().any(|i| i.message.contains("max_temp")));
        assert!(issues.iter().any(|i| i.message.contains("至少需要 2 个点")));
    }

    #[test]
    fn oversized_graph_points_are_reported() {
        let config = LimefanConfig {
            curves: vec![CurveEntry::new(
                "g",
                CurveConfig::Graph(GraphConfig {
                    points: vec![CurvePoint::new(f32::NAN, 10.0)],
                    temperature_source: "/amdcpu/0/temperature/0".into(),
                    ..Default::default()
                }),
            )],
            ..Default::default()
        };
        assert!(config.validate(&inventory()).iter().any(|i| i.message.contains("无效点")));
    }

    #[test]
    fn display_name_prefers_user_override() {
        let config = LimefanConfig {
            sensor_overrides: vec![SensorOverride {
                id: "/amdcpu/0/temperature/0".into(),
                name: Some("处理器".into()),
                hidden: false,
            }],
            ..Default::default()
        };
        assert_eq!(config.display_name("/amdcpu/0/temperature/0", "CPU (Tctl/Tdie)"), "处理器");
        assert_eq!(config.display_name("/other", "Other"), "Other");
        assert!(!config.is_hidden("/amdcpu/0/temperature/0"));
    }
}
