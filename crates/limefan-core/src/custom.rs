// SPDX-License-Identifier: GPL-3.0-or-later
//! 自定义传感器：从已有传感器派生出新的温度源。
//!
//! 这几个是"让曲线能表达复杂意图"的关键积木：
//!
//! * [`MixFunction`] 组合多个传感器（取最热 / 平均 / 相减……）；
//! * 时间平均把尖峰抹平，避免 CPU 瞬时睿频把风扇拉起来；
//! * 偏移用于补偿"传感器读数比实际偏高/偏低"；
//! * 文件传感器让外部程序（脚本、其它监控工具）把温度注入进来。

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::curve::MixFunction;
use crate::{SensorId, is_valid_reading};

/// 自定义传感器的配置。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CustomSensorConfig {
    Mix {
        function: MixFunction,
        sensors: Vec<SensorId>,
        /// 允许部分传感器缺失。默认 `false`——任一缺失则整体失效。
        #[serde(default)]
        allow_missing: bool,
    },
    /// 滑动平均：窗口内最近 `window` 个有效读数的均值。
    TimeAverage {
        sensor: SensorId,
        #[serde(default = "default_window")]
        window: u32,
    },
    Offset {
        sensor: SensorId,
        offset: f32,
        /// `true` 时按百分比缩放（`v * (1 + offset/100)`）。
        #[serde(default)]
        proportional: bool,
    },
    /// 从文件第一行读取一个摄氏温度。
    File { path: PathBuf },
}

const fn default_window() -> u32 {
    10
}

impl CustomSensorConfig {
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Mix { .. } => "mix",
            Self::TimeAverage { .. } => "timeAverage",
            Self::Offset { .. } => "offset",
            Self::File { .. } => "file",
        }
    }

    /// 引用到的下层传感器 id。
    #[must_use]
    pub fn sources(&self) -> Vec<&SensorId> {
        match self {
            Self::Mix { sensors, .. } => sensors.iter().collect(),
            Self::TimeAverage { sensor, .. } | Self::Offset { sensor, .. } => vec![sensor],
            Self::File { .. } => Vec::new(),
        }
    }
}

/// 带运行状态的自定义传感器。
#[derive(Debug, Clone)]
pub struct CustomSensor {
    name: String,
    config: CustomSensorConfig,
    buffer: Vec<f32>,
    cursor: usize,
    last: Option<f32>,
}

impl CustomSensor {
    #[must_use]
    pub fn new(name: impl Into<String>, config: CustomSensorConfig) -> Self {
        let mut this = Self { name: name.into(), config, buffer: Vec::new(), cursor: 0, last: None };
        this.resize_buffer();
        this
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub const fn config(&self) -> &CustomSensorConfig {
        &self.config
    }

    #[must_use]
    pub const fn last(&self) -> Option<f32> {
        self.last
    }

    pub fn set_name(&mut self, name: impl Into<String>) {
        self.name = name.into();
    }

    pub fn apply_config(&mut self, config: CustomSensorConfig) {
        if self.config == config {
            return;
        }
        self.config = config;
        self.buffer.clear();
        self.cursor = 0;
        self.last = None;
        self.resize_buffer();
    }

    fn resize_buffer(&mut self) {
        if let CustomSensorConfig::TimeAverage { window, .. } = &self.config {
            let window = (*window).max(1) as usize;
            self.buffer = Vec::with_capacity(window);
        }
    }

    /// 求值。`temps` 是本 tick 的全部温度读数。
    pub fn update(&mut self, temps: &BTreeMap<SensorId, Option<f32>>) -> Option<f32> {
        let value = match &self.config {
            CustomSensorConfig::Mix { function, sensors, allow_missing } => {
                let mut values = Vec::with_capacity(sensors.len());
                for id in sensors {
                    values.push(read(temps, id));
                }
                let unusable = values.is_empty() || (!allow_missing && values.iter().any(Option::is_none));
                if unusable { None } else { mix(*function, &values) }
            }
            CustomSensorConfig::TimeAverage { sensor, window } => {
                let window = (*window).max(1) as usize;
                if let Some(value) = read(temps, sensor) {
                    if self.buffer.len() < window {
                        self.buffer.push(value);
                    } else {
                        self.buffer[self.cursor] = value;
                    }
                    self.cursor = (self.cursor + 1) % window;
                }
                if self.buffer.is_empty() {
                    None
                } else {
                    Some(self.buffer.iter().sum::<f32>() / self.buffer.len() as f32)
                }
            }
            CustomSensorConfig::Offset { sensor, offset, proportional } => read(temps, sensor)
                .map(|value| if *proportional { value * (1.0 + offset / 100.0) } else { value + offset }),
            CustomSensorConfig::File { path } => read_temperature_file(path),
        };
        self.last = value;
        value
    }
}

fn read(temps: &BTreeMap<SensorId, Option<f32>>, id: &str) -> Option<f32> {
    temps.get(id).copied().flatten().filter(|v| is_valid_reading(*v))
}

fn mix(function: MixFunction, values: &[Option<f32>]) -> Option<f32> {
    match function {
        MixFunction::Max => values.iter().flatten().copied().reduce(f32::max),
        MixFunction::Min => values.iter().flatten().copied().reduce(f32::min),
        MixFunction::Average => {
            let present: Vec<f32> = values.iter().flatten().copied().collect();
            if present.is_empty() { None } else { Some(present.iter().sum::<f32>() / present.len() as f32) }
        }
        MixFunction::Sum => {
            let mut sum = 0.0;
            for value in values {
                sum += (*value)?;
            }
            Some(sum)
        }
        MixFunction::Subtract => {
            let mut iter = values.iter();
            let mut acc = iter.next().copied().flatten()?;
            for value in iter {
                acc -= (*value)?;
            }
            Some(acc)
        }
    }
}

fn read_temperature_file(path: &PathBuf) -> Option<f32> {
    let text = std::fs::read_to_string(path).ok()?;
    let first = text.lines().next()?.trim();
    let value = first.parse::<f32>().ok()?;
    is_valid_reading(value).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temps(pairs: &[(&str, Option<f32>)]) -> BTreeMap<SensorId, Option<f32>> {
        pairs.iter().map(|(k, v)| ((*k).to_string(), *v)).collect()
    }

    #[test]
    fn mix_max_picks_hottest() {
        let mut s = CustomSensor::new(
            "m",
            CustomSensorConfig::Mix {
                function: MixFunction::Max,
                sensors: vec!["a".into(), "b".into()],
                allow_missing: false,
            },
        );
        assert_eq!(s.update(&temps(&[("a", Some(40.0)), ("b", Some(55.0))])), Some(55.0));
    }

    #[test]
    fn mix_fails_when_any_missing_unless_allowed() {
        let strict = CustomSensorConfig::Mix {
            function: MixFunction::Average,
            sensors: vec!["a".into(), "b".into()],
            allow_missing: false,
        };
        let mut s = CustomSensor::new("m", strict.clone());
        assert_eq!(s.update(&temps(&[("a", Some(40.0)), ("b", None)])), None);

        let lenient = CustomSensorConfig::Mix {
            function: MixFunction::Average,
            sensors: vec!["a".into(), "b".into()],
            allow_missing: true,
        };
        let mut s = CustomSensor::new("m", lenient);
        assert_eq!(s.update(&temps(&[("a", Some(40.0)), ("b", None)])), Some(40.0));
    }

    #[test]
    fn time_average_smooths() {
        let mut s =
            CustomSensor::new("avg", CustomSensorConfig::TimeAverage { sensor: "cpu".into(), window: 3 });
        assert_eq!(s.update(&temps(&[("cpu", Some(10.0))])), Some(10.0));
        assert_eq!(s.update(&temps(&[("cpu", Some(20.0))])), Some(15.0));
        assert_eq!(s.update(&temps(&[("cpu", Some(30.0))])), Some(20.0));
        // 窗口满后开始滚动
        assert_eq!(s.update(&temps(&[("cpu", Some(60.0))])), Some(110.0 / 3.0));
    }

    #[test]
    fn time_average_skips_missing_readings() {
        let mut s =
            CustomSensor::new("avg", CustomSensorConfig::TimeAverage { sensor: "cpu".into(), window: 3 });
        s.update(&temps(&[("cpu", Some(10.0))]));
        assert_eq!(s.update(&temps(&[("cpu", None)])), Some(10.0));
        assert_eq!(s.update(&temps(&[("cpu", Some(20.0))])), Some(15.0));
    }

    #[test]
    fn offset_absolute_and_proportional() {
        let mut abs = CustomSensor::new(
            "o",
            CustomSensorConfig::Offset { sensor: "cpu".into(), offset: 5.0, proportional: false },
        );
        assert_eq!(abs.update(&temps(&[("cpu", Some(40.0))])), Some(45.0));

        let mut prop = CustomSensor::new(
            "o",
            CustomSensorConfig::Offset { sensor: "cpu".into(), offset: 50.0, proportional: true },
        );
        assert_eq!(prop.update(&temps(&[("cpu", Some(40.0))])), Some(60.0));
    }

    #[test]
    fn file_sensor_reads_first_line() {
        let dir = std::env::temp_dir().join("limefan-core-tests");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("temp.sensor");
        std::fs::write(&path, "62.5\nignored\n").unwrap();
        let mut s = CustomSensor::new("f", CustomSensorConfig::File { path });
        assert_eq!(s.update(&BTreeMap::new()), Some(62.5));
    }

    #[test]
    fn file_sensor_returns_none_on_garbage() {
        let dir = std::env::temp_dir().join("limefan-core-tests");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("garbage.sensor");
        std::fs::write(&path, "not a number").unwrap();
        let mut s = CustomSensor::new("f", CustomSensorConfig::File { path });
        assert_eq!(s.update(&BTreeMap::new()), None);
    }

    #[test]
    fn apply_config_resets_state() {
        let mut s =
            CustomSensor::new("avg", CustomSensorConfig::TimeAverage { sensor: "cpu".into(), window: 3 });
        s.update(&temps(&[("cpu", Some(10.0))]));
        s.apply_config(CustomSensorConfig::TimeAverage { sensor: "cpu".into(), window: 3 });
        assert_eq!(s.last(), Some(10.0), "相同配置不应重置");
        s.apply_config(CustomSensorConfig::TimeAverage { sensor: "cpu".into(), window: 5 });
        assert_eq!(s.last(), None);
    }
}
