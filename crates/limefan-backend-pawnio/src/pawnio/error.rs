// SPDX-License-Identifier: GPL-3.0-or-later
//! 状态码与错误。
//!
//! PawnIO 的调用返回 `HRESULT`，而模块里的函数返回 `NTSTATUS`，两者都是 `i32`，
//! 而且**都可能原样冒到调用方**（`pawnio_execute` 会把模块的状态码透出来）。
//! 所以这里必须同时认识两套码。
//!
//! 分类的目标只有一个：让上层能决定"该重试、该降级、还是该告诉用户去装驱动"。
//! 错误文案里带上原始码，因为用户报 bug 时那一串十六进制是最有用的信息。

use super::ffi::PawnIoHandle;

/// 一个状态码。0 是成功。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Status;

impl Status {
    pub const SUCCESS: i32 = 0x0000_0000;
    /// 模块还没准备好（没选 slot / 没 find_bars）。
    pub const DEVICE_NOT_READY: i32 = 0xC000_00A3u32 as i32;
    /// 找不到（例如 Super I/O 没进入配置模式）。
    pub const NOT_FOUND: i32 = 0xC000_0225u32 as i32;
    /// 端口不在允许范围内（LpcIO 的 `is_port_allowed` 拒绝）。
    pub const ACCESS_DENIED: i32 = 0xC000_0022u32 as i32;
    /// 参数不合法（in/out 长度不对）。
    pub const INVALID_PARAMETER: i32 = 0xC000_000Du32 as i32;
    /// 不支持（例如 32 位进程）。
    pub const NOT_SUPPORTED: i32 = 0xC000_00BBu32 as i32;
    /// Win32 `ERROR_ACCESS_DENIED`：没提权。
    pub const WIN32_ACCESS_DENIED: i32 = 0x8007_0005u32 as i32;
    /// Win32 `ERROR_FILE_NOT_FOUND`：驱动没装。
    pub const WIN32_FILE_NOT_FOUND: i32 = 0x8007_0002u32 as i32;
    /// Win32 `ERROR_NOT_FOUND`：设备对象不存在（驱动在但设备没起来）。
    pub const WIN32_NOT_FOUND: i32 = 0x8007_0490u32 as i32;

    // ---- 裸 Win32 码（`DeviceIoControl` 失败时 `GetLastError` 给的就是这些，
    //      而 `PawnIOLib.dll` 给的是 HRESULT_FROM_WIN32 包装过的版本。
    //      两套都要认，否则同一个问题在两条路径上会得到不同的分类。）----
    /// `ERROR_ACCESS_DENIED`。
    pub const ERROR_ACCESS_DENIED: i32 = 5;
    /// `ERROR_DEVICE_NOT_READY`。
    pub const ERROR_DEVICE_NOT_READY: i32 = 21;
    /// `ERROR_FILE_NOT_FOUND`。
    pub const ERROR_FILE_NOT_FOUND: i32 = 2;
    /// `ERROR_PATH_NOT_FOUND`。
    pub const ERROR_PATH_NOT_FOUND: i32 = 3;
    /// `ERROR_INVALID_PARAMETER`。
    pub const ERROR_INVALID_PARAMETER: i32 = 87;
    /// `ERROR_NOT_SUPPORTED`。
    pub const ERROR_NOT_SUPPORTED: i32 = 50;
    /// `ERROR_SHARING_VIOLATION`。
    pub const ERROR_SHARING_VIOLATION: i32 = 32;

    /// 成功吗？
    #[must_use]
    pub const fn is_success(status: i32) -> bool {
        status >= 0
    }

    /// 状态码 → 人类可读的原因（含原始码）。
    #[must_use]
    pub fn describe(status: i32) -> String {
        let known = match status {
            Self::SUCCESS => "成功",
            Self::DEVICE_NOT_READY => "模块还没准备好（没有选 slot 或没 find_bars）",
            Self::NOT_FOUND => "找不到设备（Super I/O 没有进入配置模式？）",
            Self::ACCESS_DENIED => "端口不在允许范围内（被 LpcIO 的 is_port_allowed 拒绝）",
            Self::INVALID_PARAMETER => "参数不合法（in/out 长度不对）",
            Self::NOT_SUPPORTED => "不支持（需要 64 位进程）",
            Self::WIN32_ACCESS_DENIED => "拒绝访问：需要以管理员身份运行",
            Self::WIN32_FILE_NOT_FOUND => "找不到驱动文件：PawnIO 没有安装",
            Self::WIN32_NOT_FOUND => "设备对象不存在：PawnIO 驱动在但设备没起来",
            Self::ERROR_ACCESS_DENIED => "拒绝访问：需要以管理员身份运行",
            Self::ERROR_DEVICE_NOT_READY => "设备没就绪",
            Self::ERROR_FILE_NOT_FOUND => "找不到设备或文件",
            Self::ERROR_PATH_NOT_FOUND => "找不到设备路径：PawnIO 驱动没有安装",
            Self::ERROR_INVALID_PARAMETER => "参数不合法",
            Self::ERROR_NOT_SUPPORTED => "驱动不支持这个操作",
            Self::ERROR_SHARING_VIOLATION => "设备被别的程序独占（关掉 HWiNFO 之类的再试）",
            _ => return format!("未知状态 0x{status:08X}"),
        };
        format!("{known}（0x{status:08X}）")
    }

    /// 成功就 `Ok`，否则翻译成错误。
    pub fn check(status: i32) -> Result<(), PawnIoError> {
        if Self::is_success(status) { Ok(()) } else { Err(PawnIoError::from_status(status, "")) }
    }
}

/// PawnIO 相关的错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PawnIoError {
    /// PawnIO 不可用：可能是驱动库加载不了，也可能是设备打不开。
    ///
    /// 文案刻意中性（"PawnIO 不可用"而不是"加载驱动库失败"）：`path` 有时是
    /// 库文件、有时是设备对象，写死一种说法会在另一种情形下误导人。
    #[error("PawnIO 不可用（{path}）：{message}")]
    LibraryUnavailable { path: String, message: String },

    /// 设备打不开（最常见的原因：没提权）。
    #[error("打开 PawnIO 设备失败：{0}")]
    Device(String),

    /// 模块加载失败（blob 不对、版本不匹配、被驱动拒绝）。
    #[error("加载 PawnIO 模块失败：{0}")]
    Module(String),

    /// 模块还没准备好 —— 调用方应当先 `select_slot` + `find_bars`。
    #[error("PawnIO 模块还没准备好（{0}）")]
    NotReady(String),

    /// 端口/寄存器被模块拒绝。
    #[error("PawnIO 拒绝访问：{0}")]
    AccessDenied(String),

    /// 参数不合法 —— **这是我们的 bug**（in/out 长度与模块契约不符）。
    #[error("PawnIO 调用参数不合法：{0}")]
    InvalidParameter(String),

    /// 驱动或模块返回了别的问题。
    #[error("PawnIO 驱动错误：{0}")]
    Driver(String),

    /// 对面写回的东西不符合契约（例如声称写入了超过缓冲区的条目数）。
    #[error("PawnIO 协议错误：{0}")]
    Protocol(String),
}

impl PawnIoError {
    /// 状态码 + 上下文 → 分类错误。
    #[must_use]
    pub fn from_status(status: i32, context: &str) -> Self {
        let detail = Status::describe(status);
        let detail = if context.is_empty() { detail } else { format!("{context}：{detail}") };
        match status {
            Status::DEVICE_NOT_READY | Status::ERROR_DEVICE_NOT_READY => Self::NotReady(detail),
            Status::ACCESS_DENIED
            | Status::WIN32_ACCESS_DENIED
            | Status::ERROR_ACCESS_DENIED
            | Status::ERROR_SHARING_VIOLATION => Self::AccessDenied(detail),
            Status::INVALID_PARAMETER | Status::ERROR_INVALID_PARAMETER => Self::InvalidParameter(detail),
            Status::WIN32_FILE_NOT_FOUND
            | Status::WIN32_NOT_FOUND
            | Status::ERROR_FILE_NOT_FOUND
            | Status::ERROR_PATH_NOT_FOUND => Self::LibraryUnavailable {
                path: super::device_ioctl::DEVICE_PATH.to_string(),
                message: detail,
            },
            _ => Self::Driver(detail),
        }
    }

    /// 值得重试吗？（设备暂时不可用值得，参数错误不值得。）
    #[must_use]
    pub const fn is_transient(&self) -> bool {
        matches!(self, Self::NotReady(_) | Self::Driver(_))
    }

    /// 是"没装驱动/没提权"这一类需要用户动手的问题吗？
    #[must_use]
    pub const fn needs_user_action(&self) -> bool {
        matches!(self, Self::LibraryUnavailable { .. } | Self::Device(_) | Self::AccessDenied(_))
    }
}

/// 一个"设备"抽象：持有句柄与 API，析构时关闭。
pub struct PawnIoDevice {
    api: Box<dyn super::ffi::PawnIoApi>,
    handle: PawnIoHandle,
    /// 已经加载的模块名（诊断用）。
    module: Option<String>,
}

impl std::fmt::Debug for PawnIoDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PawnIoDevice")
            .field("handle", &self.handle)
            .field("module", &self.module)
            .finish_non_exhaustive()
    }
}

impl PawnIoDevice {
    /// 打开设备。
    ///
    /// **不校验版本号**：直接对设备对象说话时没有版本这一说（那是 DLL 的接口），
    /// 而 `open` 本身成功就已经说明设备可用。版本只用于日志。
    pub fn open(api: Box<dyn super::ffi::PawnIoApi>) -> Result<Self, PawnIoError> {
        let handle = api.open().map_err(|error| match error {
            PawnIoError::AccessDenied(detail) => PawnIoError::Device(detail),
            other => other,
        })?;
        Ok(Self { api, handle, module: None })
    }

    /// 驱动版本，`(major, minor, patch)`。
    ///
    /// `(0, 0, 0)` 表示"这个后端不提供版本号"（直接对设备对象说话时就是这样）。
    pub fn version(&self) -> Result<(u32, u32, u32), PawnIoError> {
        let raw = self.api.version()?;
        Ok(((raw >> 16) & 0xFF, (raw >> 8) & 0xFF, raw & 0xFF))
    }

    /// 后端自述（设备对象 / DLL 路径），诊断用。
    #[must_use]
    pub fn describe(&self) -> &str {
        self.api.describe()
    }

    /// 加载一个模块。同一个设备上可以连续加载多个模块吗？**不行** ——
    /// PawnIO 的执行器一次只持有一个模块，`pawnio_load` 会替换它。所以调用方
    /// （芯片驱动）应当一次性加载它需要的那个模块。
    pub fn load_module(&mut self, name: &str, blob: &[u8]) -> Result<(), PawnIoError> {
        self.api.load(self.handle, blob).map_err(|error| match error {
            PawnIoError::Driver(detail) | PawnIoError::Protocol(detail) => PawnIoError::Module(detail),
            other => other,
        })?;
        self.module = Some(name.to_string());
        Ok(())
    }

    /// 已经加载的模块名。
    #[must_use]
    pub fn module(&self) -> Option<&str> {
        self.module.as_deref()
    }

    /// 调用模块里的一个函数。
    pub fn execute(&self, name: &str, input: &[u64], output: &mut [u64]) -> Result<usize, PawnIoError> {
        if self.module.is_none() {
            return Err(PawnIoError::Module("还没有加载任何模块".into()));
        }
        self.api.execute(self.handle, name, input, output)
    }

    /// 调用一个"只写一个值"的函数（`out_size = 1`）。
    pub fn execute_read(&self, name: &str, input: &[u64]) -> Result<u64, PawnIoError> {
        let mut out = [0u64; 1];
        let written = self.execute(name, input, &mut out)?;
        if written == 0 {
            // 真机上这对应"模块里的函数没写 out"。宁可报错，也不要返回一个 0
            // 让上层当成"读到 0" —— 0 是合法的寄存器值。
            return Err(PawnIoError::Protocol(format!("{name} 没有写回任何值")));
        }
        Ok(out[0])
    }

    /// 调用一个不需要返回值的函数。
    pub fn execute_write(&self, name: &str, input: &[u64]) -> Result<(), PawnIoError> {
        let mut out = [0u64; 0];
        self.execute(name, input, &mut out)?;
        Ok(())
    }
}

impl Drop for PawnIoDevice {
    fn drop(&mut self) {
        self.api.close(self.handle);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_status_codes_have_readable_messages() {
        assert!(Status::describe(Status::ACCESS_DENIED).contains("允许范围"));
        assert!(Status::describe(Status::WIN32_ACCESS_DENIED).contains("管理员"));
        assert!(Status::describe(Status::WIN32_FILE_NOT_FOUND).contains("没有安装"));
        // 未知的也要带上原始码：用户报 bug 时那一串十六进制最有用
        assert_eq!(Status::describe(0x1234_5678), "未知状态 0x12345678");
    }

    #[test]
    fn statuses_are_classified_for_the_caller() {
        assert!(matches!(
            PawnIoError::from_status(Status::DEVICE_NOT_READY, "ioctl_superio_inb"),
            PawnIoError::NotReady(_)
        ));
        assert!(matches!(
            PawnIoError::from_status(Status::ACCESS_DENIED, "ioctl_pio_inb"),
            PawnIoError::AccessDenied(_)
        ));
        // 参数不合法是我们自己的 bug，必须能一眼看出来
        assert!(matches!(
            PawnIoError::from_status(Status::INVALID_PARAMETER, "ioctl_pio_outb"),
            PawnIoError::InvalidParameter(_)
        ));
        assert!(matches!(
            PawnIoError::from_status(Status::WIN32_FILE_NOT_FOUND, ""),
            PawnIoError::LibraryUnavailable { .. }
        ));
    }

    /// 同一种问题在两条路径上（DLL 的 HRESULT vs 设备的裸 Win32 码）
    /// 必须归到同一类，否则"没提权"在一条路径上是 AccessDenied、
    /// 在另一条上是 Driver，上层没法统一处理。
    #[test]
    fn the_same_problem_maps_to_the_same_kind_on_both_paths() {
        for (hresult, plain) in [
            (Status::WIN32_ACCESS_DENIED, Status::ERROR_ACCESS_DENIED),
            (Status::WIN32_FILE_NOT_FOUND, Status::ERROR_FILE_NOT_FOUND),
        ] {
            let from_dll = PawnIoError::from_status(hresult, "测试");
            let from_device = PawnIoError::from_status(plain, "测试");
            assert_eq!(
                std::mem::discriminant(&from_dll),
                std::mem::discriminant(&from_device),
                "{from_dll:?} 与 {from_device:?} 应当同类"
            );
        }
    }

    #[test]
    fn transience_and_user_action_are_distinguishable() {
        let not_ready = PawnIoError::from_status(Status::DEVICE_NOT_READY, "");
        assert!(not_ready.is_transient() && !not_ready.needs_user_action());

        let denied = PawnIoError::from_status(Status::WIN32_ACCESS_DENIED, "");
        assert!(!denied.is_transient() && denied.needs_user_action());

        let invalid = PawnIoError::from_status(Status::INVALID_PARAMETER, "");
        assert!(!invalid.is_transient() && !invalid.needs_user_action());
    }

    #[test]
    fn the_context_is_prepended_to_the_message() {
        let error = PawnIoError::from_status(Status::DEVICE_NOT_READY, "ioctl_find_bars");
        assert!(error.to_string().contains("ioctl_find_bars"), "{error}");
    }

    #[test]
    fn success_is_not_an_error() {
        assert!(Status::check(Status::SUCCESS).is_ok());
        assert!(Status::is_success(0x0000_0001));
        assert!(!Status::is_success(Status::ACCESS_DENIED));
    }
}
