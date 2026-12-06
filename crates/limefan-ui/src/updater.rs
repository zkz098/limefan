// SPDX-License-Identifier: GPL-3.0-or-later
//! 安装版自更新模块（基于 `sigilup`）。
//!
//! 职责边界：
//! - 非提权 `limefan-ui` 负责检查签名清单、执行防回滚/防冻结校验、流式下载并校验
//!   `limefan-setup-<version>.exe` 的混合签名（Ed25519 + ML-DSA-65）与双哈希（BLAKE3 + SHA-512）；
//! - 校验通过后，拉起 Inno Setup 安装包（由 Windows UAC 提权并由安装脚本优雅停止
//!   `limefan-service`、`limefan-ui` 与 `lhm-sidecar` 后完成全量替换与重启）。

use std::fmt;
use std::path::{Path, PathBuf};

use sigilup::VerifyContext;
use sigilup::manifest::{
    AvailableUpdate, Error as SigilupManifestError, FileEpochStore, KeyPinFile, UpdateDecision,
    UpdateEvaluator, UrlPolicy, semver,
};
use sigilup::transport::BlockingUpdater;

/// 默认更新清单地址（GitHub Releases 最新版）。
pub const MANIFEST_URL: &str = "https://github.com/zkz098/limefan/releases/latest/download/latest.hsig.json";

/// 允许下载更新包的 URL 前缀。
pub const RELEASE_URL_PREFIX: &str = "https://github.com/zkz098/limefan/releases/";

/// 安装版产物在清单中的 `kind` 标识。
pub const INSTALLER_KIND: &str = "installer";

/// 编译期嵌入的签名公钥固定文件（`sigilup-pins.json`）。
pub const EMBEDDED_PINS_JSON: &str = include_str!("../sigilup-pins.json");

/// 检查更新的结果。
#[derive(Debug, Clone)]
pub enum CheckOutcome {
    /// 已是最新版本（或当前平台暂无更新产物）。
    UpToDate,
    /// 发现并验证通过的新版本安装程序。
    UpdateAvailable(Box<AvailableUpdate<serde_json::Value>>),
}

/// 更新流程中的错误。
#[derive(Debug)]
pub enum UpdateError {
    /// 当前构建尚未配置可信签名公钥（`trustedKeys` 为空）。
    NoTrustedKeys,
    /// 当前平台不支持运行 Windows 安装程序。
    UnsupportedPlatform,
    /// 下载的产物不是预期的 `.exe` 安装包。
    InvalidInstallerArtifact(PathBuf),
    /// 版本号解析失败。
    InvalidVersion(String),
    /// 清单或密钥固定文件解析/校验失败。
    Manifest(SigilupManifestError),
    /// 网络传输或签名/哈希校验失败。
    Transport(sigilup::transport::TransportError),
    /// 本地 I/O 错误。
    Io(std::io::Error),
}

impl fmt::Display for UpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoTrustedKeys => {
                write!(f, "当前构建未配置更新签名公钥（sigilup-pins.json 中 trustedKeys 为空）")
            }
            Self::UnsupportedPlatform => write!(f, "安装版自更新仅支持在 Windows 上运行"),
            Self::InvalidInstallerArtifact(path) => {
                write!(f, "下载的更新产物不是 .exe 安装程序：{}", path.display())
            }
            Self::InvalidVersion(err) => write!(f, "当前版本号解析失败：{err}"),
            Self::Manifest(err) => write!(f, "更新清单或信任策略校验失败：{err}"),
            Self::Transport(err) => write!(f, "获取或校验更新包失败：{err}"),
            Self::Io(err) => write!(f, "本地文件操作失败：{err}"),
        }
    }
}

impl std::error::Error for UpdateError {}

impl From<SigilupManifestError> for UpdateError {
    fn from(err: SigilupManifestError) -> Self {
        Self::Manifest(err)
    }
}

impl From<sigilup::transport::TransportError> for UpdateError {
    fn from(err: sigilup::transport::TransportError) -> Self {
        Self::Transport(err)
    }
}

impl From<std::io::Error> for UpdateError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

/// 返回用户可写的更新状态目录（用于存放 `epoch.json` 与下载的安装包）。
#[must_use]
pub fn updater_data_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            return PathBuf::from(local).join("limefan").join("updater");
        }
        if let Some(appdata) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
            return PathBuf::from(appdata).join("limefan").join("updater");
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(xdg).join("limefan").join("updater");
        }
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home).join(".local/share/limefan/updater");
        }
    }
    std::env::temp_dir().join("limefan-updater")
}

fn epoch_store_path(base_dir: &Path) -> PathBuf {
    base_dir.join("epoch.json")
}

fn downloads_dir(base_dir: &Path) -> PathBuf {
    base_dir.join("downloads")
}

/// 根据给定的 `sigilup-pins.json` 内容、当前版本和允许的 URL 前缀构建评估器。
pub fn build_evaluator(
    pins_json: &str,
    current_version: semver::Version,
    url_prefix: &str,
) -> Result<UpdateEvaluator, UpdateError> {
    let pins = KeyPinFile::from_json_str(pins_json)?;
    if pins.trusted_keys.is_empty() {
        return Err(UpdateError::NoTrustedKeys);
    }

    Ok(UpdateEvaluator::new(pins.to_trust_store(), current_version)
        .with_url_policy(UrlPolicy::with_prefixes([url_prefix]))
        .with_expected_kind(INSTALLER_KIND))
}

/// 向默认 Release 清单检查是否存在可用的安装版更新。
pub fn check_for_installer_update() -> Result<CheckOutcome, UpdateError> {
    let current = semver::Version::parse(env!("CARGO_PKG_VERSION"))
        .map_err(|e| UpdateError::InvalidVersion(e.to_string()))?;
    let mut evaluator = build_evaluator(EMBEDDED_PINS_JSON, current, RELEASE_URL_PREFIX)?;
    let data_dir = updater_data_dir();
    let mut epoch_store = FileEpochStore::new(epoch_store_path(&data_dir));
    let updater = BlockingUpdater::default();
    let ctx = VerifyContext::now();

    match updater.check_for_update::<serde_json::Value, _>(
        MANIFEST_URL,
        &mut evaluator,
        &mut epoch_store,
        ctx,
    )? {
        UpdateDecision::UpToDate => Ok(CheckOutcome::UpToDate),
        UpdateDecision::UpdateAvailable(update) => Ok(CheckOutcome::UpdateAvailable(update)),
    }
}

/// 下载并流式校验安装版更新包（`limefan-setup-<version>.exe`）。
pub fn download_verified_installer<F>(
    update: &AvailableUpdate<serde_json::Value>,
    on_progress: F,
) -> Result<PathBuf, UpdateError>
where
    F: FnMut(u64, Option<u64>),
{
    let dest_dir = downloads_dir(&updater_data_dir());
    let updater = BlockingUpdater::default();
    let path = updater.download_and_verify(update, &dest_dir, on_progress)?;

    let is_exe = path.extension().and_then(|s| s.to_str()).is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
    if !is_exe {
        return Err(UpdateError::InvalidInstallerArtifact(path));
    }

    Ok(path)
}

/// 启动已校验的 Inno Setup 安装程序（Windows 上通过 `cmd /C start` 触发标准 UAC 提权）。
pub fn launch_installer(installer_path: &Path) -> Result<(), UpdateError> {
    #[cfg(target_os = "windows")]
    {
        // 通过 ShellExecute（cmd start）拉起带 requireAdministrator 清单的安装程序，
        // 避免非提权 UI 直接 CreateProcess 触发 ERROR_ELEVATION_REQUIRED (740)。
        std::process::Command::new("cmd").args(["/C", "start", ""]).arg(installer_path).spawn()?;
        Ok(())
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = installer_path;
        Err(UpdateError::UnsupportedPlatform)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use sigilup::core::{ArtifactDigest, EpochStore as _, SecretKeyBundle, VerifyContext};
    use sigilup::manifest::{
        MemoryEpochStore, PlatformAsset, SignedManifest, UpdateManifest, current_platform_base,
    };

    use super::*;

    #[test]
    fn embedded_pins_json_is_valid_v2_and_builds_evaluator() {
        let parsed = KeyPinFile::from_json_str(EMBEDDED_PINS_JSON).expect("有效 v2 pin 文件");
        assert_eq!(parsed.version, 2);
        assert!(!parsed.trusted_keys.is_empty(), "嵌入的 sigilup-pins.json 应包含已配置的发布公钥");
        build_evaluator(EMBEDDED_PINS_JSON, semver::Version::new(0, 1, 0), RELEASE_URL_PREFIX)
            .expect("使用嵌入公钥构建评估器");
    }

    #[test]
    fn empty_pins_json_fails_closed() {
        let empty_pins = r#"{"version":2,"minSecurityEpoch":0,"trustedKeys":[]}"#;
        let err = build_evaluator(empty_pins, semver::Version::new(0, 1, 0), RELEASE_URL_PREFIX)
            .expect_err("空 trustedKeys 必须拒绝校验");
        assert!(matches!(err, UpdateError::NoTrustedKeys));
    }

    #[test]
    fn signed_installer_manifest_evaluates_and_enforces_epoch() {
        let sk = SecretKeyBundle::generate().expect("生成测试密钥");
        let pins = KeyPinFile::new(vec![sk.public_key().clone()]);
        let pins_json = serde_json::to_string(&pins).expect("序列化 pins");

        let mut assets = BTreeMap::new();
        assets.insert(
            current_platform_base(),
            PlatformAsset {
                kind: INSTALLER_KIND.to_string(),
                url: format!("{RELEASE_URL_PREFIX}download/v0.2.0/limefan-setup-0.2.0.exe"),
                fallback_urls: Vec::new(),
                digest: ArtifactDigest { size: 1024, blake3: [0u8; 32], sha512: [0x11u8; 64] },
                metadata: None,
            },
        );

        let manifest: UpdateManifest<serde_json::Value> = UpdateManifest {
            schema_version: 2,
            version: semver::Version::new(0, 2, 0),
            security_epoch: 5,
            min_supported_version: None,
            published_at: 1_760_000_000,
            expires_at: Some(1_800_000_000),
            notes: "Test installer release".to_string(),
            key_rotations: Vec::new(),
            assets,
        };
        let signed = SignedManifest::sign(&manifest, &sk, 1_760_000_000).expect("签名清单");

        let mut evaluator = build_evaluator(&pins_json, semver::Version::new(0, 1, 0), RELEASE_URL_PREFIX)
            .expect("构建评估器");
        let mut epoch_store = MemoryEpochStore::default();
        let ctx = VerifyContext::at_unix(1_760_000_100);

        let decision =
            evaluator.evaluate::<serde_json::Value, _>(&signed, &mut epoch_store, ctx).expect("评估更新");
        match decision {
            UpdateDecision::UpdateAvailable(avail) => {
                assert_eq!(avail.version, semver::Version::new(0, 2, 0));
                assert_eq!(avail.asset.kind, INSTALLER_KIND);
            }
            UpdateDecision::UpToDate => panic!("应检测到新版本"),
        }
        assert_eq!(epoch_store.load_min_epoch().expect("读取 epoch"), 5);
    }
}
