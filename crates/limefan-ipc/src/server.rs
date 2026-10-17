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
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use interprocess::local_socket::prelude::*;
use interprocess::local_socket::{GenericNamespaced, ListenerNonblockingMode, ListenerOptions};

use crate::client::IpcError;
use crate::framing::{FrameReader, FrameStatus, PipeName, write_frame};
use crate::protocol::{ErrorKind, Request, Response};

/// 两次 `accept` 之间的检查间隔。
///
/// 必须轮询是因为 `accept` 会阻塞，而我们要能及时看到 `stop` 标志。
/// 这个值同时决定了"客户端连上来之后多久被 accept" —— 太大会让
/// **客户端的握手超时**和 accept 延迟赛跑（短超时的测试会误判）。
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// 连接内两次读轮询之间的间隔。
const READ_POLL_INTERVAL: Duration = Duration::from_millis(2);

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
pub struct SidecarServer {
    pipe: PipeName,
    handler: Box<dyn SidecarHandler>,
}

impl std::fmt::Debug for SidecarServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SidecarServer").field("pipe", &self.pipe).finish_non_exhaustive()
    }
}

impl SidecarServer {
    pub fn new(pipe: PipeName, handler: Box<dyn SidecarHandler>) -> Self {
        Self { pipe, handler }
    }

    /// 在当前线程上跑，直到收到 `shutdown` 或 [`SidecarHandle::stop`] 被调用。
    pub fn run(self, stop: Arc<AtomicBool>) -> Result<(), IpcError> {
        self.serve(stop, None)
    }

    /// `spawn` 的等待就绪用同一个实现。
    fn serve(
        self,
        stop: Arc<AtomicBool>,
        ready: Option<std::sync::mpsc::SyncSender<Result<(), String>>>,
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

        let mut handler = self.handler;
        loop {
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            match listener.accept() {
                Ok(stream) => {
                    if !serve_connection(stream, handler.as_mut(), &stop)? {
                        return Ok(());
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
        let join =
            std::thread::Builder::new().name(format!("ipc-server-{}", pipe.as_str())).spawn(move || {
                if let Err(error) = self.serve(thread_stop, Some(ready_tx)) {
                    // 服务端线程里的错误没有别的地方能报，落到 stderr。
                    // 测试里用 `cargo test -- --nocapture` 能看到。
                    eprintln!("[limefan-ipc] sidecar server stopped: {error}");
                }
            })?;

        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(SidecarHandle { pipe, stop, join: Some(join) }),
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
    handler: &mut dyn SidecarHandler,
    stop: &AtomicBool,
) -> Result<bool, IpcError> {
    // 与客户端同理：Windows 命名管道不支持读超时，所以用非阻塞 + 轮询。
    // 设不上就退回阻塞读 —— 服务端的功能不受影响，只是 stop 标志要等到
    // 对面发下一帧才会被看到。
    let _interruptible = stream.set_nonblocking(true).is_ok();
    let mut frames = FrameReader::new();

    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(false);
        }
        let frame = match frames.poll(&mut stream) {
            Ok(FrameStatus::Complete(frame)) => frame,
            // 对面正常断开：回到 accept。
            Ok(FrameStatus::Closed) => return Ok(true),
            Ok(FrameStatus::Incomplete) => {
                std::thread::sleep(READ_POLL_INTERVAL);
                continue;
            }
            // 坏连接不影响继续服务下一位。
            Err(_) => return Ok(true),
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
        let response = handler.handle(request);
        respond(&mut stream, &response)?;
        if shutdown {
            return Ok(false);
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
    join: Option<std::thread::JoinHandle<()>>,
}

impl SidecarHandle {
    #[must_use]
    pub fn pipe(&self) -> &PipeName {
        &self.pipe
    }

    /// 请求停止（异步）。服务端最迟在一个轮询间隔内退出。
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    /// 等待服务端线程结束。
    pub fn join(mut self) {
        self.stop();
        if let Some(join) = self.join.take() {
            let _ = join.join();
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
