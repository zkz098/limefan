// SPDX-License-Identifier: GPL-3.0-or-later
//! limefan 配置层：TOML 读写、校验、版本迁移、profile 管理。
//!
//! 这一层的职责边界很明确：**只处理"配置是什么"，不处理"配置怎么用"**。
//! 它不依赖 Windows、不依赖 UI、也不依赖引擎；引擎反过来依赖它。
//!
//! ```text
//!   limefan-core  ←  limefan-config  ←  limefan-engine  ←  {cli, service, ui}
//!                      ↑
//!              人类可读的 TOML 文件
//! ```
//!
//! # 三件事
//!
//! * [`model`]：配置的**结构**（同时也是 TOML 文件的结构，刻意不做 DTO 层）；
//! * [`toml_format`]：读写（原子替换、带说明头、未知字段容忍）；
//! * [`migrate`]：版本迁移链，保证老配置文件继续可用；
//! * [`profiles`]：多套配置的目录布局与"当前用哪套"的状态。
//!
//! # 例子
//!
//! ```no_run
//! use limefan_config::{LimefanConfig, ProfileStore, validate_profile_name};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let store = ProfileStore::discover();
//! let name = store.ensure_default(LimefanConfig::empty)?;
//! let config = store.load(&name)?;
//! println!("{}：{} 条曲线", validate_profile_name(&name)?, config.curves.len());
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]
#![warn(missing_debug_implementations, rust_2018_idioms)]

pub mod fancontrol_import;
pub mod migrate;
pub mod model;
pub mod profiles;
pub mod rules;
pub mod sensor_filter;
pub mod toml_format;

pub use fancontrol_import::{ImportReport, import_fancontrol_file, import_fancontrol_json};
pub use migrate::{MIGRATIONS, MIN_SUPPORTED_VERSION, MigrateError, migrate};
pub use model::{
    CurveEntry, CustomSensorEntry, FORMAT_VERSION, HardwareInventory, LimefanConfig, SafetyConfig,
    SensorOverride, detect_curve_cycle, detect_custom_sensor_cycle, index_by_name, topological_order,
};
pub use profiles::{
    APP_DIR, DEFAULT_PROFILE, PROFILE_EXTENSION, PROFILES_DIR, ProfileInfo, ProfileStore, STATE_FILE, State,
    validate_profile_name,
};
pub use rules::{
    AutoProfileRule, RULES_FILE, RuleContext, RuleEvaluator, RuleTransition, RuleTrigger, RulesConfig,
    load_rules, rules_path, save_rules,
};
pub use sensor_filter::{SuspectReason, classify_sensor_suspect, is_spd_pseudo_temp};
pub use toml_format::{ConfigError, load, parse, save, to_toml_string, write_atomic};
