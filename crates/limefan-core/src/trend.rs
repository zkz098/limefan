// SPDX-License-Identifier: GPL-3.0-or-later
//! 温度趋势判断：滑动窗口最小二乘回归。
//!
//! 只被 `Auto` 曲线使用。温度是慢变量，直接看相邻两点差分会淹没在传感器噪声里，
//! 所以在固定长度的窗口上拟合一条直线，用斜率判断趋势。

/// 趋势方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trend {
    /// 窗口还没填满，或斜率太小且不足以判定方向。
    Unknown,
    Down,
    Neutral,
    Up,
}

impl Trend {
    #[must_use]
    pub const fn is_up(self) -> bool {
        matches!(self, Self::Up)
    }

    #[must_use]
    pub const fn is_down(self) -> bool {
        matches!(self, Self::Down)
    }

    #[must_use]
    pub const fn is_neutral(self) -> bool {
        matches!(self, Self::Neutral)
    }
}

/// 在滑动窗口上做一元线性回归，把斜率翻译成 [`Trend`]。
///
/// * `window`：窗口长度（tick）。<= 1 时视为窗口长度为 1，恒为 `Unknown`。
/// * `tolerance`：判定阈值，单位是"整个窗口上的温度变化量"。也就是说
///   `|slope * window / 2| > tolerance` 时才会给出 `Up`/`Down`。
///
/// 阈值判定之后还有一个抗抖动的累积器：斜率不够大时把斜率累加进 `creep`，
/// 只有累积量超过 `tolerance` 才给出方向，然后清零。这样在临界温度附近
/// 不会来回翻转。
#[derive(Debug, Clone)]
pub struct LinearRegressionTrend {
    window: usize,
    tolerance: f32,
    /// 环形缓冲，逻辑顺序由 `next` 决定（最旧 → 最新）。
    buffer: Vec<f32>,
    /// 已经写入过的样本数（上限为 `window`）。
    filled: usize,
    next: usize,
    initialized: bool,
    creep: f32,
}

impl LinearRegressionTrend {
    #[must_use]
    pub fn new(window: usize, tolerance: f32) -> Self {
        let window = window.max(1);
        Self {
            window,
            tolerance: tolerance.abs(),
            buffer: vec![0.0; window],
            filled: 0,
            next: 0,
            initialized: false,
            creep: 0.0,
        }
    }

    #[must_use]
    pub fn window(&self) -> usize {
        self.window
    }

    /// 改参数（窗口或容差）。会重置全部状态。
    pub fn reconfigure(&mut self, window: usize, tolerance: f32) {
        let window = window.max(1);
        if window != self.window {
            self.window = window;
            self.buffer = vec![0.0; window];
        }
        self.tolerance = tolerance.abs();
        self.reset();
    }

    pub fn reset(&mut self) {
        self.filled = 0;
        self.next = 0;
        self.initialized = false;
        self.creep = 0.0;
        self.buffer.fill(0.0);
    }

    /// 推入一个新样本并返回当前趋势。
    pub fn update(&mut self, value: f32) -> Trend {
        if !value.is_finite() {
            return Trend::Unknown;
        }
        self.buffer[self.next] = value;
        self.next = (self.next + 1) % self.window;
        if self.filled < self.window {
            self.filled += 1;
        }
        if self.filled < self.window {
            return Trend::Unknown;
        }
        // 第一个完整窗口只用来"预热"，不产生方向判断。
        if !self.initialized {
            self.initialized = true;
            return Trend::Unknown;
        }

        let slope = self.slope();
        // 温度变化量 = 斜率 × 半个窗口（回归线在窗口两端的跨度）。
        let delta = slope * (self.window as f32) * 0.5;
        if delta.abs() > self.tolerance {
            self.creep = 0.0;
            return if slope > 0.0 { Trend::Up } else { Trend::Down };
        }

        self.creep += slope;
        if self.creep.abs() > self.tolerance {
            let trend = if self.creep > 0.0 { Trend::Up } else { Trend::Down };
            self.creep = 0.0;
            return trend;
        }
        Trend::Neutral
    }

    /// 当前窗口上的最小二乘斜率（按时间顺序，单位 °C/tick）。
    #[must_use]
    pub fn slope(&self) -> f32 {
        let n = self.window;
        if n < 2 {
            return 0.0;
        }
        let n_f = n as f32;
        // x 取 0..n-1，y 按时间顺序取。
        let mut sum_x = 0.0f32;
        let mut sum_xx = 0.0f32;
        let mut sum_y = 0.0f32;
        let mut sum_xy = 0.0f32;
        for i in 0..n {
            let y = self.buffer[(self.next + i) % n];
            let x = i as f32;
            sum_x += x;
            sum_xx += x * x;
            sum_y += y;
            sum_xy += x * y;
        }
        let denom = n_f * sum_xx - sum_x * sum_x;
        if denom.abs() < f32::EPSILON {
            return 0.0;
        }
        (n_f * sum_xy - sum_x * sum_y) / denom
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_until_window_filled() {
        let mut t = LinearRegressionTrend::new(4, 1.0);
        // 前 4 个样本把窗口填满，一直返回 Unknown
        for _ in 0..4 {
            assert_eq!(t.update(50.0), Trend::Unknown);
        }
        // 第 5 个样本开始给出方向：恒定温度 → Neutral
        assert_eq!(t.update(50.0), Trend::Neutral);
        assert_eq!(t.update(50.0), Trend::Neutral);
    }

    #[test]
    fn detects_rising() {
        let mut t = LinearRegressionTrend::new(6, 1.0);
        for _ in 0..6 {
            t.update(50.0);
        }
        let mut last = Trend::Unknown;
        for i in 0..10 {
            last = t.update(50.0 + i as f32);
        }
        assert_eq!(last, Trend::Up);
    }

    #[test]
    fn detects_falling() {
        let mut t = LinearRegressionTrend::new(6, 1.0);
        for _ in 0..6 {
            t.update(70.0);
        }
        let mut last = Trend::Unknown;
        for i in 0..10 {
            last = t.update(70.0 - i as f32);
        }
        assert_eq!(last, Trend::Down);
    }

    #[test]
    fn tiny_noise_stays_neutral() {
        let mut t = LinearRegressionTrend::new(6, 1.0);
        for _ in 0..6 {
            t.update(60.0);
        }
        let mut last = Trend::Unknown;
        for i in 0..20 {
            last = t.update(60.0 + if i % 2 == 0 { 0.05 } else { -0.05 });
        }
        assert_eq!(last, Trend::Neutral);
    }

    #[test]
    fn slope_of_perfect_ramp_is_exact() {
        let mut t = LinearRegressionTrend::new(5, 1.0);
        for i in 0..5 {
            t.update(i as f32 * 2.0);
        }
        assert!((t.slope() - 2.0).abs() < 1e-4, "slope = {}", t.slope());
    }

    #[test]
    fn nan_is_ignored() {
        let mut t = LinearRegressionTrend::new(3, 1.0);
        assert_eq!(t.update(f32::NAN), Trend::Unknown);
        assert_eq!(t.update(1.0), Trend::Unknown);
    }
}
