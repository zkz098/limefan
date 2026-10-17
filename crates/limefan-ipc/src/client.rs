// SPDX-License-Identifier: GPL-3.0-or-later
//! 侧车协议的客户端：在通用传输层之上只加"握手 + 消息方法"。
//!
//! 传输层的细节（读线程、超时、`poisoned`、Windows 命名管道的种种现实）都在
//! [`crate::transport`] 里 —— 那些是真机上踩出来的，两个协议共用同一份。

use std::time::Duration;

use crate::protocol::{ErrorKind, PROTOCOL_VERSION, Request, Response, SensorDto, SnapshotPayload};
use crate::transport::{Connection, WireResponse};

/// 为了兼容保留在这里：`limefan_ipc::client::IpcError` 与 `limefan_ipc::IpcError` 是同一个类型。
pub use crate::error::IpcError;

/// 默认的收发超时。1 Hz 的控制环里，一个 tick 的预算远大于这个数，
/// 但又不至于让 UI 觉得"卡住了"。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_millis(2000);

impl WireResponse for Response {
    fn is_ok(&self) -> bool {
        self.ok
    }

    fn wire_error(&self) -> Option<(String, String)> {
        Some((self.kind().as_str().to_string(), self.error.clone().unwrap_or_else(|| "no message".into())))
    }

    fn invalid_request(message: String) -> Self {
        Response::failure(ErrorKind::InvalidRequest, message)
    }
}

/// LHM sidecar 客户端。
pub struct SidecarClient {
    connection: Connection<Response>,
    driver: Option<String>,
    warnings: Vec<String>,
}

impl std::fmt::Debug for SidecarClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SidecarClient")
            .field("pipe", &self.connection.pipe())
            .field("timeout", &self.connection.timeout())
            .field("driver", &self.driver)
            .field("poisoned", &self.connection.is_poisoned())
            .finish_non_exhaustive()
    }
}

impl SidecarClient {
    /// 连接并完成握手。失败时返回 [`IpcError::Connect`]，调用方可以稍后重试。
    pub fn connect(
        pipe: &crate::framing::PipeName,
        timeout: Duration,
    ) -> Result<Self, crate::client::IpcError> {
        let mut connection = Connection::<Response>::connect(pipe, timeout)?;
        let response = connection.request(&Request::Hello {
            protocol: PROTOCOL_VERSION,
            client: format!("limefan/{}", env!("CARGO_PKG_VERSION")),
        })?;
        if let Some(version) = response.protocol
            && version != PROTOCOL_VERSION
        {
            return Err(crate::client::IpcError::ProtocolMismatch {
                theirs: version,
                ours: PROTOCOL_VERSION,
            });
        }
        Ok(Self { connection, driver: response.driver, warnings: response.warnings })
    }

    #[must_use]
    pub fn pipe(&self) -> &crate::framing::PipeName {
        self.connection.pipe()
    }

    /// sidecar 自述（握手时拿到的）。
    #[must_use]
    pub fn driver(&self) -> Option<&str> {
        self.driver.as_deref()
    }

    /// 握手时 sidecar 给出的提示。
    ///
    /// 存在的理由：LHM 的失败是**静默**的 —— 主板那一路拿不到 ISA 总线互斥体就整段跳过，
    /// 结果"温度、风扇一个都没有"而没有任何错误。sidecar 把这种情况翻译成人能照做的话，
    /// 我们负责把它显示出来。
    #[must_use]
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// 改超时。
    ///
    /// 启动路径（握手、首次枚举）可以等久一点，而控制环里的每次调用应当短 ——
    /// 1 Hz 的 tick 预算不能被一个慢 sidecar 吃掉。
    pub fn set_timeout(&mut self, timeout: Duration) {
        self.connection.set_timeout(timeout);
    }

    #[must_use]
    pub const fn timeout(&self) -> Duration {
        self.connection.timeout()
    }

    /// 上一次调用超时之后连接是否已被作废。
    #[must_use]
    pub const fn is_poisoned(&self) -> bool {
        self.connection.is_poisoned()
    }

    /// 枚举传感器（客户端缓存后不必每 tick 调用）。
    pub fn list(&mut self) -> Result<Vec<SensorDto>, crate::client::IpcError> {
        let response = self.call(&Request::List)?;
        response.sensors.ok_or(crate::client::IpcError::Incomplete("sensors"))
    }

    pub fn snapshot(&mut self) -> Result<SnapshotPayload, crate::client::IpcError> {
        let response = self.call(&Request::Snapshot)?;
        Ok(response.payload())
    }

    pub fn set_percent(
        &mut self,
        id: &str,
        percent: f32,
        force: bool,
    ) -> Result<(), crate::client::IpcError> {
        self.call(&Request::Set { id: id.to_string(), percent, force })?;
        Ok(())
    }

    pub fn restore_default(&mut self, id: &str) -> Result<(), crate::client::IpcError> {
        self.call(&Request::Restore { id: id.to_string() })?;
        Ok(())
    }

    pub fn report(&mut self) -> Result<String, crate::client::IpcError> {
        let response = self.call(&Request::Report)?;
        response.report.ok_or(crate::client::IpcError::Incomplete("report"))
    }

    /// 请 sidecar 退出（它可能自己也会退出）。
    pub fn shutdown(&mut self) -> Result<(), crate::client::IpcError> {
        self.call(&Request::Shutdown)?;
        Ok(())
    }

    /// 一次完整的往返。
    pub fn call(&mut self, request: &Request) -> Result<Response, crate::client::IpcError> {
        self.connection.request(request)
    }
}

/// 带重试的连接（等 sidecar 启动用）。
///
/// sidecar 是我们自己拉起来的进程，管道出现需要几十到几百毫秒，所以启动路径
/// 必须容忍一段时间的"还没起来"。
pub fn connect_with_retry(
    pipe: &crate::framing::PipeName,
    timeout: Duration,
    attempts: u32,
    delay: Duration,
) -> Result<SidecarClient, crate::client::IpcError> {
    let mut last = None;
    for attempt in 0..attempts.max(1) {
        match SidecarClient::connect(pipe, timeout) {
            Ok(client) => return Ok(client),
            Err(error) => {
                last = Some(error);
                if attempt + 1 < attempts {
                    std::thread::sleep(delay);
                }
            }
        }
    }
    Err(last.unwrap_or_else(|| crate::client::IpcError::Connect {
        pipe: pipe.to_string(),
        source: std::io::Error::new(std::io::ErrorKind::NotFound, "no attempt was made"),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::IpcError;
    use crate::framing::PipeName;

    #[test]
    fn transient_classification() {
        assert!(IpcError::Timeout(Duration::from_millis(1)).is_transient());
        assert!(IpcError::Disconnected.is_transient());
        assert!(IpcError::Poisoned("x").is_transient());
        assert!(IpcError::Io(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "x")).is_transient());
        assert!(!IpcError::ProtocolMismatch { theirs: 2, ours: 1 }.is_transient());
    }

    #[test]
    fn connecting_to_a_missing_pipe_is_a_connect_error() {
        let pipe = PipeName::new(format!("limefan-absent-{}", std::process::id())).unwrap();
        let error = SidecarClient::connect(&pipe, Duration::from_millis(50)).unwrap_err();
        assert!(matches!(error, IpcError::Connect { .. }), "{error}");
    }

    #[test]
    fn retry_gives_up_and_reports_the_last_error() {
        let pipe = PipeName::new(format!("limefan-absent-retry-{}", std::process::id())).unwrap();
        let error =
            connect_with_retry(&pipe, Duration::from_millis(20), 2, Duration::from_millis(1)).unwrap_err();
        assert!(matches!(error, IpcError::Connect { .. }), "{error}");
    }
}
