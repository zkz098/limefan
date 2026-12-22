// SPDX-License-Identifier: GPL-3.0-or-later
//! 原生 CPU 温度读取器：通过 PawnIO 模块读取 Intel MSR 或 AMD Ryzen SMU 温度寄存器。
//!
//! # 模块查找策略
//!
//! `LpcIO.bin` 内嵌在 `limefan-backend-pawnio` 中，而 CPU 模块（`IntelMSR.bin` /
//! `AMDFamily17.bin` / `RyzenSMU.bin`）按以下顺序从磁盘发现，用户也可通过环境变量
//! `LIMEFAN_PAWNIO_MODULES_DIR` 指定模块目录：
//!
//! 1. `LIMEFAN_PAWNIO_MODULES_DIR`
//! 2. 当前可执行文件同级目录及 `modules/` 子目录
//! 3. `%ProgramFiles%\PawnIO\modules\` 与 `%ProgramData%\PawnIO\modules\`
//!
//! 全部读取逻辑都通过 [`PawnIoApi`] 抽象完成，因此在 Linux 上也能用测试实现
//! 对 Intel MSR 和 AMD SMN 两条路径做完整单元测试。

use std::path::{Path, PathBuf};

use limefan_backend_pawnio::pawnio::{DeviceApi, LibloadingApi, PawnIoApi, PawnIoDevice};
use limefan_core::{SensorId, SensorKind};
use limefan_engine::SensorInfo;

use crate::cpu_decode::{decode_amd_tctl, decode_intel_temp};

/// 覆盖 PawnIO 模块搜索目录的环境变量。
pub const MODULES_DIR_ENV: &str = "LIMEFAN_PAWNIO_MODULES_DIR";

const MSR_TEMPERATURE_TARGET: u64 = 0x1A2;
const IA32_THERM_STATUS: u64 = 0x19C;
const IA32_PACKAGE_THERM_STATUS: u64 = 0x1B1;
const AMD_THM_TCON_CUR_TMP_SMN: u64 = 0x0005_9800;

/// 已探测到的 CPU 温度读取方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuVendor {
    Intel,
    Amd,
}

/// 通过 PawnIO 读取 CPU 温度的会话。
#[derive(Debug)]
pub struct CpuTempReader {
    vendor: CpuVendor,
    device: PawnIoDevice,
    tjmax_msr: u64,
    use_package_msr: bool,
}

/// CPU 温度采样结果。
#[derive(Debug, Clone, PartialEq)]
pub struct CpuReading {
    pub id: SensorId,
    pub temp_c: Option<f32>,
}

fn open_system_api() -> Result<Box<dyn PawnIoApi>, String> {
    match DeviceApi::open() {
        Ok(dev) => Ok(Box::new(dev)),
        Err(dev_err) => match LibloadingApi::load(None) {
            Ok(lib) => Ok(Box::new(lib)),
            Err(_) => Err(dev_err.to_string()),
        },
    }
}

impl CpuTempReader {
    /// 尝试在真实系统上打开 PawnIO 并加载对应 CPU 温度模块。
    ///
    /// 返回 `(Option<Self>, Vec<String>)`：无法打开时不作为致命错误，而是返回可操作的提示。
    #[must_use]
    pub fn open_system() -> (Option<Self>, Vec<String>) {
        let mut warnings = Vec::new();
        let dirs = module_search_dirs();

        if let Some((name, blob)) = load_first_module(&dirs, &["AMDFamily17.bin", "RyzenSMU.bin"]) {
            match open_system_api().and_then(|api| Self::open_amd_with_api(api, &name, &blob)) {
                Ok(reader) => return (Some(reader), warnings),
                Err(err) => warnings.push(format!("AMD Ryzen SMU 模块初始化失败：{err}")),
            }
        }
        if let Some((name, blob)) = load_first_module(&dirs, &["IntelMSR.bin"]) {
            match open_system_api().and_then(|api| Self::open_intel_with_api(api, &name, &blob)) {
                Ok(reader) => return (Some(reader), warnings),
                Err(err) => warnings.push(format!("Intel MSR 模块初始化失败：{err}")),
            }
        }

        if warnings.is_empty() {
            warnings.push(
                "原生 CPU 温度未启用：未找到 IntelMSR.bin 或 AMDFamily17.bin（可设置 LIMEFAN_PAWNIO_MODULES_DIR）"
                    .to_string(),
            );
        }
        (None, warnings)
    }

    /// 用指定的 [`PawnIoApi`] 与 `IntelMSR` 字节码构造 Intel CPU 温度读取器（便于单测）。
    pub fn open_intel_with_api(
        api: Box<dyn PawnIoApi>,
        module_name: &str,
        module_blob: &[u8],
    ) -> Result<Self, String> {
        let mut device = PawnIoDevice::open(api).map_err(|e| e.to_string())?;
        device.load_module(module_name, module_blob).map_err(|e| e.to_string())?;
        let tjmax_msr = read_msr(&device, MSR_TEMPERATURE_TARGET)?;
        // 优先探测 Package 温度寄存器，若不可用则回退到单核热状态寄存器。
        let use_package_msr = read_msr(&device, IA32_PACKAGE_THERM_STATUS)
            .ok()
            .and_then(|v| decode_intel_temp(tjmax_msr, v))
            .is_some();
        Ok(Self { vendor: CpuVendor::Intel, device, tjmax_msr, use_package_msr })
    }

    /// 用指定的 [`PawnIoApi`] 与 `AMDFamily17` / `RyzenSMU` 字节码构造 AMD CPU 温度读取器。
    pub fn open_amd_with_api(
        api: Box<dyn PawnIoApi>,
        module_name: &str,
        module_blob: &[u8],
    ) -> Result<Self, String> {
        let mut device = PawnIoDevice::open(api).map_err(|e| e.to_string())?;
        device.load_module(module_name, module_blob).map_err(|e| e.to_string())?;
        // 探测一次 SMN 温度寄存器，确认模块与 CPU 匹配。
        let _ = read_amd_smn(&device, AMD_THM_TCON_CUR_TMP_SMN)?;
        Ok(Self { vendor: CpuVendor::Amd, device, tjmax_msr: 0, use_package_msr: false })
    }

    #[must_use]
    pub const fn vendor(&self) -> CpuVendor {
        self.vendor
    }

    /// 暴露给引擎的传感器清单。
    #[must_use]
    pub fn sensors(&self) -> Vec<SensorInfo> {
        match self.vendor {
            CpuVendor::Intel => vec![SensorInfo {
                id: "/intelcpu/0/temperature/0".into(),
                name: "Intel CPU Package".into(),
                origin: "PawnIO IntelMSR".into(),
                kind: SensorKind::Temperature,
            }],
            CpuVendor::Amd => vec![SensorInfo {
                id: "/amdcpu/0/temperature/0".into(),
                name: "AMD CPU (Tctl/Tdie)".into(),
                origin: "PawnIO RyzenSMU".into(),
                kind: SensorKind::Temperature,
            }],
        }
    }

    /// 采样一次 CPU 温度。
    #[must_use]
    pub fn read(&self) -> Vec<CpuReading> {
        match self.vendor {
            CpuVendor::Intel => {
                let msr = if self.use_package_msr { IA32_PACKAGE_THERM_STATUS } else { IA32_THERM_STATUS };
                let temp_c =
                    read_msr(&self.device, msr).ok().and_then(|raw| decode_intel_temp(self.tjmax_msr, raw));
                vec![CpuReading { id: "/intelcpu/0/temperature/0".into(), temp_c }]
            }
            CpuVendor::Amd => {
                let temp_c = read_amd_smn(&self.device, AMD_THM_TCON_CUR_TMP_SMN)
                    .ok()
                    .map(|raw| decode_amd_tctl(raw, 0.0))
                    .filter(|t| t.is_finite() && *t > -20.0 && *t < 150.0);
                vec![CpuReading { id: "/amdcpu/0/temperature/0".into(), temp_c }]
            }
        }
    }
}

fn read_msr(device: &PawnIoDevice, msr: u64) -> Result<u64, String> {
    device.execute_read("ioctl_read_msr", &[msr]).map_err(|e| e.to_string())
}

fn read_amd_smn(device: &PawnIoDevice, address: u64) -> Result<u32, String> {
    let val = device
        .execute_read("ioctl_read_smn", &[address])
        .or_else(|_| device.execute_read("ioctl_smn_read", &[address]))
        .map_err(|e| e.to_string())?;
    Ok(val as u32)
}

/// 候选模块搜索目录。
#[must_use]
pub fn module_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(configured) = std::env::var_os(MODULES_DIR_ENV) {
        dirs.push(PathBuf::from(configured));
    }
    if let Some(exe_dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) {
        dirs.push(exe_dir.join("modules"));
        dirs.push(exe_dir);
    }
    for env_key in ["ProgramFiles", "ProgramW6432", "ProgramData"] {
        if let Some(root) = std::env::var_os(env_key) {
            dirs.push(PathBuf::from(root).join("PawnIO").join("modules"));
        }
    }
    dirs.dedup();
    dirs
}

fn load_first_module(dirs: &[PathBuf], filenames: &[&str]) -> Option<(String, Vec<u8>)> {
    for dir in dirs {
        for filename in filenames {
            let path = dir.join(filename);
            if let Ok(bytes) = std::fs::read(&path)
                && !bytes.is_empty()
            {
                return Some(((*filename).to_string(), bytes));
            }
        }
    }
    None
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::BTreeMap;

    use limefan_backend_pawnio::pawnio::{PawnIoApi, PawnIoError, PawnIoHandle};

    #[derive(Debug, Default)]
    pub(crate) struct MapPawnIo {
        pub(crate) replies: BTreeMap<(String, u64), u64>,
    }

    impl PawnIoApi for MapPawnIo {
        fn version(&self) -> Result<u32, PawnIoError> {
            Ok(0x0002_0200)
        }

        fn open(&self) -> Result<PawnIoHandle, PawnIoError> {
            Ok(1)
        }

        fn load(&self, _handle: PawnIoHandle, _blob: &[u8]) -> Result<(), PawnIoError> {
            Ok(())
        }

        fn execute(
            &self,
            _handle: PawnIoHandle,
            name: &str,
            input: &[u64],
            output: &mut [u64],
        ) -> Result<usize, PawnIoError> {
            let key = (name.to_string(), input.first().copied().unwrap_or(0));
            if let Some(&val) = self.replies.get(&key)
                && let Some(slot) = output.first_mut()
            {
                *slot = val;
                return Ok(1);
            }
            Err(PawnIoError::Protocol(format!("unexpected call {name}({input:?})")))
        }

        fn close(&self, _handle: PawnIoHandle) {}
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::MapPawnIo;
    use super::*;

    #[test]
    fn intel_msr_reader_decodes_package_temperature() {
        let mut fake = MapPawnIo::default();
        fake.replies.insert(("ioctl_read_msr".into(), MSR_TEMPERATURE_TARGET), 100u64 << 16);
        fake.replies
            .insert(("ioctl_read_msr".into(), IA32_PACKAGE_THERM_STATUS), (1u64 << 31) | (38u64 << 16));

        let reader =
            CpuTempReader::open_intel_with_api(Box::new(fake), "IntelMSR", &[0x00, 0x02, 0x00, 0x00])
                .unwrap();
        assert_eq!(reader.vendor(), CpuVendor::Intel);
        assert_eq!(reader.sensors().len(), 1);
        assert_eq!(reader.sensors()[0].id, "/intelcpu/0/temperature/0");

        let readings = reader.read();
        assert_eq!(readings.len(), 1);
        assert_eq!(readings[0].temp_c, Some(62.0));
    }

    #[test]
    fn amd_smn_reader_decodes_tctl_temperature() {
        let mut fake = MapPawnIo::default();
        // 58.5 °C = 468 * 0.125
        fake.replies.insert(("ioctl_read_smn".into(), AMD_THM_TCON_CUR_TMP_SMN), 468u64 << 21);

        let reader =
            CpuTempReader::open_amd_with_api(Box::new(fake), "AMDFamily17", &[0x00, 0x02, 0x00, 0x00])
                .unwrap();
        assert_eq!(reader.vendor(), CpuVendor::Amd);
        assert_eq!(reader.sensors()[0].id, "/amdcpu/0/temperature/0");

        let readings = reader.read();
        assert_eq!(readings.len(), 1);
        assert!((readings[0].temp_c.unwrap() - 58.5).abs() < 0.01);
    }
}
