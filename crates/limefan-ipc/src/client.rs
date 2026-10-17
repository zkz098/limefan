// SPDX-License-Identifier: GPL-3.0-or-later
//! 客户端：同步请求/响应，**超时由我们自己实现**。
//!
//! # 为什么不用 `set_recv_timeout`
//!
//! 最初这里写的是 `stream.set_recv_timeout(...)`，在 Linux 上测试全过 —— 然后在
//! 真机上直接失败：
//!
//! ```text
//! 与 sidecar 通信失败：named pipes do not support I/O timeouts
//! ```
//!
//! Windows 命名管道没有"读超时"这个概念（`PIPE_NOWAIT` 是非阻塞，不是超时），
//! 所以 `interprocess` 在命名管道上把这两个方法实现成了 `Unsupported`。
//! 依赖 socket 选项来做超时是不可移植的，超时必须在我们这一层实现：
//!
//! * 起一个**独立读线程**持有读半边，用**阻塞读**把完整帧推进 channel，
//! * `call()` 用 `recv_timeout` 等响应 —— 这才是真正的超时。
//!
//! 好处是它同时解决了"卡住的 sidecar 会把控制环堵死"这个更严重的问题：
//! 超时后我们**主动把连接作废**（`poisoned`），调用方下一次会重连，
//! 而不是带着一个状态未知的连接继续发请求。
//!
//! # 为什么连"非阻塞读"也不做
//!
//! 一个自然想法是"把流设成非阻塞，这样读线程能被及时叫停"。在 Windows 上这条路
//! 走不通，而且是**踩过两次的坑**：
//!
//! * 命名管道的非阻塞是 `PIPE_NOWAIT`，而 interprocess 的读写走的是 overlapped
//!   `ReadFileEx` / `WriteFileEx`。MSDN 明确说非阻塞等待模式**不支持异步 I/O**。
//! * 真机表现：帧头 4 字节写出去了，紧接着载荷的写入返回"0 字节"，对面读到一半的
//!   帧然后报 `Unable to read beyond the end of the stream`。
//!
//! 所以 Windows 上**刻意不设非阻塞**，宁可接受下面的代价。
//!
//! # 关于 Drop
//!
//! 读线程阻塞在 read 上，`Drop` 时无法 join 它，于是**放弃 join**：
//! 那个线程会一直阻塞到 sidecar 说话或断开。之所以可以接受：
//!
//! * 它读的是我们已经放弃的管道句柄，不会影响新连接；
//! * 真正导致它长期阻塞的场景（sidecar 挂死）一旦重启 sidecar，管道关闭，线程自然退出；
//! * 我们只在"上一次连接已经作废"时才新建客户端，重连是低频事件。

use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use interprocess::local_socket::prelude::*;
use interprocess::local_socket::{ConnectOptions, GenericNamespaced};

use crate::framing::{FrameReader, FrameStatus, FrameWriter, PipeName};
use crate::protocol::{ErrorKind, PROTOCOL_VERSION, Request, Response, SensorDto, SnapshotPayload};

/// 默认的收发超时。1 Hz 的控制环里，一个 tick 的预算远大于这个数，
/// 但又不至于让 UI 觉得"卡住了"。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_millis(2000);

/// 若将来改成非阻塞读，读线程的轮询间隔。
const POLL_BUSY: Duration = Duration::from_millis(1);
const POLL_IDLE: Duration = Duration::from_millis(20);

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
    #[error("上一次调用超时，连接状态未知；请重连（{0}）")]
    Poisoned(&'static str),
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
    /// 这个错误是否值得重连一次再试（进程重启、管道被关掉、超时这类）。
    #[must_use]
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Connect { .. } | Self::Disconnected | Self::Timeout(_) | Self::Poisoned(_) => true,
            Self::Io(error) => matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::NotConnected
                    | io::ErrorKind::NotFound
                    | io::ErrorKind::WouldBlock
                    | io::ErrorKind::TimedOut
            ),
            _ => false,
        }
    }
}

#[derive(Debug)]
enum ReaderEvent {
    Frame(Vec<u8>),
    /// 连接结束（正常关闭或出错）。
    Closed(String),
}

/// LHM sidecar 客户端。
pub struct SidecarClient {
    writer: Box<dyn Write + Send>,
    /// 出站帧的续写状态（非阻塞写可能写一半）。
    outgoing: FrameWriter,
    responses: Receiver<ReaderEvent>,
    reader: Option<std::thread::JoinHandle<()>>,
    stop: Arc<AtomicBool>,
    in_flight: Arc<AtomicU32>,
    /// 读线程能否被及时叫停。Windows 上恒为 `false`（不设非阻塞），
    /// 决定 `Drop` 是 join 还是放弃 join。
    interruptible: bool,
    pipe: PipeName,
    timeout: Duration,
    driver: Option<String>,
    /// 握手时 sidecar 给出的提示（PawnIO 没装、主板传感器一个都没有……）。
    warnings: Vec<String>,
    poisoned: bool,
}

impl std::fmt::Debug for SidecarClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SidecarClient")
            .field("pipe", &self.pipe)
            .field("timeout", &self.timeout)
            .field("driver", &self.driver)
            .field("interruptible", &self.interruptible)
            .field("poisoned", &self.poisoned)
            .finish_non_exhaustive()
    }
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

        // 刻意**不**设非阻塞：见模块文档。超时不依赖它。
        let interruptible = false;

        let (recv_half, send_half) = stream.split();
        let (sender, responses) = channel();
        let stop = Arc::new(AtomicBool::new(false));
        let in_flight = Arc::new(AtomicU32::new(0));
        let reader_stop = Arc::clone(&stop);
        let reader_in_flight = Arc::clone(&in_flight);

        let reader = std::thread::Builder::new()
            .name(format!("ipc-reader-{}", pipe.as_str()))
            .spawn(move || read_loop(recv_half, sender, reader_stop, reader_in_flight))?;

        let mut client = Self {
            writer: Box::new(send_half),
            outgoing: FrameWriter::new(),
            responses,
            reader: Some(reader),
            stop,
            in_flight,
            interruptible,
            pipe: pipe.clone(),
            timeout,
            driver: None,
            warnings: Vec::new(),
            poisoned: false,
        };

        let response = client.call(&Request::Hello {
            protocol: PROTOCOL_VERSION,
            client: format!("limefan/{}", env!("CARGO_PKG_VERSION")),
        })?;
        if let Some(version) = response.protocol
            && version != PROTOCOL_VERSION
        {
            return Err(IpcError::ProtocolMismatch { theirs: version, ours: PROTOCOL_VERSION });
        }
        client.driver = response.driver;
        client.warnings = response.warnings;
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
        self.timeout = timeout;
    }

    #[must_use]
    pub const fn timeout(&self) -> Duration {
        self.timeout
    }

    /// 上一次调用超时之后连接是否已被作废。
    #[must_use]
    pub const fn is_poisoned(&self) -> bool {
        self.poisoned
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

    /// 一次完整的往返：写一帧 → 等一帧（带超时）。
    pub fn call(&mut self, request: &Request) -> Result<Response, IpcError> {
        if self.poisoned {
            return Err(IpcError::Poisoned("上一次调用超时，连接状态未知"));
        }

        let body = serde_json::to_vec(request)?;
        self.in_flight.fetch_add(1, Ordering::Relaxed);
        if let Err(error) = self.send_frame(&body) {
            self.in_flight.fetch_sub(1, Ordering::Relaxed);
            return Err(error);
        }

        let outcome = match self.responses.recv_timeout(self.timeout) {
            Ok(ReaderEvent::Frame(frame)) => match serde_json::from_slice::<Response>(&frame) {
                Ok(response) => {
                    if response.ok {
                        Ok(response)
                    } else {
                        Err(IpcError::Remote {
                            kind: response.kind(),
                            message: response.error.unwrap_or_else(|| "no message".into()),
                        })
                    }
                }
                Err(error) => Err(IpcError::Codec(error)),
            },
            Ok(ReaderEvent::Closed(reason)) => {
                Err(IpcError::Io(io::Error::new(io::ErrorKind::ConnectionAborted, reason)))
            }
            Err(RecvTimeoutError::Timeout) => {
                // 超时意味着连接状态未知：可能对面晚一点才回，那个响应会留在
                // channel 里污染下一次调用。所以直接把连接作废，让调用方重连。
                self.poisoned = true;
                Err(IpcError::Timeout(self.timeout))
            }
            Err(RecvTimeoutError::Disconnected) => Err(IpcError::Disconnected),
        };
        self.in_flight.fetch_sub(1, Ordering::Relaxed);
        outcome
    }
}

impl SidecarClient {
    /// 把一帧完整写出去（非阻塞写要重试，但**不能**重发已经写过的部分）。
    fn send_frame(&mut self, body: &[u8]) -> Result<(), IpcError> {
        self.outgoing.queue(body)?;
        let deadline = Instant::now() + self.timeout;
        loop {
            if self.outgoing.flush(&mut self.writer)? {
                return Ok(());
            }
            if Instant::now() >= deadline {
                self.poisoned = true;
                return Err(IpcError::Timeout(self.timeout));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

impl Drop for SidecarClient {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if self.interruptible
            && let Some(reader) = self.reader.take()
        {
            // 非阻塞读，线程最多在一个轮询间隔内看到 stop 标志。
            let _ = reader.join();
        }
        // Windows 上必然走这条路：读线程阻塞在 read 上，join 会挂死。
        // 它读的是我们已经放弃的句柄，不影响新连接（见模块文档）。
    }
}

/// 读线程：把完整帧推进 channel。
fn read_loop(
    mut reader: impl io::Read,
    sender: std::sync::mpsc::Sender<ReaderEvent>,
    stop: Arc<AtomicBool>,
    in_flight: Arc<AtomicU32>,
) {
    let mut frames = FrameReader::new();
    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        match frames.poll(&mut reader) {
            Ok(FrameStatus::Complete(payload)) => {
                if sender.send(ReaderEvent::Frame(payload)).is_err() {
                    return;
                }
            }
            Ok(FrameStatus::Closed) => {
                let _ = sender.send(ReaderEvent::Closed("sidecar 关闭了连接".into()));
                return;
            }
            Ok(FrameStatus::Incomplete) => {
                // 阻塞读上不该出现；万一出现（将来改成非阻塞）就按负载调节轮询间隔。
                let interval = if in_flight.load(Ordering::Relaxed) > 0 { POLL_BUSY } else { POLL_IDLE };
                std::thread::sleep(interval);
            }
            Err(error) => {
                let _ = sender.send(ReaderEvent::Closed(error.to_string()));
                return;
            }
        }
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
    let deadline = Instant::now() + delay.saturating_mul(attempts.max(1));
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
    let _ = deadline;
    Err(last.unwrap_or_else(|| IpcError::Connect {
        pipe: pipe.to_string(),
        source: io::Error::new(io::ErrorKind::NotFound, "no attempt was made"),
    }))
}

/// 把 [`IpcError`] 分类给调用方（`limefan-backend-lhm` 用它决定是否重连）。
#[must_use]
pub fn is_transient(error: &IpcError) -> bool {
    error.is_transient()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_classification() {
        assert!(IpcError::Timeout(Duration::from_millis(1)).is_transient());
        assert!(IpcError::Disconnected.is_transient());
        assert!(IpcError::Poisoned("x").is_transient());
        assert!(IpcError::Io(io::Error::new(io::ErrorKind::BrokenPipe, "x")).is_transient());
        assert!(IpcError::Io(io::Error::new(io::ErrorKind::WouldBlock, "x")).is_transient());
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
