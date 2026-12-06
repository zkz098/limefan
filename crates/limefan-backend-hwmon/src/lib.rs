// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux `/sys/class/hwmon` 硬件后端。
//!
//! 枚举 `hwmon*` 目录下的温度（`temp*_input`）、转速（`fan*_input`）和
//! PWM 控制点（`pwm*` / `pwm*_enable`），并在首次接管控制权时保存原始
//! `pwm*_enable` 状态，退出或调用 `restore_default` 时自动交还内核/BIOS。

#![forbid(unsafe_code)]
#![warn(missing_debug_implementations, rust_2018_idioms)]

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use limefan_core::{SensorId, SensorKind};
use limefan_engine::{ControlInfo, Hardware, HwError, HwSnapshot, SensorInfo};

pub const DEFAULT_HWMON_ROOT: &str = "/sys/class/hwmon";
pub const BACKEND_NAME: &str = "Linux hwmon (sysfs)";

#[derive(Debug, Clone)]
struct TempEntry {
    info: SensorInfo,
    input_path: PathBuf,
}

#[derive(Debug, Clone)]
struct FanEntry {
    info: SensorInfo,
    input_path: PathBuf,
}

#[derive(Debug, Clone)]
struct PwmEntry {
    info: ControlInfo,
    pwm_path: PathBuf,
    enable_path: Option<PathBuf>,
}

#[derive(Debug, Clone)]
struct SavedPwmState {
    enable: Option<String>,
    pwm: String,
}

/// Linux sysfs `hwmon` 硬件后端。
#[derive(Debug)]
pub struct HwmonHardware {
    root: PathBuf,
    opened: bool,
    temps: Vec<TempEntry>,
    fans: Vec<FanEntry>,
    pwms: Vec<PwmEntry>,
    pwm_by_id: HashMap<SensorId, usize>,
    saved_defaults: HashMap<SensorId, SavedPwmState>,
    warnings: Vec<String>,
}

impl Default for HwmonHardware {
    fn default() -> Self {
        Self::new()
    }
}

impl HwmonHardware {
    #[must_use]
    pub fn new() -> Self {
        Self::with_root(DEFAULT_HWMON_ROOT)
    }

    #[must_use]
    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            opened: false,
            temps: Vec::new(),
            fans: Vec::new(),
            pwms: Vec::new(),
            pwm_by_id: HashMap::new(),
            saved_defaults: HashMap::new(),
            warnings: Vec::new(),
        }
    }

    fn scan_devices(&mut self) -> Result<(), HwError> {
        self.temps.clear();
        self.fans.clear();
        self.pwms.clear();
        self.pwm_by_id.clear();
        self.warnings.clear();

        if !self.root.exists() {
            return Err(HwError::Backend(format!("hwmon 目录不存在：{}", self.root.display())));
        }

        let mut dirs: Vec<PathBuf> = fs::read_dir(&self.root)
            .map_err(|e| HwError::Backend(format!("读取 {} 失败：{e}", self.root.display())))?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("hwmon")))
            .collect();
        dirs.sort();

        let mut chip_counts: HashMap<String, usize> = HashMap::new();
        for dir in dirs {
            let raw_name = read_trimmed(&dir.join("name"))
                .unwrap_or_else(|| dir.file_name().and_then(|n| n.to_str()).unwrap_or("unknown").to_string());
            let chip_slug = sanitize_slug(&raw_name);
            let dev_idx = chip_counts.entry(chip_slug.clone()).or_insert(0);
            let idx = *dev_idx;
            *dev_idx += 1;

            self.scan_single_device(&dir, &raw_name, &chip_slug, idx);
        }

        if self.temps.is_empty() && self.fans.is_empty() && self.pwms.is_empty() {
            self.warnings.push(format!("在 {} 下未发现任何 hwmon 传感器", self.root.display()));
        }
        Ok(())
    }

    fn scan_single_device(&mut self, dir: &Path, chip_name: &str, chip_slug: &str, dev_idx: usize) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        let mut filenames: Vec<String> = entries
            .filter_map(Result::ok)
            .filter_map(|e| e.file_name().to_str().map(str::to_string))
            .collect();
        filenames.sort();

        let mut fan_ids_by_index: HashMap<u32, SensorId> = HashMap::new();
        for name in &filenames {
            if let Some(num) = parse_indexed_suffix(name, "temp", "_input") {
                let id = format!("/hwmon/{chip_slug}/{dev_idx}/temperature/{num}");
                let label = read_trimmed(&dir.join(format!("temp{num}_label")))
                    .unwrap_or_else(|| format!("{chip_name} Temp #{num}"));
                self.temps.push(TempEntry {
                    info: SensorInfo {
                        id,
                        name: label,
                        origin: chip_name.to_string(),
                        kind: SensorKind::Temperature,
                    },
                    input_path: dir.join(name),
                });
            } else if let Some(num) = parse_indexed_suffix(name, "fan", "_input") {
                let id = format!("/hwmon/{chip_slug}/{dev_idx}/fan/{num}");
                let label = read_trimmed(&dir.join(format!("fan{num}_label")))
                    .unwrap_or_else(|| format!("{chip_name} Fan #{num}"));
                fan_ids_by_index.insert(num, id.clone());
                self.fans.push(FanEntry {
                    info: SensorInfo {
                        id,
                        name: label,
                        origin: chip_name.to_string(),
                        kind: SensorKind::Rpm,
                    },
                    input_path: dir.join(name),
                });
            }
        }

        for name in &filenames {
            if let Some(num) = parse_bare_index(name, "pwm") {
                let id = format!("/hwmon/{chip_slug}/{dev_idx}/control/{num}");
                let enable_candidate = dir.join(format!("pwm{num}_enable"));
                let enable_path = enable_candidate.exists().then_some(enable_candidate);
                let paired_rpm = fan_ids_by_index.get(&num).cloned();
                let idx = self.pwms.len();
                self.pwm_by_id.insert(id.clone(), idx);
                self.pwms.push(PwmEntry {
                    info: ControlInfo {
                        id,
                        name: format!("{chip_name} PWM #{num}"),
                        origin: chip_name.to_string(),
                        paired_rpm,
                        supports_restore: true,
                    },
                    pwm_path: dir.join(name),
                    enable_path,
                });
            }
        }
    }
}

impl Hardware for HwmonHardware {
    fn name(&self) -> &str {
        BACKEND_NAME
    }

    fn open(&mut self) -> Result<(), HwError> {
        if self.opened {
            return Ok(());
        }
        self.scan_devices()?;
        self.opened = true;
        Ok(())
    }

    fn close(&mut self) {
        let ids: Vec<SensorId> = self.saved_defaults.keys().cloned().collect();
        for id in ids {
            let _ = self.restore_default(&id);
        }
        self.opened = false;
    }

    fn sensors(&self) -> Vec<SensorInfo> {
        let mut all = Vec::with_capacity(self.temps.len() + self.fans.len() + self.pwms.len());
        all.extend(self.temps.iter().map(|t| t.info.clone()));
        all.extend(self.fans.iter().map(|f| f.info.clone()));
        all.extend(self.pwms.iter().map(|p| SensorInfo {
            id: p.info.id.clone(),
            name: p.info.name.clone(),
            origin: p.info.origin.clone(),
            kind: SensorKind::Control,
        }));
        all
    }

    fn controls(&self) -> Vec<ControlInfo> {
        self.pwms.iter().map(|p| p.info.clone()).collect()
    }

    fn warnings(&self) -> &[String] {
        &self.warnings
    }

    fn refresh(&mut self) -> Result<HwSnapshot, HwError> {
        if !self.opened {
            return Err(HwError::NotOpen);
        }
        let mut temps = BTreeMap::new();
        for t in &self.temps {
            let val = read_f32(&t.input_path).map(|milli| milli / 1000.0);
            temps.insert(t.info.id.clone(), val);
        }
        let mut rpms = BTreeMap::new();
        for f in &self.fans {
            rpms.insert(f.info.id.clone(), read_f32(&f.input_path));
        }
        let mut controls = BTreeMap::new();
        for p in &self.pwms {
            let pct = read_f32(&p.pwm_path).map(|raw| (raw / 255.0 * 100.0).clamp(0.0, 100.0));
            controls.insert(p.info.id.clone(), pct);
        }
        Ok(HwSnapshot { temps, rpms, controls })
    }

    fn set_percent(&mut self, id: &SensorId, percent: f32, _force: bool) -> Result<(), HwError> {
        if !self.opened {
            return Err(HwError::NotOpen);
        }
        let &idx = self.pwm_by_id.get(id).ok_or_else(|| HwError::UnknownSensor(id.clone()))?;
        let entry = &self.pwms[idx];

        if !self.saved_defaults.contains_key(id) {
            let enable = entry.enable_path.as_deref().and_then(read_trimmed);
            let pwm = read_trimmed(&entry.pwm_path).unwrap_or_else(|| "128".to_string());
            self.saved_defaults.insert(id.clone(), SavedPwmState { enable, pwm });
        }

        if let Some(enable_path) = &entry.enable_path {
            fs::write(enable_path, "1")
                .map_err(|e| HwError::Backend(format!("写入 {} 失败：{e}", enable_path.display())))?;
        }
        let raw = ((percent.clamp(0.0, 100.0) / 100.0) * 255.0).round() as u8;
        fs::write(&entry.pwm_path, raw.to_string())
            .map_err(|e| HwError::Backend(format!("写入 {} 失败：{e}", entry.pwm_path.display())))?;
        Ok(())
    }

    fn restore_default(&mut self, id: &SensorId) -> Result<(), HwError> {
        let Some(saved) = self.saved_defaults.remove(id) else {
            return Ok(());
        };
        let &idx = self.pwm_by_id.get(id).ok_or_else(|| HwError::UnknownSensor(id.clone()))?;
        let entry = &self.pwms[idx];
        let _ = fs::write(&entry.pwm_path, saved.pwm);
        if let Some(enable_path) = &entry.enable_path {
            let mode = saved.enable.as_deref().unwrap_or("2");
            fs::write(enable_path, mode)
                .map_err(|e| HwError::Backend(format!("恢复 {} 失败：{e}", enable_path.display())))?;
        }
        Ok(())
    }
}

fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn read_f32(path: &Path) -> Option<f32> {
    read_trimmed(path)?.parse::<f32>().ok().filter(|v| v.is_finite())
}

fn sanitize_slug(name: &str) -> String {
    let slug: String =
        name.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect();
    slug.trim_matches('-').to_string()
}

fn parse_indexed_suffix(filename: &str, prefix: &str, suffix: &str) -> Option<u32> {
    let rest = filename.strip_prefix(prefix)?.strip_suffix(suffix)?;
    if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    rest.parse().ok()
}

fn parse_bare_index(filename: &str, prefix: &str) -> Option<u32> {
    let rest = filename.strip_prefix(prefix)?;
    if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    rest.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_fake_sysfs() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let hw0 = dir.path().join("hwmon0");
        fs::create_dir_all(&hw0).unwrap();
        fs::write(hw0.join("name"), "k10temp\n").unwrap();
        fs::write(hw0.join("temp1_label"), "Tctl\n").unwrap();
        fs::write(hw0.join("temp1_input"), "54250\n").unwrap();

        let hw1 = dir.path().join("hwmon1");
        fs::create_dir_all(&hw1).unwrap();
        fs::write(hw1.join("name"), "nct6798\n").unwrap();
        fs::write(hw1.join("fan1_input"), "1120\n").unwrap();
        fs::write(hw1.join("pwm1"), "102\n").unwrap();
        fs::write(hw1.join("pwm1_enable"), "2\n").unwrap();
        dir
    }

    #[test]
    fn discovers_reads_writes_and_restores_hwmon_devices() {
        let sysfs = create_fake_sysfs();
        let mut hw = HwmonHardware::with_root(sysfs.path());
        hw.open().unwrap();

        let sensors = hw.sensors();
        assert!(sensors.iter().any(|s| s.id == "/hwmon/k10temp/0/temperature/1" && s.name == "Tctl"));
        let controls = hw.controls();
        assert_eq!(controls.len(), 1);
        assert_eq!(controls[0].paired_rpm.as_deref(), Some("/hwmon/nct6798/0/fan/1"));

        let snap = hw.refresh().unwrap();
        assert!((snap.temps["/hwmon/k10temp/0/temperature/1"].unwrap() - 54.25).abs() < 0.01);
        assert_eq!(snap.rpms["/hwmon/nct6798/0/fan/1"], Some(1120.0));
        assert!((snap.controls["/hwmon/nct6798/0/control/1"].unwrap() - 40.0).abs() < 0.5);

        hw.set_percent(&controls[0].id, 75.0, false).unwrap();
        assert_eq!(fs::read_to_string(sysfs.path().join("hwmon1/pwm1_enable")).unwrap(), "1");
        assert_eq!(fs::read_to_string(sysfs.path().join("hwmon1/pwm1")).unwrap(), "191");

        hw.close();
        assert_eq!(fs::read_to_string(sysfs.path().join("hwmon1/pwm1_enable")).unwrap(), "2");
        assert_eq!(fs::read_to_string(sysfs.path().join("hwmon1/pwm1")).unwrap(), "102");
    }
}
