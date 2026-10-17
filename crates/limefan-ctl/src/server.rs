// SPDX-License-Identifier: GPL-3.0-or-later
//! 控制面服务端：在通用传输层之上只加"请求 → 响应"的适配。

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use limefan_ipc::transport::{ServerHandle, WireHandler};
use limefan_ipc::{IpcError, PipeName};

use crate::protocol::{CtlRequest, CtlResponse};

/// 处理一条请求的结果。
#[derive(Debug, Clone, PartialEq)]
pub struct CtlOutcome {
    pub response: CtlResponse,
    /// 要求宿主收摊（对应 `Shutdown` 请求）。
    pub shutdown: bool,
}

impl CtlOutcome {
    #[must_use]
    pub const fn reply(response: CtlResponse) -> Self {
        Self { response, shutdown: false }
    }

    #[must_use]
    pub const fn shutdown(response: CtlResponse) -> Self {
        Self { response, shutdown: true }
    }
}

/// 控制面处理器。
pub trait CtlHandler: Send {
    fn handle(&mut self, request: CtlRequest) -> CtlOutcome;
}

/// 用闭包实现 [`CtlHandler`]（测试与简单宿主用）。
pub struct HandlerFn<F>(pub F);

impl<F> std::fmt::Debug for HandlerFn<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HandlerFn")
    }
}

impl<F> CtlHandler for HandlerFn<F>
where
    F: FnMut(CtlRequest) -> CtlOutcome + Send,
{
    fn handle(&mut self, request: CtlRequest) -> CtlOutcome {
        (self.0)(request)
    }
}

/// `Box<dyn CtlHandler + Send>` 也是一个 `CtlHandler`。
impl<T: CtlHandler + ?Sized> CtlHandler for Box<T> {
    fn handle(&mut self, request: CtlRequest) -> CtlOutcome {
        (**self).handle(request)
    }
}

struct Adapter<H>(H);

impl<H: CtlHandler> WireHandler<CtlRequest, CtlResponse> for Adapter<H> {
    fn handle(&mut self, request: CtlRequest) -> (CtlResponse, bool) {
        let outcome = self.0.handle(request);
        (outcome.response, outcome.shutdown)
    }
}

/// 控制面服务端。
pub struct CtlServer {
    pipe: PipeName,
    handler: Box<dyn CtlHandler + Send>,
}

impl std::fmt::Debug for CtlServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CtlServer").field("pipe", &self.pipe).finish_non_exhaustive()
    }
}

impl CtlServer {
    pub fn new(pipe: PipeName, handler: Box<dyn CtlHandler + Send>) -> Self {
        Self { pipe, handler }
    }

    /// 在当前线程上跑，直到收到 `Shutdown` 或 `stop` 被置位。
    pub fn run(self, stop: Arc<AtomicBool>) -> Result<(), IpcError> {
        limefan_ipc::transport::serve::<CtlRequest, CtlResponse, Adapter<Box<dyn CtlHandler + Send>>>(
            self.pipe,
            Adapter(self.handler),
            stop,
            None,
        )
    }

    /// 后台线程 + 句柄。返回时监听器已经就绪。
    pub fn spawn(self) -> std::io::Result<ServerHandle> {
        limefan_ipc::transport::spawn::<CtlRequest, CtlResponse, Adapter<Box<dyn CtlHandler + Send>>>(
            self.pipe,
            Adapter(self.handler),
        )
    }
}
