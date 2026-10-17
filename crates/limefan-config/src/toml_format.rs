// SPDX-License-Identifier: GPL-3.0-or-later
//! TOML 读写。
//!
//! 选择 TOML 而不是 JSON 的原因很实际：这个文件是给**人**看的。
//! 用户会想加一行注释解释"为什么这里设成 70 度"，会在论坛里贴出配置片段，
//! 会用 git 版本化自己的配置。JSON 做不到这些，而 TOML 是为此而生的。
//!
//! 读写策略：
//!
//! * **读**：先解析成 `toml::Table`，跑迁移链，再反序列化。未知字段被忽略而不是报错，
//!   这样未来版本回退到旧版本运行时不会立刻炸掉。
//! * **写**：原子替换（先写临时文件再 rename），避免磁盘写一半留下半个配置文件。
//! * 生成的文件带一段说明头，里面写清楚"这个文件可以手改"。

use std::path::{Path, PathBuf};

use crate::migrate::MigrateError;
use crate::model::LimefanConfig;

/// 生成的配置文件头部说明。
const HEADER: &str = "\
# limefan 配置文件
#
# 这个文件可以直接手工编辑；limefan 会在启动时读取它，并报告语法错误所在的行。
# 常用单位：温度 = 摄氏度，转速 = RPM，占空比 = 0..100 的百分比。
# 所有 *_ticks 参数的单位是控制周期（1 秒）。
#
# 详细字段说明见 https://github.com/limefan/limefan/blob/main/docs/control-semantics.md
";

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("读取 {path} 失败：{source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("写入 {path} 失败：{source}")]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{path} 不是合法的 TOML：{source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: Box<toml::de::Error>,
    },
    #[error("配置序列化失败：{0}")]
    Serialize(#[from] toml::ser::Error),
    #[error("配置排版失败：{0}")]
    Format(#[from] toml_edit::TomlError),
    #[error("{0}")]
    Migrate(#[from] MigrateError),
    #[error("{0}")]
    Profile(String),
}

impl ConfigError {
    /// 出错的配置文件名（用于 UI 提示）；来自"校验"类错误时为 `None`。
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::Read { path, .. } | Self::Write { path, .. } | Self::Parse { path, .. } => {
                Some(path.as_path())
            }
            _ => None,
        }
    }
}

/// 解析（含版本迁移）。
///
/// `origin` 只用于错误信息，可以是真实路径，也可以是 `<memory>` 之类。
pub fn parse_with_origin(text: &str, origin: &Path) -> Result<LimefanConfig, ConfigError> {
    let mut table: toml::Table = text
        .parse()
        .map_err(|source| ConfigError::Parse { path: origin.to_path_buf(), source: Box::new(source) })?;
    crate::migrate::migrate(&mut table)?;
    let config: LimefanConfig = table
        .try_into()
        .map_err(|source| ConfigError::Parse { path: origin.to_path_buf(), source: Box::new(source) })?;
    Ok(config)
}

/// 解析内存里的配置文本。
pub fn parse(text: &str) -> Result<LimefanConfig, ConfigError> {
    parse_with_origin(text, Path::new("<memory>"))
}

/// 序列化成带说明头的 TOML 文本。
///
/// 分两步：先用 serde 拿到结构正确的 TOML，再做一遍"排版"——
/// 把若干个小的嵌套表（曲线上的 `points`、`hysteresis`，控制点上的 `calibration`）
/// 折叠成内联表。原因很直接：serde 会把 `Vec<Struct>` 一律写成 `[[curves.points]]`，
/// 于是一条 4 个点的曲线要占 12 行；折叠成
/// `points = [{ temp = 40.0, speed = 20.0 }, ...]` 之后一屏能看完一套配置，
/// 手工编辑和 diff 都舒服得多。
pub fn to_toml_string(config: &LimefanConfig) -> Result<String, ConfigError> {
    let mut document: toml_edit::DocumentMut = toml::to_string(config)?.parse()?;
    inline_nested_tables(&mut document);
    Ok(format!("{HEADER}\n{document}"))
}

/// 需要折叠成内联表的 `(父表, 子表)` 组合。
const INLINE_WHERE: &[(&str, &str)] =
    &[("curves", "points"), ("curves", "hysteresis"), ("controls", "calibration")];

fn inline_nested_tables(document: &mut toml_edit::DocumentMut) {
    for (parent, child) in INLINE_WHERE {
        let Some(parent_item) = document.get_mut(parent) else {
            continue;
        };
        // 父项有两种可能：`[[curves]]`（数组表）或 `[curves]`（普通表）。
        match parent_item {
            toml_edit::Item::ArrayOfTables(tables) => {
                for table in tables.iter_mut() {
                    inline_child(table, child);
                }
            }
            toml_edit::Item::Table(table) => inline_child(table, child),
            _ => {}
        }
    }
}

/// 把一组 `Item` 组成内联表。
///
/// 手工设置装饰而不是依赖 toml_edit 的默认值：默认值只在"从源码重新编码"时
/// 才会补上空格，我们这里是凭空构造的值，必须自己给出 prefix/suffix，否则
/// 会渲染成 `{ temp = 40.0, speed = 20.0}`（右花括号前少一个空格）。
fn build_inline_table<'a>(
    entries: impl Iterator<Item = (&'a str, &'a toml_edit::Item)>,
) -> toml_edit::InlineTable {
    let entries: Vec<(&str, &toml_edit::Item)> = entries.collect();
    let last = entries.len().saturating_sub(1);
    let mut inline = toml_edit::InlineTable::new();
    for (index, (name, item)) in entries.into_iter().enumerate() {
        let Some(value) = item.as_value() else {
            continue;
        };
        // 手工设置装饰而不是依赖 toml_edit 的默认值：默认值只在"从源码重新编码"
        // 时才会补空格，我们这里是凭空构造的值，必须自己给出 prefix/suffix，
        // 否则会渲染成 `{ temp = 40.0, speed = 20.0}`（右花括号前少一个空格）。
        let mut value = value.clone();
        value.decor_mut().set_prefix(" ");
        value.decor_mut().set_suffix(if index == last { " " } else { "" });
        inline.insert(name, value);
    }
    inline
}

fn inline_child(table: &mut toml_edit::Table, key: &str) {
    match table.get_mut(key) {
        // `[[curves.points]]`（数组表）→ `points = [{ ... }, { ... }]`
        Some(toml_edit::Item::ArrayOfTables(tables)) => {
            let mut array = toml_edit::Array::new();
            array.set_trailing_comma(false);
            array.set_trailing("");
            for entry in tables.iter() {
                let inline = build_inline_table(entry.iter());
                array.push(toml_edit::Value::InlineTable(inline));
            }
            table.insert(key, toml_edit::Item::Value(toml_edit::Value::Array(array)));
        }
        // `[curves.hysteresis]`（子表）→ `hysteresis = { ... }`
        Some(toml_edit::Item::Table(sub)) => {
            let inline = build_inline_table(sub.iter());
            table.insert(key, toml_edit::Item::Value(toml_edit::Value::InlineTable(inline)));
        }
        _ => {}
    }
}

/// 从文件读取（含版本迁移）。
pub fn load(path: impl AsRef<Path>) -> Result<LimefanConfig, ConfigError> {
    let path = path.as_ref();
    let text = std::fs::read_to_string(path)
        .map_err(|source| ConfigError::Read { path: path.to_path_buf(), source })?;
    parse_with_origin(&text, path)
}

/// 原子写入文本文件（自动创建父目录）。
pub fn write_atomic(path: impl AsRef<Path>, text: &str) -> Result<(), ConfigError> {
    let path = path.as_ref();
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|source| ConfigError::Write { path: parent.to_path_buf(), source })?;
    }
    let temporary = temporary_path(path);
    std::fs::write(&temporary, text.as_bytes())
        .map_err(|source| ConfigError::Write { path: temporary.clone(), source })?;
    // 同目录内 rename 是原子的（Windows 上 MoveFileEx 会覆盖已存在的目标），
    // 所以不会出现"读到一个被写了一半的配置"。
    std::fs::rename(&temporary, path).map_err(|source| {
        let _ = std::fs::remove_file(&temporary);
        ConfigError::Write { path: path.to_path_buf(), source }
    })
}

/// 原子写入文件（自动创建父目录）。
pub fn save(path: impl AsRef<Path>, config: &LimefanConfig) -> Result<(), ConfigError> {
    write_atomic(path, &to_toml_string(config)?)
}

fn temporary_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().map_or_else(|| "config".into(), |n| n.to_os_string());
    name.push(".tmp");
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{CurveEntry, CustomSensorEntry, FORMAT_VERSION, SensorOverride};
    use limefan_core::{
        ControlConfig, CurveConfig, CurvePoint, CustomSensorConfig, GraphConfig, HysteresisConfig, MixConfig,
        MixFunction,
    };

    fn sample() -> LimefanConfig {
        LimefanConfig {
            curves: vec![
                CurveEntry::new(
                    "CPU",
                    CurveConfig::Graph(GraphConfig {
                        points: vec![CurvePoint::new(40.0, 20.0), CurvePoint::new(80.0, 100.0)],
                        temperature_source: "/amdcpu/0/temperature/0".into(),
                        hysteresis: HysteresisConfig::default(),
                    }),
                ),
                CurveEntry::new(
                    "Case",
                    CurveConfig::Mix(MixConfig { function: MixFunction::Max, curves: vec!["CPU".into()] }),
                ),
            ],
            controls: vec![ControlConfig {
                id: "/lpc/nct6687d/control/0".into(),
                name: "CPU Fan".into(),
                enabled: true,
                curve: Some("CPU".into()),
                paired_rpm: Some("/lpc/nct6687d/fan/0".into()),
                start_percent: 30.0,
                stop_percent: 20.0,
                ..Default::default()
            }],
            custom_sensors: vec![CustomSensorEntry::new(
                "CPU 平滑",
                CustomSensorConfig::TimeAverage { sensor: "/amdcpu/0/temperature/0".into(), window: 5 },
            )],
            sensor_overrides: vec![SensorOverride {
                id: "/amdcpu/0/temperature/0".into(),
                name: Some("处理器".into()),
                hidden: false,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn round_trip_preserves_everything() {
        let config = sample();
        let text = to_toml_string(&config).unwrap();
        let back = parse(&text).unwrap();
        assert_eq!(config, back);
    }

    #[test]
    fn output_is_snake_case_and_readable() {
        let text = to_toml_string(&sample()).unwrap();
        assert!(text.starts_with("# limefan 配置文件"), "应当带说明头");
        assert!(text.contains("[[curves]]"), "曲线应当是数组表：\n{text}");
        assert!(text.contains("type = \"graph\""));
        assert!(text.contains("temperature_source = "), "字段名应当是 snake_case：\n{text}");
        assert!(text.contains("points = [{ temp = 40.0, speed = 20.0 }"), "曲线点应当折叠成内联表：\n{text}");
        assert!(text.contains("hysteresis = { up_c = 2.0, down_c = 2.0"), "迟滞应当折叠成内联表：\n{text}");
        assert!(!text.contains("[[curves.points]]"), "不应出现数组表形式的点：\n{text}");
        assert!(text.contains("[[controls]]"));
        assert!(text.contains("[[custom_sensors]]"));
        assert!(text.contains("[[sensor_overrides]]"));
        assert!(!text.contains("temperatureSource"), "不应出现 camelCase");
        assert!(!text.contains("format_version = 0"));
    }

    #[test]
    fn optional_fields_are_omitted() {
        let config = LimefanConfig {
            controls: vec![ControlConfig {
                id: "/lpc/x/control/0".into(),
                name: "x".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let text = to_toml_string(&config).unwrap();
        assert!(!text.contains("curve ="), "未绑定曲线不应写出 curve：\n{text}");
        assert!(!text.contains("paired_rpm"), "没有配对转速不应写出该字段");
        assert!(!text.contains("calibration"), "空校准表不应写出");
        assert!(!text.contains("failsafe_percent"));
    }

    #[test]
    fn empty_config_round_trips() {
        let text = to_toml_string(&LimefanConfig::empty()).unwrap();
        let back = parse(&text).unwrap();
        assert_eq!(back.format_version, FORMAT_VERSION);
        assert!(back.curves.is_empty() && back.controls.is_empty());
    }

    #[test]
    fn comments_and_unknown_fields_are_tolerated() {
        let text = format!(
            r#"
# 我自己的备注
format_version = {FORMAT_VERSION}
future_field = "来自更新版本"

[[curves]]
name = "a"
type = "flat"
percent = 40.0
"#
        );
        let config = parse(&text).unwrap();
        assert_eq!(config.curves.len(), 1);
    }

    #[test]
    fn missing_version_is_migrated() {
        let text = "[[curves]]\nname = \"a\"\ntype = \"flat\"\npercent = 40.0\n";
        let config = parse(text).unwrap();
        assert_eq!(config.format_version, FORMAT_VERSION);
    }

    #[test]
    fn syntax_error_reports_the_origin_path() {
        let error = parse_with_origin("[[curves]\n", Path::new("C:/x/limefan.toml")).unwrap_err();
        assert_eq!(error.path(), Some(Path::new("C:/x/limefan.toml")));
        assert!(matches!(error, ConfigError::Parse { .. }));
    }

    #[test]
    fn graph_without_points_is_rejected_with_a_useful_message() {
        let text = format!(
            "format_version = {FORMAT_VERSION}\n[[curves]]\nname = \"a\"\ntype = \"graph\"\n\
             temperature_source = \"/x/temp\"\n"
        );
        let error = parse(&text).unwrap_err();
        assert!(error.to_string().contains("points"), "错误信息应当点出缺哪个字段：{error}");
    }

    #[test]
    fn every_other_curve_field_can_be_omitted() {
        // 除了 id / points，其它字段都应当有默认值，让手写配置尽量短。
        let text = format!(
            r#"
format_version = {FORMAT_VERSION}
[[curves]]
name = "l"
type = "linear"
[[curves]]
name = "f"
type = "flat"
[[curves]]
name = "m"
type = "mix"
[[controls]]
id = "/lpc/x/control/0"
"#
        );
        let config = parse(&text).unwrap();
        assert_eq!(config.curves.len(), 3);
        assert_eq!(config.controls.len(), 1);
        assert!(!config.controls[0].enabled);
    }

    #[test]
    fn unknown_curve_type_is_a_parse_error_not_a_panic() {
        let text = format!("format_version = {FORMAT_VERSION}\n[[curves]]\nname = \"a\"\ntype = \"nope\"\n");
        assert!(parse(&text).is_err());
    }

    #[test]
    fn save_then_load_round_trip_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("limefan.toml");
        let config = sample();
        save(&path, &config).unwrap();
        assert!(path.exists());
        assert!(!dir.path().join("nested").join("limefan.toml.tmp").exists(), "临时文件必须被清理");
        assert_eq!(load(&path).unwrap(), config);
    }

    #[test]
    fn save_overwrites_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("limefan.toml");
        save(&path, &LimefanConfig::empty()).unwrap();
        save(&path, &sample()).unwrap();
        assert_eq!(load(&path).unwrap(), sample());
    }

    #[test]
    fn load_reports_a_missing_file() {
        let error = load("/definitely/not/here/limefan.toml").unwrap_err();
        assert!(matches!(error, ConfigError::Read { .. }));
    }
}
