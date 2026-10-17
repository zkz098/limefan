// SPDX-License-Identifier: GPL-3.0-or-later
//! 自动校准：扫出风扇的 `% ↔ RPM` 对应关系，以及启动/停止点。
//!
//! # 为什么需要它
//!
//! 不同风扇在同样的百分比下转速差别很大（同一台机器上三种风扇能差几百 RPM），
//! 所以"让所有风扇跑在 900 RPM"必须先把每把风扇的表量出来。
//!
//! # 它是一个**纯状态机**
//!
//! 扫描器自己不碰硬件、不睡觉、不看时钟：调用方每 tick 喂一次当前转速，
//! 拿到一个[动作](CalibrationAction)再执行。这样做的收益很实在：
//!
//! * 整段扫描逻辑（12 个降速台阶、稳定性判定、高原处理、启动点搜索、各种超时）
//!   都能在没有风扇的机器上跑完，包括"风扇卡住不转"这种真机上很难复现的路径；
//! * 1 Hz 的节奏由调用方决定（CLI 用 1 秒，测试用 0 秒），状态机内部只有 tick 计数。
//!
//! # 扫描流程
//!
//! ```text
//! 1. 拉满 100%，等转速稳定（窗口内回归斜率≈0 且连续 N 次），取稳定值作为满速
//! 2. 每步 -10%（10 → 1 → 0），每步等稳定后记录 (%, rpm)
//! 3. 到 0% 且风扇停转后，每步 +3% 找启动点
//! 4. 收尾：把占空比停在 resting（默认 70%），返回结果
//! ```
//!
//! 常量与对标实现一致（见 `docs/control-semantics.md` §9），这样一个用户从别的工具
//! 迁移过来时，扫出来的表与预期一致：`SAFE_OFFSET = 6%`、`COARSE_STEP = 10%`、
//! `RAPID_STEP = 3%`、稳定性容差 32 RPM。

use serde::{Deserialize, Serialize};

use crate::calibration::CalibrationPoint;
use crate::trend::{LinearRegressionTrend, Trend};

/// 扫描参数。默认值与对标实现一致；测试与 `--fast` 会覆盖它们。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "snake_case")]
pub struct ScannerOptions {
    /// 判定"稳定"需要连续多少次中性趋势。
    pub stabilize_count: u32,
    /// 判定趋势用的窗口长度（tick）。
    pub stabilize_window: usize,
    /// 趋势容差（RPM）。
    pub stabilize_tolerance: f32,
    /// 满速阶段最多等多久（tick）。
    pub max_value_ticks: u32,
    /// 每个降速台阶最多等多久（tick）。
    pub step_ticks: u32,
    /// 找启动点时每级等多久（tick）。
    pub fan_start_ticks: u32,
    /// 找启动点 / 快速步进的步长（%）。
    pub rapid_step_percent: f32,
    /// 降速阶段的粗步长（%）。
    pub coarse_step_percent: f32,
    /// 启动点/停止点的安全余量（%）。
    pub safe_offset_percent: f32,
    /// 扫描结束（以及测试）停在哪个占空比。
    pub resting_percent: f32,
    /// 满速阶段的起点。
    pub full_speed_percent: f32,
    /// "占空比降了但转速几乎没变"的判定阈值（比例）。
    pub plateau_tolerance: f32,
}

impl Default for ScannerOptions {
    fn default() -> Self {
        Self {
            stabilize_count: 3,
            stabilize_window: 6,
            stabilize_tolerance: 32.0,
            max_value_ticks: 80,
            step_ticks: 20,
            fan_start_ticks: 3,
            rapid_step_percent: 3.0,
            coarse_step_percent: 10.0,
            safe_offset_percent: 6.0,
            resting_percent: 70.0,
            full_speed_percent: 100.0,
            plateau_tolerance: 0.025,
        }
    }
}

impl ScannerOptions {
    /// 更快的扫描：稳定性判定更松、每个台阶等得更短。
    ///
    /// 代价是精度：窗口从 6 tick 降到 3 tick、容差从 32 RPM 放宽到 64 RPM，
    /// 在转速波动大的风扇上可能扫出不单调的表。适合"先看看能不能用"。
    #[must_use]
    pub fn fast() -> Self {
        Self {
            stabilize_count: 2,
            stabilize_window: 3,
            stabilize_tolerance: 64.0,
            max_value_ticks: 20,
            step_ticks: 6,
            fan_start_ticks: 2,
            ..Self::default()
        }
    }

    pub(crate) fn sanitize(&mut self) {
        self.stabilize_count = self.stabilize_count.max(1);
        self.stabilize_window = self.stabilize_window.max(2);
        self.stabilize_tolerance =
            if self.stabilize_tolerance.is_finite() { self.stabilize_tolerance.max(1.0) } else { 32.0 };
        self.max_value_ticks = self.max_value_ticks.max(1);
        self.step_ticks = self.step_ticks.max(1);
        self.fan_start_ticks = self.fan_start_ticks.max(1);
        self.rapid_step_percent = clamp_percent(self.rapid_step_percent, 3.0).max(0.5);
        self.coarse_step_percent = clamp_percent(self.coarse_step_percent, 10.0).max(1.0);
        self.safe_offset_percent = clamp_percent(self.safe_offset_percent, 6.0);
        self.resting_percent = clamp_percent(self.resting_percent, 70.0);
        self.full_speed_percent = clamp_percent(self.full_speed_percent, 100.0);
        self.plateau_tolerance =
            if self.plateau_tolerance.is_finite() { self.plateau_tolerance.max(0.0) } else { 0.025 };
    }
}

fn clamp_percent(value: f32, fallback: f32) -> f32 {
    if value.is_finite() { value.clamp(0.0, 100.0) } else { fallback }
}

/// 每 tick 喂给状态机的输入。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CalibrationInput {
    /// 配对转速传感器本 tick 的读数；`None` = 读不到。
    pub rpm: Option<f32>,
    /// 用户请求取消。
    pub cancelled: bool,
}

/// 状态机要求调用方执行的动作。
#[derive(Debug, Clone, PartialEq)]
pub enum CalibrationAction {
    /// 本 tick 什么都不做，等下一个 tick。
    Wait,
    /// 写这个占空比。
    Set { percent: f32 },
    /// 扫描完成。
    Done(CalibrationOutcome),
    /// 扫描中止。
    Aborted(CalibrationAbort),
}

/// 扫描成功的结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct CalibrationOutcome {
    /// 扫描出的 `% → RPM` 表（按百分比降序，与扫描顺序一致）。
    pub points: Vec<CalibrationPoint>,
    /// 建议的起动脉冲（%）。没观察到停转时为 0。
    pub start_percent: f32,
    /// 建议的停转阈值（%）。没观察到停转时为 0。
    pub stop_percent: f32,
    /// 观察到的最低/最高转速，方便用户一眼判断这条结果合不合理。
    pub min_rpm: u16,
    pub max_rpm: u16,
    /// 扫描过程中的非致命问题（读不到、超时、读数反常……）。
    pub warnings: Vec<String>,
}

impl CalibrationOutcome {
    /// 点数与转速范围是否够组成一张可用的表。
    ///
    /// 与 [`crate::calibration::Calibration::new`] 的判据一致：至少 2 个点、
    /// 且最高转速必须大于最低转速。不满足时 RPM 模式的曲线会拒绝激活。
    #[must_use]
    pub fn is_usable(&self) -> bool {
        self.points.len() >= 2 && self.max_rpm > self.min_rpm
    }

    /// 把结果整理成 `Calibration` 需要的点集（升序）。
    #[must_use]
    pub fn table(&self) -> Vec<CalibrationPoint> {
        let mut points = self.points.clone();
        points.sort_by_key(|point| point.percent);
        points
    }
}

/// 扫描中止的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CalibrationAbort {
    #[error("校准被取消")]
    Cancelled,
    /// 拉满之后始终读不到转速。通常是：没有配对转速传感器、风扇没接、传感器名字对不上。
    #[error("在 {at_percent}% 下始终读不到转速（检查配对转速传感器、风扇是否接好）")]
    SensorNeverReacted { at_percent: u8 },
    /// 逐步加占空比直到接近满速，风扇仍然不转。
    #[error("加到 {tried_up_to}% 风扇仍然不转")]
    FanNeverSpun { tried_up_to: u8 },
}

/// 扫描进度，给 CLI / UI 显示用。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalibrationProgress {
    pub phase: CalibrationPhase,
    /// 当前正在等的占空比。
    pub current_percent: f32,
    pub points: usize,
    pub elapsed_ticks: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CalibrationPhase {
    FullSpeed,
    Descending,
    FindingStart,
    Resting,
    Finished,
}

impl CalibrationPhase {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::FullSpeed => "拉满测满速",
            Self::Descending => "逐步降速",
            Self::FindingStart => "找启动点",
            Self::Resting => "收尾",
            Self::Finished => "已结束",
        }
    }
}

/// 「转速稳定了吗」的判据：窗口内的最小二乘斜率接近 0，且连续 N 次成立。
///
/// 用回归而不是"相邻两点差很小"，是因为风扇转速的读数本身有几十 RPM 的噪声，
/// 差分会被噪声淹没；在 6 个点的窗口上拟合斜率能把噪声平掉。
#[derive(Debug, Clone)]
pub struct ValueStability {
    trend: LinearRegressionTrend,
    required: u32,
    count: u32,
    values: Vec<f32>,
}

impl ValueStability {
    #[must_use]
    pub fn new(required: u32, window: usize, tolerance: f32) -> Self {
        Self {
            trend: LinearRegressionTrend::new(window, tolerance),
            required: required.max(1),
            count: 0,
            values: Vec::new(),
        }
    }

    #[must_use]
    pub fn from_options(options: &ScannerOptions) -> Self {
        Self::new(options.stabilize_count, options.stabilize_window, options.stabilize_tolerance)
    }

    /// 清空全部状态（每个台阶开始时要调用）。
    pub fn reset(&mut self) {
        self.trend.reset();
        self.count = 0;
        self.values.clear();
    }

    /// 喂一个读数，返回"当前是否已判定稳定"。
    pub fn observe(&mut self, rpm: Option<f32>) -> bool {
        let Some(rpm) = rpm.filter(|value| value.is_finite()) else {
            // 读不到就当作"没稳定"：不要把 `None` 算进稳定样本里。
            self.reset();
            return false;
        };
        if self.trend.update(rpm) == Trend::Neutral {
            self.values.push(rpm);
            self.count = self.count.saturating_add(1);
        } else {
            self.values.clear();
            self.count = 0;
        }
        self.is_stable()
    }

    #[must_use]
    pub const fn is_stable(&self) -> bool {
        self.count >= self.required
    }

    /// 稳定窗口内见过的最大值（满速阶段取它，避免取到下降沿）。
    #[must_use]
    pub fn max_value(&self) -> Option<f32> {
        self.values.iter().copied().reduce(f32::max)
    }

    /// 稳定窗口内的平均值。比"取最后一个"更能代表这个台阶的真实转速。
    #[must_use]
    pub fn mean_value(&self) -> Option<f32> {
        if self.values.is_empty() {
            return None;
        }
        Some(self.values.iter().sum::<f32>() / self.values.len() as f32)
    }

    /// 还在收集中的样本数（用于进度显示）。
    #[must_use]
    pub fn samples(&self) -> usize {
        self.values.len()
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    FullSpeed { waited: u32 },
    Descending { current: f32, waited: u32 },
    FindingStart { current: f32, base: f32, waited: u32 },
    Resting { waited: u32 },
    Finished,
}

/// 自动校准状态机。
#[derive(Debug, Clone)]
pub struct CalibrationScanner {
    options: ScannerOptions,
    phase: Phase,
    stability: ValueStability,
    points: Vec<CalibrationPoint>,
    start_percent: f32,
    stop_percent: f32,
    max_rpm: f32,
    elapsed: u32,
    warnings: Vec<String>,
    /// 出现过至少一个有效读数（用来区分"传感器没反应"与"读到 0"）。
    saw_any_reading: bool,
}

impl CalibrationScanner {
    /// 开始一次扫描，返回状态机与**第一个动作**（拉满）。
    #[must_use]
    pub fn start(options: ScannerOptions) -> (Self, CalibrationAction) {
        let mut options = options;
        options.sanitize();
        let scanner = Self {
            options,
            phase: Phase::FullSpeed { waited: 0 },
            stability: ValueStability::from_options(&options),
            points: Vec::new(),
            start_percent: 0.0,
            stop_percent: 0.0,
            max_rpm: 0.0,
            elapsed: 0,
            warnings: Vec::new(),
            saw_any_reading: false,
        };
        let action = CalibrationAction::Set { percent: options.full_speed_percent };
        (scanner, action)
    }

    #[must_use]
    pub const fn options(&self) -> ScannerOptions {
        self.options
    }

    #[must_use]
    pub fn points(&self) -> &[CalibrationPoint] {
        &self.points
    }

    #[must_use]
    pub fn progress(&self) -> CalibrationProgress {
        let (phase, current) = match self.phase {
            Phase::FullSpeed { .. } => (CalibrationPhase::FullSpeed, self.options.full_speed_percent),
            Phase::Descending { current, .. } => (CalibrationPhase::Descending, current),
            Phase::FindingStart { current, .. } => (CalibrationPhase::FindingStart, current),
            Phase::Resting { .. } => (CalibrationPhase::Resting, self.options.resting_percent),
            Phase::Finished => (CalibrationPhase::Finished, 0.0),
        };
        CalibrationProgress {
            phase,
            current_percent: current,
            points: self.points.len(),
            elapsed_ticks: self.elapsed,
        }
    }

    /// 推进一个 tick。
    pub fn step(&mut self, input: CalibrationInput) -> CalibrationAction {
        if input.cancelled {
            return self.abort(CalibrationAbort::Cancelled);
        }
        if input.rpm.is_some_and(|value| value.is_finite()) {
            self.saw_any_reading = true;
        }
        self.elapsed = self.elapsed.saturating_add(1);

        match self.phase {
            Phase::FullSpeed { waited } => self.step_full_speed(input, waited + 1),
            Phase::Descending { current, waited } => self.step_descending(input, current, waited + 1),
            Phase::FindingStart { current, base, waited } => {
                self.step_finding_start(input, current, base, waited + 1)
            }
            Phase::Resting { .. } => {
                self.phase = Phase::Finished;
                CalibrationAction::Done(self.outcome())
            }
            Phase::Finished => CalibrationAction::Done(self.outcome()),
        }
    }

    // ------------------------------------------------------------ 阶段 1

    fn step_full_speed(&mut self, input: CalibrationInput, waited: u32) -> CalibrationAction {
        let stable = self.stability.observe(input.rpm);

        if stable {
            let max = self.stability.max_value().unwrap_or(0.0);
            if max <= 0.0 {
                return self.abort(self.no_reading_abort());
            }
            self.max_rpm = max;
            self.points.push(CalibrationPoint::new(
                self.options.full_speed_percent.round().clamp(0.0, 100.0) as u8,
                round_rpm(max),
                false,
            ));
            return self.begin_descend(self.options.full_speed_percent);
        }

        if waited < self.options.max_value_ticks {
            self.phase = Phase::FullSpeed { waited };
            return CalibrationAction::Wait;
        }

        // 超时：参考实现此时直接用当前读数继续。我们照做，但把问题记下来 ——
        // 一条"满速没稳定"的警告能让用户明白为什么表可能是歪的。
        let fallback = input.rpm.or(self.stability.max_value());
        match fallback.filter(|value| value.is_finite() && *value > 0.0) {
            Some(value) => {
                self.warnings.push(format!(
                    "满速在 {} 个 tick 内没有稳定（最后一次读数 {:.0} rpm），表可能偏高或偏低",
                    self.options.max_value_ticks, value
                ));
                self.max_rpm = value;
                self.points.push(CalibrationPoint::new(
                    self.options.full_speed_percent.round().clamp(0.0, 100.0) as u8,
                    round_rpm(value),
                    false,
                ));
                self.begin_descend(self.options.full_speed_percent)
            }
            None => self.abort(self.no_reading_abort()),
        }
    }

    /// 拉满之后拿不到任何有效转速时，区分两种情况：
    ///
    /// * **读不到**（一路 `None`）：传感器没配好、风扇没插在测速口上；
    /// * **读到 0**：传感器是好的，但风扇就是不转（线掉了、坏了、供电没了）。
    ///
    /// 这两件事对用户的下一步动作完全不同，所以不能混成一条消息。
    fn no_reading_abort(&self) -> CalibrationAbort {
        let at_percent = self.options.full_speed_percent.round().clamp(0.0, 100.0) as u8;
        if self.saw_any_reading {
            CalibrationAbort::FanNeverSpun { tried_up_to: at_percent }
        } else {
            CalibrationAbort::SensorNeverReacted { at_percent }
        }
    }

    // ------------------------------------------------------------ 阶段 2

    fn step_descending(&mut self, input: CalibrationInput, current: f32, waited: u32) -> CalibrationAction {
        let rpm = input.rpm.filter(|value| value.is_finite());
        let stopped = rpm.is_some_and(|value| value <= 0.0);
        let stable = self.stability.observe(input.rpm);

        if !stopped && !stable && waited < self.options.step_ticks {
            self.phase = Phase::Descending { current, waited };
            return CalibrationAction::Wait;
        }

        let measured = if stopped {
            0.0
        } else if stable {
            self.stability.mean_value().or(rpm).unwrap_or(0.0)
        } else {
            self.warnings.push(format!(
                "{current:.0}% 在 {} 个 tick 内没有稳定，用了最后一次读数",
                self.options.step_ticks
            ));
            rpm.unwrap_or(0.0)
        };

        self.record_point(current, measured);

        if stopped {
            // 风扇停了 → 记下停止点，去找启动点。
            self.stop_percent = clamp_percent(current + self.options.safe_offset_percent, 0.0);
            let next = clamp_percent(current + self.options.rapid_step_percent, 100.0);
            if next <= current {
                return self.finish();
            }
            self.phase = Phase::FindingStart { current: next, base: current, waited: 0 };
            return CalibrationAction::Set { percent: next };
        }

        let next = next_coarse_step(current, self.options.coarse_step_percent);
        if next >= current {
            // 已经到 0% 而风扇还在转：不存在"停止点"，start/stop 都留 0。
            self.start_percent = 0.0;
            self.stop_percent = 0.0;
            return self.finish();
        }
        self.stability.reset();
        self.phase = Phase::Descending { current: next, waited: 0 };
        CalibrationAction::Set { percent: next }
    }

    // ------------------------------------------------------------ 阶段 3

    fn step_finding_start(
        &mut self,
        input: CalibrationInput,
        current: f32,
        base: f32,
        waited: u32,
    ) -> CalibrationAction {
        let _ = base;
        if input.rpm.is_some_and(|value| value > 0.0) {
            self.start_percent = clamp_percent(current + self.options.safe_offset_percent, 100.0);
            return self.finish();
        }
        if waited < self.options.fan_start_ticks {
            self.phase = Phase::FindingStart { current, base, waited };
            return CalibrationAction::Wait;
        }
        let next = clamp_percent(current + self.options.rapid_step_percent, 100.0);
        if next >= 100.0 && input.rpm.is_none_or(|value| value <= 0.0) {
            return self.abort(CalibrationAbort::FanNeverSpun {
                tried_up_to: current.round().clamp(0.0, 100.0) as u8,
            });
        }
        self.phase = Phase::FindingStart { current: next, base, waited: 0 };
        CalibrationAction::Set { percent: next }
    }

    // ------------------------------------------------------------ 收尾

    fn finish(&mut self) -> CalibrationAction {
        self.phase = Phase::Resting { waited: 0 };
        CalibrationAction::Set { percent: self.options.resting_percent }
    }

    fn begin_descend(&mut self, from: f32) -> CalibrationAction {
        let next = next_coarse_step(from, self.options.coarse_step_percent);
        self.stability.reset();
        self.phase = Phase::Descending { current: next, waited: 0 };
        CalibrationAction::Set { percent: next }
    }

    fn abort(&mut self, reason: CalibrationAbort) -> CalibrationAction {
        self.phase = Phase::Finished;
        CalibrationAction::Aborted(reason)
    }

    fn outcome(&self) -> CalibrationOutcome {
        let min_rpm = self.points.iter().map(|point| point.rpm).min().unwrap_or(0);
        let max_rpm = self.points.iter().map(|point| point.rpm).max().unwrap_or(0);
        let mut warnings = self.warnings.clone();
        if self.points.len() < 2 {
            warnings.push("只扫到 1 个点，RPM 模式不会生效".to_string());
        }
        if self.start_percent == 0.0 && self.stop_percent == 0.0 && min_rpm > 0 {
            warnings
                .push("全程 0% 也没停转，所以没有启动/停止点（0 RPM 模式与 Stop% 功能不可用）".to_string());
        }
        CalibrationOutcome {
            points: self.points.clone(),
            start_percent: self.start_percent,
            stop_percent: self.stop_percent,
            min_rpm,
            max_rpm,
            warnings,
        }
    }

    /// 记录一个台阶。规则（与对标实现一致，但写得更明确）：
    ///
    /// * 转速**不高于**上一点 → 记录；
    /// * 比上一点高出不到 `plateau_tolerance`（默认 2.5%）→ 当作"高原"，
    ///   沿用上一点的转速。降了占空比转速反而涨一点点，几乎一定是读数噪声；
    /// * 高出更多 → **跳过**这一点并记一条警告。这种反常读数如果写进表里，
    ///   会让 `% → RPM` 的换算在那一带变得不可信。
    fn record_point(&mut self, percent: f32, rpm: f32) {
        if !rpm.is_finite() || rpm < 0.0 {
            return;
        }
        let percent = percent.round().clamp(0.0, 100.0) as u8;
        let rpm = round_rpm(rpm);
        match self.points.last().copied() {
            None => self.points.push(CalibrationPoint::new(percent, rpm, false)),
            Some(previous) => {
                if u32::from(rpm) <= u32::from(previous.rpm) {
                    self.points.push(CalibrationPoint::new(percent, rpm, false));
                    return;
                }
                let increase = if previous.rpm > 0 {
                    (f32::from(rpm) - f32::from(previous.rpm)) / f32::from(previous.rpm)
                } else {
                    f32::INFINITY
                };
                if increase < self.options.plateau_tolerance {
                    // 高原：沿用上一点的转速，表保持单调
                    self.points.push(CalibrationPoint::new(percent, previous.rpm, false));
                } else {
                    self.warnings.push(format!(
                        "{percent}% 读到 {rpm} rpm，比上一点（{}%，{} rpm）还高，已跳过",
                        previous.percent, previous.rpm
                    ));
                }
            }
        }
    }
}

/// 下一级粗步进：`100 → 90 → … → 10 → 1 → 0`。
fn next_coarse_step(current: f32, step: f32) -> f32 {
    let next = if (current - 10.0).abs() < f32::EPSILON {
        1.0
    } else if (current - 1.0).abs() < f32::EPSILON {
        0.0
    } else {
        current - step
    };
    clamp_percent(next, 0.0)
}

fn round_rpm(rpm: f32) -> u16 {
    if !rpm.is_finite() || rpm <= 0.0 {
        return 0;
    }
    rpm.round().clamp(0.0, f32::from(u16::MAX)) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一把"正常"的风扇：低于 10% 不转，10% 起转速线性上升。
    ///
    /// 选 10% 作为启动阈值是为了让测试里的数字好核对：
    /// 100% → 1100、10% → 200、1% 与 0% → 0。
    fn normal_fan(percent: f32) -> f32 {
        if percent < 10.0 { 0.0 } else { 100.0 + percent * 10.0 }
    }

    fn quiet_options() -> ScannerOptions {
        // 让测试跑得快：每个台阶只需要 3 tick 就算稳定。
        ScannerOptions {
            stabilize_count: 1,
            stabilize_window: 2,
            stabilize_tolerance: 40.0,
            max_value_ticks: 20,
            step_ticks: 10,
            fan_start_ticks: 2,
            ..Default::default()
        }
    }

    struct Run {
        outcome: CalibrationOutcome,
        sets: Vec<f32>,
    }

    /// 用一个纯函数当"风扇"把状态机跑到底。
    fn run<F: Fn(f32) -> f32>(fan: F, options: ScannerOptions, noise: f32) -> Run {
        let (mut scanner, mut action) = CalibrationScanner::start(options);
        let mut sets = Vec::new();
        let mut current = options.full_speed_percent;
        let mut step = 0u32;
        for _ in 0..10_000 {
            match action {
                CalibrationAction::Wait => {}
                CalibrationAction::Set { percent } => {
                    sets.push(percent);
                    current = percent;
                    step = 0;
                }
                CalibrationAction::Done(outcome) => return Run { outcome, sets },
                CalibrationAction::Aborted(reason) => {
                    panic!("扫描中止：{reason}\n已设置过的值：{sets:?}")
                }
            }
            // 简单的读数模型：给定占空比下的转速，加上一点确定性"噪声"
            let base = fan(current);
            let wobble = if noise > 0.0 { ((step % 3) as f32 - 1.0) * noise } else { 0.0 };
            let rpm = if base <= 0.0 { Some(0.0) } else { Some(base + wobble) };
            step += 1;
            action = scanner.step(CalibrationInput { rpm, cancelled: false });
        }
        panic!("扫描没有收敛");
    }

    #[test]
    fn scans_a_normal_fan_end_to_end() {
        let run = run(normal_fan, quiet_options(), 0.0);
        let outcome = run.outcome;

        assert!(outcome.is_usable(), "{outcome:?}");
        // 满速 100% → 100 + 100*10 = 1100
        assert_eq!(outcome.max_rpm, 1100);
        assert_eq!(outcome.min_rpm, 0);

        // 完整的占空比序列：
        //   拉满 → 粗步进降到 1% → 风扇已停 → 每级 +3% 找启动点 → 找到了 → 收尾 70%
        assert_eq!(
            run.sets,
            vec![
                100.0, 90.0, 80.0, 70.0, 60.0, 50.0, 40.0, 30.0, 20.0, 10.0, 1.0, // 降速
                4.0, 7.0, 10.0, // 找启动点
                70.0, // 收尾
            ],
            "完整序列"
        );

        // 停止点 = 观察到停转时的占空比（1%）+ 安全余量 6
        assert_eq!(outcome.stop_percent, 7.0);
        // 启动点 = 风扇转起来的那一级（10%）+ 安全余量 6
        assert_eq!(outcome.start_percent, 16.0);

        // 表里是降速阶段记录的点，按百分比升序排列后必须单调不减
        let table = outcome.table();
        assert_eq!(table.len(), 11, "降速阶段有 11 个台阶：{table:?}");
        assert_eq!(table.first().unwrap().percent, 1);
        assert_eq!(table.first().unwrap().rpm, 0);
        assert_eq!(table.last().unwrap().percent, 100);
        assert_eq!(table.last().unwrap().rpm, 1100);
        // 表必须是单调不减的
        for window in table.windows(2) {
            assert!(
                window[0].rpm <= window[1].rpm,
                "表不单调：{}% → {} rpm，{}% → {} rpm",
                window[0].percent,
                window[0].rpm,
                window[1].percent,
                window[1].rpm
            );
        }
    }

    #[test]
    fn noise_does_not_break_the_table() {
        let run = run(normal_fan, quiet_options(), 8.0);
        let table = run.outcome.table();
        for window in table.windows(2) {
            assert!(window[0].rpm <= window[1].rpm, "有噪声时表仍然必须单调：{table:?}");
        }
    }

    #[test]
    fn a_fan_that_never_stops_gets_no_start_or_stop_percent() {
        // 0% 也转（有些风扇由 BIOS 供电，或者 DC 模式下无法真正停转）
        let run = run(|percent: f32| 400.0 + percent * 10.0, quiet_options(), 0.0);
        assert_eq!(run.outcome.start_percent, 0.0);
        assert_eq!(run.outcome.stop_percent, 0.0);
        assert!(run.outcome.is_usable());
        assert!(
            run.outcome.warnings.iter().any(|warning| warning.contains("没有启动/停止点")),
            "{:?}",
            run.outcome.warnings
        );
    }

    #[test]
    fn a_sensor_that_never_reports_aborts_with_a_clear_reason() {
        let (mut scanner, mut action) = CalibrationScanner::start(quiet_options());
        for _ in 0..200 {
            match action {
                CalibrationAction::Wait => {}
                CalibrationAction::Set { .. } => {}
                CalibrationAction::Aborted(reason) => {
                    assert_eq!(
                        reason,
                        CalibrationAbort::SensorNeverReacted {
                            at_percent: quiet_options().full_speed_percent as u8
                        }
                    );
                    return;
                }
                CalibrationAction::Done(_) => panic!("不该成功"),
            }
            action = scanner.step(CalibrationInput { rpm: None, cancelled: false });
        }
        panic!("没有中止");
    }

    #[test]
    fn a_fan_that_reads_zero_at_full_speed_is_reported_as_not_spinning() {
        // 传感器是好的（读到 0），但风扇就是不转 —— 与"读不到"必须区分开：
        // 前者用户去检查风扇接线/供电，后者去检查传感器配对。
        let (mut scanner, mut action) = CalibrationScanner::start(quiet_options());
        for _ in 0..200 {
            if let CalibrationAction::Aborted(reason) = action {
                assert_eq!(reason, CalibrationAbort::FanNeverSpun { tried_up_to: 100 });
                return;
            }
            if let CalibrationAction::Done(_) = action {
                panic!("不该成功");
            }
            action = scanner.step(CalibrationInput { rpm: Some(0.0), cancelled: false });
        }
        panic!("没有中止");
    }

    #[test]
    fn a_fan_that_never_spins_aborts_after_climbing_to_full_speed() {
        // 传感器读得到 0，但风扇根本不转
        let (mut scanner, mut action) = CalibrationScanner::start(quiet_options());
        let mut last_set = 0.0f32;
        for _ in 0..10_000 {
            match action {
                CalibrationAction::Wait => {}
                CalibrationAction::Set { percent } => last_set = percent,
                CalibrationAction::Aborted(reason) => {
                    assert!(matches!(reason, CalibrationAbort::FanNeverSpun { .. }), "{reason}");
                    assert!(last_set >= 90.0, "应当一直加到接近满速才放弃，最后是 {last_set}");
                    return;
                }
                CalibrationAction::Done(_) => panic!("不该成功"),
            }
            action = scanner.step(CalibrationInput { rpm: Some(0.0), cancelled: false });
        }
        panic!("没有中止");
    }

    #[test]
    fn cancellation_is_honoured_at_any_phase() {
        let (mut scanner, mut action) = CalibrationScanner::start(quiet_options());
        for _ in 0..5 {
            match action {
                CalibrationAction::Set { percent } => {
                    let _ = percent;
                }
                CalibrationAction::Wait => {}
                other => panic!("还没到结束：{other:?}"),
            }
            action = scanner.step(CalibrationInput { rpm: Some(1000.0), cancelled: false });
        }
        let action = scanner.step(CalibrationInput { rpm: Some(1000.0), cancelled: true });
        assert_eq!(action, CalibrationAction::Aborted(CalibrationAbort::Cancelled));
    }

    #[test]
    fn a_reading_that_rises_while_duty_drops_is_skipped_with_a_warning() {
        let mut scanner = CalibrationScanner::start(quiet_options()).0;
        scanner.points.push(CalibrationPoint::new(90, 1000, false));
        scanner.record_point(80.0, 1000.0);
        assert_eq!(scanner.points.len(), 2, "持平应当记录");
        scanner.record_point(70.0, 1010.0);
        assert_eq!(scanner.points.len(), 3, "高出 1% 属于高原，沿用上一点转速");
        assert_eq!(scanner.points.last().unwrap().rpm, 1000);
        scanner.record_point(60.0, 1500.0);
        assert_eq!(scanner.points.len(), 3, "高出 50% 属于反常读数，应当跳过");
        assert!(scanner.warnings.iter().any(|warning| warning.contains("已跳过")));
    }

    #[test]
    fn points_are_recorded_in_descending_duty_order_then_sorted_for_the_table() {
        let run = run(normal_fan, quiet_options(), 0.0);
        let recorded: Vec<u8> = run.outcome.points.iter().map(|point| point.percent).collect();
        let mut sorted = recorded.clone();
        sorted.sort_unstable();
        sorted.reverse();
        assert_eq!(recorded, sorted, "扫描顺序应当是降序：{recorded:?}");
        let table = run.outcome.table();
        assert!(table.windows(2).all(|window| window[0].percent < window[1].percent));
    }

    #[test]
    fn default_options_match_the_documented_constants() {
        let options = ScannerOptions::default();
        assert_eq!(options.stabilize_count, 3);
        assert_eq!(options.stabilize_window, 6);
        assert_eq!(options.stabilize_tolerance, 32.0);
        assert_eq!(options.max_value_ticks, 80);
        assert_eq!(options.step_ticks, 20);
        assert_eq!(options.fan_start_ticks, 3);
        assert_eq!(options.rapid_step_percent, 3.0);
        assert_eq!(options.coarse_step_percent, 10.0);
        assert_eq!(options.safe_offset_percent, 6.0);
        assert_eq!(options.resting_percent, 70.0);
    }

    #[test]
    fn options_are_sanitized() {
        let mut options = ScannerOptions {
            stabilize_count: 0,
            stabilize_window: 0,
            stabilize_tolerance: f32::NAN,
            max_value_ticks: 0,
            step_ticks: 0,
            fan_start_ticks: 0,
            rapid_step_percent: f32::NAN,
            coarse_step_percent: -5.0,
            safe_offset_percent: 1000.0,
            resting_percent: -1.0,
            full_speed_percent: f32::NAN,
            plateau_tolerance: f32::NAN,
        };
        options.sanitize();
        assert_eq!(options.stabilize_count, 1);
        assert_eq!(options.stabilize_window, 2);
        assert_eq!(options.stabilize_tolerance, 32.0);
        assert_eq!(options.max_value_ticks, 1);
        assert_eq!(options.step_ticks, 1);
        assert_eq!(options.fan_start_ticks, 1);
        assert_eq!(options.rapid_step_percent, 3.0);
        assert_eq!(options.coarse_step_percent, 1.0);
        assert_eq!(options.safe_offset_percent, 100.0);
        assert_eq!(options.resting_percent, 0.0);
        assert_eq!(options.full_speed_percent, 100.0);
    }

    #[test]
    fn coarse_steps_walk_100_90_10_1_0() {
        let options = ScannerOptions::default();
        let mut current = 100.0;
        let mut seen = vec![current];
        for _ in 0..20 {
            let next = next_coarse_step(current, options.coarse_step_percent);
            if next >= current {
                break;
            }
            current = next;
            seen.push(current);
        }
        assert_eq!(seen, vec![100.0, 90.0, 80.0, 70.0, 60.0, 50.0, 40.0, 30.0, 20.0, 10.0, 1.0, 0.0]);
    }

    #[test]
    fn stability_needs_a_flat_window() {
        let mut stability = ValueStability::new(3, 4, 32.0);
        // 上升中：不稳定
        for rpm in [1000.0, 1100.0, 1200.0, 1300.0, 1400.0] {
            assert!(!stability.observe(Some(rpm)), "{rpm} 时不该判定稳定");
        }
        // 平了：窗口填满后开始计数
        for _ in 0..6 {
            stability.observe(Some(1400.0));
        }
        assert!(stability.is_stable());
        assert_eq!(stability.max_value(), Some(1400.0));
        assert_eq!(stability.mean_value(), Some(1400.0));
    }

    #[test]
    fn a_missing_reading_resets_stability() {
        let mut stability = ValueStability::new(1, 2, 32.0);
        // 窗口 2：前两个样本只在填窗口，第三个才开始给方向
        stability.observe(Some(1000.0));
        stability.observe(Some(1000.0));
        assert!(stability.observe(Some(1000.0)));
        assert!(stability.is_stable());
        assert!(!stability.observe(None), "读不到必须当成「没稳定」");
        assert!(!stability.is_stable());
        assert_eq!(stability.samples(), 0);
    }

    #[test]
    fn progress_reports_the_phase_and_the_point_count() {
        let (mut scanner, action) = CalibrationScanner::start(quiet_options());
        assert_eq!(action, CalibrationAction::Set { percent: 100.0 });
        assert_eq!(scanner.progress().phase, CalibrationPhase::FullSpeed);

        for _ in 0..40 {
            let action = scanner.step(CalibrationInput { rpm: Some(1900.0), cancelled: false });
            if !matches!(action, CalibrationAction::Wait) {
                break;
            }
        }
        assert_eq!(scanner.progress().phase, CalibrationPhase::Descending);
        assert_eq!(scanner.progress().points, 1);
        assert!(scanner.progress().elapsed_ticks > 0);
    }
}
