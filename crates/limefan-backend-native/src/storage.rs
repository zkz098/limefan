// SPDX-License-Identifier: GPL-3.0-or-later
//! Windows Storage API (`IOCTL_STORAGE_QUERY_PROPERTY`) 硬盘温度直读。

/// 解析 `STORAGE_TEMPERATURE_DATA_DESCRIPTOR` 缓冲区中的首条有效摄氏度读数。
///
/// 布局（Windows `winioctl.h`）：
/// - `Version` (u32 @ 0)
/// - `Size` (u32 @ 4)
/// - `CriticalTemperature` (i16 @ 8)
/// - `WarningTemperature` (i16 @ 10)
/// - `InfoCount` (u16 @ 12)
/// - `Reserved0` ([u8; 2] @ 14)
/// - `Reserved1` ([u32; 2] @ 16)
/// - `TemperatureInfo[0]` (@ 24):
///   - `Index` (u16 @ +0)
///   - `Temperature` (i16 @ +2)
///   - `OverThreshold` (i16 @ +4)
///   - `UnderThreshold` (i16 @ +6)
#[must_use]
pub fn parse_storage_temperature_descriptor(buf: &[u8]) -> Option<f32> {
    if buf.len() < 32 {
        return None;
    }
    let info_count = u16::from_le_bytes([buf[12], buf[13]]);
    if info_count == 0 {
        return None;
    }
    let temp_c = i16::from_le_bytes([buf[26], buf[27]]);
    if temp_c <= -100 || temp_c >= 200 {
        return None;
    }
    Some(f32::from(temp_c))
}

#[cfg(windows)]
pub(crate) fn probe_drives() -> Vec<u32> {
    let mut found = Vec::new();
    for idx in 0..16u32 {
        if read_drive_temp(idx).is_some() {
            found.push(idx);
        }
    }
    found
}

#[cfg(not(windows))]
pub(crate) fn probe_drives() -> Vec<u32> {
    Vec::new()
}

#[cfg(windows)]
#[allow(unsafe_code)]
pub(crate) fn read_drive_temp(drive_index: u32) -> Option<f32> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{
        IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery, STORAGE_PROPERTY_QUERY,
    };

    const STORAGE_DEVICE_TEMPERATURE_PROPERTY: i32 = 50;

    let wide: Vec<u16> = format!("\\\\.\\PhysicalDrive{drive_index}\0").encode_utf16().collect();
    // SAFETY: 调用标准 Win32 `CreateFileW` 与 `DeviceIoControl` 查询只读温度属性。
    unsafe {
        let handle = CreateFileW(
            wide.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        );
        if handle == INVALID_HANDLE_VALUE {
            return None;
        }
        let query = STORAGE_PROPERTY_QUERY {
            PropertyId: STORAGE_DEVICE_TEMPERATURE_PROPERTY,
            QueryType: PropertyStandardQuery,
            AdditionalParameters: [0],
        };
        let mut out = [0u8; 256];
        let mut returned = 0u32;
        let ok = DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            (&raw const query).cast(),
            std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            out.as_mut_ptr().cast(),
            out.len() as u32,
            &raw mut returned,
            std::ptr::null_mut(),
        );
        CloseHandle(handle);
        if ok == 0 {
            return None;
        }
        parse_storage_temperature_descriptor(&out[..returned as usize])
    }
}

#[cfg(not(windows))]
pub(crate) fn read_drive_temp(_drive_index: u32) -> Option<f32> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_storage_temperature_descriptor_bytes() {
        let mut buf = [0u8; 40];
        buf[12..14].copy_from_slice(&1u16.to_le_bytes()); // InfoCount = 1
        buf[26..28].copy_from_slice(&42i16.to_le_bytes()); // Temperature = 42 °C
        assert_eq!(parse_storage_temperature_descriptor(&buf), Some(42.0));

        buf[12..14].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(parse_storage_temperature_descriptor(&buf), None);
    }
}
