// SPDX-License-Identifier: GPL-3.0-or-later
//! IPC 错误类型。
//!
//! 单独一个模块是因为两个协议（侧车、控制面）与通用传输层都要用它 ——
//! 放在 `client` 里会让 `transport` 反向依赖 `client`。

use std::io;
use std::time::Duration;

use crate::protocol::ErrorKind;

#[derive(Debug, thiserror::Error)]
pub enum IpcError {
    #[error("无法连接到 `{pipe}`：{source}")]
    Connect {
        pipe: String,
        #[source]
        source: io::Error,
    },
    #[error("通信失败：{0}")]
    Io(#[from] io::Error),
    #[error("对面超过 {0:?} 没有响应")]
    Timeout(Duration),
    #[error("对面在响应之前就断开了连接")]
    Disconnected,
    #[error("上一次调用超时，连接状态未知；请重连（{0}）")]
    Poisoned(&'static str),
    #[error("协议版本不匹配：对面是 v{theirs}，本程序需要 v{ours}")]
    ProtocolMismatch { theirs: u32, ours: u32 },
    #[error("对面拒绝了请求（{kind:?}）：{message}")]
    Remote { kind: ErrorKind, message: String },
    #[error("对面的响应不完整：缺少 {0}")]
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
