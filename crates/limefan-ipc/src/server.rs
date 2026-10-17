// SPDX-License-Identifier: GPL-3.0-or-later
//! 侧车协议的服务端：在通用传输层之上只加"请求 → 响应"的适配。
//!
//! 真正难的部分（每条连接一个线程、僵尸连接、Unix 读超时 / Windows 多实例）
//! 都在 [`crate::transport`] 里。这里只做一件事：把用户的
//! [`SidecarHandler`] 适配成通用的 [`WireHandler`]，并把 `Shutdown` 翻译成
//! "请服务端收摊"。

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crate::error::IpcError;
use crate::framing::PipeName;
use crate::protocol::{Request, Response};
use crate::transport::{ServerHandle, WireHandler};

/// 请求处理器。
pub trait SidecarHandler: Send {
    fn handle(&mut self, request: Request) -> Response;
}

/// `Box<dyn SidecarHandler + Send>` 也应当是一个 `SidecarHandler` ——
/// 否则没法把它塞进通用服务端。
impl<T: SidecarHandler + ?Sized> SidecarHandler for Box<T> {
    fn handle(&mut self, request: Request) -> Response {
        (**self).handle(request)
    }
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

/// 把 [`SidecarHandler`] 适配成通用处理器，并识别 `Shutdown`。
struct Adapter<H>(H);

impl<H: SidecarHandler> WireHandler<Request, Response> for Adapter<H> {
    fn handle(&mut self, request: Request) -> (Response, bool) {
        let shutdown = matches!(request, Request::Shutdown);
        (self.0.handle(request), shutdown)
    }
}

/// sidecar 服务端。
pub struct SidecarServer {
    pipe: PipeName,
    handler: Box<dyn SidecarHandler + Send>,
}

impl std::fmt::Debug for SidecarServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SidecarServer").field("pipe", &self.pipe).finish_non_exhaustive()
    }
}

impl SidecarServer {
    pub fn new(pipe: PipeName, handler: Box<dyn SidecarHandler + Send>) -> Self {
        Self { pipe, handler }
    }

    /// 在当前线程上跑，直到收到 `shutdown` 或 `stop` 被置位。
    pub fn run(self, stop: Arc<AtomicBool>) -> Result<(), IpcError> {
        crate::transport::serve::<Request, Response, Adapter<Box<dyn SidecarHandler + Send>>>(
            self.pipe,
            Adapter(self.handler),
            stop,
            None,
        )
    }

    /// 后台线程 + 句柄。句柄析构时会停掉服务端。
    ///
    /// **返回时监听器已经就绪**：客户端可以立刻连接，不需要重试。
    pub fn spawn(self) -> std::io::Result<ServerHandle> {
        crate::transport::spawn::<Request, Response, Adapter<Box<dyn SidecarHandler + Send>>>(
            self.pipe,
            Adapter(self.handler),
        )
    }
}

/// 后台 sidecar 服务端的句柄。
pub type SidecarHandle = ServerHandle;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::SidecarClient;
    use crate::unique_test_pipe;
    use interprocess::local_socket::prelude::*;
    use interprocess::local_socket::{ConnectOptions, GenericNamespaced};
    use std::time::Duration;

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
            crate::framing::write_frame(&mut raw, b"{not json").unwrap();
            let response = crate::framing::read_frame(&mut raw).unwrap().unwrap();
            let response: Response = serde_json::from_slice(&response).unwrap();
            assert!(!response.ok);
            assert_eq!(response.kind(), crate::protocol::ErrorKind::InvalidRequest);
        }

        // 服务端仍然健康
        let mut client = SidecarClient::connect(&pipe, Duration::from_secs(1)).unwrap();
        assert!(client.list().unwrap().is_empty());
        drop(client);
        handle.join();
    }
}
