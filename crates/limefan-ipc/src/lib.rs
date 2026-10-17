// SPDX-License-Identifier: GPL-3.0-or-later
//! limefan 的本地 IPC。
//!
//! 这一层负责"我们和硬件 sidecar 之间怎么说话"，与"控制逻辑"完全解耦：
//!
//! ```text
//!   limefan-core  ←  limefan-engine  ←  limefan-backend-lhm  ←  limefan-ipc
//!                                                                │
//!                                          \\.\pipe\limefan-lhm ─┘
//!                                                                │
//!                                            lhm-sidecar.exe（.NET，LHM 的忠实镜像）
//! ```
//!
//! # 三个刻意的决定
//!
//! 1. **JSON 而不是二进制格式**：另一端是 .NET，两边都能零依赖读写、而且出问题时
//!    可以把管道上的字节直接打出来看。1 Hz 下 10–20 KB/tick 完全无所谓。
//! 2. **同步、一次一个请求**：控制环是单线程 1 Hz，用不上多路复用；收发超时兜底，
//!    sidecar 卡住不会把控制环拖死。
//! 3. **sidecar 只做 LHM 的忠实镜像**：枚举/读数/写数/交还固件。
//!    "哪个是温度源""哪个控制点配哪个转速传感器"这些**我们的**语义全部留在 Rust 侧，
//!    因为 Rust 侧能在 Linux 上跑测试。
//!
//! # 能在没有 Windows 的情况下验证
//!
//! [`FakeSidecar`] 是一个完整的服务端实现（含占空比→转速模型和 `force` 语义），
//! 可以挂到后台线程上。所以协议、客户端、LHM 后端的行为在 Linux 上一路测到底，
//! 真实的 C# sidecar 只是把同一份契约再用 C# 写一遍。
//!
//! ```no_run
//! use limefan_ipc::{FakeSidecar, PipeName, SidecarClient, SidecarServer, DEFAULT_TIMEOUT};
//! use std::time::Duration;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let pipe = PipeName::new("limefan-demo")?;
//! let server = SidecarServer::new(pipe.clone(), Box::new(FakeSidecar::with_typical_hardware()));
//! let handle = server.spawn()?;
//!
//! let mut client = SidecarClient::connect(&pipe, DEFAULT_TIMEOUT)?;
//! assert_eq!(client.list()?.len(), 6);
//! client.set_percent("/lpc/nct6687d/control/0", 50.0, false)?;
//! let snapshot = client.snapshot()?;
//! println!("cpu fan: {:?} rpm", snapshot.rpms.get("/lpc/nct6687d/fan/0"));
//! drop(client);
//! handle.join();
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]
#![warn(missing_debug_implementations, rust_2018_idioms)]

pub mod client;
pub mod error;
pub mod fake;
pub mod framing;
pub mod protocol;
pub mod server;
pub mod transport;

pub use client::{DEFAULT_TIMEOUT, SidecarClient, connect_with_retry};
pub use error::IpcError;
pub use fake::FakeSidecar;
pub use framing::{MAX_FRAME_BYTES, PipeName, PipeNameError, read_frame, write_frame};
pub use protocol::{
    DEFAULT_LHM_PIPE, ErrorKind, PROTOCOL_VERSION, Request, Response, SensorDto, SnapshotPayload,
};
pub use server::{FuncHandler, SidecarHandle, SidecarHandler, SidecarServer};
pub use transport::{Connection, ServerHandle, WireHandler, WireResponse};

/// 给测试用的唯一管道名。
///
/// 抽象命名空间（Linux）与命名管道（Windows）都是机器全局的，所以并行跑的测试
/// 必须用互不相同的名字。
#[doc(hidden)]
#[must_use]
pub fn unique_test_pipe(label: &str) -> PipeName {
    use std::sync::atomic::{AtomicU32, Ordering};
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    PipeName::new(format!("limefan-test-{label}-{}-{n}", std::process::id()))
        .expect("test pipe names are valid")
}
