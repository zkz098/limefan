// SPDX-License-Identifier: GPL-3.0-or-later
//! 原生传感器与显卡风扇后端：
//! - CPU 温度（PawnIO Intel MSR / AMD Ryzen SMU）
//! - 硬盘温度（Windows Storage API）
//! - NVIDIA GPU（NVAPI 核心/热点/显存结温 + 转速 + PWM 风扇控制与 0-RPM 交还）
//! - AMD GPU（ADLX 核心/热点温度 + 转速 + PWM 控制接口）

#![warn(missing_debug_implementations, rust_2018_idioms)]

pub mod adlx;
pub mod cpu;
pub mod cpu_decode;
pub mod nvapi;
pub mod storage;

use std::collections::BTreeMap;

use limefan_core::{SensorId, SensorKind};
use limefan_engine::{ControlInfo, Hardware, HwError, HwSnapshot, SensorInfo};

pub const BACKEND_NAME: &str = "Native Sensors (CPU / Storage / NVAPI / ADLX)";

/// 原生硬件后端（可与 PawnIO Super-I/O 通过 `CompositeHardware` 组合）。
#[derive(Debug, Default)]
pub struct NativeSensorsHardware {
    opened: bool,
    cpu: Option<cpu::CpuTempReader>,
    drives: Vec<u32>,
    nvapi: Option<nvapi::NvapiSession>,
    nv_gpu_count: usize,
    nv_has_hotspot: Vec<bool>,
    nv_has_memory: Vec<bool>,
    adlx: Option<adlx::AdlxSession>,
    amd_gpu_count: usize,
    warnings: Vec<String>,
}

impl NativeSensorsHardware {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 注入自定义 [`cpu::CpuTempReader`]（便于测试与自定义模块路径）。
    #[must_use]
    pub fn with_cpu_reader(mut self, reader: cpu::CpuTempReader) -> Self {
        self.cpu = Some(reader);
        self
    }
}

/// 解析原生 GPU 控制点 ID，返回 `(厂商前缀, GPU 索引)`。
#[must_use]
pub fn parse_gpu_control_id(id: &str) -> Option<(&str, usize)> {
    let rest = id.strip_prefix('/')?;
    let mut parts = rest.split('/');
    let vendor = parts.next()?;
    if vendor != "gpu-nvidia" && vendor != "gpu-amd" {
        return None;
    }
    let idx: usize = parts.next()?.parse().ok()?;
    let kind = parts.next()?;
    let chan = parts.next()?;
    if kind == "control" && chan == "0" && parts.next().is_none() { Some((vendor, idx)) } else { None }
}

impl Hardware for NativeSensorsHardware {
    fn name(&self) -> &str {
        BACKEND_NAME
    }

    fn open(&mut self) -> Result<(), HwError> {
        if self.opened {
            return Ok(());
        }
        self.warnings.clear();

        if self.cpu.is_none() {
            let (reader, cpu_warnings) = cpu::CpuTempReader::open_system();
            self.cpu = reader;
            self.warnings.extend(cpu_warnings);
        }

        self.drives = storage::probe_drives();
        self.nvapi = nvapi::NvapiSession::open();
        self.nv_gpu_count = self.nvapi.as_ref().map_or(0, nvapi::NvapiSession::gpu_count);
        self.nv_has_hotspot.clear();
        self.nv_has_memory.clear();
        if let Some(session) = &self.nvapi {
            for reading in session.read_all() {
                self.nv_has_hotspot.push(reading.temp_hotspot_c.is_some());
                self.nv_has_memory.push(reading.temp_memory_c.is_some());
            }
        }

        self.adlx = adlx::AdlxSession::open();
        self.amd_gpu_count = self.adlx.as_ref().map_or(0, adlx::AdlxSession::gpu_count);

        self.opened = true;
        Ok(())
    }

    fn close(&mut self) {
        self.nvapi = None;
        self.adlx = None;
        self.cpu = None;
        self.opened = false;
    }

    fn sensors(&self) -> Vec<SensorInfo> {
        let mut all = Vec::new();
        if let Some(cpu) = &self.cpu {
            all.extend(cpu.sensors());
        }
        for &idx in &self.drives {
            all.push(SensorInfo {
                id: format!("/storage/{idx}/temperature/0"),
                name: format!("Drive #{idx} Temperature"),
                origin: "Storage API".into(),
                kind: SensorKind::Temperature,
            });
        }
        for idx in 0..self.nv_gpu_count {
            all.push(SensorInfo {
                id: format!("/gpu-nvidia/{idx}/temperature/0"),
                name: format!("NVIDIA GPU #{idx} Core"),
                origin: "NVAPI".into(),
                kind: SensorKind::Temperature,
            });
            if self.nv_has_hotspot.get(idx).copied().unwrap_or(false) {
                all.push(SensorInfo {
                    id: format!("/gpu-nvidia/{idx}/temperature/1"),
                    name: format!("NVIDIA GPU #{idx} Hot Spot"),
                    origin: "NVAPI".into(),
                    kind: SensorKind::Temperature,
                });
            }
            if self.nv_has_memory.get(idx).copied().unwrap_or(false) {
                all.push(SensorInfo {
                    id: format!("/gpu-nvidia/{idx}/temperature/2"),
                    name: format!("NVIDIA GPU #{idx} Memory Junction"),
                    origin: "NVAPI".into(),
                    kind: SensorKind::Temperature,
                });
            }
            all.push(SensorInfo {
                id: format!("/gpu-nvidia/{idx}/fan/0"),
                name: format!("NVIDIA GPU #{idx} Fan"),
                origin: "NVAPI".into(),
                kind: SensorKind::Rpm,
            });
        }
        for idx in 0..self.amd_gpu_count {
            all.push(SensorInfo {
                id: format!("/gpu-amd/{idx}/temperature/0"),
                name: format!("AMD GPU #{idx} Core"),
                origin: "ADLX".into(),
                kind: SensorKind::Temperature,
            });
            all.push(SensorInfo {
                id: format!("/gpu-amd/{idx}/temperature/1"),
                name: format!("AMD GPU #{idx} Hot Spot"),
                origin: "ADLX".into(),
                kind: SensorKind::Temperature,
            });
            all.push(SensorInfo {
                id: format!("/gpu-amd/{idx}/fan/0"),
                name: format!("AMD GPU #{idx} Fan"),
                origin: "ADLX".into(),
                kind: SensorKind::Rpm,
            });
        }
        all
    }

    fn controls(&self) -> Vec<ControlInfo> {
        let mut out = Vec::new();
        if self.nvapi.as_ref().is_some_and(nvapi::NvapiSession::supports_control) {
            for idx in 0..self.nv_gpu_count {
                out.push(ControlInfo {
                    id: format!("/gpu-nvidia/{idx}/control/0"),
                    name: format!("NVIDIA GPU #{idx} Fan"),
                    origin: "NVAPI".into(),
                    paired_rpm: Some(format!("/gpu-nvidia/{idx}/fan/0")),
                    supports_restore: true,
                });
            }
        }
        for idx in 0..self.amd_gpu_count {
            out.push(ControlInfo {
                id: format!("/gpu-amd/{idx}/control/0"),
                name: format!("AMD GPU #{idx} Fan"),
                origin: "ADLX".into(),
                paired_rpm: Some(format!("/gpu-amd/{idx}/fan/0")),
                supports_restore: true,
            });
        }
        out
    }

    fn warnings(&self) -> &[String] {
        &self.warnings
    }

    fn refresh(&mut self) -> Result<HwSnapshot, HwError> {
        if !self.opened {
            return Err(HwError::NotOpen);
        }
        let mut temps = BTreeMap::new();
        let mut rpms = BTreeMap::new();
        let mut controls = BTreeMap::new();

        if let Some(cpu) = &self.cpu {
            for reading in cpu.read() {
                temps.insert(reading.id, reading.temp_c);
            }
        }
        for &idx in &self.drives {
            temps.insert(format!("/storage/{idx}/temperature/0"), storage::read_drive_temp(idx));
        }
        if let Some(session) = &self.nvapi {
            for reading in session.read_all() {
                let idx = reading.index;
                temps.insert(format!("/gpu-nvidia/{idx}/temperature/0"), reading.temp_core_c);
                if self.nv_has_hotspot.get(idx).copied().unwrap_or(false) {
                    temps.insert(format!("/gpu-nvidia/{idx}/temperature/1"), reading.temp_hotspot_c);
                }
                if self.nv_has_memory.get(idx).copied().unwrap_or(false) {
                    temps.insert(format!("/gpu-nvidia/{idx}/temperature/2"), reading.temp_memory_c);
                }
                rpms.insert(format!("/gpu-nvidia/{idx}/fan/0"), reading.rpm);
                if session.supports_control() {
                    controls.insert(format!("/gpu-nvidia/{idx}/control/0"), reading.fan_percent);
                }
            }
        }
        if let Some(session) = &self.adlx {
            for reading in session.read_all() {
                let idx = reading.index;
                temps.insert(format!("/gpu-amd/{idx}/temperature/0"), reading.temp_core_c);
                temps.insert(format!("/gpu-amd/{idx}/temperature/1"), reading.temp_hotspot_c);
                rpms.insert(format!("/gpu-amd/{idx}/fan/0"), reading.rpm);
                controls.insert(format!("/gpu-amd/{idx}/control/0"), reading.fan_percent);
            }
        }
        Ok(HwSnapshot { temps, rpms, controls })
    }

    fn set_percent(&mut self, id: &SensorId, percent: f32, _force: bool) -> Result<(), HwError> {
        let Some((vendor, idx)) = parse_gpu_control_id(id) else {
            return Err(HwError::UnknownSensor(id.clone()));
        };
        match vendor {
            "gpu-nvidia" => self
                .nvapi
                .as_mut()
                .ok_or_else(|| HwError::UnknownSensor(id.clone()))?
                .set_fan_percent(idx, percent)
                .map_err(HwError::Backend),
            "gpu-amd" => self
                .adlx
                .as_mut()
                .ok_or_else(|| HwError::UnknownSensor(id.clone()))?
                .set_fan_percent(idx, percent)
                .map_err(HwError::Backend),
            _ => Err(HwError::UnknownSensor(id.clone())),
        }
    }

    fn restore_default(&mut self, id: &SensorId) -> Result<(), HwError> {
        let Some((vendor, idx)) = parse_gpu_control_id(id) else {
            return Ok(());
        };
        match vendor {
            "gpu-nvidia" => {
                if let Some(session) = &mut self.nvapi {
                    session.restore_fan_default(idx).map_err(HwError::Backend)?;
                }
                Ok(())
            }
            "gpu-amd" => {
                if let Some(session) = &mut self.adlx {
                    session.restore_fan_default(idx).map_err(HwError::Backend)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::cpu::test_support::MapPawnIo;
    use super::*;

    #[test]
    fn parses_gpu_control_ids() {
        assert_eq!(parse_gpu_control_id("/gpu-nvidia/0/control/0"), Some(("gpu-nvidia", 0)));
        assert_eq!(parse_gpu_control_id("/gpu-amd/1/control/0"), Some(("gpu-amd", 1)));
        assert_eq!(parse_gpu_control_id("/lpc/nct6701d/0/control/0"), None);
        assert_eq!(parse_gpu_control_id("/gpu-nvidia/0/fan/0"), None);
    }

    #[test]
    fn native_hardware_exposes_injected_cpu_reader_end_to_end() {
        let mut fake = MapPawnIo::default();
        fake.replies.insert(("ioctl_read_msr".into(), 0x1A2), 100u64 << 16);
        fake.replies.insert(("ioctl_read_msr".into(), 0x1B1), (1u64 << 31) | (30u64 << 16));
        let reader =
            cpu::CpuTempReader::open_intel_with_api(Box::new(fake), "IntelMSR", &[0x00, 0x02, 0x00, 0x00])
                .unwrap();
        let mut hw = NativeSensorsHardware::new().with_cpu_reader(reader);
        hw.open().unwrap();

        assert!(hw.sensors().iter().any(|s| s.id == "/intelcpu/0/temperature/0"));
        let snap = hw.refresh().unwrap();
        assert_eq!(snap.temps.get("/intelcpu/0/temperature/0").copied().flatten(), Some(70.0));
    }
}
