// SPDX-License-Identifier: GPL-3.0-or-later
//! 动态加载 `nvapi64.dll` 读取 NVIDIA GPU 温度（核心 / 热点 / 显存结温）、风扇转速与占空比，
//! 并支持风扇 PWM 控制与交还显卡 VBIOS 自动/0-RPM 控制。

use std::collections::BTreeSet;

/// 单张 NVIDIA GPU 的传感器读数。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NvGpuReading {
    pub(crate) index: usize,
    pub(crate) temp_core_c: Option<f32>,
    pub(crate) temp_hotspot_c: Option<f32>,
    pub(crate) temp_memory_c: Option<f32>,
    pub(crate) rpm: Option<f32>,
    pub(crate) fan_percent: Option<f32>,
}

/// 将外部传入的占空比夹紧到 `0..=100` 整数。
#[cfg_attr(not(windows), allow(dead_code))]
#[must_use]
pub(crate) fn clamp_nvapi_percent(percent: f32) -> u32 {
    if percent.is_finite() { percent.clamp(0.0, 100.0).round() as u32 } else { 0 }
}

/// 解析 `NvAPI_GPU_ThermalGetSensors` 返回的 1/256 °C 固定点数。
#[cfg_attr(not(windows), allow(dead_code))]
#[must_use]
pub(crate) fn decode_fixed_temp_256(raw: i32) -> Option<f32> {
    if raw == 0 {
        return None;
    }
    let temp = raw as f32 / 256.0;
    if temp.is_finite() && (-20.0..=150.0).contains(&temp) { Some(temp) } else { None }
}

#[cfg(windows)]
#[allow(unsafe_code)]
pub(crate) struct NvapiSession {
    _lib: libloading::Library,
    handles: Vec<*mut std::ffi::c_void>,
    get_thermal: unsafe extern "C" fn(*mut std::ffi::c_void, u32, *mut NvThermalSettings) -> i32,
    get_thermal_sensors: Option<unsafe extern "C" fn(*mut std::ffi::c_void, *mut NvThermalSensorsV2) -> i32>,
    get_tach: unsafe extern "C" fn(*mut std::ffi::c_void, *mut u32) -> i32,
    get_fan_status: Option<unsafe extern "C" fn(*mut std::ffi::c_void, *mut NvFanCoolersStatusV1) -> i32>,
    set_fan_control: Option<unsafe extern "C" fn(*mut std::ffi::c_void, *mut NvFanCoolersControlV1) -> i32>,
    set_cooler_levels: Option<unsafe extern "C" fn(*mut std::ffi::c_void, u32, *mut NvCoolerLevelsV1) -> i32>,
    taken_over: BTreeSet<usize>,
}

#[cfg(windows)]
#[allow(unsafe_code)]
// SAFETY: NVAPI 物理 GPU 句柄仅在同一线程/互斥锁保护的 Hardware 实例内使用。
unsafe impl Send for NvapiSession {}

#[cfg(windows)]
impl std::fmt::Debug for NvapiSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NvapiSession")
            .field("gpus", &self.handles.len())
            .field("supports_control", &(self.set_fan_control.is_some() || self.set_cooler_levels.is_some()))
            .finish()
    }
}

#[cfg(windows)]
impl Drop for NvapiSession {
    fn drop(&mut self) {
        let indices: Vec<usize> = self.taken_over.iter().copied().collect();
        for idx in indices {
            let _ = self.restore_fan_default(idx);
        }
    }
}

#[cfg(windows)]
#[repr(C)]
#[derive(Clone, Copy)]
struct NvThermalSensor {
    controller: i32,
    default_min_temp: i32,
    default_max_temp: i32,
    current_temp: i32,
    target: i32,
}

#[cfg(windows)]
#[repr(C)]
struct NvThermalSettings {
    version: u32,
    count: u32,
    sensors: [NvThermalSensor; 3],
}

#[cfg(windows)]
#[repr(C)]
struct NvThermalSensorsV2 {
    version: u32,
    mask: u32,
    reserved: [i32; 8],
    temperatures: [i32; 32],
}

#[cfg(windows)]
#[repr(C)]
#[derive(Clone, Copy)]
struct NvFanCoolerStatusItem {
    cooler_id: u32,
    current_rpm: u32,
    current_min_level: u32,
    current_max_level: u32,
    current_level: u32,
    reserved: [u32; 8],
}

#[cfg(windows)]
#[repr(C)]
struct NvFanCoolersStatusV1 {
    version: u32,
    count: u32,
    reserved: [u32; 8],
    items: [NvFanCoolerStatusItem; 32],
}

#[cfg(windows)]
#[repr(C)]
#[derive(Clone, Copy)]
struct NvFanCoolerControlItem {
    cooler_id: u32,
    level: u32,
    control_mode: u32,
    reserved: [u32; 8],
}

#[cfg(windows)]
#[repr(C)]
struct NvFanCoolersControlV1 {
    version: u32,
    reserved: u32,
    count: u32,
    reserved2: [u32; 8],
    items: [NvFanCoolerControlItem; 32],
}

#[cfg(windows)]
#[repr(C)]
#[derive(Clone, Copy)]
struct NvCoolerLevelItem {
    level: u32,
    policy: u32,
}

#[cfg(windows)]
#[repr(C)]
struct NvCoolerLevelsV1 {
    version: u32,
    levels: [NvCoolerLevelItem; 3],
}

#[cfg(windows)]
#[allow(unsafe_code)]
impl NvapiSession {
    pub(crate) fn open() -> Option<Self> {
        type QueryInterfaceFn = unsafe extern "C" fn(u32) -> *const std::ffi::c_void;
        type InitFn = unsafe extern "C" fn() -> i32;
        type EnumGpusFn = unsafe extern "C" fn(*mut *mut std::ffi::c_void, *mut u32) -> i32;

        // SAFETY: 动态加载系统 `nvapi64.dll` 并通过公开 QueryInterface ID 获取函数指针。
        unsafe {
            let lib = libloading::Library::new("nvapi64.dll").ok()?;
            let query: libloading::Symbol<'_, QueryInterfaceFn> = lib.get(b"nvapi_QueryInterface\0").ok()?;
            let init_ptr = query(0x0150_E828);
            let enum_ptr = query(0xE5AC_921F);
            let therm_ptr = query(0xE364_0A56);
            let tach_ptr = query(0x5F60_8315);
            if init_ptr.is_null() || enum_ptr.is_null() || therm_ptr.is_null() || tach_ptr.is_null() {
                return None;
            }
            let init: InitFn = std::mem::transmute(init_ptr);
            if init() != 0 {
                return None;
            }
            let enum_gpus: EnumGpusFn = std::mem::transmute(enum_ptr);
            let mut raw_handles = [std::ptr::null_mut(); 64];
            let mut count = 0u32;
            if enum_gpus(raw_handles.as_mut_ptr(), &raw mut count) != 0 || count == 0 {
                return None;
            }
            let thermal_sensors_ptr = query(0x65FE_3AAD);
            let fan_status_ptr = query(0x35AE_D5E8);
            let fan_control_ptr = query(0xA589_71A5);
            let cooler_levels_ptr = query(0x891F_A0AE);

            Some(Self {
                _lib: lib,
                handles: raw_handles[..count as usize].to_vec(),
                get_thermal: std::mem::transmute(therm_ptr),
                get_thermal_sensors: (!thermal_sensors_ptr.is_null())
                    .then(|| std::mem::transmute(thermal_sensors_ptr)),
                get_tach: std::mem::transmute(tach_ptr),
                get_fan_status: (!fan_status_ptr.is_null()).then(|| std::mem::transmute(fan_status_ptr)),
                set_fan_control: (!fan_control_ptr.is_null()).then(|| std::mem::transmute(fan_control_ptr)),
                set_cooler_levels: (!cooler_levels_ptr.is_null())
                    .then(|| std::mem::transmute(cooler_levels_ptr)),
                taken_over: BTreeSet::new(),
            })
        }
    }

    pub(crate) fn gpu_count(&self) -> usize {
        self.handles.len()
    }

    pub(crate) fn supports_control(&self) -> bool {
        self.set_fan_control.is_some() || self.set_cooler_levels.is_some()
    }

    pub(crate) fn read_all(&self) -> Vec<NvGpuReading> {
        self.handles.iter().enumerate().map(|(index, &handle)| self.read_gpu(index, handle)).collect()
    }

    fn read_gpu(&self, index: usize, handle: *mut std::ffi::c_void) -> NvGpuReading {
        let thermal_ver = (std::mem::size_of::<NvThermalSettings>() as u32) | (2 << 16);
        // SAFETY: 传入有效 GPU 句柄与已设置版本头的 `NvThermalSettings`。
        let temp_core_c = unsafe {
            let mut settings: NvThermalSettings = std::mem::zeroed();
            settings.version = thermal_ver;
            if (self.get_thermal)(handle, 15, &raw mut settings) == 0 && settings.count > 0 {
                Some(settings.sensors[0].current_temp as f32)
            } else {
                None
            }
        };

        let (temp_hotspot_c, temp_memory_c) = self.read_extended_temps(handle);
        let (rpm, fan_percent) = self.read_fan_status(handle);

        NvGpuReading { index, temp_core_c, temp_hotspot_c, temp_memory_c, rpm, fan_percent }
    }

    fn read_extended_temps(&self, handle: *mut std::ffi::c_void) -> (Option<f32>, Option<f32>) {
        let Some(get_sensors) = self.get_thermal_sensors else {
            return (None, None);
        };
        let sensors_ver = (std::mem::size_of::<NvThermalSensorsV2>() as u32) | (2 << 16);
        // SAFETY: 传入有效 GPU 句柄与 V2 版本头结构。
        unsafe {
            let mut raw: NvThermalSensorsV2 = std::mem::zeroed();
            raw.version = sensors_ver;
            raw.mask = 0xFFFF;
            if get_sensors(handle, &raw mut raw) == 0 {
                (decode_fixed_temp_256(raw.temperatures[1]), decode_fixed_temp_256(raw.temperatures[9]))
            } else {
                (None, None)
            }
        }
    }

    fn read_fan_status(&self, handle: *mut std::ffi::c_void) -> (Option<f32>, Option<f32>) {
        // SAFETY: 传入有效 GPU 句柄与输出 `u32` 指针。
        let mut rpm = unsafe {
            let mut value = 0u32;
            if (self.get_tach)(handle, &raw mut value) == 0 { Some(value as f32) } else { None }
        };

        let Some(get_status) = self.get_fan_status else {
            return (rpm, None);
        };
        let status_ver = (std::mem::size_of::<NvFanCoolersStatusV1>() as u32) | (1 << 16);
        // SAFETY: 传入有效 GPU 句柄与 V1 状态结构。
        let fan_percent = unsafe {
            let mut status: NvFanCoolersStatusV1 = std::mem::zeroed();
            status.version = status_ver;
            if get_status(handle, &raw mut status) == 0 && status.count > 0 {
                if rpm.is_none() {
                    rpm = Some(status.items[0].current_rpm as f32);
                }
                Some(status.items[0].current_level as f32)
            } else {
                None
            }
        };
        (rpm, fan_percent)
    }

    /// 设置指定 NVIDIA GPU 风扇占空比（0..=100%）。
    pub(crate) fn set_fan_percent(&mut self, index: usize, percent: f32) -> Result<(), String> {
        let &handle = self.handles.get(index).ok_or_else(|| format!("NVIDIA GPU #{index} 不存在"))?;
        let level = clamp_nvapi_percent(percent);

        if let Some(set_ctrl) = self.set_fan_control {
            // SAFETY: 构造 V1 `NvFanCoolersControlV1`，控制模式 `1` = 手动占空比。
            let status = unsafe {
                let mut ctrl: NvFanCoolersControlV1 = std::mem::zeroed();
                ctrl.version = (std::mem::size_of::<NvFanCoolersControlV1>() as u32) | (1 << 16);
                ctrl.count = 1;
                ctrl.items[0] =
                    NvFanCoolerControlItem { cooler_id: 1, level, control_mode: 1, reserved: [0; 8] };
                set_ctrl(handle, &raw mut ctrl)
            };
            if status == 0 {
                self.taken_over.insert(index);
                return Ok(());
            }
        }

        if let Some(set_levels) = self.set_cooler_levels {
            // SAFETY: 回退到旧版 `NvAPI_GPU_SetCoolerLevels`，policy `1` = manual。
            let status = unsafe {
                let mut levels: NvCoolerLevelsV1 = std::mem::zeroed();
                levels.version = (std::mem::size_of::<NvCoolerLevelsV1>() as u32) | (1 << 16);
                levels.levels[0] = NvCoolerLevelItem { level, policy: 1 };
                set_levels(handle, 0, &raw mut levels)
            };
            if status == 0 {
                self.taken_over.insert(index);
                return Ok(());
            }
            return Err(format!("NVAPI 写入 GPU #{index} 风扇失败（状态码 {status}）"));
        }

        Err(format!("NVAPI 驱动未导出 GPU #{index} 风扇控制接口"))
    }

    /// 将指定 NVIDIA GPU 风扇交还显卡 VBIOS 自动控制（含 0-RPM 启停）。
    pub(crate) fn restore_fan_default(&mut self, index: usize) -> Result<(), String> {
        let Some(&handle) = self.handles.get(index) else {
            return Ok(());
        };

        if let Some(set_ctrl) = self.set_fan_control {
            // SAFETY: `control_mode = 0` 表示交还显卡自动/0-RPM 策略。
            let status = unsafe {
                let mut ctrl: NvFanCoolersControlV1 = std::mem::zeroed();
                ctrl.version = (std::mem::size_of::<NvFanCoolersControlV1>() as u32) | (1 << 16);
                ctrl.count = 1;
                ctrl.items[0] =
                    NvFanCoolerControlItem { cooler_id: 1, level: 0, control_mode: 0, reserved: [0; 8] };
                set_ctrl(handle, &raw mut ctrl)
            };
            if status == 0 {
                self.taken_over.remove(&index);
                return Ok(());
            }
        }

        if let Some(set_levels) = self.set_cooler_levels {
            // SAFETY: `policy = 32` (`NVAPI_COOLER_POLICY_DEFAULT`) 交还 VBIOS 默认策略。
            let status = unsafe {
                let mut levels: NvCoolerLevelsV1 = std::mem::zeroed();
                levels.version = (std::mem::size_of::<NvCoolerLevelsV1>() as u32) | (1 << 16);
                levels.levels[0] = NvCoolerLevelItem { level: 0, policy: 32 };
                set_levels(handle, 0, &raw mut levels)
            };
            if status == 0 {
                self.taken_over.remove(&index);
                return Ok(());
            }
        }

        self.taken_over.remove(&index);
        Ok(())
    }
}

#[cfg(not(windows))]
#[derive(Debug)]
pub(crate) struct NvapiSession {
    taken_over: BTreeSet<usize>,
}

#[cfg(not(windows))]
impl NvapiSession {
    pub(crate) fn open() -> Option<Self> {
        None
    }

    pub(crate) fn gpu_count(&self) -> usize {
        let _ = &self.taken_over;
        0
    }

    pub(crate) fn supports_control(&self) -> bool {
        false
    }

    pub(crate) fn read_all(&self) -> Vec<NvGpuReading> {
        Vec::new()
    }

    pub(crate) fn set_fan_percent(&mut self, index: usize, _percent: f32) -> Result<(), String> {
        Err(format!("NVIDIA GPU #{index} 在当前平台不可用"))
    }

    pub(crate) fn restore_fan_default(&mut self, _index: usize) -> Result<(), String> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_nvapi_fixed_temps_and_clamps_percent() {
        assert_eq!(clamp_nvapi_percent(72.6), 73);
        assert_eq!(clamp_nvapi_percent(-10.0), 0);
        assert_eq!(clamp_nvapi_percent(150.0), 100);
        assert_eq!(decode_fixed_temp_256(0), None);
        assert!((decode_fixed_temp_256(78 * 256 + 128).unwrap() - 78.5).abs() < 0.01);
        assert_eq!(decode_fixed_temp_256(300 * 256), None);
    }
}
