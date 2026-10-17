// SPDX-License-Identifier: GPL-3.0-or-later
//! 防抖：温度迟滞。
//!
//! 曲线是"温度 → 占空比"的静态映射。如果直接用它，温度在阈值附近抖动
//! （现实中总是如此）就会让风扇反复升速降速，产生可听见的"呼吸声"。
//!
//! 解决办法是**独立的上升/下降迟滞**：温度必须比"上一次被接受的温度"
//! 高出 `up_c` 才允许升速、低出 `down_c` 才允许降速；在死区内，
//! [`Hysteresis::allow`] 返回 `false`，调用方**保持上一次的输出不变**。
//!
//! 每一个方向还带一个 tick 计数（响应时间），用来压制持续时间很短的尖峰。

use serde::{Deserialize, Serialize};

use crate::tick::Ticker;

/// 迟滞配置。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "snake_case")]
pub struct HysteresisConfig {
    /// 上升方向需要的温差（°C）。
    pub up_c: f32,
    /// 下降方向需要的温差（°C）。
    pub down_c: f32,
    /// 上升方向的响应时间（tick）。
    pub response_up_ticks: u32,
    /// 下降方向的响应时间（tick）。
    pub response_down_ticks: u32,
    /// 温度冲出曲线两端时是否跳过迟滞立即响应。
    ///
    /// 打开后，"过热"永远能立刻拉满、"过冷"永远能立刻降到底，迟滞只在
    /// 曲线区间内起作用。默认打开，因为它同时保证了安全性和静音。
    pub ignore_at_limits: bool,
}

impl Default for HysteresisConfig {
    fn default() -> Self {
        Self { up_c: 2.0, down_c: 2.0, response_up_ticks: 1, response_down_ticks: 1, ignore_at_limits: true }
    }
}

impl HysteresisConfig {
    /// 关掉迟滞（`up_c = down_c = 0`，响应时间 1 tick）——等价于纯曲线映射。
    #[must_use]
    pub fn disabled() -> Self {
        Self { up_c: 0.0, down_c: 0.0, response_up_ticks: 1, response_down_ticks: 1, ignore_at_limits: true }
    }

    /// 单向迟滞：降速方向用给定的温差，升速方向只需 1 °C / 1 tick。
    ///
    /// 相当于老版本配置 `OneWayHysteresis = true`，用于"允许马上加速、
    /// 但不许马上减速"的场景（机箱风扇常见）。
    #[must_use]
    pub fn one_way(hysteresis_c: f32) -> Self {
        Self {
            up_c: 1.0,
            down_c: hysteresis_c,
            response_up_ticks: 1,
            response_down_ticks: 1,
            ignore_at_limits: true,
        }
    }

    pub(crate) fn sanitize(&mut self) {
        self.up_c = if self.up_c.is_finite() { self.up_c.max(0.0) } else { 2.0 };
        self.down_c = if self.down_c.is_finite() { self.down_c.max(0.0) } else { 2.0 };
        self.response_up_ticks = self.response_up_ticks.max(1);
        self.response_down_ticks = self.response_down_ticks.max(1);
    }
}

/// 带状态的迟滞门。每个曲线实例持有自己的一个。
#[derive(Debug, Clone)]
pub struct Hysteresis {
    config: HysteresisConfig,
    up: Ticker,
    down: Ticker,
    /// "上一次被接受的温度"。
    previous: Option<f32>,
}

impl Default for Hysteresis {
    fn default() -> Self {
        Self::new(HysteresisConfig::default())
    }
}

impl Hysteresis {
    #[must_use]
    pub fn new(mut config: HysteresisConfig) -> Self {
        config.sanitize();
        let mut this = Self {
            config,
            up: Ticker::new(config.response_up_ticks.max(1), true),
            down: Ticker::new(config.response_down_ticks.max(1), true),
            previous: None,
        };
        this.up.set_threshold(this.config.response_up_ticks);
        this.down.set_threshold(this.config.response_down_ticks);
        this
    }

    #[must_use]
    pub const fn config(&self) -> HysteresisConfig {
        self.config
    }

    /// 换配置。配置真正变化时会重置状态，避免旧状态污染新参数。
    pub fn set_config(&mut self, mut config: HysteresisConfig) {
        config.sanitize();
        if config == self.config {
            return;
        }
        self.config = config;
        self.up.set_threshold(config.response_up_ticks);
        self.down.set_threshold(config.response_down_ticks);
        self.reset();
    }

    pub fn reset(&mut self) {
        self.up.reset();
        self.down.reset();
        self.previous = None;
    }

    #[must_use]
    pub const fn previous(&self) -> Option<f32> {
        self.previous
    }

    /// 推进一个 tick。返回 `true` 表示"允许更新输出"。
    ///
    /// `outside_limits` 由曲线提供：温度已经越出曲线定义域时为 `true`。
    pub fn allow(&mut self, current: f32, outside_limits: bool) -> bool {
        if !current.is_finite() {
            return false;
        }
        let Some(previous) = self.previous else {
            // 第一次永远接受，否则曲线开局会卡在"无输出"。
            self.previous = Some(current);
            return true;
        };

        let mut fired_up = false;
        let mut fired_down = false;

        if outside_limits && self.config.ignore_at_limits {
            fired_up = self.up.tick();
            fired_down = self.down.tick();
        } else if current - previous >= self.config.up_c {
            fired_up = self.up.tick();
            self.down.reset();
        } else if previous - current >= self.config.down_c {
            fired_down = self.down.tick();
            self.up.reset();
        } else {
            // 死区：两个方向的计数都清零，输出保持不动。
            self.up.reset();
            self.down.reset();
        }

        if fired_up || fired_down {
            self.previous = Some(current);
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_call_always_allows() {
        let mut h = Hysteresis::default();
        assert!(h.allow(45.0, false));
        assert_eq!(h.previous(), Some(45.0));
    }

    #[test]
    fn deadband_blocks_change() {
        let mut h = Hysteresis::new(HysteresisConfig::default()); // ±2 °C
        h.allow(50.0, false);
        assert!(!h.allow(51.9, false), "升 1.9°C 应被死区挡住");
        assert!(!h.allow(48.1, false), "降 1.9°C 应被死区挡住");
        assert_eq!(h.previous(), Some(50.0), "被挡住时基准温度不应更新");
    }

    #[test]
    fn crossing_up_threshold_allows() {
        let mut h = Hysteresis::default();
        h.allow(50.0, false);
        assert!(h.allow(52.0, false));
        assert_eq!(h.previous(), Some(52.0));
    }

    #[test]
    fn one_way_hysteresis_allows_immediate_rise() {
        let mut h = Hysteresis::new(HysteresisConfig::one_way(3.0));
        h.allow(50.0, false);
        assert!(!h.allow(50.5, false), "升速阈值是 1 °C，0.5 °C 不足以放行");
        assert!(h.allow(51.5, false), "升速只需 1 °C，比降速的 3 °C 更容易触发");
        assert!(!h.allow(49.0, false), "从 51.5 降 2.5 °C 不足以触发降速（需要 3 °C）");
        assert!(h.allow(48.4, false), "降 3.1 °C 后放行");
    }

    #[test]
    fn response_time_delays_change() {
        let cfg = HysteresisConfig { up_c: 0.0, down_c: 0.0, response_up_ticks: 3, ..Default::default() };
        let mut h = Hysteresis::new(cfg);
        h.allow(50.0, false);
        assert!(!h.allow(60.0, false));
        assert!(!h.allow(60.0, false));
        assert!(h.allow(60.0, false), "第 3 tick 才允许");
    }

    #[test]
    fn ignore_at_limits_bypasses_hysteresis() {
        let mut h = Hysteresis::new(HysteresisConfig::default());
        h.allow(60.0, false);
        // 越界：即使只有 0.1°C 变化也立即跟随
        assert!(h.allow(60.1, true));
        assert!(!h.allow(60.2, false), "回到区间内后迟滞重新生效");
    }

    #[test]
    fn limits_bypass_can_be_disabled() {
        let cfg = HysteresisConfig { ignore_at_limits: false, ..Default::default() };
        let mut h = Hysteresis::new(cfg);
        h.allow(60.0, false);
        assert!(!h.allow(60.1, true));
    }

    #[test]
    fn nan_never_allows() {
        let mut h = Hysteresis::default();
        assert!(!h.allow(f32::NAN, false));
    }
}
