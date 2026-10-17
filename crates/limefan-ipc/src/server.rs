// SPDX-License-Identifier: GPL-3.0-or-later
//! 服务端：一次一个连接，顺序处理请求。
//!
//! 只有两个使用场景：
//!
//! * **集成测试 / 开发**：`FakeSidecar` 在本进程的一个线程上跑，这样整套协议与
//!   后端逻辑都能在 Linux 上端到端验证，不需要 Windows 也不需要 .NET；
//! * **真实的 C# sidecar** 不在这里实现（它是独立的 .NET 进程），但它的行为契约
//!   与这里一致——见 `lhm-sidecar/README.md` 的协议章节。

use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use interprocess::local_socket::prelude::*;
use interprocess::local_socket::{GenericNamespaced, ListenerNonblockingMode, ListenerOptions};

use crate::client::IpcError;
use crate::framing::{FrameReader, FrameStatus, PipeName, write_frame};
use crate::protocol::{ErrorKind, Request, Response};

/// 连接内两次读轮询之间的间隔（仅在能设读超时的平台上生效）。
const READ_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// 给一条连接设读超时，好让连接线程能周期性地看到 `stop` 标志。
///
/// **只在 Unix 上做。** Windows 命名管道不支持读超时（`interprocess` 把它实现成
/// `Unsupported`），而 `PIPE_NOWAIT` 与 interprocess 用的 overlapped I/O 不能混用
/// （详见 `client.rs` 的模块文档）。所以在 Windows 上，一条"客户端没关就消失"的
/// 连接会一直阻塞在 read 上 —— 靠 [`MaxConnections`] 那样的多实例策略保证
/// **新连接不受影响**，而不是去打断旧连接。
#[cfg(unix)]
fn set_read_deadline(stream: &LocalSocketStream) -> bool {
    stream.set_recv_timeout(Some(READ_POLL_INTERVAL)).is_ok()
}

#[cfg(not(unix))]
fn set_read_deadline(_: &LocalSocketStream) -> bool {
    false
}

/// 两次 `accept` 之间的检查间隔。
///
/// 必须轮询是因为 `accept` 会阻塞，而我们要能及时看到 `stop` 标志。
/// 这个值同时决定了"客户端连上来之后多久被 accept" —— 太大会让
/// **客户端的握手超时**和 accept 延迟赛跑（短超时的测试会误判）。
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// 请求处理器。
pub trait SidecarHandler: Send {
    fn handle(&mut self, request: Request) -> Response;
}

/// 请求处理器，接受闭包。
pub struct FuncHandler<F>(pub F);

impl<F> std::fmt::Debug for FuncHandler<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FuncHandler")
    }
}

impl<F> SidecarHandler for FuncHandler<F>
where
    F: FnMut(Request) -> Response + Send,
{
    fn handle(&mut self, request: Request) -> Response {
        (self.0)(request)
    }
}

/// sidecar 服务端。
///
/// # 为什么每条连接一个线程
///
/// 服务端必须能扛住「客户端没关连接就消失了」：读半边可能被对方进程里的另一个
/// 线程持有（我们自己的客户端就是这样 —— 读线程阻塞在 read 上，`Drop` 时无法 join），
/// 于是那条连接在我们看来永远没有 EOF。
///
/// 如果 accept 循环里同步处理连接，一次这样的"僵尸连接"就会让服务端再也接不了
/// 新连接 —— 对真实的 sidecar 来说就是"客户端重启之后连不上"。所以连接被交给
/// 独立线程，accept 循环立刻回去等下一位。
///
/// 代价：僵尸连接线程会一直阻塞在 read 上（直到对面断开）。它持有的是一个已经被
/// 放弃的连接，不影响新连接；真实 sidecar（C#）那边用"允许多个管道实例"达到同样效果。
pub struct SidecarServer {
    pipe: PipeName,
    handler: Arc<Mutex<Box<dyn SidecarHandler>>>,
}

impl std::fmt::Debug for SidecarServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SidecarServer").field("pipe", &self.pipe).finish_non_exhaustive()
    }
}

impl SidecarServer {
    pub fn new(pipe: PipeName, handler: Box<dyn SidecarHandler>) -> Self {
        Self { pipe, handler: Arc::new(Mutex::new(handler)) }
    }

    /// 在当前线程上跑，直到收到 `shutdown` 或 [`SidecarHandle::stop`] 被调用。
    pub fn run(self, stop: Arc<AtomicBool>) -> Result<(), IpcError> {
        self.serve(stop, None, Arc::new(AtomicUsize::new(0)))
    }

    /// `spawn` 的等待就绪用同一个实现。
    fn serve(
        self,
        stop: Arc<AtomicBool>,
        ready: Option<std::sync::mpsc::SyncSender<Result<(), String>>>,
        active_connections: Arc<AtomicUsize>,
    ) -> Result<(), IpcError> {
        let name = self
            .pipe
            .as_str()
            .to_string()
            .to_ns_name::<GenericNamespaced>()
            .map_err(|source| IpcError::Connect { pipe: self.pipe.to_string(), source })?;
        let listener = match ListenerOptions::new().name(name).create_sync() {
            Ok(listener) => listener,
            Err(source) => {
                let error = IpcError::Connect { pipe: self.pipe.to_string(), source };
                if let Some(ready) = ready {
                    let _ = ready.send(Err(error.to_string()));
                }
                return Err(error);
            }
        };
        // 非阻塞 accept，这样 stop 标志能被及时看到。
        listener.set_nonblocking(ListenerNonblockingMode::Accept)?;
        if let Some(ready) = ready {
            let _ = ready.send(Ok(()));
        }

        let mut last_shutdown = false;
        loop {
            if stop.load(Ordering::Relaxed) || last_shutdown {
                return Ok(());
            }
            match listener.accept() {
                Ok(stream) => {
                    let handler = Arc::clone(&self.handler);
                    let connection_stop = Arc::clone(&stop);
                    let shutdown = Arc::new(AtomicBool::new(false));
                    let connection_shutdown = Arc::clone(&shutdown);
                    let active = Arc::clone(&active_connections);
                    active.fetch_add(1, Ordering::Relaxed);
                    // 连接线程**不 join**：它可能永远阻塞在 read 上（僵尸连接）。
                    // 用 JoinHandle 只为了在 spawn 失败时报错。
                    let spawned = std::thread::Builder::new()
                        .name(format!("ipc-conn-{}", self.pipe.as_str()))
                        .spawn(move || {
                            if let Err(error) =
                                serve_connection(stream, &handler, &connection_stop, &connection_shutdown)
                            {
                                eprintln!("[limefan-ipc] connection ended: {error}");
                            }
                            active.fetch_sub(1, Ordering::Relaxed);
                        });
                    if let Err(error) = spawned {
                        active_connections.fetch_sub(1, Ordering::Relaxed);
                        return Err(IpcError::Io(error));
                    }
                    // shutdown 请求会通过这条标志告诉 accept 循环"该收摊了"。
                    // 这里只能轮询它 —— 连接线程是独立的。
                    if shutdown.load(Ordering::Relaxed) {
                        last_shutdown = true;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(POLL_INTERVAL);
                }
                Err(error) => return Err(IpcError::Io(error)),
            }
        }
    }

    /// 后台线程 + 句柄。句柄析构时会停掉服务端。
    ///
    /// **返回时监听器已经就绪**：客户端可以立刻连接，不需要重试。这一点对测试很关键——
    /// 否则每个用例都要写"等一下再连"的循环。
    pub fn spawn(self) -> io::Result<SidecarHandle> {
        let pipe = self.pipe.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
        let active_connections = Arc::new(AtomicUsize::new(0));
        let thread_active = Arc::clone(&active_connections);
        let join =
            std::thread::Builder::new().name(format!("ipc-server-{}", pipe.as_str())).spawn(move || {
                if let Err(error) = self.serve(thread_stop, Some(ready_tx), thread_active) {
                    // 服务端线程里的错误没有别的地方能报，落到 stderr。
                    // 测试里用 `cargo test -- --nocapture` 能看到。
                    eprintln!("[limefan-ipc] sidecar server stopped: {error}");
                }
            })?;

        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(SidecarHandle { pipe, stop, active_connections, join: Some(join) }),
            Ok(Err(message)) => {
                let _ = join.join();
                Err(io::Error::other(message))
            }
            Err(_) => {
                stop.store(true, Ordering::Relaxed);
                let _ = join.join();
                Err(io::Error::new(io::ErrorKind::TimedOut, "sidecar server did not become ready in 5s"))
            }
        }
    }
}

fn serve_connection(
    mut stream: LocalSocketStream,
    handler: &Arc<Mutex<Box<dyn SidecarHandler>>>,
    stop: &AtomicBool,
    shutdown_requested: &AtomicBool,
) -> Result<(), IpcError> {
    // 能设读超时就设：这样连接线程每 100ms 能醒一次、看到 stop 标志，
    // 于是"停掉服务端"真的会关掉正在服务的连接（测试依赖这一点来模拟进程死掉）。
    // Windows 上设不了，那边靠多管道实例保证新连接不受影响。
    let _deadline_configured = set_read_deadline(&stream);
    let mut frames = FrameReader::new();

    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let frame = match frames.poll(&mut stream) {
            Ok(FrameStatus::Complete(frame)) => frame,
            // 对面正常断开：回到 accept。
            Ok(FrameStatus::Closed) => return Ok(()),
            Ok(FrameStatus::Incomplete) => {
                // 有读超时（Unix）时这是正常的"暂时没数据"，睡一小会儿再看 stop；
                // 没有读超时（Windows）时这一支不会走到。
                std::thread::sleep(READ_POLL_INTERVAL);
                continue;
            }
            // 坏连接不影响继续服务下一位。
            Err(_) => return Ok(()),
        };

        let request = match serde_json::from_slice::<Request>(&frame) {
            Ok(request) => request,
            Err(error) => {
                let response =
                    Response::failure(ErrorKind::InvalidRequest, format!("cannot parse request: {error}"));
                let _ = respond(&mut stream, &response);
                continue;
            }
        };

        let shutdown = matches!(request, Request::Shutdown);
        let response = {
            let mut handler = handler.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            handler.handle(request)
        };
        respond(&mut stream, &response)?;
        if shutdown {
            shutdown_requested.store(true, Ordering::Relaxed);
            return Ok(());
        }
    }
}

fn respond(stream: &mut LocalSocketStream, response: &Response) -> Result<(), IpcError> {
    let body = serde_json::to_vec(response)?;
    write_frame(stream, &body)?;
    Ok(())
}

/// 后台 sidecar 服务端的句柄。
#[derive(Debug)]
pub struct SidecarHandle {
    pipe: PipeName,
    stop: Arc<AtomicBool>,
    /// 还在服务中的连接数。`join()` 用它等到连接真的结束。
    active_connections: Arc<AtomicUsize>,
    join: Option<std::thread::JoinHandle<()>>,
}

/// `join()` 等连接结束的上限。
///
/// 有读超时的平台（Unix）上一个连接最多 `READ_POLL_INTERVAL` 就能看到 stop 并退出；
/// 没有读超时的平台（Windows）上等不到，超时后放弃等待 —— 那边靠多管道实例
/// 保证新连接不受影响，而不是去打断旧连接。
const JOIN_CONNECTION_TIMEOUT: Duration = Duration::from_millis(1500);

impl SidecarHandle {
    #[must_use]
    pub fn pipe(&self) -> &PipeName {
        &self.pipe
    }

    /// 请求停止（异步）。服务端最迟在一个轮询间隔内退出。
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    /// 等待服务端线程**以及正在服务的连接**结束。
    ///
    /// "停掉 sidecar"必须等于"连接也断了" —— 否则测试（和任何"重启 sidecar"的
    /// 逻辑）会以为旧的连接还在工作。有读超时的平台上这是确定的；没有的平台上
    /// 会等到超时后放弃，调用方应当知道那意味着旧连接可能还挂着。
    pub fn join(mut self) {
        self.stop();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        let deadline = std::time::Instant::now() + JOIN_CONNECTION_TIMEOUT;
        while self.active_connections.load(Ordering::Relaxed) > 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for SidecarHandle {
    fn drop(&mut self) {
        self.stop();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framing::read_frame;
    use crate::unique_test_pipe;
    use interprocess::local_socket::ConnectOptions;

    #[test]
    fn server_stops_when_asked() {
        let pipe = unique_test_pipe("stop");
        let server = SidecarServer::new(pipe, Box::new(FuncHandler(|_: Request| Response::ok())));
        let handle = server.spawn().unwrap();
        handle.stop();
        handle.join();
    }

    #[test]
    fn garbage_on_the_wire_does_not_kill_the_server() {
        let pipe = unique_test_pipe("garbage");
        let server = SidecarServer::new(
            pipe.clone(),
            Box::new(FuncHandler(|request: Request| {
                if matches!(request, Request::List) {
                    Response { ok: true, sensors: Some(Vec::new()), ..Default::default() }
                } else {
                    Response::ok()
                }
            })),
        );
        let handle = server.spawn().unwrap();

        // 直接往管道里写一条语法错误的报文
        {
            let name = pipe.as_str().to_string().to_ns_name::<GenericNamespaced>().unwrap();
            let mut raw = ConnectOptions::new().name(name).connect_sync().unwrap();
            write_frame(&mut raw, b"{not json").unwrap();
            let response = read_frame(&mut raw).unwrap().unwrap();
            let response: Response = serde_json::from_slice(&response).unwrap();
            assert!(!response.ok);
            assert_eq!(response.kind(), ErrorKind::InvalidRequest);
        }

        // 服务端仍然健康
        let mut client = crate::client::SidecarClient::connect(&pipe, Duration::from_secs(1)).unwrap();
        assert!(client.list().unwrap().is_empty());
        drop(client);
        handle.join();
    }
}
