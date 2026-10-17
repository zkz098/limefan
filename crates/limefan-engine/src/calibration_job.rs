// SPDX-License-Identifier: GPL-3.0-or-later
//! 校准任务：把 [`CalibrationScanner`] 挂到引擎的 tick 上。
//!
//! # 为什么校准要跑在引擎里
//!
//! 早先校准是 CLI 自己驱动的：它直接拿着 [`Hardware`](crate::hardware::Hardware)
//! 一个控制点一个控制点地扫。问题是**校准期间其它控制点没人管** —— 一台有 7 个
//! 风扇的机器上，扫第 1 个风扇的那一分钟里，另外 6 个风扇会一直停在 BIOS 最后
//! 设定的占空比上。
//!
//! 把它变成引擎内的一个任务之后：
//!
//! * 被校准的控制点由扫描器驱动；
//! * **其它控制点照常按曲线工作**；
//! * 进度与结果通过引擎的快照发布出去，UI/CLI 只是观察者；
//! * 服务化之后（M2a）可以在没有客户端的情况下继续校准。
//!
//! # 状态机仍然是纯的
//!
//! 这里只是"驱动"：每 tick 从硬件快照里取配对转速、喂给
//! [`CalibrationScanner`]、执行它要求的动作。扫描逻辑本身（12 个台阶、
//! 稳定性判定、高原处理、启动点搜索、各种超时）一点都没变，仍然是
//! 可以在没有风扇的机器上跑完的纯状态机。

use limefan_core::{
    CalibrationAbort, CalibrationAction, CalibrationInput, CalibrationOutcome, CalibrationPhase,
    CalibrationProgress, CalibrationScanner, ScannerOptions,
};

use crate::engine::EngineError;
use crate::hardware::Hardware;
use crate::hardware::HwSnapshot;

/// 一个校准任务最多跑多少 tick。
///
/// 状态机自己每个阶段都有超时，这里只是兜底：万一出现"永远不推进"的情况
/// （例如 `Set` 写不进去、转速永远读不到但也不超时），不能让校准任务永远占着
/// 那个控制点。默认参数下正常扫描约 170 tick，`--fast` 约 60 tick。
pub const MAX_CALIBRATION_TICKS: u64 = 900;

/// 任务结束的原因与结果。
#[derive(Debug, Clone, PartialEq)]
pub enum CalibrationResult {
    Done { control: String, outcome: CalibrationOutcome },
    Aborted { control: String, reason: CalibrationAbort },
}

/// 正在进行的校准任务。
#[derive(Debug)]
pub struct CalibrationJob {
    control: String,
    paired_rpm: String,
    scanner: CalibrationScanner,
    started_tick: u64,
    ticks: u64,
    /// 上一次算出来的进度，供快照发布（`CalibrationScanner` 的进度是算出来的，
    /// 存一份省得每次 tick 都重新算）。
    progress: CalibrationProgress,
}

impl CalibrationJob {
    #[must_use]
    pub fn control(&self) -> &str {
        &self.control
    }

    #[must_use]
    pub const fn progress(&self) -> CalibrationProgress {
        self.progress
    }

    #[must_use]
    pub const fn ticks(&self) -> u64 {
        self.ticks
    }

    /// 校准中的控制点由本任务驱动，引擎的正常控制流程要跳过它。
    #[must_use]
    pub fn owns(&self, control: &str) -> bool {
        self.control == control
    }

    /// 推进一个 tick。
    ///
    /// 返回 `None` 表示还在进行；`Some(result)` 表示任务结束。
    pub fn step(
        &mut self,
        hardware: &mut dyn Hardware,
        snapshot: &HwSnapshot,
        tick: u64,
    ) -> Option<CalibrationResult> {
        self.ticks = self.ticks.saturating_add(1);
        let elapsed = tick.saturating_sub(self.started_tick);
        self.progress.elapsed_ticks = elapsed as u32;

        // 注意比的是**经过的 tick 数**而不是 `self.ticks`（步数）：引擎的 seq 是
        // 单调递增的 tick 序号，用它才能表达"这个任务已经跑了多久"。
        if elapsed > MAX_CALIBRATION_TICKS {
            self.progress.phase = CalibrationPhase::Finished;
            return Some(CalibrationResult::Aborted {
                control: self.control.clone(),
                reason: CalibrationAbort::Cancelled,
            });
        }

        let rpm = snapshot.rpms.get(&self.paired_rpm).copied().flatten();
        let action = self.scanner.step(CalibrationInput { rpm, cancelled: false });
        self.progress = self.scanner.progress();

        match action {
            CalibrationAction::Wait => None,
            CalibrationAction::Set { percent } => {
                // 校准过程中的写入**不带 force**：扫描器自己会经过每个台阶，
                // 值本来就在变；而且此刻我们不想从别的程序手里抢控制权
                // （抢了反而会让用户困惑）。
                let _ = hardware.set_percent(&self.control, percent, false);
                None
            }
            CalibrationAction::Done(outcome) => {
                self.progress.phase = CalibrationPhase::Finished;
                Some(CalibrationResult::Done { control: self.control.clone(), outcome })
            }
            CalibrationAction::Aborted(reason) => {
                self.progress.phase = CalibrationPhase::Finished;
                Some(CalibrationResult::Aborted { control: self.control.clone(), reason })
            }
        }
    }
}

/// 引擎里与校准相关的那部分状态。
#[derive(Debug, Default)]
pub struct CalibrationState {
    job: Option<CalibrationJob>,
    /// 上一次结束的结果，等调用方取走。
    finished: Option<CalibrationResult>,
}

impl CalibrationState {
    #[must_use]
    pub const fn job(&self) -> Option<&CalibrationJob> {
        self.job.as_ref()
    }

    #[must_use]
    pub fn status(&self) -> Option<CalibrationProgress> {
        self.job.as_ref().map(CalibrationJob::progress)
    }

    /// 取走上一次的结果（取过就没了）。
    pub fn take_result(&mut self) -> Option<CalibrationResult> {
        self.finished.take()
    }

    pub fn cancel(&mut self) -> bool {
        if let Some(job) = self.job.take() {
            self.finished = Some(CalibrationResult::Aborted {
                control: job.control,
                reason: CalibrationAbort::Cancelled,
            });
            true
        } else {
            false
        }
    }

    /// 开始一个任务，并**立刻执行扫描器的第一个动作**（拉满）。
    ///
    /// `paired_rpm` 必须存在：没有转速反馈就没法校准（这也是 RPM 模式的前提）。
    ///
    /// 为什么要在这里就写一次寄存器：`CalibrationScanner::start` 返回的第一个动作
    /// 是 `Set { percent: 100 }`，而扫描器**从下一次 `step` 开始就假定这个动作已经生效**。
    /// 丢掉它的话，第一个 tick 会读到风扇还在旧转速（甚至 0），扫描器立刻判定
    /// "满速也不转"并中止 —— 测试抓到的就是这个：引擎路径上每一次校准都会失败。
    pub fn start(
        &mut self,
        hardware: &mut dyn Hardware,
        control: String,
        paired_rpm: String,
        options: ScannerOptions,
        tick: u64,
    ) -> Result<(), EngineError> {
        if self.job.is_some() {
            return Err(EngineError::CalibrationInProgress);
        }
        let (scanner, first_action) = CalibrationScanner::start(options);
        if let CalibrationAction::Set { percent } = first_action {
            let _ = hardware.set_percent(&control, percent, false);
        }
        self.finished = None;
        self.job = Some(CalibrationJob {
            control,
            paired_rpm,
            progress: scanner.progress(),
            scanner,
            started_tick: tick,
            ticks: 0,
        });
        Ok(())
    }

    /// 推进一个 tick。返回 `true` 表示这一 tick 里任务结束了。
    pub fn step(&mut self, hardware: &mut dyn Hardware, snapshot: &HwSnapshot, tick: u64) -> bool {
        let Some(job) = self.job.as_mut() else {
            return false;
        };
        match job.step(hardware, snapshot, tick) {
            Some(result) => {
                self.job = None;
                self.finished = Some(result);
                true
            }
            None => false,
        }
    }

    /// 正在校准的控制点 id（如果有）。
    #[must_use]
    pub fn active_control(&self) -> Option<&str> {
        self.job.as_ref().map(CalibrationJob::control)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::MockHardware;

    /// 一把"低于 15% 不转"的风扇，用假的硬件跑完整条校准流程。
    fn scan_with_mock(options: ScannerOptions) -> CalibrationResult {
        let mut hardware = MockHardware::new("校准测试");
        hardware.add_temperature("/t", "温度", 40.0);
        hardware.add_control("/c", "风扇", Some("/f"), 0.0, 1800.0);
        hardware.set_fan_map("/c", vec![(0.0, 0.0), (14.0, 0.0), (15.0, 180.0), (100.0, 1800.0)]);
        hardware.open().unwrap();

        let mut state = CalibrationState::default();
        state.start(&mut hardware, "/c".into(), "/f".into(), options, 0).unwrap();
        assert_eq!(state.active_control(), Some("/c"));

        for tick in 1..2000u64 {
            let snapshot = hardware.refresh().unwrap();
            if state.step(&mut hardware, &snapshot, tick) {
                return state.take_result().expect("结束时应当有结果");
            }
        }
        panic!("校准没有在 2000 tick 内结束");
    }

    fn fast() -> ScannerOptions {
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

    #[test]
    fn a_job_runs_to_completion_and_reports_a_table() {
        let result = scan_with_mock(fast());
        let CalibrationResult::Done { control, outcome } = result else {
            panic!("期望成功，实际 {result:?}");
        };
        assert_eq!(control, "/c");
        assert!(outcome.is_usable(), "{outcome:?}");
        assert_eq!(outcome.max_rpm, 1800);
        // 这把风扇低于 15% 不转：粗步进降到 10% 时观察到停转 → stop = 10 + 6 = 16；
        // 找启动点从 13% 起（13 不转、16 转起来）→ start = 16 + 6 = 22。
        assert_eq!(outcome.stop_percent, 16.0, "在 10% 观察到停转，+6 = 16");
        assert_eq!(outcome.start_percent, 22.0, "在 16% 转起来，+6 = 22");
        // 表单调
        let table = outcome.table();
        for window in table.windows(2) {
            assert!(window[0].rpm <= window[1].rpm, "{table:?}");
        }
    }

    #[test]
    fn the_progress_is_published_while_running() {
        let mut hardware = MockHardware::new("进度测试");
        hardware.add_control("/c", "风扇", Some("/f"), 0.0, 1800.0);
        hardware.open().unwrap();

        let mut state = CalibrationState::default();
        state.start(&mut hardware, "/c".into(), "/f".into(), fast(), 0).unwrap();
        let first = state.status().unwrap();
        assert_eq!(first.phase, CalibrationPhase::FullSpeed);
        assert_eq!(first.elapsed_ticks, 0);

        for tick in 1..=5u64 {
            let snapshot = hardware.refresh().unwrap();
            state.step(&mut hardware, &snapshot, tick);
        }
        let later = state.status().unwrap();
        assert!(later.elapsed_ticks >= 4, "elapsed 应当随 tick 增长：{later:?}");
    }

    /// 回归测试：`start` 必须立刻执行扫描器的第一个动作。
    ///
    /// 丢掉它的话扫描器会以为已经在满速了，实际读到旧转速（甚至 0），
    /// 于是立刻判定"满速也不转"并中止 —— 引擎路径上每一次校准都会失败。
    #[test]
    fn start_immediately_drives_the_fan_to_full_speed() {
        let mut hardware = MockHardware::new("拉满");
        hardware.add_control("/c", "风扇", Some("/f"), 0.0, 1800.0);
        hardware.open().unwrap();

        let mut state = CalibrationState::default();
        state.start(&mut hardware, "/c".into(), "/f".into(), fast(), 0).unwrap();

        assert_eq!(hardware.hardware_percent("/c"), Some(100.0), "第一个动作必须是拉满");
        let snapshot = hardware.refresh().unwrap();
        assert_eq!(snapshot.rpms["/f"], Some(1800.0));
    }

    #[test]
    fn only_one_job_at_a_time() {
        let mut hardware = MockHardware::typical();
        hardware.open().unwrap();
        let mut state = CalibrationState::default();
        state.start(&mut hardware, "/c".into(), "/f".into(), fast(), 0).unwrap();
        let error = state.start(&mut hardware, "/c2".into(), "/f2".into(), fast(), 0).unwrap_err();
        assert!(matches!(error, EngineError::CalibrationInProgress), "{error}");
    }

    #[test]
    fn cancel_reports_a_result_and_frees_the_slot() {
        let mut hardware = MockHardware::typical();
        hardware.open().unwrap();
        let mut state = CalibrationState::default();
        state.start(&mut hardware, "/c".into(), "/f".into(), fast(), 0).unwrap();
        assert!(state.cancel());
        assert!(state.active_control().is_none());
        match state.take_result() {
            Some(CalibrationResult::Aborted { control, reason }) => {
                assert_eq!(control, "/c");
                assert_eq!(reason, CalibrationAbort::Cancelled);
            }
            other => panic!("期望 Aborted，实际 {other:?}"),
        }
        assert!(state.take_result().is_none(), "结果取过就没了");
        assert!(!state.cancel(), "没有任务时 cancel 返回 false");
        // 取消之后可以再开一个
        state.start(&mut hardware, "/c".into(), "/f".into(), fast(), 0).unwrap();
    }

    #[test]
    fn a_control_without_a_paired_sensor_aborts_instead_of_hanging() {
        let mut hardware = MockHardware::new("没有转速");
        hardware.add_control("/c", "风扇", None, 0.0, 1800.0);
        hardware.open().unwrap();

        let mut state = CalibrationState::default();
        // 没有配对转速 → 扫描器一路读不到转速 → 应当以"读不到"中止
        state.start(&mut hardware, "/c".into(), "/不存在的转速".into(), fast(), 0).unwrap();
        for tick in 1..2000u64 {
            let snapshot = hardware.refresh().unwrap();
            if state.step(&mut hardware, &snapshot, tick) {
                match state.take_result() {
                    Some(CalibrationResult::Aborted { reason, .. }) => {
                        assert_eq!(reason, CalibrationAbort::SensorNeverReacted { at_percent: 100 });
                        return;
                    }
                    other => panic!("期望 SensorNeverReacted，实际 {other:?}"),
                }
            }
        }
        panic!("没有中止");
    }

    #[test]
    fn a_stuck_job_is_given_up_on_by_the_tick_guard() {
        let mut hardware = MockHardware::new("卡住");
        hardware.add_control("/c", "风扇", Some("/f"), 0.0, 1800.0);
        hardware.open().unwrap();

        let mut state = CalibrationState::default();
        state.start(&mut hardware, "/c".into(), "/f".into(), fast(), 0).unwrap();
        let snapshot = hardware.refresh().unwrap();
        // 直接跳到上限之后
        assert!(state.step(&mut hardware, &snapshot, MAX_CALIBRATION_TICKS + 1));
        assert!(matches!(state.take_result(), Some(CalibrationResult::Aborted { .. })));
    }
}
