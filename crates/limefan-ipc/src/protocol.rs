// SPDX-License-Identifier: GPL-3.0-or-later
//! sidecar 协议。
//!
//! # 为什么是 JSON 而不是 postcard / MessagePack
//!
//! sidecar 的另一端是 .NET（`System.Text.Json`）。选一个 C# 与 Rust 都**零依赖**
//! 能读写、而且出问题时能直接 `cat` 出来看的格式，比省下几百字节重要得多：
//!
//! * 1 Hz 下每 tick 一次快照，一台典型机器约 100 个传感器，JSON 大约 10–20 KB；
//!   也就是 20 KB/s，对本地命名管道完全无所谓；
//! * 控制类 bug 十有八九靠"把管道上的字节打出来看"定位，二进制格式会让这件事变难；
//! * C# 侧不需要引入任何 NuGet 包（`System.Text.Json` 在 BCL 里）。
//!
//! # 形状
//!
//! 每条消息是「4 字节小端长度 + UTF-8 JSON」。请求带 `op` 标签，响应是**一个扁平结构**
//! 而不是 tagged union —— 这样 C# 侧只需要两个 DTO 类，不用写自定义 `JsonConverter`：
//!
//! ```text
//! → {"op":"snapshot"}
//! ← {"ok":true,"temps":{"/amdcpu/0/temperature/0":45.5},"rpms":{...},"duties":{...}}
//! → {"op":"set","id":"/lpc/nct6687d/control/0","percent":55,"force":false}
//! ← {"ok":true}
//! → {"op":"list"}
//! ← {"ok":true,"sensors":[{"id":"...","name":"...","hardware":"...","type":"Temperature","controllable":false}]}
//! ```
//!
//! 语义分层很清楚：**sidecar 只做 LHM 的忠实镜像**（枚举传感器、读值、写值、交还固件），
//! 而"哪个传感器算温度源""哪个控制点和哪个转速传感器配对"这类我们的语义，全部留在
//! Rust 侧——因为 Rust 侧能在 Linux 上跑单元测试，C# 侧只能在 Windows 上手工验。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// 协议版本。任何不兼容改动都必须 +1，并且客户端要在 `Hello` 里校验。
pub const PROTOCOL_VERSION: u32 = 1;

/// LHM sidecar 的默认管道名。
///
/// Windows 上是 `\\.\pipe\limefan-lhm`；Linux 上（只用于开发与测试）是抽象命名空间
/// socket `@limefan-lhm`。
pub const DEFAULT_LHM_PIPE: &str = "limefan-lhm";

/// 一次快照的载荷。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SnapshotPayload {
    /// 温度传感器 id → 摄氏度。值缺失（`null` 或键不存在）表示"读不到"。
    #[serde(default)]
    pub temps: BTreeMap<String, Option<f32>>,
    /// 转速传感器 id → RPM。`0` 是合法读数（风扇停转）。
    #[serde(default)]
    pub rpms: BTreeMap<String, Option<f32>>,
    /// 控制点 id → 硬件**报告**的占空比。
    #[serde(default)]
    pub duties: BTreeMap<String, Option<f32>>,
}

/// 请求。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum Request {
    /// 握手：校验协议版本，拿回 sidecar 的驱动信息。
    Hello { protocol: u32, client: String },
    /// 枚举全部传感器（一次，之后缓存）。
    List,
    /// 整机原子快照。
    Snapshot,
    /// 写占空比。
    Set {
        id: String,
        percent: f32,
        /// `true` 表示"即使这个值与硬件缓存相同也必须产生一次真实寄存器写"。
        force: bool,
    },
    /// 交还固件缺省（BIOS 曲线 / GPU zero-RPM）。
    Restore { id: String },
    /// 诊断报告（"导出硬件报告"用）。
    Report,
    /// 请求 sidecar 退出。
    Shutdown,
}

impl Request {
    #[must_use]
    pub const fn op(&self) -> &'static str {
        match self {
            Self::Hello { .. } => "hello",
            Self::List => "list",
            Self::Snapshot => "snapshot",
            Self::Set { .. } => "set",
            Self::Restore { .. } => "restore",
            Self::Report => "report",
            Self::Shutdown => "shutdown",
        }
    }
}

/// 响应。扁平结构，两端都好写。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Response {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// 错误分类，取自 [`ErrorKind`] 的字符串形式；未知值一律当 `other`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<u32>,
    /// sidecar 自述（例如 `LibreHardwareMonitorLib 0.9.5 / net8.0`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sensors: Option<Vec<SensorDto>>,
    /// 温度快照。放在扁平结构里（而不是嵌套一个对象）是为了让 C# 侧只需要一个 DTO 类。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temps: Option<BTreeMap<String, Option<f32>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rpms: Option<BTreeMap<String, Option<f32>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duties: Option<BTreeMap<String, Option<f32>>>,
    /// 非致命问题（例如某个硬件读失败）。仍然 `ok = true`。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<String>,
}

impl Response {
    #[must_use]
    pub fn ok() -> Self {
        Self { ok: true, ..Self::default() }
    }

    #[must_use]
    pub fn failure(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(message.into()),
            error_kind: Some(kind.as_str().to_string()),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn with_warning(mut self, warning: impl Into<String>) -> Self {
        self.warnings.push(warning.into());
        self
    }

    /// 解析出来的错误分类。
    #[must_use]
    pub fn kind(&self) -> ErrorKind {
        self.error_kind.as_deref().map_or(ErrorKind::Other, ErrorKind::parse)
    }

    /// 组装成快照载荷（缺失的字段当空表）。
    #[must_use]
    pub fn payload(&self) -> SnapshotPayload {
        SnapshotPayload {
            temps: self.temps.clone().unwrap_or_default(),
            rpms: self.rpms.clone().unwrap_or_default(),
            duties: self.duties.clone().unwrap_or_default(),
        }
    }

    /// 带着快照载荷的响应。
    #[must_use]
    pub fn with_payload(payload: SnapshotPayload) -> Self {
        Self {
            ok: true,
            temps: Some(payload.temps),
            rpms: Some(payload.rpms),
            duties: Some(payload.duties),
            ..Self::default()
        }
    }
}

/// 错误分类。**两个协议（侧车、控制面）共用这一套词汇。**
///
/// 共用的理由：传输层要把 `errorKind` 字符串翻译成类型化错误，而它不该知道
/// "现在走的是哪个协议"。分成两套词汇会让控制面的分类在传输层被解析成
/// `Other` —— 真机上第一次跑就是这样，`unknownCurve` 变成了 `other`，
/// 客户端只能靠解析文案判断。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// 客户端给的传感器 id 不在清单里。
    UnknownSensor,
    /// 这个操作在该传感器上不支持（例如对只读传感器调用 `set`）。
    Unsupported,
    /// 请求本身不合法（缺字段、百分比越界……）。
    InvalidRequest,
    /// 驱动/硬件层失败。
    Driver,
    /// 协议版本不匹配。
    Protocol,
    // ---- 控制面（`limefan-ctl`）用到的分类 ----
    /// 控制点不存在。
    UnknownControl,
    /// 曲线不存在。
    UnknownCurve,
    /// 配置档不存在。
    UnknownProfile,
    /// 校准相关：已经有校准在跑，或没有校准可取消。
    Calibration,
    /// 引擎内部错误。
    Engine,
    Internal,
    /// 未分类（含 unrecognized 字符串）。
    Other,
}

impl ErrorKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UnknownSensor => "unknownSensor",
            Self::Unsupported => "unsupported",
            Self::InvalidRequest => "invalidRequest",
            Self::Driver => "driver",
            Self::Protocol => "protocol",
            Self::UnknownControl => "unknownControl",
            Self::UnknownCurve => "unknownCurve",
            Self::UnknownProfile => "unknownProfile",
            Self::Calibration => "calibration",
            Self::Engine => "engine",
            Self::Internal => "internal",
            Self::Other => "other",
        }
    }

    /// 从字符串解析；不认识的值一律归到 [`ErrorKind::Other`]。
    ///
    /// 故意不做成 serde 枚举：`#[serde(other)]` 只支持内部标记的枚举，
    /// 而一个"未来版本多了一种错误类型"的字符串不应该让整条报文解析失败。
    #[must_use]
    pub fn parse(text: &str) -> Self {
        match text {
            "unknownSensor" => Self::UnknownSensor,
            "unsupported" => Self::Unsupported,
            "invalidRequest" => Self::InvalidRequest,
            "driver" => Self::Driver,
            "protocol" => Self::Protocol,
            "unknownControl" => Self::UnknownControl,
            "unknownCurve" => Self::UnknownCurve,
            "unknownProfile" => Self::UnknownProfile,
            "calibration" => Self::Calibration,
            "engine" => Self::Engine,
            "internal" => Self::Internal,
            _ => Self::Other,
        }
    }
}

/// 一个传感器的描述。只读与可控传感器都走这一个结构。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SensorDto {
    /// LHM 原生的 `sensor.Identifier`，例如 `/lpc/nct6687d/control/0`。
    ///
    /// 这个字符串同时也是配置文件里的主键——不做任何转换，这样任何基于 LHM 的
    /// 后端都天然对得上，从别的工具导入配置时也不用映射。
    pub id: String,
    pub name: String,
    /// 宿主硬件名（主板型号 / 显卡型号 / `CPU`……），用于 UI 分组。
    pub hardware: String,
    /// LHM 的 `SensorType` 名字：`Temperature` / `Fan` / `Control` / …
    #[serde(rename = "type")]
    pub kind: String,
    /// `sensor.Control != null`。
    #[serde(default)]
    pub controllable: bool,
}

impl SensorDto {
    #[must_use]
    pub fn is_temperature(&self) -> bool {
        self.kind == "Temperature"
    }

    #[must_use]
    pub fn is_rpm(&self) -> bool {
        self.kind == "Fan"
    }

    #[must_use]
    pub fn is_control(&self) -> bool {
        self.kind == "Control"
    }

    /// 是一个**可以写**的控制点。
    #[must_use]
    pub fn is_writable_control(&self) -> bool {
        self.is_control() && self.controllable
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_serializes_with_op_tag() {
        let json = serde_json::to_string(&Request::Snapshot).unwrap();
        assert_eq!(json, r#"{"op":"snapshot"}"#);

        let json = serde_json::to_string(&Request::Set {
            id: "/lpc/x/control/0".into(),
            percent: 55.0,
            force: true,
        })
        .unwrap();
        assert_eq!(json, r#"{"op":"set","id":"/lpc/x/control/0","percent":55.0,"force":true}"#);

        let json =
            serde_json::to_string(&Request::Hello { protocol: 1, client: "limefan/0.1".into() }).unwrap();
        assert_eq!(json, r#"{"op":"hello","protocol":1,"client":"limefan/0.1"}"#);
    }

    #[test]
    fn request_parses_csharp_style_payloads() {
        // C# 侧会多写字段（它用一个扁平 DTO），必须容忍
        let request: Request =
            serde_json::from_str(r#"{"op":"set","id":"/a","percent":30,"force":false,"extra":1}"#).unwrap();
        assert_eq!(request, Request::Set { id: "/a".into(), percent: 30.0, force: false });
    }

    #[test]
    fn snapshot_response_round_trips() {
        let response = Response::with_payload(SnapshotPayload {
            temps: [("/cpu".to_string(), Some(45.5)), ("/gpu".to_string(), None)].into_iter().collect(),
            rpms: [("/fan/0".to_string(), Some(900.0))].into_iter().collect(),
            duties: [("/control/0".to_string(), Some(42.0))].into_iter().collect(),
        });
        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains(r#""ok":true"#), "{json}");
        assert!(json.contains(r#""temps":{"/cpu":45.5,"/gpu":null}"#), "{json}");
        let back: Response = serde_json::from_str(&json).unwrap();
        assert_eq!(back, response);
        assert_eq!(back.payload(), response.payload());
    }

    #[test]
    fn null_and_missing_values_both_mean_unreadable() {
        let with_null: Response =
            serde_json::from_str(r#"{"ok":true,"temps":{"/a":null},"rpms":{},"duties":{}}"#).unwrap();
        let without: Response =
            serde_json::from_str(r#"{"ok":true,"temps":{},"rpms":{},"duties":{}}"#).unwrap();
        assert_eq!(with_null.payload().temps.get("/a"), Some(&None));
        assert_eq!(without.payload().temps.get("/a"), None);
    }

    #[test]
    fn response_without_snapshot_fields_gives_empty_payload() {
        let response: Response = serde_json::from_str(r#"{"ok":true}"#).unwrap();
        assert_eq!(response.payload(), SnapshotPayload::default());
    }

    #[test]
    fn failure_response_reports_kind() {
        let response = Response::failure(ErrorKind::UnknownSensor, "no such sensor: /x");
        let json = serde_json::to_string(&response).unwrap();
        assert_eq!(json, r#"{"ok":false,"error":"no such sensor: /x","errorKind":"unknownSensor"}"#);
        let back: Response = serde_json::from_str(&json).unwrap();
        assert_eq!(back.kind(), ErrorKind::UnknownSensor);
    }

    #[test]
    fn unknown_error_kind_falls_back_to_other_instead_of_failing() {
        let response: Response =
            serde_json::from_str(r#"{"ok":false,"error":"x","errorKind":"somethingNewInV2"}"#).unwrap();
        assert_eq!(response.kind(), ErrorKind::Other);
        assert_eq!(response.error.as_deref(), Some("x"));
    }

    #[test]
    fn error_kind_strings_are_stable() {
        for kind in [
            ErrorKind::UnknownSensor,
            ErrorKind::Unsupported,
            ErrorKind::InvalidRequest,
            ErrorKind::Driver,
            ErrorKind::Protocol,
            ErrorKind::UnknownControl,
            ErrorKind::UnknownCurve,
            ErrorKind::UnknownProfile,
            ErrorKind::Calibration,
            ErrorKind::Engine,
            ErrorKind::Internal,
            ErrorKind::Other,
        ] {
            assert_eq!(ErrorKind::parse(kind.as_str()), kind);
        }
    }

    #[test]
    fn sensor_kind_predicates() {
        let sensor = |kind: &str, controllable: bool| SensorDto {
            id: "/a".into(),
            name: "a".into(),
            hardware: "h".into(),
            kind: kind.into(),
            controllable,
        };
        assert!(sensor("Temperature", false).is_temperature());
        assert!(sensor("Fan", false).is_rpm());
        assert!(!sensor("Control", false).is_writable_control());
        assert!(sensor("Control", true).is_writable_control());
    }

    #[test]
    fn hello_and_warnings_survive_a_round_trip() {
        let response = Response {
            ok: true,
            protocol: Some(PROTOCOL_VERSION),
            driver: Some("LibreHardwareMonitorLib 0.9.5".into()),
            warnings: vec!["主板温度读不到".into()],
            ..Default::default()
        };
        let json = serde_json::to_string(&response).unwrap();
        let back: Response = serde_json::from_str(&json).unwrap();
        assert_eq!(back, response);
    }
}
