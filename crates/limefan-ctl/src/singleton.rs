// SPDX-License-Identifier: GPL-3.0-or-later
//! 单一引擎不变式：同一时刻只能有一个东西在写寄存器。
//!
//! 两个引擎同时跑，会互相把对方的写入判成"外部篡改"，表现是风扇在两个值之间
//! 来回跳 —— 这是最难查的一类故障（两个进程各自都"正确"）。所以需要一个**跨进程**
//! 的锁，而且这个锁必须在进程被硬杀时**自动释放**，否则一次崩溃就把用户永久挡在门外。
//!
//! 平台实现：
//!
//! * Windows：命名互斥体 `Global\LimeFan.Engine`。它天然跨会话可见、进程退出即
//!   释放；被硬杀时下一位拿锁的人会得到 `WAIT_ABANDONED`，我们把它当作"上一位
//!   异常退出"（[`LockOutcome::RecoveredFromCrash`]）—— 这正是 M2a 的 A5
//!   （"杀掉引擎 → 交还固件"）能实现的基础。
//! * Unix（开发与 CI）：`flock` 一个锁文件。进程退出（含被 SIGKILL）时内核释放。
//!
// 本模块是全 crate 唯一允许 `unsafe` 的地方：它必须直接调平台 API
// （Windows 的 `CreateMutexW`、Unix 的 `flock`）。除此之外一律禁止。
#![allow(unsafe_code)]

//! 名字里带 `Global\` 是刻意的：不同用户会话之间也必须互斥，否则"另一个用户登录
//! 后跑了一个 CLI"就能和我们的服务抢硬件。

use std::path::PathBuf;

/// 引擎锁的名字。Windows 上是内核对象名，Unix 上是锁文件名的一部分。
pub const ENGINE_LOCK_NAME: &str = "Global\\LimeFan.Engine";
/// UI 单实例锁的名字。Windows 上用 `Local\`（按用户会话隔离）。
pub const UI_LOCK_NAME: &str = "Local\\LimeFan.Ui";
const ENGINE_UNIX_STEM: &str = "limefan-engine";
const UI_UNIX_STEM: &str = "limefan-ui";

/// 拿到锁的方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockOutcome {
    /// 我们是第一个。
    Acquired,
    /// 上一位持有者异常退出（Windows 的 `WAIT_ABANDONED`）。锁现在是我们的，
    /// 但调用方应当知道"上一次没人交还固件"。
    RecoveredFromCrash,
}

/// 拿不到锁的原因。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LockError {
    /// 已经有一个引擎在跑。
    #[error("已经有一个 limefan 引擎在运行（互斥体 {ENGINE_LOCK_NAME}）")]
    AlreadyRunning,
    /// 锁本身不可用（权限、路径……）。
    #[error("无法使用引擎互斥体：{0}")]
    Unavailable(String),
}

/// 引擎锁的持有者。**只要它还活着，就没有第二个引擎能起来。**
///
/// 析构即释放。刻意不实现 `Clone` —— 一个进程只应有一份。
pub struct EngineLock {
    /// 只为生命周期而存在：drop 它就释放锁。刻意不读它。
    _inner: imp::Handle,
    outcome: LockOutcome,
}

impl std::fmt::Debug for EngineLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineLock").field("outcome", &self.outcome).finish()
    }
}

impl EngineLock {
    /// 尝试成为唯一的引擎。
    pub fn try_acquire() -> Result<Self, LockError> {
        let (inner, outcome) = imp::acquire(ENGINE_LOCK_NAME, ENGINE_UNIX_STEM)?;
        Ok(Self { _inner: inner, outcome })
    }

    /// 上一位持有者是否异常退出（用来决定要不要先把固件交还一遍再开工）。
    #[must_use]
    pub const fn outcome(&self) -> LockOutcome {
        self.outcome
    }

    /// 现在有没有别人持有引擎锁？只查询，不获取。
    ///
    /// 注意：查询结果是**瞬时**的（查完可能就被别人拿走了），只适合用来给用户
    /// 提示，不能用来做"那我就不加锁了"的决定。
    #[must_use]
    pub fn is_held_by_another() -> bool {
        imp::is_held_by_another(ENGINE_LOCK_NAME, ENGINE_UNIX_STEM)
    }

    /// 锁文件/内核对象的位置（诊断用）。
    #[must_use]
    pub fn describe() -> String {
        imp::describe(ENGINE_LOCK_NAME, ENGINE_UNIX_STEM)
    }

    /// 告诉下一位持有者"我是干净退出的"。
    ///
    /// 看门狗靠这个区分两种情况：
    ///
    /// * **干净退出**（走正常收摊路径，风扇已经交还固件）→ 什么都不用做；
    /// * **被硬杀**（`TerminateProcess`，`Drop` 没跑）→ 风扇还锁在我们最后写入的值上，
    ///   看门狗必须去交还。
    ///
    /// Windows 上这是空操作：命名互斥体的 `WAIT_ABANDONED` 本身就表达了"持有者
    /// 没释放就死了"。Unix 的 `flock` 没有这个语义，所以在锁文件里留一个标记。
    pub fn mark_clean_shutdown(&self) {
        imp::mark_clean(ENGINE_UNIX_STEM);
    }
}

/// UI 单实例锁的持有者。析构即释放。
pub struct UiLock {
    _inner: imp::Handle,
}

impl std::fmt::Debug for UiLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UiLock").finish()
    }
}

impl UiLock {
    /// 尝试成为当前用户会话中唯一的 UI 实例。
    pub fn try_acquire() -> Result<Self, LockError> {
        let (inner, _) = imp::acquire(UI_LOCK_NAME, UI_UNIX_STEM)?;
        Ok(Self { _inner: inner })
    }

    /// 现在有没有另一个 UI 实例在运行？
    #[must_use]
    pub fn is_held_by_another() -> bool {
        imp::is_held_by_another(UI_LOCK_NAME, UI_UNIX_STEM)
    }
}

// ------------------------------------------------------------------- Unix

#[cfg(unix)]
mod imp {
    use std::fs::{File, OpenOptions};
    use std::os::unix::io::AsRawFd;
    use std::path::PathBuf;

    use super::{LockError, LockOutcome};

    fn lock_path(stem: &str) -> PathBuf {
        if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
            return PathBuf::from(dir).join(format!("{stem}.lock"));
        }
        std::env::temp_dir().join(format!("{stem}-{}.lock", unsafe { libc::getuid() }))
    }

    #[derive(Debug)]
    pub struct Handle {
        _file: File,
    }

    /// 干净退出的标记。写在锁文件里。
    const CLEAN: &[u8] = b"clean\n";

    pub fn acquire(_win_name: &str, stem: &str) -> Result<(Handle, LockOutcome), LockError> {
        let path = lock_path(stem);
        // 先看这个文件**存不存在**：不存在 = 第一次跑，不该报"上次崩了"。
        let existed = path.exists();
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(|error| LockError::Unavailable(format!("{}：{error}", path.display())))?;
        // LOCK_NB：拿不到就立刻返回，而不是阻塞（阻塞会让 CLI 卡住）。
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result != 0 {
            let error = std::io::Error::last_os_error();
            return match error.raw_os_error() {
                Some(libc::EWOULDBLOCK) => Err(LockError::AlreadyRunning),
                _ => Err(LockError::Unavailable(format!("flock：{error}"))),
            };
        }
        // 拿到了锁。现在判断上一位持有者是不是**异常退出**：
        // 文件里有 "clean" 标记 = 它走完了收摊路径；文件存在但没标记 = 它被硬杀了。
        let mut previous = Vec::new();
        {
            use std::io::{Read as _, Seek as _};
            let mut reader = &file;
            let _ = reader.read_to_end(&mut previous);
            let _ = reader.seek(std::io::SeekFrom::Start(0));
        }
        let crashed = existed && previous.as_slice() != CLEAN;

        // 立刻把标记清掉：从现在起"我们正在跑"，被硬杀的话下一位会看到空文件。
        // （`truncate` 需要写权限，上面已经按读写打开了。）
        file.set_len(0).map_err(|error| LockError::Unavailable(format!("清空锁文件失败：{error}")))?;
        // 记下我们的 pid，纯粹为了诊断（"谁占着锁"）。
        {
            use std::io::{Seek as _, Write as _};
            let mut writer = &file;
            let _ = writer.write_all(format!("running {}\n", std::process::id()).as_bytes());
            let _ = writer.flush();
            let _ = writer.seek(std::io::SeekFrom::Start(0));
        }

        Ok((
            Handle { _file: file },
            if crashed { LockOutcome::RecoveredFromCrash } else { LockOutcome::Acquired },
        ))
    }

    /// 在锁文件里写下"干净退出"。
    pub fn mark_clean(stem: &str) {
        let path = lock_path(stem);
        // 只在**我们持有锁**的时候才该写；拿不到就不写（说明我们已经不是持有者了）。
        let Ok(file) = OpenOptions::new().read(true).write(true).open(&path) else {
            return;
        };
        let Ok(()) = (|| -> std::io::Result<()> {
            file.set_len(0)?;
            use std::io::Write as _;
            let mut writer = &file;
            writer.write_all(CLEAN)?;
            writer.flush()
        })() else {
            return;
        };
    }

    pub fn is_held_by_another(_win_name: &str, stem: &str) -> bool {
        let path = lock_path(stem);
        let Ok(file) = OpenOptions::new().read(true).write(true).open(&path) else {
            return false;
        };
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result == 0 {
            // 我们自己拿到了，说明没人持有；立刻放掉，别把锁留住。
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
            false
        } else {
            true
        }
    }

    pub fn describe(_win_name: &str, stem: &str) -> String {
        lock_path(stem).display().to_string()
    }
}

// ---------------------------------------------------------------- Windows

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};

    use super::{LockError, LockOutcome};

    pub struct Handle {
        mutex: HANDLE,
    }

    impl std::fmt::Debug for Handle {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            // HANDLE 是裸指针，不能 derive；只报地址就够诊断了。
            f.debug_struct("Handle").field("mutex", &(self.mutex as usize)).finish()
        }
    }

    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe {
                // 先释放再关句柄：关句柄也会释放，但显式释放让"锁已放开"这件事
                // 立刻可见（另一个正在等待的进程不用等我们退出）。
                ReleaseMutex(self.mutex);
                CloseHandle(self.mutex);
            }
        }
    }

    fn wide(name: &str) -> Vec<u16> {
        name.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn acquire(win_name: &str, _stem: &str) -> Result<(Handle, LockOutcome), LockError> {
        let name = wide(win_name);
        // 第二个参数 FALSE：我们不要求初始所有权，而是显式 Wait 一次 ——
        // 这样才能区分 WAIT_OBJECT_0（我们是第一个）和 WAIT_ABANDONED（上一位
        // 异常退出）。
        let mutex = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        if mutex.is_null() {
            return Err(LockError::Unavailable(format!(
                "CreateMutexW 失败：{}",
                std::io::Error::last_os_error()
            )));
        }
        match unsafe { WaitForSingleObject(mutex, 0) } {
            WAIT_OBJECT_0 => Ok((Handle { mutex }, LockOutcome::Acquired)),
            WAIT_ABANDONED => Ok((Handle { mutex }, LockOutcome::RecoveredFromCrash)),
            WAIT_TIMEOUT => {
                unsafe { CloseHandle(mutex) };
                Err(LockError::AlreadyRunning)
            }
            other => {
                unsafe { CloseHandle(mutex) };
                Err(LockError::Unavailable(format!("WaitForSingleObject 返回 {other}")))
            }
        }
    }

    pub fn is_held_by_another(win_name: &str, _stem: &str) -> bool {
        let name = wide(win_name);
        // OpenMutexW 只打开已存在的对象；打开不到说明没人创建过。
        // 但"存在"不等于"被持有"，所以这里仍然用一次非阻塞 Wait 来判断 ——
        // 拿到就立刻放掉。
        let mutex = unsafe {
            windows_sys::Win32::System::Threading::OpenMutexW(
                windows_sys::Win32::System::Threading::MUTEX_ALL_ACCESS,
                0,
                name.as_ptr(),
            )
        };
        if mutex.is_null() {
            return false;
        }
        let held = match unsafe { WaitForSingleObject(mutex, 0) } {
            WAIT_OBJECT_0 => {
                unsafe { ReleaseMutex(mutex) };
                false
            }
            WAIT_ABANDONED => {
                unsafe { ReleaseMutex(mutex) };
                false
            }
            _ => true,
        };
        unsafe { CloseHandle(mutex) };
        held
    }

    pub fn describe(win_name: &str, _stem: &str) -> String {
        win_name.to_string()
    }

    /// 空操作：命名互斥体的 `WAIT_ABANDONED` 本身就表达了"持有者没释放就死了"。
    /// 正常退出走 `ReleaseMutex`（在 `Handle::drop` 里），于是下一位拿到的是
    /// `WAIT_OBJECT_0` 而不是 `WAIT_ABANDONED`。
    pub fn mark_clean(_stem: &str) {}
}

/// 其它平台（理论上不会有）：退化成一个永远可获取的锁，并让调用方知道。
#[cfg(not(any(unix, windows)))]
mod imp {
    use super::{LockError, LockOutcome};

    #[derive(Debug)]
    pub struct Handle;

    pub fn acquire() -> Result<(Handle, LockOutcome), LockError> {
        Err(LockError::Unavailable("这个平台没有实现引擎互斥体".into()))
    }

    pub fn is_held_by_another() -> bool {
        false
    }

    pub fn describe() -> String {
        "（本平台无实现）".to_string()
    }

    pub fn mark_clean(_stem: &str) {}
}

/// 诊断用：锁的位置。
#[must_use]
pub fn describe_location() -> String {
    imp::describe(ENGINE_LOCK_NAME, ENGINE_UNIX_STEM)
}

/// 锁文件路径（Unix 诊断用；Windows 上是互斥体名）。
#[must_use]
pub fn location() -> Option<PathBuf> {
    cfg!(unix).then(|| PathBuf::from(imp::describe(ENGINE_LOCK_NAME, ENGINE_UNIX_STEM)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **一个**测试，一把全局锁。
    ///
    /// 刻意不拆开：引擎互斥体是**全局**的（这正是它的意义），而 `cargo test` 默认
    /// 并行跑同一个文件里的测试 —— 拆开之后它们会互相干扰。这不是测试写法问题，
    /// 而是被测试的性质本身。
    ///
    /// 同一进程内两次 `flock` 会冲突吗？Linux 的 `flock` 是按**打开文件描述**加锁的，
    /// 同一进程再 open 一次会拿到新的描述，所以第二次会失败 —— 正好是我们要的语义。
    #[test]
    fn the_engine_lock_is_exclusive_and_tells_clean_exits_from_crashes() {
        // 1) 独占
        let first = EngineLock::try_acquire().expect("第一个应当拿到锁");
        assert!(EngineLock::is_held_by_another(), "持有期间查询应当说有人在持有");
        assert!(matches!(EngineLock::try_acquire(), Err(LockError::AlreadyRunning)), "第二个必须被挡住");

        // 2) 干净退出：写下标记再释放 → 下一位应当看到 Acquired
        first.mark_clean_shutdown();
        drop(first);
        let second = EngineLock::try_acquire().expect("释放之后应当能拿到");
        assert_eq!(second.outcome(), LockOutcome::Acquired, "干净退出之后不该报崩溃");

        // 3) 被硬杀：直接释放、不写标记 → 下一位应当看到 RecoveredFromCrash
        //    （看门狗全靠这个信号：风扇还锁在我们最后写入的值上，必须去交还）
        drop(second);
        let third = EngineLock::try_acquire().expect("应当能再拿");
        assert_eq!(third.outcome(), LockOutcome::RecoveredFromCrash, "没写干净标记就释放 = 被硬杀");

        // 收尾：留下一个干净的状态，免得影响别的测试
        third.mark_clean_shutdown();
        drop(third);
        assert!(!EngineLock::is_held_by_another(), "释放之后查询应当说没人持有");
    }

    #[test]
    fn location_is_reported_for_diagnostics() {
        assert!(!describe_location().is_empty());
    }

    #[test]
    fn the_ui_lock_enforces_single_instance() {
        let first = UiLock::try_acquire().expect("第一个 UI 应当拿到锁");
        assert!(UiLock::is_held_by_another());
        assert!(matches!(UiLock::try_acquire(), Err(LockError::AlreadyRunning)));
        drop(first);
        assert!(!UiLock::is_held_by_another());
    }
}
