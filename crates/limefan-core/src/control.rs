// SPDX-License-Identifier: GPL-3.0-or-later
//! 控制输出级：把曲线输出加工成"这一 tick 应该写给硬件的百分比"。
//!
//! 这一层是整份代码里最需要逐字对齐语义的地方——用户从别的工具迁移过来时，
//! 参数名字都认识，但如果不按同样的规则运算，结果就会"感觉不对"。
//!
//! 每个 tick 的处理顺序（顺序不可变，每一步都会影响下一步的输入）：
//!
//! ```text
//! 0. 解析曲线输出（RPM → %）；不可用则放弃控制权（或走兜底）
//! 1. 外部篡改检测（读回来的值与指令不符）
//! 2. +offset，再夹到 [minimumPercent, 100]
//! 3. 校准避让区修正
//! 4. 首次运行以硬件当前读数为起点
//! 5. 步进限幅 + 起动脉冲 / 停转阈值
//! ```
//!
//! 完整规格见 `docs/control-semantics.md`。

use serde::{Deserialize, Serialize};

use crate::calibration::{Calibration, CalibrationPoint};
use crate::curve::CommandMode;
use crate::tick::Ticker;
use crate::{SensorId, is_valid_reading};

/// 读回来的占空比与上个 tick 指令相差超过这个值，就认为有别的程序在写。
pub const OVERRIDE_TOLERANCE: f32 = 1.0;
/// 实测转速与校准表反推值相差超过满量程的这个比例，就认为校准失效/被覆盖。
pub const DISCREPANCY_TOLERANCE: f32 = 0.25;
/// 起动脉冲持续的 tick 数（前 `KICKSTART_TICKS - 1` tick 输出 start%）。
pub const KICKSTART_TICKS: u32 = 6;
/// 起动脉冲失效后，每 tick 强制爬升的百分比。
pub const KICKSTART_RAMP: f32 = 3.0;
/// 外部篡改需要连续多少个 tick 才判定（未开启 forceApply 时）。
pub const OVERRIDE_STUCK_TICKS: u32 = 10;
/// 校准偏差需要连续多少个 tick 才判定。
pub const DISCREPANCY_TICKS: u32 = 7;
/// 默认步进限幅。
pub const DEFAULT_STEP: f32 = 8.0;

/// 控制点的配置。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "snake_case")]
pub struct ControlConfig {
    /// 硬件标识，例如 `/lpc/nct6687d/control/0`。
    pub id: SensorId,
    /// 显示名（用户可改）。
    pub name: String,
    /// 是否启用控制。关闭时立即交还固件。
    pub enabled: bool,
    /// 绑定的曲线名。`None` 表示未绑定（此时控制不激活，除非开手动）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub curve: Option<String>,
    /// 手动模式：忽略曲线，直接输出 `manual_percent`。
    pub manual: bool,
    pub manual_percent: f32,
    /// 加在曲线输出上的偏移，**在** clamp 之前施加。
    pub offset: f32,
    /// 硬下限。手动模式下同样生效。
    pub minimum_percent: f32,
    /// 起动脉冲百分比。为 0 时停转阈值整体失效（见 `docs/control-semantics.md`）。
    pub start_percent: f32,
    /// 低于该值时直接写 0。
    pub stop_percent: f32,
    pub step_up: f32,
    pub step_down: f32,
    /// 检测到外部篡改时主动抢回控制权。
    pub force_apply: bool,
    /// 配对的转速传感器（用于起动脉冲判断与校准校验）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paired_rpm: Option<SensorId>,
    /// 校准表。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub calibration: Vec<CalibrationPoint>,
    /// 可选兜底：曲线输入不可用时，输出这个百分比而不是交还固件。
    /// 默认 `None`——交还固件是更安全的选择。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failsafe_percent: Option<f32>,
    /// 兜底生效前需要连续丢失输入的 tick 数。
    pub failsafe_after_ticks: u32,
}

impl Default for ControlConfig {
    fn default() -> Self {
        Self {
            id: SensorId::new(),
            name: String::new(),
            enabled: false,
            curve: None,
            manual: false,
            manual_percent: 50.0,
            offset: 0.0,
            minimum_percent: 0.0,
            start_percent: 0.0,
            stop_percent: 0.0,
            step_up: DEFAULT_STEP,
            step_down: DEFAULT_STEP,
            force_apply: false,
            paired_rpm: None,
            calibration: Vec::new(),
            failsafe_percent: None,
            failsafe_after_ticks: 3,
        }
    }
}

impl ControlConfig {
    #[must_use]
    pub fn new(id: impl Into<SensorId>, name: impl Into<String>) -> Self {
        Self { id: id.into(), name: name.into(), ..Default::default() }
    }

    /// 与硬件标识相同即为同一个控制点。
    #[must_use]
    pub fn matches(&self, id: &str) -> bool {
        self.id == id
    }

    fn sanitized(mut self) -> Self {
        let fix = |v: f32, fallback: f32| if v.is_finite() { v.clamp(0.0, 100.0) } else { fallback };
        self.manual_percent = fix(self.manual_percent, 50.0);
        self.minimum_percent = fix(self.minimum_percent, 0.0);
        self.start_percent = fix(self.start_percent, 0.0);
        self.stop_percent = fix(self.stop_percent, 0.0);
        if self.stop_percent > self.start_percent {
            // UI 层禁止这种组合；从配置文件读进来时静默修正，保证不变式成立。
            self.stop_percent = self.start_percent;
        }
        self.offset = if self.offset.is_finite() { self.offset } else { 0.0 };
        self.step_up = if self.step_up.is_finite() { self.step_up.max(0.0) } else { DEFAULT_STEP };
        self.step_down = if self.step_down.is_finite() { self.step_down.max(0.0) } else { DEFAULT_STEP };
        self.failsafe_percent = self.failsafe_percent.map(|v| fix(v, 100.0));
        self.failsafe_after_ticks = self.failsafe_after_ticks.max(1);
        self
    }
}

/// 曲线本 tick 的输出，连同它的单位。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CurveSample {
    pub value: f32,
    pub mode: CommandMode,
}

impl CurveSample {
    #[must_use]
    pub const fn percent(value: f32) -> Self {
        Self { value, mode: CommandMode::Percent }
    }

    #[must_use]
    pub const fn rpm(value: f32) -> Self {
        Self { value, mode: CommandMode::Rpm }
    }
}

/// 一个 tick 的输入。
#[derive(Debug, Clone, Copy, Default)]
pub struct ControlInput {
    /// 绑定的曲线本 tick 的输出；`None` = 曲线不可用 / 未绑定 / 已禁用。
    pub curve: Option<CurveSample>,
    /// 硬件**报告**的当前占空比。
    pub hardware_percent: Option<f32>,
    /// 配对转速传感器的读数。
    pub paired_rpm: Option<f32>,
}

/// 控制层要求硬件执行的动作。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Step {
    /// 本 tick 什么都不做（控制未激活，已经交还过固件了）。
    Idle,
    /// 交还固件缺省（BIOS 曲线 / GPU zero-RPM）。
    RestoreDefault,
    /// 写入占空比。
    Set {
        percent: f32,
        /// `true` 表示必须产生一次**真实**的寄存器写：即使这个值和硬件
        /// 缓存的当前值相同，也要先写一个不同的值再写目标值。用于从
        /// 外部程序手里抢回控制权。
        force: bool,
    },
}

/// 单个控制点的运行状态。
#[derive(Debug, Clone)]
pub struct ControlRuntime {
    config: ControlConfig,
    calibration: Option<Calibration>,
    last: Option<f32>,
    activated: bool,
    /// 起动脉冲计数器（不自动复位）。
    kickstart: Ticker,
    /// 外部篡改计数器（不自动复位）。
    stuck: Ticker,
    /// 校准偏差计数器（不自动复位）。
    discrepancy: Ticker,
    external_override: bool,
    in_avoid: bool,
    missing_ticks: u32,
}

impl ControlRuntime {
    #[must_use]
    pub fn new(config: ControlConfig) -> Self {
        let mut this = Self {
            config: ControlConfig::default(),
            calibration: None,
            last: None,
            activated: false,
            kickstart: Ticker::new(KICKSTART_TICKS, false),
            stuck: Ticker::new(OVERRIDE_STUCK_TICKS, false),
            discrepancy: Ticker::new(DISCREPANCY_TICKS, false),
            external_override: false,
            in_avoid: false,
            missing_ticks: 0,
        };
        this.apply_config(config);
        this
    }

    #[must_use]
    pub fn config(&self) -> &ControlConfig {
        &self.config
    }

    #[must_use]
    pub fn calibration(&self) -> Option<&Calibration> {
        self.calibration.as_ref()
    }

    /// 最近一个 tick 实际写出的百分比。
    #[must_use]
    pub const fn last_command(&self) -> Option<f32> {
        self.last
    }

    /// 是否检测到别的程序在写这个控制点（UI 上显示 `?`）。
    #[must_use]
    pub const fn external_override(&self) -> bool {
        self.external_override
    }

    /// 本 tick 的输出是否被校准避让区改过。
    #[must_use]
    pub const fn in_avoid(&self) -> bool {
        self.in_avoid
    }

    #[must_use]
    pub const fn is_activated(&self) -> bool {
        self.activated
    }

    /// 换配置。会重建校准表；参数变化不会重置步进状态（避免编辑配置时风扇抽风）。
    pub fn apply_config(&mut self, config: ControlConfig) {
        let config = config.sanitized();
        if config == self.config {
            return;
        }
        self.calibration = Calibration::new(&config.calibration, config.start_percent, config.stop_percent);
        // 起动脉冲阈值依赖 start/stop，参数变了要重新计数。
        if self.config.start_percent != config.start_percent
            || self.config.stop_percent != config.stop_percent
        {
            self.kickstart.reset();
        }
        if self.config.force_apply != config.force_apply {
            self.stuck.reset();
        }
        self.config = config;
    }

    /// 主动放弃控制并交还固件（关闭控制、应用退出、后端摘除时调用）。
    pub fn deactivate(&mut self) -> Step {
        let was_active = self.activated;
        self.reset_state();
        if was_active { Step::RestoreDefault } else { Step::Idle }
    }

    fn reset_state(&mut self) {
        self.last = None;
        self.activated = false;
        self.external_override = false;
        self.in_avoid = false;
        self.missing_ticks = 0;
        self.kickstart.reset();
        self.stuck.reset();
        self.discrepancy.reset();
    }

    /// 曲线输出 → 目标百分比。
    ///
    /// RPM 模式在这里被换算成百分比；没有校准表就无法换算，直接视为不可用。
    #[must_use]
    pub fn resolve_curve(&self, sample: Option<CurveSample>) -> Option<f32> {
        if !self.config.enabled {
            return None;
        }
        if self.config.manual {
            return Some(self.config.manual_percent);
        }
        self.config.curve.as_ref()?;
        let sample = sample?;
        if !sample.value.is_finite() {
            return None;
        }
        match sample.mode {
            CommandMode::Percent => Some(sample.value.clamp(0.0, 100.0)),
            CommandMode::Rpm => self.calibration.as_ref().map(|cal| cal.percent_for_rpm(sample.value)),
        }
    }

    /// 推进一个 tick。
    pub fn step(&mut self, input: ControlInput) -> Step {
        // 硬件报告的占空比必须落在 0..=100 且不是哨兵值，否则视为"读不到"。
        let hardware = input.hardware_percent.filter(|v| is_valid_reading(*v) && (0.0..=100.0).contains(v));

        let target0 = match self.resolve_curve(input.curve) {
            Some(value) => {
                self.missing_ticks = 0;
                value
            }
            None => {
                self.missing_ticks = self.missing_ticks.saturating_add(1);
                match self.config.failsafe_percent {
                    Some(fallback) => {
                        if self.missing_ticks >= self.config.failsafe_after_ticks {
                            fallback
                        } else {
                            // 兜底还没生效：先保持上一次输出，避免抖动。
                            self.last.unwrap_or(fallback)
                        }
                    }
                    None => {
                        if self.activated {
                            self.reset_state();
                            return Step::RestoreDefault;
                        }
                        return Step::Idle;
                    }
                }
            }
        };
        self.activated = true;

        // 1) 外部篡改检测
        let stuck = self.check_stuck(hardware);
        let discrepant = self.check_discrepancy(input.paired_rpm, hardware);
        self.external_override = stuck || discrepant;

        let mut force = false;
        if self.config.force_apply && self.external_override {
            self.last = None;
            force = true;
        }

        // 2) 偏移 + 下限
        let mut target = (target0 + self.config.offset).clamp(self.config.minimum_percent, 100.0);

        // 3) 校准避让区
        self.in_avoid = false;
        if let Some(calibration) = &self.calibration {
            let before = target;
            target = calibration.avoided_percent(target, self.last).clamp(self.config.minimum_percent, 100.0);
            self.in_avoid = (target - before).abs() >= 1.0;
        }

        // 4) 首次运行：以硬件当前读数为起点，避免从 0 猛冲
        let previous = self.last.or(hardware).unwrap_or(target);

        // 5) 步进 + 启停
        let next = self.get_updated_command(target, previous, input.paired_rpm);
        self.last = Some(next);
        Step::Set { percent: next, force }
    }

    fn check_stuck(&mut self, hardware: Option<f32>) -> bool {
        let (Some(hardware), Some(command)) = (hardware, self.last) else {
            self.stuck.reset();
            return false;
        };
        if (hardware - command).abs() > OVERRIDE_TOLERANCE {
            if self.config.force_apply { true } else { self.stuck.tick() }
        } else {
            self.stuck.reset();
            false
        }
    }

    fn check_discrepancy(&mut self, paired_rpm: Option<f32>, hardware: Option<f32>) -> bool {
        let (Some(calibration), Some(rpm), Some(percent)) = (&self.calibration, paired_rpm, hardware) else {
            self.discrepancy.reset();
            return false;
        };
        if !is_valid_reading(rpm) {
            self.discrepancy.reset();
            return false;
        }
        let full_scale = calibration.rpm_for_percent(100.0);
        if full_scale <= 0.0 {
            self.discrepancy.reset();
            return false;
        }
        let expected = calibration.rpm_for_percent(percent);
        if (rpm - expected).abs() / full_scale > DISCREPANCY_TOLERANCE {
            self.discrepancy.tick()
        } else {
            self.discrepancy.reset();
            false
        }
    }

    /// 步进限幅 + 起动脉冲 + 停转阈值。
    fn get_updated_command(&mut self, target: f32, previous: f32, paired_rpm: Option<f32>) -> f32 {
        let start = self.config.start_percent;
        let stop = self.config.stop_percent;

        // start == 0 时阈值恒为 0：此时停转阈值不生效。
        let threshold = if start <= 0.0 {
            0.0
        } else if stop <= 0.0 || (stop - start).abs() < f32::EPSILON {
            start - 1.0
        } else {
            stop
        };

        let below_threshold = previous <= threshold;
        let rpm_is_zero = paired_rpm.is_some_and(|r| is_valid_reading(r) && r <= 0.0);
        let at_start_without_rpm = paired_rpm.is_none() && (previous - start).abs() < f32::EPSILON;

        if threshold > 0.0 && target > threshold && (below_threshold || rpm_is_zero || at_start_without_rpm) {
            if !self.kickstart.tick() {
                // 起动脉冲：连续输出 start%。
                return start;
            }
            if rpm_is_zero {
                // 脉冲没能把风扇转起来：每 tick 硬爬 3%。
                return (previous + KICKSTART_RAMP).clamp(0.0, 100.0);
            }
        } else {
            self.kickstart.reset();
        }

        let delta = (target - previous).clamp(-self.config.step_down, self.config.step_up);
        let next = (previous + delta).clamp(0.0, 100.0);
        if next <= threshold { 0.0 } else { next }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(id: &str) -> ControlConfig {
        ControlConfig {
            id: id.into(),
            name: id.into(),
            enabled: true,
            curve: Some("c".into()),
            ..Default::default()
        }
    }

    fn input(percent: Option<f32>, hardware: Option<f32>, rpm: Option<f32>) -> ControlInput {
        ControlInput { curve: percent.map(CurveSample::percent), hardware_percent: hardware, paired_rpm: rpm }
    }

    fn set(step: Step) -> f32 {
        match step {
            Step::Set { percent, .. } => percent,
            other => panic!("expected Set, got {other:?}"),
        }
    }

    // C-01
    #[test]
    fn inactive_when_curve_is_missing() {
        let mut rt = ControlRuntime::new(cfg("a"));
        assert_eq!(rt.step(input(None, Some(40.0), None)), Step::Idle);
        // 先激活再丢失 → 交还固件
        set(rt.step(input(Some(50.0), Some(40.0), None)));
        assert_eq!(rt.step(input(None, Some(50.0), None)), Step::RestoreDefault);
        assert_eq!(rt.step(input(None, Some(50.0), None)), Step::Idle);
    }

    #[test]
    fn disabled_control_never_activates() {
        let mut c = cfg("a");
        c.enabled = false;
        let mut rt = ControlRuntime::new(c);
        assert_eq!(rt.step(input(Some(80.0), Some(20.0), None)), Step::Idle);
    }

    #[test]
    fn unbounded_curve_is_inactive() {
        let mut c = cfg("a");
        c.curve = None;
        let mut rt = ControlRuntime::new(c);
        assert_eq!(rt.step(input(Some(80.0), Some(20.0), None)), Step::Idle);
    }

    // C-02
    #[test]
    fn first_step_starts_from_hardware_reading() {
        let mut c = cfg("a");
        c.step_up = 8.0;
        c.step_down = 8.0;
        let mut rt = ControlRuntime::new(c);
        assert_close(set(rt.step(input(Some(60.0), Some(42.0), None))), 50.0);
    }

    // C-03 / C-04
    #[test]
    fn stepping_is_limited_per_tick() {
        let mut rt = ControlRuntime::new(cfg("a"));
        assert_close(set(rt.step(input(Some(30.0), Some(30.0), None))), 30.0);
        assert_close(set(rt.step(input(Some(60.0), Some(30.0), None))), 38.0);
        assert_close(set(rt.step(input(Some(0.0), Some(38.0), None))), 30.0);
    }

    // C-05
    #[test]
    fn kickstart_pulses_then_steps() {
        let mut c = cfg("a");
        c.start_percent = 40.0;
        c.stop_percent = 25.0;
        let mut rt = ControlRuntime::new(c);
        for tick in 0..5 {
            assert_close(set(rt.step(input(Some(50.0), Some(0.0), None))), 40.0);
            assert!(tick < 5);
        }
        // 第 6 tick 起走正常步进（起点是 40）
        assert_close(set(rt.step(input(Some(50.0), Some(40.0), None))), 48.0);
    }

    // C-06
    #[test]
    fn target_below_stop_threshold_snaps_to_zero() {
        let mut c = cfg("a");
        c.start_percent = 40.0;
        c.stop_percent = 25.0;
        let mut rt = ControlRuntime::new(c);
        // 硬件已经在 30，目标 20 < threshold 25 → 归零
        assert_close(set(rt.step(input(Some(20.0), Some(30.0), None))), 0.0);
    }

    // C-07
    #[test]
    fn stop_without_start_is_inert() {
        let mut c = cfg("a");
        c.start_percent = 0.0;
        c.stop_percent = 25.0; // 被 sanitize 成 0（stop <= start）
        let mut rt = ControlRuntime::new(c);
        assert_eq!(rt.config().stop_percent, 0.0);
        // 目标 10 会原样输出，而不是归零
        assert_close(set(rt.step(input(Some(10.0), Some(10.0), None))), 10.0);
    }

    // C-08
    #[test]
    fn start_equal_stop_sets_threshold_below_start() {
        let mut c = cfg("a");
        c.start_percent = 40.0;
        c.stop_percent = 40.0;
        let mut rt = ControlRuntime::new(c.clone());
        // 目标 50 > 39，且 previous 39 <= 39 → 起动脉冲
        assert_close(set(rt.step(input(Some(50.0), Some(39.0), None))), 40.0);
        // 目标 38 <= 39 → 归零
        let mut rt2 = ControlRuntime::new(c);
        assert_close(set(rt2.step(input(Some(38.0), Some(39.0), None))), 0.0);
    }

    // C-09 / C-10
    #[test]
    fn offset_then_minimum_clamp() {
        let mut c = cfg("a");
        c.offset = 10.0;
        c.minimum_percent = 30.0;
        // 硬件没有报告值时以目标为起点，一步到位
        let mut rt = ControlRuntime::new(c);
        assert_close(set(rt.step(input(Some(25.0), None, None))), 35.0);
        // 硬件报告 25% 时受步进限幅约束：目标 35，25 + 8 = 33
        let mut c3 = cfg("a2");
        c3.offset = 10.0;
        c3.minimum_percent = 30.0;
        let mut rt_b = ControlRuntime::new(c3);
        assert_close(set(rt_b.step(input(Some(25.0), Some(25.0), None))), 33.0);

        let mut c2 = cfg("b");
        c2.minimum_percent = 30.0;
        let mut rt2 = ControlRuntime::new(c2);
        assert_close(set(rt2.step(input(Some(0.0), None, None))), 30.0);
    }

    #[test]
    fn minimum_percent_applies_in_manual_mode() {
        let mut c = cfg("a");
        c.manual = true;
        c.manual_percent = 10.0;
        c.minimum_percent = 35.0;
        let mut rt = ControlRuntime::new(c);
        // 手动模式也受 minimumPercent 约束
        assert_close(set(rt.step(input(None, None, None))), 35.0);
        // 硬件报告 10% 时仍受步进限幅：10 + 8 = 18
        let mut c2 = cfg("b");
        c2.manual = true;
        c2.manual_percent = 10.0;
        c2.minimum_percent = 35.0;
        let mut rt2 = ControlRuntime::new(c2);
        assert_close(set(rt2.step(input(None, Some(10.0), None))), 18.0);
    }

    // C-14
    #[test]
    fn external_override_is_detected_after_ten_ticks() {
        let mut rt = ControlRuntime::new(cfg("a"));
        set(rt.step(input(Some(50.0), Some(50.0), None)));
        for _ in 0..(OVERRIDE_STUCK_TICKS - 1) {
            rt.step(input(Some(50.0), Some(90.0), None));
            assert!(!rt.external_override());
        }
        rt.step(input(Some(50.0), Some(90.0), None));
        assert!(rt.external_override());
    }

    #[test]
    fn external_override_is_cleared_when_values_match_again() {
        let mut rt = ControlRuntime::new(cfg("a"));
        set(rt.step(input(Some(50.0), Some(50.0), None)));
        for _ in 0..10 {
            rt.step(input(Some(50.0), Some(90.0), None));
        }
        assert!(rt.external_override());
        rt.step(input(Some(50.0), Some(50.0), None));
        assert!(!rt.external_override());
    }

    // C-15
    #[test]
    fn force_apply_requests_a_real_write() {
        let mut c = cfg("a");
        c.force_apply = true;
        let mut rt = ControlRuntime::new(c);
        set(rt.step(input(Some(50.0), Some(50.0), None)));
        let step = rt.step(input(Some(50.0), Some(90.0), None));
        assert!(matches!(step, Step::Set { force: true, .. }), "got {step:?}");
    }

    // C-16
    #[test]
    fn rpm_mode_without_calibration_is_inactive() {
        let mut rt = ControlRuntime::new(cfg("a"));
        let inp = ControlInput {
            curve: Some(CurveSample::rpm(900.0)),
            hardware_percent: Some(30.0),
            paired_rpm: None,
        };
        assert_eq!(rt.step(inp), Step::Idle);
    }

    // C-17
    #[test]
    fn rpm_mode_uses_calibration() {
        let mut c = cfg("a");
        c.calibration = vec![CalibrationPoint::new(20, 400, false), CalibrationPoint::new(80, 1600, false)];
        let mut rt = ControlRuntime::new(c);
        let inp = ControlInput {
            curve: Some(CurveSample::rpm(1000.0)),
            hardware_percent: Some(200.0),
            paired_rpm: None,
        };
        // 1000 rpm ≈ 49.6%，硬件报告 200% 超出 0..=100 会被当成无效读数 → 起点就是目标值
        let v = set(rt.step(inp));
        assert!((v - 49.6).abs() < 0.5, "expected ~49.6, got {v}");
    }

    #[test]
    fn rpm_below_minimum_maps_to_zero() {
        let mut c = cfg("a");
        c.calibration = vec![CalibrationPoint::new(20, 600, false), CalibrationPoint::new(80, 1600, false)];
        let mut rt = ControlRuntime::new(c);
        let inp = ControlInput {
            curve: Some(CurveSample::rpm(200.0)),
            hardware_percent: Some(0.0),
            paired_rpm: None,
        };
        assert_close(set(rt.step(inp)), 0.0);
    }

    // C-18 / C-19
    #[test]
    fn avoid_region_is_applied_and_flagged() {
        let mut c = cfg("a");
        c.calibration = vec![
            CalibrationPoint::new(20, 400, false),
            CalibrationPoint::new(40, 800, true),
            CalibrationPoint::new(60, 1200, true),
            CalibrationPoint::new(80, 1600, false),
        ];
        let mut rt = ControlRuntime::new(c);
        // 从下往上接近避让区 → 被推到下界 40，再受步进限幅从 39 走到 40
        set(rt.step(input(Some(39.0), Some(39.0), None)));
        let v = set(rt.step(input(Some(45.0), Some(39.0), None)));
        assert_close(v, 40.0);
        assert!(rt.in_avoid());
    }

    #[test]
    fn avoid_region_pushes_downward_to_upper_edge() {
        let mut c = cfg("a");
        c.calibration = vec![
            CalibrationPoint::new(20, 400, false),
            CalibrationPoint::new(40, 800, true),
            CalibrationPoint::new(60, 1200, true),
            CalibrationPoint::new(80, 1600, false),
        ];
        let mut rt = ControlRuntime::new(c);
        set(rt.step(input(Some(70.0), Some(70.0), None)));
        let v = set(rt.step(input(Some(45.0), Some(70.0), None)));
        assert_close(v, 62.0);
    }

    #[test]
    fn paired_rpm_zero_ramps_the_fan_up() {
        let mut c = cfg("a");
        c.start_percent = 40.0;
        c.stop_percent = 25.0;
        c.paired_rpm = Some("/lpc/x/fan/0".into());
        let mut rt = ControlRuntime::new(c);
        // 配对转速为 0：前 5 tick 输出 40，第 6 tick 起每 tick +3
        for _ in 0..5 {
            assert_close(set(rt.step(input(Some(60.0), Some(0.0), Some(0.0)))), 40.0);
        }
        assert_close(set(rt.step(input(Some(60.0), Some(40.0), Some(0.0)))), 43.0);
        assert_close(set(rt.step(input(Some(60.0), Some(43.0), Some(0.0)))), 46.0);
    }

    #[test]
    fn failsafe_holds_then_forces() {
        let mut c = cfg("a");
        c.failsafe_percent = Some(80.0);
        c.failsafe_after_ticks = 3;
        let mut rt = ControlRuntime::new(c);
        set(rt.step(input(Some(40.0), Some(40.0), None)));
        // 丢失第 1、2 tick：保持 40
        assert_close(set(rt.step(input(None, Some(40.0), None))), 40.0);
        assert_close(set(rt.step(input(None, Some(40.0), None))), 40.0);
        // 第 3 tick：启动兜底，但受步进限幅约束
        assert_close(set(rt.step(input(None, Some(40.0), None))), 48.0);
    }

    #[test]
    fn failsafe_without_prior_value_engages_eventually() {
        let mut c = cfg("a");
        c.failsafe_percent = Some(100.0);
        c.failsafe_after_ticks = 1;
        let mut rt = ControlRuntime::new(c);
        assert_close(set(rt.step(input(None, Some(0.0), None))), 8.0);
    }

    #[test]
    fn deactivate_restores_default_once() {
        let mut rt = ControlRuntime::new(cfg("a"));
        set(rt.step(input(Some(50.0), Some(50.0), None)));
        assert_eq!(rt.deactivate(), Step::RestoreDefault);
        assert_eq!(rt.deactivate(), Step::Idle);
    }

    #[test]
    fn config_is_sanitized() {
        let mut c = cfg("a");
        c.start_percent = 30.0;
        c.stop_percent = 50.0; // 非法：stop > start
        c.step_up = f32::NAN;
        c.offset = f32::INFINITY;
        let rt = ControlRuntime::new(c);
        assert_eq!(rt.config().stop_percent, 30.0);
        assert_close(rt.config().step_up, DEFAULT_STEP);
        assert_close(rt.config().offset, 0.0);
    }

    #[test]
    fn output_is_always_in_range() {
        let mut rt = ControlRuntime::new(cfg("a"));
        for i in 0..200 {
            let target = if i % 3 == 0 { -50.0 } else { 500.0 };
            let v = set(rt.step(input(Some(target), Some(i as f32), Some(i as f32 * 10.0))));
            assert!((0.0..=100.0).contains(&v), "out of range: {v}");
        }
    }

    #[track_caller]
    fn assert_close(actual: f32, expected: f32) {
        assert!((actual - expected).abs() < 1e-3, "expected {expected}, got {actual}");
    }
}
