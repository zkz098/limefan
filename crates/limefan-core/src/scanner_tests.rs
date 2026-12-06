// SPDX-License-Identifier: GPL-3.0-or-later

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
