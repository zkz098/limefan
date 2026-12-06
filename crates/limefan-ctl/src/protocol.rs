// SPDX-License-Identifier: GPL-3.0-or-later
//! 控制面协议：UI/CLI 与「引擎宿主」（服务或本地临时引擎）之间说什么。
//!
//! # 为什么单独一个协议
//!
//! 侧车协议（[`limefan_ipc::protocol`]）说的是"LHM 看到了什么、把它写下去"，
//! 是**硬件层**的语言。控制面说的是"哪个控制点该跟哪条曲线、现在在不在校准"，
//! 是**应用层**的语言。混在一起会让两边都难改。
//!
//! 形状与侧车协议一致（JSON + 长度前缀、扁平响应、`ok`/`error`/`errorKind`），
//! 因为它们共用同一个传输层（[`limefan_ipc::transport`]）与同一套错误词汇。

use limefan_config::AutoProfileRule;
use limefan_core::{CalibrationAbort, CalibrationOutcome, CalibrationProgress};
use limefan_engine::Snapshot;
pub use limefan_ipc::ErrorKind as CtlErrorKind;
use serde::{Deserialize, Serialize};

/// 控制面的管道名。Windows 上是 `\\.\pipe\limefan-ctl`。
pub const CTL_PIPE: &str = "limefan-ctl";

/// 协议版本。任何不兼容改动都要 +1。
pub const CTL_PROTOCOL_VERSION: u32 = 1;

/// 请求。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum CtlRequest {
    /// 握手：校验协议版本，拿回引擎自述。
    Hello { protocol: u32, client: String },
    /// 引擎状态：在不在跑、跑了多久、当前后端、后端提示、校准进度。
    Status,
    /// 当前快照（与 [`limefan_engine::Snapshot`] 同构）。
    Snapshot,
    /// 取走已结束的校准结果（取过就没了）。
    TakeCalibrationResult,
    /// 取当前生效的配置（TOML 文本）。
    ///
    /// `sim --apply` 靠它先存下引擎原来的配置，跑完再放回去。
    Config,
    /// 临时应用一份配置（TOML 文本），**不落盘**。
    ApplyConfig { toml: String },
    /// 列出配置档。
    Profiles,
    /// 载入一个配置档。
    LoadProfile { name: String },
    /// 保存一份配置到某个配置档（TOML 文本）。
    SaveProfile { name: String, toml: String },
    /// 开关一个控制点。
    SetEnabled { control: String, enabled: bool },
    /// 手动设定占空比（会打开手动模式）。
    SetManual { control: String, percent: f32 },
    /// 给控制点绑定曲线（`None` = 解绑）。
    AssignCurve { control: String, curve: Option<String> },
    /// 开关"检测到外部篡改时抢回控制权"。
    SetForceApply { control: String, force: bool },
    /// 开始校准一个控制点。
    StartCalibration { control: String, fast: bool },
    /// 取消正在进行的校准。
    CancelCalibration,
    /// 把一个控制点交还固件。
    RestoreControl { control: String },
    /// 交还全部控制权（临时让位给别的软件）。
    RestoreAll,
    /// 开关应急 100% 满速模式。
    SetEmergencyMode { active: bool },
    /// 读取场景联动规则。
    Rules,
    /// 保存场景联动规则。
    SaveRules { rules: Vec<AutoProfileRule> },
    /// 暂停/恢复自动场景联动。
    SetAutoRulesPaused { paused: bool },
    /// 让引擎宿主退出。
    Shutdown,
}

impl CtlRequest {
    #[must_use]
    pub const fn op(&self) -> &'static str {
        match self {
            Self::Hello { .. } => "hello",
            Self::Status => "status",
            Self::Snapshot => "snapshot",
            Self::TakeCalibrationResult => "takeCalibrationResult",
            Self::Config => "config",
            Self::ApplyConfig { .. } => "applyConfig",
            Self::Profiles => "profiles",
            Self::LoadProfile { .. } => "loadProfile",
            Self::SaveProfile { .. } => "saveProfile",
            Self::SetEnabled { .. } => "setEnabled",
            Self::SetManual { .. } => "setManual",
            Self::AssignCurve { .. } => "assignCurve",
            Self::SetForceApply { .. } => "setForceApply",
            Self::StartCalibration { .. } => "startCalibration",
            Self::CancelCalibration => "cancelCalibration",
            Self::RestoreControl { .. } => "restoreControl",
            Self::RestoreAll => "restoreAll",
            Self::SetEmergencyMode { .. } => "setEmergencyMode",
            Self::Rules => "rules",
            Self::SaveRules { .. } => "saveRules",
            Self::SetAutoRulesPaused { .. } => "setAutoRulesPaused",
            Self::Shutdown => "shutdown",
        }
    }
}

/// 引擎状态。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusPayload {
    /// 引擎版本。
    pub version: String,
    /// 已跑过的 tick 数（= 快照的 seq）。
    pub ticks: u64,
    /// 引擎宿主启动了多少秒。
    pub uptime_seconds: u64,
    /// 当前后端名（例如 `LibreHardwareMonitor (sidecar)`）。
    pub backend: String,
    /// 后端在启动时发现的、需要让用户知道的问题。
    pub warnings: Vec<String>,
    pub control_count: usize,
    pub enabled_controls: usize,
    /// 正在进行的校准任务。
    pub calibration: Option<CalibrationProgress>,
    pub current_profile: Option<String>,
    /// 是否处于应急 100% 满速模式。
    #[serde(default)]
    pub emergency_mode: bool,
    /// 当前命中并生效的场景联动规则名（如果有）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_rule: Option<String>,
}

/// 配置档摘要（`profile list` 需要的信息）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileDto {
    pub name: String,
    pub curves: usize,
    pub controls: usize,
    pub custom_sensors: usize,
    pub current: bool,
    /// 读不动时的原因。
    pub error: Option<String>,
}

/// 已结束的校准结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum CalibrationResultPayload {
    Done { control: String, outcome: CalibrationOutcome },
    Aborted { control: String, reason: CalibrationAbort },
}

/// 响应。与侧车协议一样是扁平结构：两端都好写。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CtlResponse {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<StatusPayload>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Snapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibration: Option<CalibrationProgress>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<CalibrationResultPayload>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profiles: Option<Vec<ProfileDto>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_profile: Option<String>,
    /// TOML 文本（`Config` 请求的响应）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules: Option<Vec<AutoProfileRule>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

impl CtlResponse {
    #[must_use]
    pub fn succeed() -> Self {
        Self { ok: true, ..Self::default() }
    }

    #[must_use]
    pub fn failure(kind: CtlErrorKind, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(message.into()),
            error_kind: Some(kind.as_str().to_string()),
            ..Self::default()
        }
    }

    /// 带上负载的成功响应。
    #[must_use]
    pub fn with(mut self, payload: impl FnOnce(&mut Self)) -> Self {
        self.ok = true;
        payload(&mut self);
        self
    }
}

impl limefan_ipc::transport::WireResponse for CtlResponse {
    fn is_ok(&self) -> bool {
        self.ok
    }

    fn wire_error(&self) -> Option<(String, String)> {
        Some((
            self.error_kind.clone().unwrap_or_else(|| "other".into()),
            self.error.clone().unwrap_or_else(|| "no message".into()),
        ))
    }

    fn invalid_request(message: String) -> Self {
        CtlResponse::failure(CtlErrorKind::InvalidRequest, message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_serialize_with_an_op_tag() {
        assert_eq!(serde_json::to_string(&CtlRequest::Status).unwrap(), r#"{"op":"status"}"#);
        assert_eq!(
            serde_json::to_string(&CtlRequest::StartCalibration {
                control: "/lpc/x/control/0".into(),
                fast: true
            })
            .unwrap(),
            r#"{"op":"startCalibration","control":"/lpc/x/control/0","fast":true}"#
        );
    }

    #[test]
    fn requests_tolerate_extra_fields() {
        let request: CtlRequest =
            serde_json::from_str(r#"{"op":"setEnabled","control":"/a","enabled":true,"x":1}"#).unwrap();
        assert_eq!(request, CtlRequest::SetEnabled { control: "/a".into(), enabled: true });
    }

    #[test]
    fn failure_carries_a_kind() {
        let response = CtlResponse::failure(CtlErrorKind::UnknownControl, "没有这个控制点：/x");
        let json = serde_json::to_string(&response).unwrap();
        assert_eq!(json, r#"{"ok":false,"error":"没有这个控制点：/x","errorKind":"unknownControl"}"#);
    }

    #[test]
    fn error_kind_strings_are_stable() {
        for kind in [
            CtlErrorKind::UnknownControl,
            CtlErrorKind::UnknownCurve,
            CtlErrorKind::UnknownProfile,
            CtlErrorKind::InvalidRequest,
            CtlErrorKind::Calibration,
            CtlErrorKind::Engine,
            CtlErrorKind::Internal,
            CtlErrorKind::Other,
        ] {
            assert_eq!(CtlErrorKind::parse(kind.as_str()), kind);
        }
        assert_eq!(CtlErrorKind::parse("somethingNewInV2"), CtlErrorKind::Other);
    }

    #[test]
    fn a_snapshot_response_round_trips() {
        let response = CtlResponse::succeed().with(|response| {
            response.snapshot = Some(Snapshot { seq: 7, ..Default::default() });
        });
        let json = serde_json::to_string(&response).unwrap();
        let back: CtlResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(back, response);
        assert_eq!(back.snapshot.unwrap().seq, 7);
    }
}
