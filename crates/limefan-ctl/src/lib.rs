// SPDX-License-Identifier: GPL-3.0-or-later
//! limefan 控制面：**引擎与 UI/CLI 之间说什么**。
//!
//! ```text
//!   limefan-service（引擎宿主）            limefan.exe / limefan-ui.exe
//!         │                                        │
//!         │  \\.\pipe\limefan-ctl  ← 本 crate →     │
//!         ▼                                        ▼
//!     EngineHandler  ←── CtlServer          CtlClient ──→ CtlRequest/CtlResponse
//! ```
//!
//! # 为什么需要它
//!
//! 早先控制环活在 CLI 进程里：命令行一退就停止控制，而且两个 CLI 实例会互相
//! 抢同一批寄存器（互相判为"外部篡改"）。控制面把"谁在控"变成一个明确的角色：
//! **引擎宿主**（服务，或 CLI 起的临时引擎）拥有引擎，UI/CLI 只是客户端。
//!
//! # 三层
//!
//! * [`protocol`]：消息定义。与侧车协议一样是 JSON + 扁平响应，两端都好写；
//! * [`client`] / [`server`]：薄封装，真正难的部分（超时、读线程、僵尸连接、
//!   Windows 命名管道的现实）都在 [`limefan_ipc::transport`] 里，两个协议共用；
//! * [`handler`]：把 [`limefan_engine::Engine`] 适配成处理器。这是协议与引擎之间
//!   唯一的胶水层，**不驱动 tick** —— tick 由宿主的时钟线程负责，所以同一套处理器
//!   既能在服务里跑，也能在测试里被手动驱动。

#![deny(unsafe_code)]
#![warn(missing_debug_implementations, rust_2018_idioms)]

pub mod client;
pub mod handler;
pub mod protocol;
pub mod server;
pub mod singleton;

pub use client::{CTL_TIMEOUT, CtlClient, connect_with_retry};
pub use handler::EngineHandler;
pub use limefan_ipc::transport::ServerHandle;
pub use protocol::{
    CTL_PIPE, CTL_PROTOCOL_VERSION, CalibrationResultPayload, CtlErrorKind, CtlRequest, CtlResponse,
    ProfileDto, StatusPayload,
};
pub use server::{CtlHandler, CtlOutcome, CtlServer, HandlerFn};
pub use singleton::{ENGINE_LOCK_NAME, EngineLock, LockError, LockOutcome, UI_LOCK_NAME, UiLock};
