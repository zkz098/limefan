// SPDX-License-Identifier: GPL-3.0-or-later
//! 通用传输层：一条**带超时**的请求/响应连接，以及一个能扛住僵尸连接的服务端。
//!
//! # 为什么要单独抽出来
//!
//! 这一层里的每一处设计都是真机上踩出来的，重写一遍一定会再踩一次：
//!
//! * **Windows 命名管道不支持读超时**（`interprocess` 把它实现成 `Unsupported`），
//!   所以超时必须由"独立读线程 + channel `recv_timeout`"实现；
//! * **不要设非阻塞**：Windows 的非阻塞是 `PIPE_NOWAIT`，与 interprocess 用的
//!   overlapped I/O 不能混用（表现为"帧头写出去了、载荷写入返回 0 字节"）；
//! * **超时后连接状态未知**：迟到的响应会留在 channel 里污染下一次调用，
//!   所以要把连接标记成 `poisoned`，让调用方重连；
//! * **服务端每条连接一个线程**：客户端可能"没关连接就消失"（读线程还阻塞在
//!   read 上），单连接的服务端会因此再也接不了新连接；
//! * **可续读/续写**的帧编解码（[`FrameReader`] / [`FrameWriter`]）。
//!
//! 侧车协议（[`crate::client`]）与控制面协议（`limefan-ctl`）共用这一层，
//! 各自只提供消息类型与错误映射。

use std::io::{self, Write};
use std::marker::PhantomData;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use interprocess::local_socket::prelude::*;
use interprocess::local_socket::{
    ConnectOptions, GenericNamespaced, ListenerNonblockingMode, ListenerOptions,
};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::error::IpcError;
use crate::framing::{FrameReader, FrameStatus, FrameWriter, PipeName, write_frame};

/// 读线程在"有请求在飞"时的轮询间隔（仅在能设非阻塞的平台上用得到）。
const POLL_BUSY: Duration = Duration::from_millis(1);
/// 读线程空闲时的轮询间隔。
const POLL_IDLE: Duration = Duration::from_millis(20);

/// 服务端两次 `accept` 之间的检查间隔。
///
/// 必须轮询是因为 `accept` 会阻塞，而我们要能及时看到 `stop`。
/// 这个值同时决定了"客户端连上来之后多久被 accept" —— 太大会让客户端的
/// 握手超时和 accept 延迟赛跑。
const ACCEPT_POLL: Duration = Duration::from_millis(10);

/// 连接内两次读轮询之间的间隔（仅在能设读超时的平台上生效）。
const READ_POLL: Duration = Duration::from_millis(100);

/// `join()` 等连接结束的上限。
const JOIN_CONNECTION_TIMEOUT: Duration = Duration::from_millis(1500);

/// 一个"线上响应"需要提供的最小信息：成功与否 + 错误分类与文案。
///
/// 有了它，[`Connection::request`] 就能把"对面回了 `ok: false`"统一翻译成
/// [`IpcError::Remote`]，而不用每个协议各写一遍。
pub trait WireResponse: DeserializeOwned {
    fn is_ok(&self) -> bool;
    /// `(错误分类, 文案)`。分类是给程序看的，文案是给人看的。
    fn wire_error(&self) -> Option<(String, String)>;
    /// 构造一条"请求无法解析"的响应 —— 传输层用它回答坏报文，
    /// 而不是把连接直接掐掉（对面至少能知道是自己发的报文有问题）。
    fn invalid_request(message: String) -> Self;
}

#[derive(Debug)]
enum ReaderEvent {
    Frame(Vec<u8>),
    Closed(String),
}

/// 一条已经连上、且带超时的请求/响应连接。
pub struct Connection<Resp> {
    writer: Box<dyn Write + Send>,
    outgoing: FrameWriter,
    responses: Receiver<ReaderEvent>,
    reader: Option<std::thread::JoinHandle<()>>,
    stop: Arc<AtomicBool>,
    in_flight: Arc<AtomicU32>,
    /// 读线程能否被及时叫停。Windows 上恒为 `false`（刻意不设非阻塞）。
    interruptible: bool,
    pipe: PipeName,
    timeout: Duration,
    poisoned: bool,
    _response: PhantomData<fn() -> Resp>,
}

impl<Resp: WireResponse> std::fmt::Debug for Connection<Resp> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("pipe", &self.pipe)
            .field("timeout", &self.timeout)
            .field("interruptible", &self.interruptible)
            .field("poisoned", &self.poisoned)
            .finish_non_exhaustive()
    }
}

impl<Resp: WireResponse> Connection<Resp> {
    /// 连接（不做握手；握手由各协议自己发第一条消息）。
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
        let shared = Arc::new(stream);
        let recv_half = SharedStream(Arc::clone(&shared));
        let send_half = SharedStream(shared);
        let (sender, responses) = channel();
        let stop = Arc::new(AtomicBool::new(false));
        let in_flight = Arc::new(AtomicU32::new(0));
        let reader_stop = Arc::clone(&stop);
        let reader_in_flight = Arc::clone(&in_flight);

        let reader = std::thread::Builder::new()
            .name(format!("ipc-reader-{}", pipe.as_str()))
            .spawn(move || read_loop(recv_half, sender, reader_stop, reader_in_flight))?;

        Ok(Self {
            writer: Box::new(send_half),
            outgoing: FrameWriter::new(),
            responses,
            reader: Some(reader),
            stop,
            in_flight,
            interruptible,
            pipe: pipe.clone(),
            timeout,
            poisoned: false,
            _response: PhantomData,
        })
    }

    #[must_use]
    pub fn pipe(&self) -> &PipeName {
        &self.pipe
    }

    #[must_use]
    pub const fn timeout(&self) -> Duration {
        self.timeout
    }

    /// 改超时。启动路径（握手、首次枚举）可以等久一点，控制环里的调用要短。
    pub fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    /// 上一次调用超时之后连接是否已被作废。
    #[must_use]
    pub const fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    /// 一次完整的往返：写一帧 → 等一帧（带超时）。
    pub fn request<Req: Serialize>(&mut self, request: &Req) -> Result<Resp, IpcError> {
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
            Ok(ReaderEvent::Frame(frame)) => match serde_json::from_slice::<Resp>(&frame) {
                Ok(response) => {
                    if response.is_ok() {
                        Ok(response)
                    } else {
                        let (kind, message) = response
                            .wire_error()
                            .unwrap_or_else(|| ("other".to_string(), "no message".to_string()));
                        Err(IpcError::Remote { kind: crate::protocol::ErrorKind::parse(&kind), message })
                    }
                }
                Err(error) => Err(IpcError::Codec(error)),
            },
            Ok(ReaderEvent::Closed(reason)) => {
                Err(IpcError::Io(io::Error::new(io::ErrorKind::ConnectionAborted, reason)))
            }
            Err(RecvTimeoutError::Timeout) => {
                // 超时意味着连接状态未知：迟到的响应会留在 channel 里污染下一次调用。
                self.poisoned = true;
                Err(IpcError::Timeout(self.timeout))
            }
            Err(RecvTimeoutError::Disconnected) => Err(IpcError::Disconnected),
        };
        self.in_flight.fetch_sub(1, Ordering::Relaxed);
        outcome
    }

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

impl<Resp> Drop for Connection<Resp> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if self.interruptible
            && let Some(reader) = self.reader.take()
        {
            let _ = reader.join();
        }
        // Windows 上必然走这条路：读线程阻塞在 read 上，join 会挂死。
        // 它读的是我们已经放弃的句柄，不影响新连接（见模块文档）。
    }
}

/// 读线程：把完整帧推进 channel。
struct SharedStream(Arc<interprocess::local_socket::Stream>);

impl io::Read for SharedStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&*self.0).read(buf)
    }
}

impl io::Write for SharedStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&*self.0).write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&*self.0).flush()
    }
}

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
                let _ = sender.send(ReaderEvent::Closed("对面关闭了连接".into()));
                return;
            }
            Ok(FrameStatus::Incomplete) => {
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

/// 带重试的连接（等对面进程启动用）。
pub fn connect_with_retry<Resp: WireResponse>(
    pipe: &PipeName,
    timeout: Duration,
    attempts: u32,
    delay: Duration,
) -> Result<Connection<Resp>, IpcError> {
    let mut last = None;
    for attempt in 0..attempts.max(1) {
        match Connection::<Resp>::connect(pipe, timeout) {
            Ok(connection) => return Ok(connection),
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

// ------------------------------------------------------------------ 服务端

/// 服务端处理一条请求：返回要回的响应，以及是否要求服务端收摊。
pub trait WireHandler<Req, Resp>: Send {
    fn handle(&mut self, request: Req) -> (Resp, bool);
}

/// 用闭包实现 [`WireHandler`]。
pub struct HandlerFn<F>(pub F);

impl<F> std::fmt::Debug for HandlerFn<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HandlerFn")
    }
}

impl<Req, Resp, F> WireHandler<Req, Resp> for HandlerFn<F>
where
    F: FnMut(Req) -> (Resp, bool) + Send,
{
    fn handle(&mut self, request: Req) -> (Resp, bool) {
        (self.0)(request)
    }
}

/// 在 `pipe` 上服务请求，直到 `stop` 被置位或某个处理器要求收摊。
///
/// **每条连接一个线程**：客户端可能"没关连接就消失"（它那边的读线程还阻塞在
/// read 上、句柄没关），同步处理连接会让服务端再也接不了新连接。
pub fn serve<Req, Resp, H>(
    pipe: PipeName,
    handler: H,
    stop: Arc<AtomicBool>,
    ready: Option<std::sync::mpsc::SyncSender<Result<(), String>>>,
) -> Result<(), IpcError>
where
    Req: DeserializeOwned + Send + 'static,
    Resp: WireResponse + Serialize + Send + 'static,
    H: WireHandler<Req, Resp> + 'static,
{
    let name = pipe
        .as_str()
        .to_string()
        .to_ns_name::<GenericNamespaced>()
        .map_err(|source| IpcError::Connect { pipe: pipe.to_string(), source })?;
    let options = ListenerOptions::new().name(name);
    #[cfg(windows)]
    let options = match apply_windows_pipe_dacl(options) {
        Ok(options) => options,
        Err(error) => {
            if let Some(ready) = ready {
                let _ = ready.send(Err(error.to_string()));
            }
            return Err(error);
        }
    };
    let listener = match options.create_sync() {
        Ok(listener) => listener,
        Err(source) => {
            let error = IpcError::Connect { pipe: pipe.to_string(), source };
            if let Some(ready) = ready {
                let _ = ready.send(Err(error.to_string()));
            }
            return Err(error);
        }
    };
    listener.set_nonblocking(ListenerNonblockingMode::Accept)?;
    if let Some(ready) = ready {
        let _ = ready.send(Ok(()));
    }

    let active = Arc::new(AtomicUsize::new(0));
    let handler = Arc::new(std::sync::Mutex::new(handler));
    let mut shutdown_requested = false;

    while !stop.load(Ordering::Relaxed) && !shutdown_requested {
        match listener.accept() {
            Ok(stream) => {
                let handler = Arc::clone(&handler);
                let connection_stop = Arc::clone(&stop);
                let connection_active = Arc::clone(&active);
                let shutdown = Arc::new(AtomicBool::new(false));
                let connection_shutdown = Arc::clone(&shutdown);
                active.fetch_add(1, Ordering::Relaxed);
                let spawned = std::thread::Builder::new().name(format!("ipc-conn-{}", pipe.as_str())).spawn(
                    move || {
                        if let Err(error) = serve_connection::<Req, Resp, H>(
                            stream,
                            &handler,
                            &connection_stop,
                            &connection_shutdown,
                        ) {
                            eprintln!("[limefan-ipc] connection ended: {error}");
                        }
                        connection_active.fetch_sub(1, Ordering::Relaxed);
                    },
                );
                if let Err(error) = spawned {
                    active.fetch_sub(1, Ordering::Relaxed);
                    return Err(IpcError::Io(error));
                }
                if shutdown.load(Ordering::Relaxed) {
                    shutdown_requested = true;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(ACCEPT_POLL);
            }
            Err(error) => return Err(IpcError::Io(error)),
        }
    }
    // 等正在服务的连接结束（有上限）。
    let deadline = Instant::now() + JOIN_CONNECTION_TIMEOUT;
    while active.load(Ordering::Relaxed) > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

/// 为 Windows 命名管道设置显式 DACL，使高权限服务（计划任务 `/RL HIGHEST` 或
/// SCM `LocalSystem`）创建的管道允许同机非提权 UI / CLI 读写连接。
///
/// SDDL 说明：
/// * `SY`（SYSTEM）：完全控制（`GA`）
/// * `BA`（Administrators）：完全控制（`GA`）
/// * `AU`（Authenticated Users）：读写（`GRGW`），允许非提权用户进程连接；
///   `interprocess` 同时默认开启 `PIPE_REJECT_REMOTE_CLIENTS` 拒绝远程网络客户端。
#[cfg(windows)]
fn apply_windows_pipe_dacl(options: ListenerOptions<'_>) -> Result<ListenerOptions<'_>, IpcError> {
    use interprocess::os::windows::local_socket::ListenerOptionsExt as _;
    use interprocess::os::windows::security_descriptor::SecurityDescriptor;

    const PIPE_SDDL: &str = "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;AU)";
    let sddl = widestring::U16CString::from_str(PIPE_SDDL)
        .map_err(|error| IpcError::Io(io::Error::new(io::ErrorKind::InvalidInput, error)))?;
    let sd = SecurityDescriptor::deserialize(sddl.as_ucstr()).map_err(IpcError::Io)?;
    Ok(options.security_descriptor(sd))
}

/// 给一条连接设读超时，好让连接线程能周期性地看到 `stop`。
///
/// **只在 Unix 上做。** Windows 命名管道不支持读超时，而 `PIPE_NOWAIT` 与
/// interprocess 用的 overlapped I/O 不能混用（见模块文档）。Windows 上靠
/// "每条连接一个线程 + 允许多个管道实例"保证新连接不受影响。
#[cfg(unix)]
fn set_read_deadline(stream: &LocalSocketStream) -> bool {
    stream.set_recv_timeout(Some(READ_POLL)).is_ok()
}

#[cfg(not(unix))]
fn set_read_deadline(_: &LocalSocketStream) -> bool {
    false
}

fn serve_connection<Req, Resp, H>(
    mut stream: LocalSocketStream,
    handler: &Arc<std::sync::Mutex<H>>,
    stop: &AtomicBool,
    shutdown_requested: &AtomicBool,
) -> Result<(), IpcError>
where
    Req: DeserializeOwned + Send + 'static,
    Resp: WireResponse + Serialize + Send + 'static,
    H: WireHandler<Req, Resp>,
{
    let _deadline_configured = set_read_deadline(&stream);
    let mut frames = FrameReader::new();

    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let frame = match frames.poll(&mut stream) {
            Ok(FrameStatus::Complete(frame)) => frame,
            Ok(FrameStatus::Closed) => return Ok(()),
            Ok(FrameStatus::Incomplete) => {
                std::thread::sleep(READ_POLL);
                continue;
            }
            Err(_) => return Ok(()),
        };

        let request = match serde_json::from_slice::<Req>(&frame) {
            Ok(request) => request,
            Err(error) => {
                let response = Resp::invalid_request(format!("cannot parse request: {error}"));
                let body = serde_json::to_vec(&response)?;
                let _ = write_frame(&mut stream, &body);
                continue;
            }
        };

        let (response, shutdown) = {
            let mut handler = handler.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            handler.handle(request)
        };
        let body = serde_json::to_vec(&response)?;
        write_frame(&mut stream, &body)?;
        if shutdown {
            shutdown_requested.store(true, Ordering::Relaxed);
            return Ok(());
        }
    }
}

/// 后台运行的服务端句柄。析构时会停掉服务端。
#[derive(Debug)]
pub struct ServerHandle {
    pipe: PipeName,
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl ServerHandle {
    #[must_use]
    pub fn pipe(&self) -> &PipeName {
        &self.pipe
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    pub fn join(mut self) {
        self.stop();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.stop();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// 在后台线程上服务请求。
///
/// **返回时监听器已经就绪**：客户端可以立刻连接，不需要重试。这一点对测试很关键 ——
/// 否则每个用例都要写"等一下再连"的循环。
pub fn spawn<Req, Resp, H>(pipe: PipeName, handler: H) -> io::Result<ServerHandle>
where
    Req: DeserializeOwned + Send + 'static,
    Resp: WireResponse + Serialize + Send + 'static,
    H: WireHandler<Req, Resp> + 'static,
{
    let thread_pipe = pipe.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
    let join =
        std::thread::Builder::new().name(format!("ipc-server-{}", pipe.as_str())).spawn(move || {
            if let Err(error) = serve::<Req, Resp, H>(thread_pipe, handler, thread_stop, Some(ready_tx)) {
                eprintln!("[limefan-ipc] server stopped: {error}");
            }
        })?;

    match ready_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(())) => Ok(ServerHandle { pipe, stop, join: Some(join) }),
        Ok(Err(message)) => {
            let _ = join.join();
            Err(io::Error::other(message))
        }
        Err(_) => {
            stop.store(true, Ordering::Relaxed);
            let _ = join.join();
            Err(io::Error::new(io::ErrorKind::TimedOut, "server did not become ready in 5s"))
        }
    }
}
