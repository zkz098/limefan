// SPDX-License-Identifier: GPL-3.0-or-later
//! 原生用户态传感器后端：Windows Storage API 硬盘温度 + NVAPI 显卡温度/转速 + CPU 寄存器解码。

#![warn(missing_debug_implementations, rust_2018_idioms)]

pub mod cpu_decode;
pub mod nvapi;
pub mod storage;

use std::collections::BTreeMap;

use limefan_core::{SensorId, SensorKind};
use limefan_engine::{ControlInfo, Hardware, HwError, HwSnapshot, SensorInfo};

pub const BACKEND_NAME: &str = "Native Sensors (Storage / NVAPI)";

/// 原生用户态只读传感器后端（可与 PawnIO Super-I/O 通过 `CompositeHardware` 组合）。
#[derive(Debug, Default)]
pub struct NativeSensorsHardware {
    opened: bool,
    drives: Vec<u32>,
    nvapi: Option<nvapi::NvapiSession>,
    gpu_count: usize,
    warnings: Vec<String>,
}

impl NativeSensorsHardware {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl Hardware for NativeSensorsHardware {
    fn name(&self) -> &str {
        BACKEND_NAME
    }

    fn open(&mut self) -> Result<(), HwError> {
        if self.opened {
            return Ok(());
        }
        self.drives = storage::probe_drives();
        self.nvapi = nvapi::NvapiSession::open();
        self.gpu_count = self.nvapi.as_ref().map_or(0, |session| session.read_all().len());
        self.opened = true;
        Ok(())
    }

    fn close(&mut self) {
        self.nvapi = None;
        self.opened = false;
    }

    fn sensors(&self) -> Vec<SensorInfo> {
        let mut all = Vec::new();
        for &idx in &self.drives {
            all.push(SensorInfo {
                id: format!("/storage/{idx}/temperature/0"),
                name: format!("Drive #{idx} Temperature"),
                origin: "Storage API".into(),
                kind: SensorKind::Temperature,
            });
        }
        for idx in 0..self.gpu_count {
            all.push(SensorInfo {
                id: format!("/gpu-nvidia/{idx}/temperature/0"),
                name: format!("NVIDIA GPU #{idx} Core"),
                origin: "NVAPI".into(),
                kind: SensorKind::Temperature,
            });
            all.push(SensorInfo {
                id: format!("/gpu-nvidia/{idx}/fan/0"),
                name: format!("NVIDIA GPU #{idx} Fan"),
                origin: "NVAPI".into(),
                kind: SensorKind::Rpm,
            });
        }
        all
    }

    fn controls(&self) -> Vec<ControlInfo> {
        Vec::new()
    }

    fn warnings(&self) -> &[String] {
        &self.warnings
    }

    fn refresh(&mut self) -> Result<HwSnapshot, HwError> {
        if !self.opened {
            return Err(HwError::NotOpen);
        }
        let mut temps = BTreeMap::new();
        for &idx in &self.drives {
            temps.insert(format!("/storage/{idx}/temperature/0"), storage::read_drive_temp(idx));
        }
        let mut rpms = BTreeMap::new();
        if let Some(session) = &self.nvapi {
            for reading in session.read_all() {
                temps.insert(format!("/gpu-nvidia/{}/temperature/0", reading.index), reading.temp_c);
                rpms.insert(format!("/gpu-nvidia/{}/fan/0", reading.index), reading.rpm);
            }
        }
        Ok(HwSnapshot { temps, rpms, controls: BTreeMap::new() })
    }

    fn set_percent(&mut self, id: &SensorId, _percent: f32, _force: bool) -> Result<(), HwError> {
        Err(HwError::UnknownSensor(id.clone()))
    }

    fn restore_default(&mut self, _id: &SensorId) -> Result<(), HwError> {
        Ok(())
    }
}
