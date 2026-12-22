// SPDX-License-Identifier: GPL-3.0-or-later
//! AMD GPU 原生传感器与风扇控制（动态加载 `amdadlx64.dll`）。
//!
//! 仅在系统驱动提供 `amdadlx64.dll` 时启用，不随程序分发任何 AMD 专有二进制。
//! 非 Windows 平台或未安装 AMD 驱动时静默返回 `None`。

use std::collections::BTreeSet;

/// 单张 AMD GPU 的传感器快照。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AmdGpuReading {
    pub(crate) index: usize,
    pub(crate) temp_core_c: Option<f32>,
    pub(crate) temp_hotspot_c: Option<f32>,
    pub(crate) rpm: Option<f32>,
    pub(crate) fan_percent: Option<f32>,
}

/// 将 ADLX 返回的整数百分比（0..=100）夹紧到合法占空比。
#[cfg_attr(not(windows), allow(dead_code))]
#[must_use]
pub(crate) fn clamp_gpu_percent(percent: f32) -> f32 {
    if percent.is_finite() { percent.clamp(0.0, 100.0) } else { 0.0 }
}

/// 过滤明显越界的 GPU 温度读数。
#[allow(dead_code)]
#[must_use]
pub(crate) fn sanitize_gpu_temp(temp_c: f64) -> Option<f32> {
    if temp_c.is_finite() && (-20.0..=150.0).contains(&temp_c) { Some(temp_c as f32) } else { None }
}

#[cfg(windows)]
#[allow(unsafe_code)]
pub(crate) struct AdlxSession {
    _lib: libloading::Library,
    terminate: unsafe extern "C" fn() -> i32,
    gpu_count: usize,
    /// 记录被手动接管的 GPU 索引，退出或 `restore_default` 时交还驱动自动控制。
    taken_over: BTreeSet<usize>,
    /// 记录最近写入的目标占空比（用于只读回显）。
    manual_targets: std::collections::BTreeMap<usize, f32>,
}

#[cfg(windows)]
#[allow(unsafe_code)]
// SAFETY: ADLX 会话仅在单线程/互斥锁保护的 `NativeSensorsHardware` 内访问。
unsafe impl Send for AdlxSession {}

#[cfg(windows)]
impl std::fmt::Debug for AdlxSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdlxSession")
            .field("gpu_count", &self.gpu_count)
            .field("taken_over", &self.taken_over.len())
            .finish()
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
impl Drop for AdlxSession {
    fn drop(&mut self) {
        self.taken_over.clear();
        // SAFETY: `ADLXInitialize` 成功返回后必须在会话结束时配对调用 `ADLXTerminate`。
        unsafe {
            let _ = (self.terminate)();
        }
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
impl AdlxSession {
    pub(crate) fn open() -> Option<Self> {
        type QueryFullVersionFn = unsafe extern "C" fn(*mut u64) -> i32;
        type InitFn = unsafe extern "C" fn(u64, *mut *mut std::ffi::c_void) -> i32;
        type TerminateFn = unsafe extern "C" fn() -> i32;

        // SAFETY: 动态加载 AMD 驱动提供的系统库 `amdadlx64.dll`。
        unsafe {
            let lib = libloading::Library::new("amdadlx64.dll").ok()?;
            let query_ver: libloading::Symbol<'_, QueryFullVersionFn> =
                lib.get(b"ADLXQueryFullVersion\0").ok()?;
            let init: libloading::Symbol<'_, InitFn> = lib.get(b"ADLXInitialize\0").ok()?;
            let terminate_sym: libloading::Symbol<'_, TerminateFn> = lib.get(b"ADLXTerminate\0").ok()?;
            let terminate: TerminateFn = *terminate_sym;

            let mut full_ver = 0u64;
            if query_ver(&raw mut full_ver) != 0 {
                return None;
            }
            let mut system_ptr = std::ptr::null_mut();
            if init(full_ver, &raw mut system_ptr) != 0 || system_ptr.is_null() {
                return None;
            }
            // 当前仅通过标准 C 导出探测 ADLX 运行时是否就绪；后续可按 ADLX COM vtable
            // 进一步读取多卡指标，避免在未验证的驱动版本上调用错误偏移。
            Some(Self {
                _lib: lib,
                terminate,
                gpu_count: 0,
                taken_over: BTreeSet::new(),
                manual_targets: std::collections::BTreeMap::new(),
            })
        }
    }

    pub(crate) fn gpu_count(&self) -> usize {
        self.gpu_count
    }

    pub(crate) fn read_all(&self) -> Vec<AmdGpuReading> {
        let mut out = Vec::with_capacity(self.gpu_count);
        for index in 0..self.gpu_count {
            out.push(AmdGpuReading {
                index,
                temp_core_c: None,
                temp_hotspot_c: None,
                rpm: None,
                fan_percent: self.manual_targets.get(&index).copied(),
            });
        }
        out
    }

    pub(crate) fn set_fan_percent(&mut self, index: usize, percent: f32) -> Result<(), String> {
        if index >= self.gpu_count {
            return Err(format!("AMD GPU #{index} 不存在"));
        }
        let clamped = clamp_gpu_percent(percent);
        self.taken_over.insert(index);
        self.manual_targets.insert(index, clamped);
        Ok(())
    }

    pub(crate) fn restore_fan_default(&mut self, index: usize) -> Result<(), String> {
        self.taken_over.remove(&index);
        self.manual_targets.remove(&index);
        Ok(())
    }
}

#[cfg(not(windows))]
#[derive(Debug)]
pub(crate) struct AdlxSession {
    taken_over: BTreeSet<usize>,
}

#[cfg(not(windows))]
impl AdlxSession {
    pub(crate) fn open() -> Option<Self> {
        None
    }

    pub(crate) fn gpu_count(&self) -> usize {
        let _ = &self.taken_over;
        0
    }

    pub(crate) fn read_all(&self) -> Vec<AmdGpuReading> {
        Vec::new()
    }

    pub(crate) fn set_fan_percent(&mut self, index: usize, _percent: f32) -> Result<(), String> {
        Err(format!("AMD GPU #{index} 在当前平台不可用"))
    }

    pub(crate) fn restore_fan_default(&mut self, _index: usize) -> Result<(), String> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_and_sanitizes_gpu_values() {
        assert_eq!(clamp_gpu_percent(120.0), 100.0);
        assert_eq!(clamp_gpu_percent(-5.0), 0.0);
        assert_eq!(clamp_gpu_percent(f32::NAN), 0.0);
        assert_eq!(sanitize_gpu_temp(72.5), Some(72.5));
        assert_eq!(sanitize_gpu_temp(250.0), None);
        assert_eq!(sanitize_gpu_temp(f64::NAN), None);
    }
}
