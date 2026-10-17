// SPDX-License-Identifier: GPL-3.0-or-later
//! 客户端：同步请求/响应。
//!
//! 控制环是单线程、1 Hz、严格"一次一个请求"的，所以这里刻意**不做**多路复用、
//! 不做异步、不加读线程：直接「写一帧 → 读一帧」，用 socket 自带的收发超时兜底。
//!
//! 超时是必须的。sidecar 卡住（驱动死锁、被 AV 拦下、进程被挂起）时，
//! 控制环绝不能跟着卡住——读超时返回 `Ok(None)` 级别的错误，引擎侧按
//! "本 tick 采样失败"处理，连续 5 次就摘除后端并把控制权交还固件。

use std::io;
use std::time::Duration;

use interprocess::local_socket::prelude::*;
use interprocess::local_socket::{ConnectOptions, GenericNamespaced};

use crate::framing::{PipeName, read_frame, write_frame};
use crate::protocol::{ErrorKind, PROTOCOL_VERSION, Request, Response, SensorDto, SnapshotPayload};

/// 默认的收发超时。1 Hz 的控制环里，一个 tick 的预算远大于这个数，
/// 但又不至于让 UI 觉得"卡住了"。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_millis(2000);

#[derive(Debug, thiserror::Error)]
pub enum IpcError {
    #[error("无法连接到 sidecar `{pipe}`：{source}")]
    Connect {
        pipe: String,
        #[source]
        source: io::Error,
    },
    #[error("与 sidecar 通信失败：{0}")]
    Io(#[from] io::Error),
    #[error("sidecar 超过 {0:?} 没有响应")]
    Timeout(Duration),
    #[error("sidecar 在响应之前就断开了连接")]
    Disconnected,
    #[error("sidecar 协议版本不匹配：它是 v{theirs}，本程序需要 v{ours}")]
    ProtocolMismatch { theirs: u32, ours: u32 },
    #[error("sidecar 拒绝了请求（{kind:?}）：{message}")]
    Remote { kind: ErrorKind, message: String },
    #[error("sidecar 的响应不完整：缺少 {0}")]
    Incomplete(&'static str),
    #[error("报文编解码失败：{0}")]
    Codec(#[from] serde_json::Error),
}

impl IpcError {
    /// 这个错误是否值得重连一次再试（进程重启、管道被关掉这类）。
    #[must_use]
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Connect { .. } | Self::Disconnected => true,
            Self::Io(error) => matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::NotConnected
                    | io::ErrorKind::NotFound
            ),
            Self::Timeout(_) => true,
            _ => false,
        }
    }
}

/// LHM sidecar 客户端。
#[derive(Debug)]
pub struct SidecarClient {
    stream: LocalSocketStream,
    pipe: PipeName,
    timeout: Duration,
    driver: Option<String>,
}

impl SidecarClient {
    /// 连接并完成握手。失败时返回 [`IpcError::Connect`]，调用方可以稍后重试。
    pub fn connect(pipe: &PipeName, timeout: Duration) -> Result<Self, IpcError> {
        let name = pipe
            .as_str()
            .to_string()
            .to_ns_name::<GenericNamespaced>()
            .map_err(|source| IpcError::Connect { pipe: pipe.to_string(), source })?;
        let stream = ConnectOptions::new()
            .name(name)
            .connect_sync()
            .map_err(|source| IpcError::Connect { pipe: pipe.to_string(), source })?;
        // 收发超时都要设：写超时防止 sidecar 不再读取时我们把控制环堵死。
        stream.set_recv_timeout(Some(timeout))?;
        stream.set_send_timeout(Some(timeout))?;

        let mut client = Self { stream, pipe: pipe.clone(), timeout, driver: None };
        let response = client.call(&Request::Hello {
            protocol: PROTOCOL_VERSION,
            client: format!("limefan/{}", env!("CARGO_PKG_VERSION")),
        })?;
        match response.protocol {
            Some(version) if version != PROTOCOL_VERSION => {
                return Err(IpcError::ProtocolMismatch { theirs: version, ours: PROTOCOL_VERSION });
            }
            _ => {}
        }
        client.driver = response.driver;
        Ok(client)
    }

    #[must_use]
    pub fn pipe(&self) -> &PipeName {
        &self.pipe
    }

    /// sidecar 自述（握手时拿到的）。
    #[must_use]
    pub fn driver(&self) -> Option<&str> {
        self.driver.as_deref()
    }

    /// 枚举传感器（客户端缓存后不必每 tick 调用）。
    pub fn list(&mut self) -> Result<Vec<SensorDto>, IpcError> {
        let response = self.call(&Request::List)?;
        response.sensors.ok_or(IpcError::Incomplete("sensors"))
    }

    pub fn snapshot(&mut self) -> Result<SnapshotPayload, IpcError> {
        let response = self.call(&Request::Snapshot)?;
        Ok(response.payload())
    }

    pub fn set_percent(&mut self, id: &str, percent: f32, force: bool) -> Result<(), IpcError> {
        self.call(&Request::Set { id: id.to_string(), percent, force })?;
        Ok(())
    }

    pub fn restore_default(&mut self, id: &str) -> Result<(), IpcError> {
        self.call(&Request::Restore { id: id.to_string() })?;
        Ok(())
    }

    pub fn report(&mut self) -> Result<String, IpcError> {
        let response = self.call(&Request::Report)?;
        response.report.ok_or(IpcError::Incomplete("report"))
    }

    /// 请 sidecar 退出（它可能自己也会退出）。
    pub fn shutdown(&mut self) -> Result<(), IpcError> {
        self.call(&Request::Shutdown)?;
        Ok(())
    }

    /// 一次完整的往返。
    pub fn call(&mut self, request: &Request) -> Result<Response, IpcError> {
        let body = serde_json::to_vec(request)?;
        write_frame(&mut self.stream, &body).map_err(map_io(self.timeout))?;
        let frame = read_frame(&mut self.stream).map_err(map_io(self.timeout))?;
        let Some(frame) = frame else {
            return Err(IpcError::Disconnected);
        };
        let response: Response = serde_json::from_slice(&frame)?;
        if response.ok {
            Ok(response)
        } else {
            Err(IpcError::Remote {
                kind: response.kind(),
                message: response.error.unwrap_or_else(|| "no message".into()),
            })
        }
    }
}

/// 把超时错误翻译成一个可识别的变体（`io::ErrorKind` 在不同平台上分别是
/// `WouldBlock` 和 `TimedOut`，两者都归到 [`IpcError::Timeout`]）。
fn map_io(timeout: Duration) -> impl FnOnce(io::Error) -> IpcError {
    move |error| match error.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => IpcError::Timeout(timeout),
        _ => IpcError::Io(error),
    }
}

/// 带重试的连接（等 sidecar 启动用）。
///
/// sidecar 是我们自己拉起来的进程，管道出现需要几十到几百毫秒，所以启动路径
/// 必须容忍一段时间的"还没起来"。
pub fn connect_with_retry(
    pipe: &PipeName,
    timeout: Duration,
    attempts: u32,
    delay: Duration,
) -> Result<SidecarClient, IpcError> {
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
    Err(last.unwrap_or_else(|| IpcError::Connect {
        pipe: pipe.to_string(),
        source: io::Error::new(io::ErrorKind::NotFound, "no attempt was made"),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_classification() {
        let timeout = IpcError::Timeout(Duration::from_millis(1));
        assert!(timeout.is_transient());
        assert!(IpcError::Disconnected.is_transient());
        assert!(IpcError::Io(io::Error::new(io::ErrorKind::BrokenPipe, "x")).is_transient());
        assert!(!IpcError::ProtocolMismatch { theirs: 2, ours: 1 }.is_transient());
        assert!(!IpcError::Remote { kind: ErrorKind::UnknownSensor, message: "x".into() }.is_transient());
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
