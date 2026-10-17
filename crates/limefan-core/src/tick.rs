// SPDX-License-Identifier: GPL-3.0-or-later
//! 把「连续 N 次」这种条件抽象成一个可复用的计数器。
//!
//! 控制环固定 1 Hz，所以一个 tick 约等于一秒；本项目所有 `*_ticks` 配置项
//! 的单位都是 tick，而不是墙钟时间。这样做的好处是：不需要为每个状态机
//! 各存一份时间戳，行为在单测里完全确定（不会有 flaky 的时间相关断言）。

/// 一个「需要连续触发 `threshold` 次」的计数器。
///
/// * `threshold == 0` 时，第一次 [`Ticker::tick`] 就会返回 `true`。
/// * `auto_reset == true`（默认）时，触发后自动清零，适合"每 N tick 做一次"。
/// * `auto_reset == false` 时，触发后保持"已触发"状态，直到显式 [`Ticker::reset`]；
///   适合"起动脉冲"这类"到点后切换到另一条逻辑"的场景。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ticker {
    threshold: u32,
    count: u32,
    auto_reset: bool,
}

impl Default for Ticker {
    fn default() -> Self {
        Self { threshold: 1, count: 0, auto_reset: true }
    }
}

impl Ticker {
    #[must_use]
    pub const fn new(threshold: u32, auto_reset: bool) -> Self {
        Self { threshold, count: 0, auto_reset }
    }

    #[must_use]
    pub const fn threshold(&self) -> u32 {
        self.threshold
    }

    /// 改阈值。阈值变化时计数清零，避免"改配置后立刻误触发"。
    pub fn set_threshold(&mut self, threshold: u32) {
        if self.threshold != threshold {
            self.threshold = threshold;
            self.count = 0;
        }
    }

    #[must_use]
    pub const fn count(&self) -> u32 {
        self.count
    }

    /// 推进一个 tick，返回是否达到阈值。
    pub fn tick(&mut self) -> bool {
        self.count = self.count.saturating_add(1);
        let fired = self.count >= self.threshold;
        if fired && self.auto_reset {
            self.count = 0;
        }
        fired
    }

    pub fn reset(&mut self) {
        self.count = 0;
    }

    /// 距离阈值还差几个 tick（已达到则为 0）。用于 UI 上的倒计时展示。
    #[must_use]
    pub const fn remaining(&self) -> u32 {
        self.threshold.saturating_sub(self.count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn threshold_one_fires_every_tick() {
        let mut t = Ticker::new(1, true);
        for _ in 0..5 {
            assert!(t.tick());
        }
    }

    #[test]
    fn threshold_zero_fires_immediately() {
        let mut t = Ticker::new(0, true);
        assert!(t.tick());
    }

    #[test]
    fn auto_reset_repeats() {
        let mut t = Ticker::new(3, true);
        assert!(!t.tick());
        assert!(!t.tick());
        assert!(t.tick());
        // 自动复位后重新计数
        assert!(!t.tick());
        assert!(!t.tick());
        assert!(t.tick());
    }

    #[test]
    fn no_auto_reset_latches_until_reset() {
        let mut t = Ticker::new(3, false);
        assert!(!t.tick());
        assert!(!t.tick());
        assert!(t.tick());
        assert!(t.tick(), "未复位的计数器必须保持已触发");
        t.reset();
        assert!(!t.tick());
    }

    #[test]
    fn changing_threshold_clears_count() {
        let mut t = Ticker::new(5, true);
        t.tick();
        t.tick();
        assert_eq!(t.count(), 2);
        t.set_threshold(7);
        assert_eq!(t.count(), 0);
        t.set_threshold(7);
        // 相同阈值不改动计数
        assert_eq!(t.count(), 0);
    }

    #[test]
    fn remaining_counts_down() {
        let mut t = Ticker::new(3, false);
        assert_eq!(t.remaining(), 3);
        t.tick();
        assert_eq!(t.remaining(), 2);
        t.tick();
        t.tick();
        assert_eq!(t.remaining(), 0);
    }
}
