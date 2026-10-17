// SPDX-License-Identifier: GPL-3.0-or-later
//! 直接对 PawnIO 的设备对象发 IOCTL —— **不需要 `PawnIOLib.dll`**。
//!
//! # 为什么不用那个 DLL
//!
//! `PawnIOLib.dll` 只是一个薄包装，它自己也是打开这个设备对象、发同样的 IOCTL。
//! 走 DLL 会额外引入两个纯粹的麻烦：
//!
//! * **DLL 得找得到。** 安装程序不一定把它加进 `PATH`（本机就没加），于是
//!   `LoadLibraryExW("PawnIOLib.dll")` 直接失败 —— 而驱动其实装得好好的。
//! * **多一层版本耦合。** 我们要的只是驱动，不是那个包装。
//!
//! 所以默认走这条路，DLL 只作为后备（见 [`super::ffi::LibloadingApi`]）。
//!
//! # 契约
//!
//! 设备对象：`\\?\GLOBALROOT\Device\PawnIO`，以读写方式打开（需要管理员）。
//! 两个 IOCTL（`CTL_CODE` 编码：`DeviceType << 16 | Function << 2`）：
//!
//! ```text
//! DeviceType = 41394 = 0xA1B2
//! LoadBinary = 0xA1B20000 | (0x821 << 2) = 0xA1B22084   输入 = 模块 blob
//! Execute    = 0xA1B20000 | (0x841 << 2) = 0xA1B22104   输入 = 名字 + 参数
//! ```
//!
//! `Execute` 的缓冲区布局（**这一段最容易写错，所以有专门的测试**）：
//!
//! ```text
//! 输入：[ 32 字节函数名（NUL 填充）][ in[0] as u64 LE ][ in[1] ... ]
//! 输出：[ out[0] as u64 LE ][ out[1] ... ]
//! DeviceIoControl 返回的字节数 / 8 = 写进了几个 u64
//! ```
//!
//! 这一份常量与布局取自真机驱动（LibreHardwareMonitor 的 `PawnIo.cs`，MPL-2.0，
//! 只作规格参考）。它与 `PawnIOLib.h` 的 `pawnio_*` 导出是同一套东西的两层皮。

// 本模块要直接调 `CreateFileW` / `DeviceIoControl`，所以允许 `unsafe`。
// 每一个 `unsafe` 块上面都写了它为什么安全。
#![allow(unsafe_code)]

use super::error::PawnIoError;
use super::ffi::{PawnIoApi, PawnIoHandle};

/// 设备对象路径。
///
/// `\\?\GLOBALROOT\Device\...` 而不是 `\\.\PawnIO`：驱动注册的是前者，
/// 后者在没装符号链接时打不开。
pub const DEVICE_PATH: &str = r"\\?\GLOBALROOT\Device\PawnIO";

/// 函数名在输入缓冲里占多少字节。
pub const FN_NAME_LENGTH: usize = 32;

/// `CTL_CODE(0xA1B2, 0x821, METHOD_BUFFERED, FILE_ANY_ACCESS)`。
pub const IOCTL_LOAD_BINARY: u32 = 0xA1B2_2084;
/// `CTL_CODE(0xA1B2, 0x841, METHOD_BUFFERED, FILE_ANY_ACCESS)`。
pub const IOCTL_EXECUTE: u32 = 0xA1B2_2104;

/// 把一次 `Execute` 的输入缓冲拼出来。
///
/// 单独抽成函数是为了能在 Linux 上测 —— 布局写错会得到一个"能跑但结果全错"
/// 的后端，而真机上很难看出是布局错了还是寄存器错了。
#[must_use]
pub fn build_execute_input(name: &str, input: &[u64]) -> Vec<u8> {
    let mut buffer = vec![0u8; FN_NAME_LENGTH + input.len() * 8];
    // 名字按 ASCII 写进去，最多 31 字节，剩下用 NUL 填充（第 32 个字节必须是 NUL）。
    let bytes = name.as_bytes();
    let count = bytes.len().min(FN_NAME_LENGTH - 1);
    buffer[..count].copy_from_slice(&bytes[..count]);
    for (index, value) in input.iter().enumerate() {
        let offset = FN_NAME_LENGTH + index * 8;
        buffer[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }
    buffer
}

/// 把 `DeviceIoControl` 写回的字节解析成 `u64` 数组。
///
/// 末尾不足 8 字节的部分会被丢掉（驱动不该那么干，但宁可丢掉也不要 panic）。
#[must_use]
pub fn parse_execute_output(bytes: &[u8]) -> Vec<u64> {
    bytes
        .chunks_exact(8)
        .map(|chunk| u64::from_le_bytes(chunk.try_into().expect("chunks_exact(8)")))
        .collect()
}

/// 一次 `Execute` 的返回。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Executed {
    /// 驱动写回的 `u64`。
    pub values: Vec<u64>,
    /// 驱动声称写了多少字节（诊断用）。
    pub bytes_written: usize,
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;

    use windows_sys::Win32::Foundation::{
        CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;

    use crate::pawnio::error::PawnIoError;

    /// 一个打开的 PawnIO 设备句柄。
    ///
    /// 句柄存成 `isize` 而不是 `HANDLE`（裸指针）：裸指针不是 `Send`，
    /// 而后端需要能放进一个线程里。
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
            // SAFETY: 句柄来自 `CreateFileW`，且只在这里关一次。
            unsafe { CloseHandle(self.raw()) };
        }
    }

    fn wide(path: &str) -> Vec<u16> {
        path.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn open(path: &str) -> Result<Handle, PawnIoError> {
        let wide = wide(path);
        // SAFETY: 路径是 NUL 结尾的宽字符串；返回的句柄由 `Handle` 负责关闭。
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            let status = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            return Err(PawnIoError::from_status(status, &format!("打开 {path}")));
        }
        Ok(Handle { handle: handle as isize })
    }

    /// 发一个 IOCTL。
    pub fn ioctl(handle: &Handle, code: u32, input: &[u8], output: &mut [u8]) -> Result<usize, PawnIoError> {
        let mut written = 0u32;
        // SAFETY: 句柄有效；两个缓冲区由切片给出，指针与长度都有效且调用期间存活；
        // 没有传 OVERLAPPED，所以是同步调用。
        let ok = unsafe {
            DeviceIoControl(
                handle.raw(),
                code,
                input.as_ptr().cast::<c_void>(),
                input.len() as u32,
                output.as_mut_ptr().cast::<c_void>(),
                output.len() as u32,
                &mut written,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            let status = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            return Err(PawnIoError::from_status(status, &format!("IOCTL {code:#010X}")));
        }
        Ok(written as usize)
    }

    /// 这个平台上有没有 PawnIO 设备（不打开它）。
    #[must_use]
    pub fn is_available() -> bool {
        open(super::DEVICE_PATH).is_ok()
    }
}

/// 直接对设备对象说话的后端。
#[derive(Debug)]
pub struct DeviceApi {
    #[cfg(windows)]
    handle: imp::Handle,
    /// 打开的设备路径。
    path: String,
}

impl DeviceApi {
    /// 打开设备。**需要管理员权限。**
    pub fn open() -> Result<Self, PawnIoError> {
        #[cfg(windows)]
        {
            let handle = imp::open(DEVICE_PATH)?;
            return Ok(Self { handle, path: DEVICE_PATH.to_string() });
        }
        #[cfg(not(windows))]
        {
            Err(PawnIoError::LibraryUnavailable {
                path: DEVICE_PATH.to_string(),
                message: "这个平台没有 PawnIO 设备（Super I/O 只存在于 x86 主板上）".into(),
            })
        }
    }

    /// 设备路径（诊断用）。
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// 设备能不能打开（用于 `--backend auto` 的探测；会真的打开一次）。
    #[must_use]
    pub fn is_available() -> bool {
        #[cfg(windows)]
        {
            imp::is_available()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    #[cfg(windows)]
    fn ioctl(&self, code: u32, input: &[u8], output: &mut [u8]) -> Result<usize, PawnIoError> {
        imp::ioctl(&self.handle, code, input, output)
    }
}

impl PawnIoApi for DeviceApi {
    fn describe(&self) -> &str {
        &self.path
    }

    fn version(&self) -> Result<u32, PawnIoError> {
        // 设备对象没有版本号这一说 —— 那是 DLL 的接口。
        // 返回 0 让调用方知道"没这个信息"，而不是编一个。
        Ok(0)
    }

    fn open(&self) -> Result<PawnIoHandle, PawnIoError> {
        // 句柄在 `DeviceApi::open` 时就拿到了。这里返回一个非零值表示"已打开"：
        // `PawnIoApi` 的其余实现都用这个值当"句柄"，而设备后端只有一个句柄。
        Ok(1)
    }

    fn load(&self, _handle: PawnIoHandle, blob: &[u8]) -> Result<(), PawnIoError> {
        if blob.is_empty() {
            return Err(PawnIoError::Module("模块 blob 是空的".into()));
        }
        #[cfg(windows)]
        {
            // LoadBinary 没有输出缓冲：传一个空的。
            self.ioctl(IOCTL_LOAD_BINARY, blob, &mut [])?;
            Ok(())
        }
        #[cfg(not(windows))]
        {
            Err(PawnIoError::LibraryUnavailable {
                path: self.path.clone(),
                message: "这个平台没有 PawnIO 设备".into(),
            })
        }
    }

    fn execute(
        &self,
        _handle: PawnIoHandle,
        name: &str,
        input: &[u64],
        output: &mut [u64],
    ) -> Result<usize, PawnIoError> {
        if name.len() >= FN_NAME_LENGTH {
            return Err(PawnIoError::InvalidParameter(format!(
                "函数名太长（最多 {} 字节）：{name}",
                FN_NAME_LENGTH - 1
            )));
        }
        let request = build_execute_input(name, input);
        let mut raw = vec![0u8; output.len() * 8];
        #[cfg(windows)]
        {
            let written = self.ioctl(IOCTL_EXECUTE, &request, &mut raw)?;
            let values = parse_execute_output(&raw[..written.min(raw.len())]);
            let count = values.len().min(output.len());
            output[..count].copy_from_slice(&values[..count]);
            Ok(count)
        }
        #[cfg(not(windows))]
        {
            let _ = (&request, &mut raw);
            Err(PawnIoError::LibraryUnavailable {
                path: self.path.clone(),
                message: "这个平台没有 PawnIO 设备".into(),
            })
        }
    }

    fn close(&self, _handle: PawnIoHandle) {
        // 句柄由 `DeviceApi` 自己的 `Drop` 关闭。
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 输入缓冲的布局：32 字节名字 + u64 小端参数。
    #[test]
    fn the_execute_input_layout_matches_the_driver() {
        let buffer = build_execute_input("ioctl_superio_inb", &[0x20]);
        assert_eq!(buffer.len(), FN_NAME_LENGTH + 8);
        // 名字在开头，NUL 填充
        assert_eq!(&buffer[..17], b"ioctl_superio_inb");
        assert_eq!(buffer[17..FN_NAME_LENGTH], [0u8; 15]);
        // 参数在 32 字节之后，小端
        assert_eq!(&buffer[FN_NAME_LENGTH..], &[0x20, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn several_arguments_are_packed_in_order() {
        let buffer = build_execute_input("ioctl_pio_outb", &[0x0A00, 0xFF]);
        assert_eq!(buffer.len(), FN_NAME_LENGTH + 16);
        assert_eq!(
            u64::from_le_bytes(buffer[FN_NAME_LENGTH..FN_NAME_LENGTH + 8].try_into().unwrap()),
            0x0A00
        );
        assert_eq!(u64::from_le_bytes(buffer[FN_NAME_LENGTH + 8..].try_into().unwrap()), 0xFF);
    }

    #[test]
    fn no_arguments_is_just_the_name() {
        let buffer = build_execute_input("ioctl_find_bars", &[]);
        assert_eq!(buffer.len(), FN_NAME_LENGTH);
        assert_eq!(&buffer[..15], b"ioctl_find_bars");
        assert_eq!(buffer[15], 0, "名字之后必须是 NUL");
    }

    /// 名字最多 31 字节，第 32 个字节必须是 NUL。
    #[test]
    fn a_long_name_is_truncated_not_overflowed() {
        let long = "a".repeat(40);
        let buffer = build_execute_input(&long, &[1]);
        assert_eq!(buffer.len(), FN_NAME_LENGTH + 8);
        assert_eq!(buffer[FN_NAME_LENGTH - 1], 0, "第 32 个字节必须是 NUL");
    }

    #[test]
    fn the_output_is_parsed_as_little_endian_u64s() {
        assert_eq!(parse_execute_output(&[]), Vec::<u64>::new());
        assert_eq!(parse_execute_output(&[0xA5, 0, 0, 0, 0, 0, 0, 0]), vec![0xA5]);
        // 不足 8 字节的尾巴被丢掉，而不是 panic
        assert_eq!(parse_execute_output(&[1, 2, 3]), Vec::<u64>::new());
        assert_eq!(parse_execute_output(&[0, 0, 0, 0, 0, 0, 0, 0, 9]), vec![0]);
    }

    #[test]
    fn the_ioctl_codes_match_ctl_code_encoding() {
        // CTL_CODE(0xA1B2, Function, METHOD_BUFFERED, FILE_ANY_ACCESS)
        assert_eq!(IOCTL_LOAD_BINARY, 0xA1B2_0000 | (0x821 << 2));
        assert_eq!(IOCTL_EXECUTE, 0xA1B2_0000 | (0x841 << 2));
        assert_eq!(IOCTL_LOAD_BINARY, 0xA1B2_2084);
        assert_eq!(IOCTL_EXECUTE, 0xA1B2_2104);
    }

    #[test]
    fn the_device_path_is_the_one_the_driver_registers() {
        assert_eq!(DEVICE_PATH, r"\\?\GLOBALROOT\Device\PawnIO");
    }

    /// 这个平台上没有设备时必须是一个干净的、能降级的错误。
    #[test]
    fn opening_without_a_device_is_a_clean_error() {
        match DeviceApi::open() {
            Ok(api) => {
                // 在 Windows 上跑测试时可能真的打开了 —— 那也是我们要的结果
                assert!(!api.path().is_empty());
            }
            Err(error) => {
                assert!(
                    error.needs_user_action() || matches!(error, PawnIoError::Driver(_)),
                    "错误应当是可降级/可理解的：{error:?}"
                );
            }
        }
    }
}
