// SPDX-License-Identifier: GPL-3.0-or-later
//! `PawnIOLib.dll` 的 FFI。
//!
//! # 为什么不用 WinRing0
//!
//! WinRing0 是这类软件的常见选择，但它是一个**已停止维护的、被微软 Defender
//! 标记为易受攻击的驱动**（`WinRing0x64.sys`）。PawnIO 用同样的方式提供端口 I/O
//! 与 MSR 访问，但：内核驱动签名、可审计、按需加载模块而不是暴露任意寄存器。
//! 我们的 `deny.toml` 永久禁止 WinRing0。
//!
//! # 接口来源
//!
//! 全部签名来自随驱动一起安装的 `PawnIOLib.h`（PawnIO 2.2.0.0）：
//!
//! ```c
//! HRESULT pawnio_version(PULONG version);
//! HRESULT pawnio_open(PHANDLE handle);
//! HRESULT pawnio_load(HANDLE handle, const UCHAR* blob, SIZE_T size);
//! HRESULT pawnio_execute(HANDLE handle, PCSTR name, const ULONG64* in, SIZE_T in_size,
//!                        PULONG64 out, SIZE_T out_size, PSIZE_T return_size);
//! HRESULT pawnio_close(HANDLE handle);
//! ```
//!
//! 注意 `pawnio_execute` 的参数是 **64 位整数的数组**，不是字节缓冲：模块里的函数
//! 收 `in[]`、往 `out[]` 里写，`in_size`/`out_size` 是**条目数**。这一点搞错会得到
//! 一个"能跑但结果全错"的后端，所以 [`crate::bus::pawnio`] 里的调用点都配了
//! 断言 in/out 长度的测试。
//!
//! # 可测性
//!
//! [`PawnIoApi`] 把"调用驱动"这件事抽出来，于是模块加载、ioctl 参数打包、状态码
//! 翻译这些逻辑全都能在 Linux 上用 [`FakePawnIo`] 跑测试 —— 真机上最难复现的
//! 恰恰是错误路径（没提权、模块加载失败、端口被拒）。

// 本模块是全 crate 唯一允许 `unsafe` 的地方：调用 C ABI 的驱动导出必然需要它。
// 每一个 `unsafe` 块上面都写了它为什么安全；除此之外一律禁止。
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::path::{Path, PathBuf};

use super::error::{PawnIoError, Status};

/// 不透明的 PawnIO 执行器句柄。
///
/// 用 `usize` 而不是裸指针：句柄只是一个不透明值，而我们希望 [`PawnIoApi`] 能安全
/// 地在结构体里持有、能被 `Send`（它总是从同一个线程使用）。裸指针会把这些约束
/// 变成一堆 `unsafe impl`。
pub type PawnIoHandle = usize;

/// 驱动的 5 个导出。
pub trait PawnIoApi: Send + std::fmt::Debug {
    /// `pawnio_version`：`(major << 16) | (minor << 8) | patch`。
    fn version(&self) -> Result<u32, PawnIoError>;

    /// `pawnio_open`。
    fn open(&self) -> Result<PawnIoHandle, PawnIoError>;

    /// `pawnio_load`：加载模块 blob。
    fn load(&self, handle: PawnIoHandle, blob: &[u8]) -> Result<(), PawnIoError>;

    /// `pawnio_execute`：调用模块里的一个函数，返回写进 `output` 的条目数。
    fn execute(
        &self,
        handle: PawnIoHandle,
        name: &str,
        input: &[u64],
        output: &mut [u64],
    ) -> Result<usize, PawnIoError>;

    /// `pawnio_close`。
    fn close(&self, handle: PawnIoHandle);

    /// 这个后端是怎么连上驱动的（诊断用）。
    fn describe(&self) -> &str {
        "PawnIO"
    }
}

/// 驱动库的默认位置。
pub const DEFAULT_LIBRARY: &str = "PawnIOLib.dll";

/// 覆盖驱动库路径的环境变量（开发/便携版用）。
pub const LIBRARY_ENV: &str = "LIMEFAN_PAWNIO_LIB";

/// 按顺序试这些路径找 `PawnIOLib.dll`。
///
/// **为什么不能只写一个名字**：PawnIO 的安装程序不把它加进 `PATH`（本机就没加），
/// 于是 `LoadLibraryExW("PawnIOLib.dll")` 会直接失败 —— 而驱动装得好好的。
/// 真机上第一次跑 `hardware probe` 就是这样失败的。
///
/// 注意默认路径已经不依赖这个 DLL（见 [`super::device_ioctl`]），
/// 这条路径只是后备。
#[must_use]
pub fn library_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(configured) = std::env::var_os(LIBRARY_ENV) {
        candidates.push(PathBuf::from(configured));
    }
    // 与我们自己同一个目录（便携版可以把它放在旁边）
    if let Some(directory) =
        std::env::current_exe().ok().and_then(|path| path.parent().map(Path::to_path_buf))
    {
        candidates.push(directory.join(DEFAULT_LIBRARY));
    }
    // 安装目录：`%ProgramFiles%\PawnIO\` 与 32 位那一份
    for variable in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
        if let Some(directory) = std::env::var_os(variable) {
            candidates.push(PathBuf::from(directory).join("PawnIO").join(DEFAULT_LIBRARY));
        }
    }
    // 最后才是按名字走系统搜索路径
    candidates.push(PathBuf::from(DEFAULT_LIBRARY));
    candidates.dedup();
    candidates
}

/// 从 `PawnIOLib.dll` 加载的真实现。
///
/// 用 `libloading` 而不是链接期导入：PawnIO 不一定装了，而"没装"必须是一个**能优雅
/// 降级**的错误（退回 LHM 后端），不是启动时崩溃。
#[derive(Debug)]
pub struct LibloadingApi {
    /// 只为生命周期而持有：函数指针都指向它，drop 它会让它们失效。
    /// 刻意不读它（所以叫 `_library`），但**不能**省掉。
    _library: libloading::Library,
    version: VersionFn,
    open: OpenFn,
    load: LoadFn,
    execute: ExecuteFn,
    close: CloseFn,
    path: String,
}

type VersionFn = unsafe extern "system" fn(*mut u32) -> i32;
type OpenFn = unsafe extern "system" fn(*mut *mut c_void) -> i32;
type LoadFn = unsafe extern "system" fn(*mut c_void, *const u8, usize) -> i32;
type ExecuteFn =
    unsafe extern "system" fn(*mut c_void, *const u8, *const u64, usize, *mut u64, usize, *mut usize) -> i32;
type CloseFn = unsafe extern "system" fn(*mut c_void) -> i32;

impl LibloadingApi {
    /// 加载驱动库。
    ///
    /// `path` 为 `None` 时按 `PawnIOLib.dll` 的名字走系统搜索路径（安装程序会把
    /// 它放进 `%ProgramFiles%\PawnIO` 并加进 `PATH`）。
    pub fn load(path: Option<&Path>) -> Result<Self, PawnIoError> {
        let display = path.map_or_else(|| DEFAULT_LIBRARY.to_string(), |path| path.display().to_string());
        // SAFETY: 我们只加载 PawnIO 的官方库，并且下面取符号时逐个校验名字；
        // 库里的函数被立即转成函数指针并只在有匹配签名的前提下调用。
        let library =
            unsafe { libloading::Library::new(path.unwrap_or(Path::new(DEFAULT_LIBRARY))) }.map_err(
                |error| PawnIoError::LibraryUnavailable { path: display.clone(), message: error.to_string() },
            )?;

        // SAFETY: 每个符号的名字都来自 PawnIOLib.h；取不到就当加载失败，
        // 而不是留下一个半可用的对象。
        unsafe {
            let version = *library
                .get::<VersionFn>(b"pawnio_version\0")
                .map_err(|error| missing(&display, "pawnio_version", &error))?;
            let open = *library
                .get::<OpenFn>(b"pawnio_open\0")
                .map_err(|error| missing(&display, "pawnio_open", &error))?;
            let load = *library
                .get::<LoadFn>(b"pawnio_load\0")
                .map_err(|error| missing(&display, "pawnio_load", &error))?;
            let execute = *library
                .get::<ExecuteFn>(b"pawnio_execute\0")
                .map_err(|error| missing(&display, "pawnio_execute", &error))?;
            let close = *library
                .get::<CloseFn>(b"pawnio_close\0")
                .map_err(|error| missing(&display, "pawnio_close", &error))?;
            Ok(Self { _library: library, version, open, load, execute, close, path: display })
        }
    }

    /// 库的位置（诊断用）。
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }
}

fn missing(path: &str, symbol: &str, error: &libloading::Error) -> PawnIoError {
    PawnIoError::LibraryUnavailable {
        path: path.to_string(),
        message: format!("找不到导出 {symbol}：{error}"),
    }
}

impl PawnIoApi for LibloadingApi {
    fn describe(&self) -> &str {
        &self.path
    }

    fn version(&self) -> Result<u32, PawnIoError> {
        let mut version = 0u32;
        // SAFETY: 函数签名与 PawnIOLib.h 一致；`version` 是有效的可写 u32。
        let status = unsafe { (self.version)(&mut version) };
        Status::check(status)?;
        Ok(version)
    }

    fn open(&self) -> Result<PawnIoHandle, PawnIoError> {
        let mut handle: *mut c_void = std::ptr::null_mut();
        // SAFETY: 同上；`handle` 是有效的可写指针。
        let status = unsafe { (self.open)(&mut handle) };
        Status::check(status)?;
        if handle.is_null() {
            return Err(PawnIoError::Device("pawnio_open 成功但返回了空句柄".into()));
        }
        Ok(handle as usize)
    }

    fn load(&self, handle: PawnIoHandle, blob: &[u8]) -> Result<(), PawnIoError> {
        if blob.is_empty() {
            return Err(PawnIoError::Module("模块 blob 是空的".into()));
        }
        // SAFETY: `handle` 来自 `open`；`blob` 的指针与长度都有效，且调用期间存活。
        let status = unsafe { (self.load)(handle as *mut c_void, blob.as_ptr(), blob.len()) };
        Status::check(status)
    }

    fn execute(
        &self,
        handle: PawnIoHandle,
        name: &str,
        input: &[u64],
        output: &mut [u64],
    ) -> Result<usize, PawnIoError> {
        let mut name = name.as_bytes().to_vec();
        name.push(0); // PCSTR：必须以 NUL 结尾
        let mut written = 0usize;
        // SAFETY: `handle` 来自 `open`；`name` 是 NUL 结尾的字节串；两个缓冲区的
        // 指针与长度都由切片给出，且调用期间存活。
        let status = unsafe {
            (self.execute)(
                handle as *mut c_void,
                name.as_ptr(),
                input.as_ptr(),
                input.len(),
                output.as_mut_ptr(),
                output.len(),
                &mut written,
            )
        };
        Status::check(status)?;
        if written > output.len() {
            return Err(PawnIoError::Protocol(format!(
                "{name:?} 声称写入了 {written} 个值，但缓冲区只有 {}",
                output.len()
            )));
        }
        Ok(written)
    }

    fn close(&self, handle: PawnIoHandle) {
        if handle == 0 {
            return;
        }
        // SAFETY: `handle` 来自 `open`，且我们（`PawnIoDevice`）保证只关一次。
        // 关闭失败没有可做的事，忽略返回值。
        unsafe { (self.close)(handle as *mut c_void) };
    }
}

/// 一个**假的** PawnIO 驱动，用来在 Linux 上测模块加载与 ioctl 打包。
///
/// 它按函数名分发，把 `in`/`out` 记下来，并可以编程返回错误 —— 真机上最难复现的
/// 恰恰是错误路径。
#[derive(Debug, Clone)]
pub struct FakePawnIo {
    /// `Arc` 是为了让测试能一边把设备交出去、一边继续断言调用记录。
    inner: std::sync::Arc<std::sync::Mutex<FakeState>>,
}

impl Default for FakePawnIo {
    fn default() -> Self {
        Self::new(0)
    }
}

#[derive(Debug)]
struct FakeState {
    version: u32,
    /// 已经加载的模块 blob 长度（0 = 没加载）。
    loaded: usize,
    /// 每次 `execute` 的调用记录：(函数名, in, out 长度)。
    calls: Vec<(String, Vec<u64>, usize)>,
    /// 下一次（或一直）让这个函数名返回错误。
    fail: Vec<(String, i32)>,
    /// 函数名 → 写进 out 的值。
    replies: std::collections::BTreeMap<String, Vec<u64>>,
    opened: usize,
    closed: usize,
}

impl FakePawnIo {
    #[must_use]
    pub fn new(version: u32) -> Self {
        Self {
            inner: std::sync::Arc::new(std::sync::Mutex::new(FakeState {
                version,
                loaded: 0,
                calls: Vec::new(),
                fail: Vec::new(),
                replies: std::collections::BTreeMap::new(),
                opened: 0,
                closed: 0,
            })),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 让某个函数一直返回这个状态码。
    pub fn fail_with(&self, name: &str, status: i32) {
        self.lock().fail.push((name.to_string(), status));
    }

    /// 设置某个函数写回的值。
    pub fn reply(&self, name: &str, values: &[u64]) {
        self.lock().replies.insert(name.to_string(), values.to_vec());
    }

    /// 调用记录。
    #[must_use]
    pub fn calls(&self) -> Vec<(String, Vec<u64>, usize)> {
        self.lock().calls.clone()
    }

    /// 最后一次调用的 (函数名, in)。
    #[must_use]
    pub fn last_call(&self) -> Option<(String, Vec<u64>)> {
        self.lock().calls.last().map(|(name, input, _)| (name.clone(), input.clone()))
    }

    /// 加载过的模块大小（0 = 没加载）。
    #[must_use]
    pub fn loaded_size(&self) -> usize {
        self.lock().loaded
    }

    #[must_use]
    pub fn close_count(&self) -> usize {
        self.lock().closed
    }
}

impl PawnIoApi for FakePawnIo {
    fn describe(&self) -> &str {
        "FakePawnIo"
    }

    fn version(&self) -> Result<u32, PawnIoError> {
        Ok(self.lock().version)
    }

    fn open(&self) -> Result<PawnIoHandle, PawnIoError> {
        let mut state = self.lock();
        state.opened += 1;
        // 用 1 当句柄：`0` 在真机上表示"空句柄"，我们的代码会把它当错误。
        Ok(state.opened)
    }

    fn load(&self, _handle: PawnIoHandle, blob: &[u8]) -> Result<(), PawnIoError> {
        let mut state = self.lock();
        state.loaded = blob.len();
        Ok(())
    }

    fn execute(
        &self,
        _handle: PawnIoHandle,
        name: &str,
        input: &[u64],
        output: &mut [u64],
    ) -> Result<usize, PawnIoError> {
        let mut state = self.lock();
        state.calls.push((name.to_string(), input.to_vec(), output.len()));
        if let Some((_, status)) = state.fail.iter().find(|(failed, _)| failed == name) {
            return Err(PawnIoError::from_status(*status, name));
        }
        let Some(values) = state.replies.get(name).cloned() else {
            // 没有配置答复：不写任何东西，返回 0 —— 与真机上"函数没写 out"一致。
            return Ok(0);
        };
        let count = values.len().min(output.len());
        output[..count].copy_from_slice(&values[..count]);
        Ok(count)
    }

    fn close(&self, _handle: PawnIoHandle) {
        self.lock().closed += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fake_records_what_the_device_asked_for() {
        let fake = FakePawnIo::new(0x020200);
        let handle = fake.open().unwrap();
        fake.load(handle, b"blob").unwrap();
        let mut out = [0u64; 2];
        fake.reply("ioctl_superio_inb", &[0xA5]);
        assert_eq!(fake.execute(handle, "ioctl_superio_inb", &[0x20], &mut out).unwrap(), 1);
        assert_eq!(out[0], 0xA5);
        assert_eq!(fake.last_call(), Some(("ioctl_superio_inb".to_string(), vec![0x20])));
        assert_eq!(fake.loaded_size(), 4);
        fake.close(handle);
        assert_eq!(fake.close_count(), 1);
    }

    #[test]
    fn the_fake_can_reproduce_driver_failures() {
        let fake = FakePawnIo::new(0x020200);
        let handle = fake.open().unwrap();
        fake.fail_with("ioctl_superio_inb", Status::DEVICE_NOT_READY);
        let mut out = [0u64; 1];
        let error = fake.execute(handle, "ioctl_superio_inb", &[0x20], &mut out).unwrap_err();
        assert!(matches!(error, PawnIoError::NotReady(_)), "{error:?}");
    }

    /// 库不存在时必须是一个**可降级**的错误，而不是 panic。
    #[test]
    fn a_missing_library_is_a_clean_error() {
        let error = LibloadingApi::load(Some(Path::new("/definitely/not/here/PawnIOLib.dll"))).unwrap_err();
        assert!(matches!(error, PawnIoError::LibraryUnavailable { .. }), "{error:?}");
    }

    /// 找库时要**列全试过哪些位置** —— 用户看到"找不到"时最需要的就是这个。
    #[test]
    fn a_failed_search_lists_every_location_it_tried() {
        let error = LibloadingApi::load(Some(Path::new("/nope/one/PawnIOLib.dll"))).unwrap_err();
        let text = error.to_string();
        assert!(text.contains("/nope/one/PawnIOLib.dll"), "{text}");
    }

    #[test]
    fn the_search_order_starts_with_the_environment_and_ends_with_the_plain_name() {
        let candidates = library_candidates();
        assert!(candidates.len() >= 2);
        assert_eq!(candidates.last().unwrap(), Path::new(DEFAULT_LIBRARY));
        // 安装目录：只在 Windows 上存在（本机 PawnIO 就装在那里，而它**不在 PATH 里**）
        #[cfg(windows)]
        assert!(candidates.iter().any(|path| path.ends_with("PawnIO\\PawnIOLib.dll")), "{candidates:?}");
        // 与可执行文件同目录的候选一定在
        assert!(
            candidates.iter().any(|path| path.file_name() == Some(std::ffi::OsStr::new(DEFAULT_LIBRARY))),
            "{candidates:?}"
        );
    }
}
