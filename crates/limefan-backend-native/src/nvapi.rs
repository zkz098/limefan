// SPDX-License-Identifier: GPL-3.0-or-later
//! 动态加载 `nvapi64.dll` 读取 NVIDIA GPU 温度与风扇转速。

#[derive(Debug, Clone)]
pub(crate) struct NvGpuReading {
    pub(crate) index: usize,
    pub(crate) temp_c: Option<f32>,
    pub(crate) rpm: Option<f32>,
}

#[cfg(windows)]
#[allow(unsafe_code)]
pub(crate) struct NvapiSession {
    _lib: libloading::Library,
    handles: Vec<*mut std::ffi::c_void>,
    get_thermal: unsafe extern "C" fn(*mut std::ffi::c_void, u32, *mut NvThermalSettings) -> i32,
    get_tach: unsafe extern "C" fn(*mut std::ffi::c_void, *mut u32) -> i32,
}

#[cfg(windows)]
#[allow(unsafe_code)]
// SAFETY: NVAPI 物理 GPU 句柄仅在同一线程/互斥锁保护的 Hardware 实例内使用。
unsafe impl Send for NvapiSession {}

#[cfg(windows)]
impl std::fmt::Debug for NvapiSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NvapiSession").field("gpus", &self.handles.len()).finish()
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
            Some(Self {
                _lib: lib,
                handles: raw_handles[..count as usize].to_vec(),
                get_thermal: std::mem::transmute(therm_ptr),
                get_tach: std::mem::transmute(tach_ptr),
            })
        }
    }

    pub(crate) fn read_all(&self) -> Vec<NvGpuReading> {
        let mut out = Vec::with_capacity(self.handles.len());
        let version = (std::mem::size_of::<NvThermalSettings>() as u32) | (2 << 16);
        for (index, &handle) in self.handles.iter().enumerate() {
            // SAFETY: 传入有效 GPU 句柄与已设置版本头的 `NvThermalSettings`。
            let temp_c = unsafe {
                let mut settings: NvThermalSettings = std::mem::zeroed();
                settings.version = version;
                if (self.get_thermal)(handle, 15, &raw mut settings) == 0 && settings.count > 0 {
                    Some(settings.sensors[0].current_temp as f32)
                } else {
                    None
                }
            };
            // SAFETY: 传入有效 GPU 句柄与输出 `u32` 指针。
            let rpm = unsafe {
                let mut value = 0u32;
                if (self.get_tach)(handle, &raw mut value) == 0 { Some(value as f32) } else { None }
            };
            out.push(NvGpuReading { index, temp_c, rpm });
        }
        out
    }
}

#[cfg(not(windows))]
#[derive(Debug)]
pub(crate) struct NvapiSession;

#[cfg(not(windows))]
impl NvapiSession {
    pub(crate) fn open() -> Option<Self> {
        None
    }

    pub(crate) fn read_all(&self) -> Vec<NvGpuReading> {
        Vec::new()
    }
}
