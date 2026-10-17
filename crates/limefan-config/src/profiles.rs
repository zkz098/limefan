// SPDX-License-Identifier: GPL-3.0-or-later
//! Profile（配置档）管理。
//!
//! 用户会想要多套配置："日常静音""渲染""游戏"。每套就是一个 TOML 文件，
//! 放在同一个目录里：
//!
//! ```text
//! %APPDATA%/limefan/            （Windows）
//! ~/.config/limefan/            （Linux）
//!   profiles/
//!     静音.toml
//!     渲染.toml
//!   state.toml                  # 记住当前用的是哪一套
//! ```
//!
//! 为什么不把 `current_profile` 写进每个 profile 里：那是**应用状态**而不是**配置**。
//! 用户把 profiles 目录拷到另一台机器上时，不应该连带"上次用的是哪个"一起带过去。

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::model::LimefanConfig;
use crate::toml_format::{self, ConfigError};

/// 应用目录名。
pub const APP_DIR: &str = "limefan";
/// 子目录名。
pub const PROFILES_DIR: &str = "profiles";
/// profile 文件扩展名。
pub const PROFILE_EXTENSION: &str = "toml";
/// 应用状态文件名。
pub const STATE_FILE: &str = "state.toml";
/// 首次运行时创建的 profile 名。
pub const DEFAULT_PROFILE: &str = "default";

/// 应用状态（与配置分开存放）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct State {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_profile: Option<String>,
}

/// `profile list` 需要的信息。
#[derive(Debug, Clone, PartialEq)]
pub struct ProfileInfo {
    pub name: String,
    pub path: PathBuf,
    /// 是否是当前使用的 profile。
    pub current: bool,
    pub curves: usize,
    pub controls: usize,
    pub custom_sensors: usize,
    pub modified: Option<SystemTime>,
    /// 读取失败的原因（例如文件被写坏）。`None` 表示这个 profile 是好的。
    pub error: Option<String>,
}

impl ProfileInfo {
    #[must_use]
    pub const fn is_valid(&self) -> bool {
        self.error.is_none()
    }
}

/// 一个 profile 目录。
#[derive(Debug, Clone)]
pub struct ProfileStore {
    root: PathBuf,
}

impl ProfileStore {
    /// 按平台约定找出配置目录。
    ///
    /// * Windows：`%APPDATA%\limefan`
    /// * macOS：`$HOME/Library/Application Support/limefan`
    /// * 其它：`$XDG_CONFIG_HOME/limefan`（回退到 `$HOME/.config/limefan`）
    ///
    /// 环境变量不提供时回退到当前目录下的 `./limefan`，这样便携版
    /// （解压即用、不写系统目录）也能工作。
    #[must_use]
    pub fn default_root() -> PathBuf {
        if cfg!(target_os = "windows") {
            if let Some(appdata) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
                return PathBuf::from(appdata).join(APP_DIR);
            }
        } else if cfg!(target_os = "macos") {
            if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
                return PathBuf::from(home).join("Library/Application Support").join(APP_DIR);
            }
        } else if let Some(config) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(config).join(APP_DIR);
        } else if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home).join(".config").join(APP_DIR);
        }
        PathBuf::from(APP_DIR)
    }

    /// 用平台默认目录创建。
    #[must_use]
    pub fn discover() -> Self {
        Self::open(Self::default_root())
    }

    /// 用指定目录创建（测试与便携模式）。
    #[must_use]
    pub fn open(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub fn profiles_dir(&self) -> PathBuf {
        self.root.join(PROFILES_DIR)
    }

    #[must_use]
    pub fn state_path(&self) -> PathBuf {
        self.root.join(STATE_FILE)
    }

    /// profile 文件路径。名字非法时返回错误（**不**做路径拼接，避免目录穿越）。
    pub fn profile_path(&self, name: &str) -> Result<PathBuf, ConfigError> {
        let name = validate_profile_name(name)?;
        Ok(self.profiles_dir().join(format!("{name}.{PROFILE_EXTENSION}")))
    }

    /// 列出全部 profile（按名字排序，当前项标 `current`）。
    pub fn list(&self) -> Result<Vec<ProfileInfo>, ConfigError> {
        let directory = self.profiles_dir();
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            // 目录还不存在 = 用户还没创建过任何 profile，这不是错误。
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(source) => return Err(ConfigError::Read { path: directory, source }),
        };
        let current = self.current().ok().flatten();
        let mut infos = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some(PROFILE_EXTENSION) {
                continue;
            }
            let Some(name) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let (counts, error) = match toml_format::load(&path) {
                Ok(config) => {
                    ((config.curves.len(), config.controls.len(), config.custom_sensors.len()), None)
                }
                Err(error) => ((0, 0, 0), Some(error.to_string())),
            };
            infos.push(ProfileInfo {
                name: name.to_string(),
                path: path.clone(),
                current: current.as_deref().is_some_and(|c| c.eq_ignore_ascii_case(name)),
                curves: counts.0,
                controls: counts.1,
                custom_sensors: counts.2,
                modified: entry.metadata().ok().and_then(|m| m.modified().ok()),
                error,
            });
        }
        infos.sort_by_key(|info| info.name.to_lowercase());
        Ok(infos)
    }

    /// 读取一个 profile（按名字，大小写不敏感匹配已存在的文件）。
    pub fn load(&self, name: &str) -> Result<LimefanConfig, ConfigError> {
        let path = self.resolve_existing(name).unwrap_or(self.profile_path(name)?);
        toml_format::load(path)
    }

    /// 写入一个 profile，返回文件路径。
    pub fn save(&self, name: &str, config: &LimefanConfig) -> Result<PathBuf, ConfigError> {
        // 已存在同名（忽略大小写）的文件时改写它，避免在大小写不敏感的文件系统上产生
        // "两个名字同一个文件"的混乱。
        let path = self.resolve_existing(name).unwrap_or(self.profile_path(name)?);
        toml_format::save(&path, config)?;
        Ok(path)
    }

    /// 删除一个 profile。返回是否真的删掉了文件。
    pub fn delete(&self, name: &str) -> Result<bool, ConfigError> {
        let Some(path) = self.resolve_existing(name) else {
            return Ok(false);
        };
        std::fs::remove_file(&path).map_err(|source| ConfigError::Write { path: path.clone(), source })?;
        if self.current()?.as_deref().is_some_and(|c| c.eq_ignore_ascii_case(name)) {
            self.set_current(None)?;
        }
        Ok(true)
    }

    /// 改名。目标已存在时返回错误，避免静默覆盖用户的配置。
    pub fn rename(&self, from: &str, to: &str) -> Result<PathBuf, ConfigError> {
        let to = validate_profile_name(to)?;
        let Some(source) = self.resolve_existing(from) else {
            return Err(ConfigError::Profile(format!("找不到 profile `{from}`")));
        };
        if self.resolve_existing(to).is_some() {
            return Err(ConfigError::Profile(format!("profile `{to}` 已经存在")));
        }
        let destination = self.profile_path(to)?;
        std::fs::rename(&source, &destination)
            .map_err(|error| ConfigError::Write { path: destination.clone(), source: error })?;
        if self.current()?.as_deref().is_some_and(|c| c.eq_ignore_ascii_case(from)) {
            self.set_current(Some(to))?;
        }
        Ok(destination)
    }

    /// 当前使用的 profile 名。
    pub fn current(&self) -> Result<Option<String>, ConfigError> {
        let path = self.state_path();
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(ConfigError::Read { path, source }),
        };
        let state: State = toml::from_str(&text)
            .map_err(|source| ConfigError::Parse { path: path.clone(), source: Box::new(source) })?;
        Ok(state.current_profile)
    }

    /// 记住当前使用的 profile（`None` = 清除）。
    pub fn set_current(&self, name: Option<&str>) -> Result<(), ConfigError> {
        if let Some(name) = name {
            validate_profile_name(name)?;
        }
        let state = State { current_profile: name.map(str::to_string) };
        let body = toml::to_string_pretty(&state)?;
        toml_format::write_atomic(self.state_path(), &body)
    }

    /// 首次运行时创建一个默认 profile。返回它的名字。
    ///
    /// `template` 由调用方提供（CLI 用示例配置、UI 用引导式设置的结果），
    /// 这样这个 crate 不需要知道"什么样的配置是合理的"。
    pub fn ensure_default(&self, template: impl FnOnce() -> LimefanConfig) -> Result<String, ConfigError> {
        if let Some(current) = self.current()?
            && self.resolve_existing(&current).is_some()
        {
            return Ok(current);
        }
        let existing = self.list()?;
        if let Some(first) = existing.iter().find(|info| info.is_valid()) {
            self.set_current(Some(&first.name))?;
            return Ok(first.name.clone());
        }
        self.save(DEFAULT_PROFILE, &template())?;
        self.set_current(Some(DEFAULT_PROFILE))?;
        Ok(DEFAULT_PROFILE.to_string())
    }

    /// 在已存在的 profile 里按名字找实际文件（大小写不敏感）。
    fn resolve_existing(&self, name: &str) -> Option<PathBuf> {
        let wanted = name.trim();
        let directory = self.profiles_dir();
        let entries = std::fs::read_dir(&directory).ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some(PROFILE_EXTENSION) {
                continue;
            }
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                && stem.eq_ignore_ascii_case(wanted)
            {
                return Some(path);
            }
        }
        None
    }
}

/// Windows 上保留的设备名，不能作为文件名。
const RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9",
    "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// 校验 profile 名并返回去掉首尾空白后的形式。
///
/// 这里卡得很紧是有意的：profile 名会**参与路径拼接**，放松校验就等于给了
/// 一个目录穿越的入口（`../../Windows/System32/x`）。所以宁可拒绝，
/// 也不做"过滤掉坏字符"这种看起来友好的处理——静默改名字会让用户困惑。
pub fn validate_profile_name(name: &str) -> Result<&str, ConfigError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(ConfigError::Profile("profile 名不能为空".into()));
    }
    if trimmed.chars().count() > 64 {
        return Err(ConfigError::Profile("profile 名不能超过 64 个字符".into()));
    }
    if let Some(bad) = trimmed
        .chars()
        .find(|c| c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
    {
        return Err(ConfigError::Profile(format!("profile 名不能包含 `{bad}`")));
    }
    if trimmed.starts_with('.') || trimmed.ends_with('.') {
        return Err(ConfigError::Profile("profile 名不能以点号开头或结尾".into()));
    }
    let upper = trimmed.to_ascii_uppercase();
    if RESERVED_NAMES.contains(&upper.as_str()) {
        return Err(ConfigError::Profile(format!("`{trimmed}` 是系统保留名，不能作为 profile 名")));
    }
    Ok(trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, ProfileStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = ProfileStore::open(dir.path().join("limefan"));
        (dir, store)
    }

    fn config_with(curve_name: &str) -> LimefanConfig {
        LimefanConfig {
            curves: vec![crate::model::CurveEntry::new(
                curve_name,
                limefan_core::CurveConfig::Flat(limefan_core::FlatConfig { percent: 40.0 }),
            )],
            ..Default::default()
        }
    }

    #[test]
    fn save_and_load_round_trip() {
        let (_dir, store) = store();
        let path = store.save("quiet", &config_with("a")).unwrap();
        assert!(path.ends_with("profiles/quiet.toml"));
        assert_eq!(store.load("quiet").unwrap(), config_with("a"));
    }

    #[test]
    fn load_is_case_insensitive() {
        let (_dir, store) = store();
        store.save("Quiet", &config_with("a")).unwrap();
        assert_eq!(store.load("quiet").unwrap(), config_with("a"));
        // 大小写不同不应产生第二个文件
        store.save("QUIET", &config_with("b")).unwrap();
        assert_eq!(store.list().unwrap().len(), 1);
        assert_eq!(store.load("quiet").unwrap(), config_with("b"));
    }

    #[test]
    fn list_reports_counts_and_marks_current() {
        let (_dir, store) = store();
        store.save("a", &config_with("x")).unwrap();
        store.save("b", &LimefanConfig::empty()).unwrap();
        store.set_current(Some("b")).unwrap();
        let list = store.list().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].name, "a");
        assert_eq!(list[0].curves, 1);
        assert!(!list[0].current);
        assert_eq!(list[1].name, "b");
        assert!(list[1].current);
        assert!(list.iter().all(ProfileInfo::is_valid));
    }

    #[test]
    fn list_marks_broken_profiles_instead_of_failing() {
        let (_dir, store) = store();
        std::fs::create_dir_all(store.profiles_dir()).unwrap();
        std::fs::write(store.profiles_dir().join("broken.toml"), "this is not toml = = =").unwrap();
        let list = store.list().unwrap();
        assert_eq!(list.len(), 1);
        assert!(!list[0].is_valid());
        assert!(list[0].error.as_ref().unwrap().contains("TOML"));
    }

    #[test]
    fn list_on_missing_directory_is_empty() {
        let (_dir, store) = store();
        assert!(store.list().unwrap().is_empty());
        assert_eq!(store.current().unwrap(), None);
    }

    #[test]
    fn delete_clears_current() {
        let (_dir, store) = store();
        store.save("a", &LimefanConfig::empty()).unwrap();
        store.set_current(Some("a")).unwrap();
        assert!(store.delete("a").unwrap());
        assert_eq!(store.current().unwrap(), None);
        assert!(!store.delete("a").unwrap());
    }

    #[test]
    fn rename_moves_file_and_follows_current() {
        let (_dir, store) = store();
        store.save("old", &config_with("x")).unwrap();
        store.set_current(Some("old")).unwrap();
        store.rename("old", "new").unwrap();
        assert_eq!(store.current().unwrap().as_deref(), Some("new"));
        assert_eq!(store.load("new").unwrap(), config_with("x"));
        assert!(store.load("old").is_err());
    }

    #[test]
    fn rename_refuses_to_overwrite() {
        let (_dir, store) = store();
        store.save("a", &LimefanConfig::empty()).unwrap();
        store.save("b", &LimefanConfig::empty()).unwrap();
        let error = store.rename("a", "b").unwrap_err();
        assert!(error.to_string().contains("已经存在"));
    }

    #[test]
    fn ensure_default_creates_then_reuses() {
        let (_dir, store) = store();
        let name = store.ensure_default(|| config_with("tpl")).unwrap();
        assert_eq!(name, DEFAULT_PROFILE);
        assert_eq!(store.load(DEFAULT_PROFILE).unwrap(), config_with("tpl"));
        assert_eq!(store.current().unwrap().as_deref(), Some(DEFAULT_PROFILE));

        // 第二次调用不应覆盖用户已经改过的内容
        store.save(DEFAULT_PROFILE, &config_with("edited")).unwrap();
        let name = store.ensure_default(|| config_with("tpl")).unwrap();
        assert_eq!(name, DEFAULT_PROFILE);
        assert_eq!(store.load(DEFAULT_PROFILE).unwrap(), config_with("edited"));
    }

    #[test]
    fn ensure_default_adopts_existing_profile() {
        let (_dir, store) = store();
        store.save("手工", &config_with("x")).unwrap();
        let name = store.ensure_default(|| config_with("tpl")).unwrap();
        assert_eq!(name, "手工");
    }

    #[test]
    fn state_survives_without_any_profile() {
        let (_dir, store) = store();
        assert_eq!(store.current().unwrap(), None);
        store.set_current(None).unwrap();
        assert_eq!(store.current().unwrap(), None);
    }

    #[test]
    fn corrupt_state_file_is_reported() {
        let (_dir, store) = store();
        std::fs::create_dir_all(store.root()).unwrap();
        std::fs::write(store.state_path(), "current_profile = [broken").unwrap();
        assert!(matches!(store.current(), Err(ConfigError::Parse { .. })));
    }

    #[test]
    fn profile_names_are_validated() {
        assert_eq!(validate_profile_name("  quiet  ").unwrap(), "quiet");
        assert_eq!(validate_profile_name("渲染 2024").unwrap(), "渲染 2024");
        for bad in ["", "   ", "../x", "a/b", "a\\b", "con", "CON", "a:b", ".hidden", "trail."] {
            assert!(validate_profile_name(bad).is_err(), "应当拒绝 `{bad}`");
        }
        assert!(validate_profile_name(&"x".repeat(65)).is_err());
    }

    #[test]
    fn profile_path_rejects_traversal() {
        let (_dir, store) = store();
        assert!(store.profile_path("../../evil").is_err());
    }

    #[test]
    fn default_root_is_absolute_or_fallback() {
        let root = ProfileStore::default_root();
        assert!(root.ends_with(APP_DIR));
    }
}
