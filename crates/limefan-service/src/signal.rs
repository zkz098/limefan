// SPDX-License-Identifier: GPL-3.0-or-later
//! 让"被要求退出"这件事变得干净。
//!
//! 服务的正常退出路径是：收到 `Shutdown` 请求 → 控制线程发现标志 → 交还固件 → 退出。
//! 但用户手动跑 `limefan-service --daemon` 时用的是 Ctrl+C，计划任务被"结束任务"时
//! 用的是 `TerminateProcess`。前者可以拦，后者拦不住（那是 a6 的看门狗要解决的）。
//!
//! 这里只做能做的：把 Ctrl+C / 控制台关闭 / SIGINT / SIGTERM 变成**设置一个标志**，
//! 让控制线程走正常收摊路径。**不**在这里直接退出 —— 交还固件必须由持有引擎的那个
//! 线程来做。
//!
//! 如果装不上处理器（例如服务模式下没有控制台），退化成"什么都不做"，服务照常运行。

// 本模块是全 crate 唯一允许 `unsafe` 的地方：信号/控制台处理器必须是 `extern "C"`
// 回调，只能用平台 API 装。除此之外一律禁止。
#![allow(unsafe_code)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

/// 全局标志：信号处理器需要一个 `extern "C"` 回调，没法捕获闭包。
static FLAG: OnceLock<Arc<AtomicBool>> = OnceLock::new();

/// 安装处理器。重复调用只有第一次生效。
pub fn install(flag: Arc<AtomicBool>) {
    let _ = FLAG.set(Arc::clone(&flag));
    imp::install();
}

/// 请求退出（信号处理器调用它）。
fn request() {
    if let Some(flag) = FLAG.get() {
        flag.store(true, Ordering::Relaxed);
    }
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::Foundation::TRUE;
    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, SetConsoleCtrlHandler,
    };
    use windows_sys::core::BOOL;

    /// 控制台控制事件回调。
    ///
    /// 返回 `TRUE` 表示"我处理了，别走默认的立即终止"。
    /// 注意 `CTRL_CLOSE_EVENT` 之后系统只给 ~5 秒，所以控制线程的 tick 周期（1 秒）
    /// 是安全的。
    unsafe extern "system" fn handler(event: u32) -> BOOL {
        match event {
            CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT => {
                super::request();
                TRUE
            }
            _ => 0,
        }
    }

    pub fn install() {
        // 失败也没关系：那说明我们本来就没有控制台（服务模式），
        // 退出路径只剩 IPC 的 Shutdown。
        unsafe {
            SetConsoleCtrlHandler(Some(handler), TRUE);
        }
    }
}

#[cfg(unix)]
mod imp {
    extern "C" fn handler(_signal: i32) {
        super::request();
    }

    pub fn install() {
        unsafe {
            // 用 signal() 而不是 sigaction()：这里只是设一个原子标志，
            // 不需要 SA_RESTART 之类的精细控制。
            libc::signal(libc::SIGINT, handler as *const () as libc::sighandler_t);
            libc::signal(libc::SIGTERM, handler as *const () as libc::sighandler_t);
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod imp {
    pub fn install() {}
}
