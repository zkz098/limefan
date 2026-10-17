// SPDX-License-Identifier: GPL-3.0-or-later
//! ISA 总线互斥体：和别的监控软件抢 Super I/O 寄存器。
//!
//! # 为什么必须有
//!
//! Super I/O 的配置空间不是原子的：读一个寄存器要"先写索引、再读数据"两步。
//! 如果两个程序同时做这件事，A 写完索引、B 插进来改了索引、A 再读数据 ——
//! 读到的就是 B 那个寄存器的值。更糟的是**写**：A 打算写 bank 3 的 0x50，
//! B 中间把 bank 切到 5，A 就写到了 bank 5 的 0x50 上。那颗寄存器可能是
//! 某个电压的上下限，也可能是风扇的失控保护。
//!
//! 所以这类软件之间有一个约定：**访问 Super I/O 前先持有
//! `Global\Access_ISABUS.HTP.Method`**。HWiNFO、AIDA64、LibreHardwareMonitor
//! 都用它。
//!
//! # 两种"拿不到锁"，处理方式不同
//!
//! * **锁对象本身不可用**（没人创建过、我们没权限创建）：没有约定可遵守，
//!   只能照常访问，并把这件事作为 warning 暴露给用户 —— 让他们知道
//!   "现在和别的监控软件同时读，可能读到乱跳的值"。
//! * **锁被别人持有**：约定生效中，**必须放弃这次访问**。写操作尤其如此：
//!   宁可这一拍不写（风扇保持上一拍的转速），也不要冒写错寄存器的风险。
//!
//! 名字与语义取自真机驱动（LibreHardwareMonitor 的 `Mutexes.cs`，MPL-2.0）。

// 本模块是全 crate 里允许 `unsafe` 的两处之一（另一处是 `pawnio/ffi.rs`）：
// Windows 的命名互斥体只能通过平台 API 拿到。除此之外一律禁止。
#![allow(unsafe_code)]

use std::time::Duration;

/// Super I/O 访问的全局互斥体名字。
pub const ISA_BUS_MUTEX_NAME: &str = "Global\\Access_ISABUS.HTP.Method";

/// 等待互斥体的默认超时。1 Hz 的控制环不能被它拖住，所以很短。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_millis(50);

/// ISA 总线互斥体。
///
/// 句柄在 Windows 上是线程相关的（互斥体的持有者必须是同一个线程），
/// 所以这个类型**不实现** `Sync` 的跨线程共享语义：它属于持有它的那个控制线程。
#[derive(Debug, Clone)]
pub struct IsaBusLock {
    /// 句柄用 `Arc` 包着，于是 [`IsaGuard`] 可以是**自有**的：
    /// 驱动需要"持锁 + 读写寄存器"同时发生，而借用 `&mut self` 的守卫会让
    /// 那两件事没法同时写出来（同一个字段的不可变借用 + 可变借用）。
    inner: Option<std::sync::Arc<imp::Handle>>,
    /// 拿不到锁对象时的原因（暴露给 `Hardware::warnings`）。
    warning: Option<String>,
}

impl IsaBusLock {
    /// 打开（必要时创建）互斥体。
    ///
    /// 失败**不是**致命错误：会记一条 warning 然后照常工作（见模块头）。
    #[must_use]
    pub fn open() -> Self {
        match imp::open_or_create(ISA_BUS_MUTEX_NAME) {
            Ok(handle) => Self { inner: Some(std::sync::Arc::new(handle)), warning: None },
            Err(reason) => Self {
                inner: None,
                warning: Some(format!(
                    "拿不到 ISA 总线互斥体（{ISA_BUS_MUTEX_NAME}）：{reason}。\
                     和别的监控软件同时读取时，数值可能会乱跳。"
                )),
            },
        }
    }

    /// 一个"没有锁"的实现（Unix 与测试用）。
    #[must_use]
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self { inner: None, warning: Some(reason.into()) }
    }

    /// 拿不到锁对象的原因。
    #[must_use]
    pub fn warning(&self) -> Option<&str> {
        self.warning.as_deref()
    }

    /// 锁对象可用吗？
    #[must_use]
    pub const fn is_available(&self) -> bool {
        self.inner.is_some()
    }

    /// 抢锁。
    ///
    /// * 拿到 → 返回守卫，`drop` 时释放；
    /// * 锁对象不可用 → 返回 `Some(守卫)`（没有约定可遵守，照常访问）；
    /// * 被别人持有且超时 → 返回 `None`，**调用方必须放弃这次寄存器访问**。
    pub fn acquire(&self, timeout: Duration) -> Option<IsaGuard> {
        match self.inner.as_ref() {
            None => Some(IsaGuard { handle: None, owned: false }),
            Some(handle) => match imp::wait(handle, timeout) {
                true => Some(IsaGuard { handle: Some(std::sync::Arc::clone(handle)), owned: true }),
                false => None,
            },
        }
    }

    /// 抢锁，拿不到就返回错误描述（给驱动用）。
    pub fn acquire_or_report(&self, timeout: Duration) -> Result<IsaGuard, String> {
        match self.acquire(timeout) {
            Some(guard) => Ok(guard),
            None => Err(format!(
                "ISA 总线被别的程序占着（超过 {timeout:?} 没拿到 {ISA_BUS_MUTEX_NAME}），\
                 这一拍跳过寄存器访问"
            )),
        }
    }
}

/// 持有互斥体期间的守卫。`drop` 即释放。
#[derive(Debug)]
pub struct IsaGuard {
    handle: Option<std::sync::Arc<imp::Handle>>,
    /// 是不是真的持有（`false` = 锁对象不可用，只是走个形式）。
    owned: bool,
}

impl IsaGuard {
    /// 真的持有锁吗？
    #[must_use]
    pub const fn is_owned(&self) -> bool {
        self.owned
    }
}

impl Drop for IsaGuard {
    fn drop(&mut self) {
        if self.owned
            && let Some(handle) = self.handle.as_ref()
        {
            imp::release(handle);
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::time::Duration;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        CreateMutexW, OpenMutexW, ReleaseMutex, WaitForSingleObject,
    };

    /// 一个互斥体句柄。
    ///
    /// 句柄存成 `isize` 而不是 `HANDLE`（裸指针）：裸指针不是 `Send`，
    /// 而 [`limefan_engine::hardware::Hardware`] 要求后端可以放进一个线程里。
    /// 真正的约束是"同一个线程持有与释放"（Windows 互斥体是线程相关的），
    /// 而控制环本来就是单线程的 —— 这一点在 [`super::IsaBusLock`] 的文档里写了。
    #[derive(Debug)]
    pub struct Handle {
        handle: isize,
    }

    impl Handle {
        fn raw(&self) -> HANDLE {
            self.handle as HANDLE
        }
    }

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: 句柄来自 `open_or_create`，且只在这里关一次。
            unsafe { CloseHandle(self.raw()) };
        }
    }

    fn wide(name: &str) -> Vec<u16> {
        name.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// 打开已存在的互斥体；没有就创建。
    ///
    /// 先 `OpenMutexW` 再 `CreateMutexW`：如果别的监控软件已经创建了它，
    /// 我们不该试图重新创建（那样可能改变它的 ACL）。
    pub fn open_or_create(name: &str) -> Result<Handle, String> {
        let wide = wide(name);
        // SAFETY: 名字是 NUL 结尾的宽字符串；下面只用返回的句柄做互斥体操作。
        unsafe {
            // SYNCHRONIZE 就够等了；MUTEX_MODIFY_STATE 用来释放。
            const NEEDED: u32 = 0x0010_0001;
            let mut handle = OpenMutexW(NEEDED, 0, wide.as_ptr());
            if handle.is_null() {
                // 不存在（或权限不足）→ 试着创建。
                handle = CreateMutexW(std::ptr::null(), 0, wide.as_ptr());
            }
            if handle.is_null() {
                return Err(std::io::Error::last_os_error().to_string());
            }
            Ok(Handle { handle: handle as isize })
        }
    }

    /// 等待。`true` = 拿到了。
    ///
    /// `WAIT_ABANDONED` 也算拿到：上一位持有者在持有期间崩了，锁现在是我们的。
    pub fn wait(handle: &Handle, timeout: Duration) -> bool {
        let milliseconds = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
        // SAFETY: 句柄来自 `open_or_create`，在这里仍然有效。
        match unsafe { WaitForSingleObject(handle.raw(), milliseconds) } {
            WAIT_OBJECT_0 | WAIT_ABANDONED => true,
            WAIT_TIMEOUT => false,
            // 其它返回值（失败）一律当作"没拿到"：宁可少写一拍。
            _ => false,
        }
    }

    pub fn release(handle: &Handle) {
        // SAFETY: 句柄有效，且我们只在真正 `wait` 成功之后才调这里。
        unsafe { ReleaseMutex(handle.raw()) };
    }
}

/// 非 Windows：没有这个约定，也没有 Super I/O 可访问。
///
/// 保留这个实现是为了让整个芯片层能在 Linux 上编译与测试（用 `MockBus`）。
#[cfg(not(windows))]
mod imp {
    use std::time::Duration;

    #[derive(Debug)]
    pub struct Handle;

    pub fn open_or_create(_name: &str) -> Result<Handle, String> {
        Err("这个平台没有 ISA 总线互斥体（Super I/O 只存在于 x86 主板上）".into())
    }

    pub fn wait(_handle: &Handle, _timeout: Duration) -> bool {
        true
    }

    pub fn release(_handle: &Handle) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unavailable_mutex_is_reported_but_not_fatal() {
        let lock = IsaBusLock::unavailable("测试：没有锁");
        assert!(!lock.is_available());
        assert!(lock.warning().unwrap().contains("测试"));
        // 没有锁对象时仍然放行（没有约定可遵守），但守卫知道自己没真持有
        let guard = lock.acquire(Duration::from_millis(1)).expect("应当放行");
        assert!(!guard.is_owned());
        drop(guard);
    }

    #[test]
    fn a_real_mutex_can_be_taken_and_released() {
        let lock = IsaBusLock::open();
        // 这个平台上拿不到锁对象也不该 panic —— 那正是"优雅降级"的意思
        let first = lock.acquire(Duration::from_millis(10));
        assert!(first.is_some(), "第一次抢锁应当成功（或降级放行）");
        let owned = first.as_ref().unwrap().is_owned();
        drop(first);
        if owned {
            // 释放之后还能再抢一次（说明 ReleaseMutex 真的执行了）
            assert!(lock.acquire(Duration::from_millis(10)).is_some());
        }
    }

    #[test]
    fn the_timeout_is_bounded_so_the_control_loop_is_not_stalled() {
        // 1 Hz 的控制环里，抢锁最多只能花掉一小部分预算
        assert!(DEFAULT_TIMEOUT <= Duration::from_millis(200));
    }
}
