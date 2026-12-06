// SPDX-License-Identifier: GPL-3.0-or-later

use crate::*;

#[derive(Debug)]
pub(crate) struct CalibrateRequest {
    pub(crate) id: Option<String>,
    pub(crate) all: bool,
    pub(crate) yes: bool,
    pub(crate) fast: bool,
    pub(crate) save: bool,
    pub(crate) profile: Option<String>,
    pub(crate) backend: Backend,
    pub(crate) interval_ms: u64,
    pub(crate) quiet: bool,
}

/// 校准需要写 PWM 且会把风扇拉到满速，所以单独走一条路径，不经过引擎。
pub(crate) fn calibrate(
    settings: &SidecarSettings,
    ctl: &CtlSettings,
    engine: Option<&mut CtlClient>,
    store: &ProfileStore,
    request: CalibrateRequest,
) -> AnyResult {
    if !request.yes {
        println!("校准会真的驱动风扇，包括短时间拉到满速。");
        println!("期间请勿让机器处于高负载（满速是为了量出上限，但低占空比阶段散热会变弱）。");
        println!();
        println!("将要校准的控制点：");
        println!("  {}", request.id.as_deref().unwrap_or("（用 --all：配置里全部启用的控制点）"));
        println!();
        println!("确认无误后加 --yes。");
        return Ok(());
    }
    if request.id.is_none() && !request.all {
        return Err("要么给一个控制点 id，要么加 --all".into());
    }
    if request.all && request.id.is_some() {
        return Err("--all 与具体 id 只能选一个".into());
    }

    let resolved = resolve(store, &ConfigSource { path: None, profile: request.profile.clone() })?;
    let targets = pick_targets(&resolved.config, &request)?;
    if targets.is_empty() {
        return Err("没有可校准的控制点（需要已启用、且配对转速传感器存在）".into());
    }

    let options = if request.fast { ScannerOptions::fast() } else { ScannerOptions::default() };
    let interval = Duration::from_millis(request.interval_ms.max(50));
    if request.interval_ms < 1000 {
        println!("⚠ 间隔 {} ms 小于 1000 ms：扫描更快，但风扇转速可能还没稳定下来，", request.interval_ms);
        println!("  扫出来的表只适合验证链路是否通，不适合长期使用（也别 --save）。");
    }
    if request.fast {
        println!("⚠ --fast：稳定性判定更松、每级等得更短，同样只建议用来先跑通链路。");
    }

    // 校准跑在**引擎**里，而不是由 CLI 直接驱动控制点。
    //
    // 这样被校准的那个控制点由扫描器驱动，**其它控制点照常按曲线工作** ——
    // 早先 CLI 自己驱动时，一台有 7 个风扇的机器上另外 6 个会一直停在
    // BIOS 最后设的占空比上，没人管。
    let mut results: Vec<(String, CalibrationOutcome)> = Vec::new();
    let mut failures: Vec<String> = Vec::new();

    if let Some(client) = engine {
        calibrate_via_engine(
            client,
            &targets,
            request.fast,
            interval,
            request.quiet,
            &mut results,
            &mut failures,
        );
    } else {
        calibrate_standalone(
            settings,
            ctl,
            &resolved.config,
            &targets,
            request.backend,
            options,
            interval,
            request.quiet,
            &mut results,
            &mut failures,
        )?;
    }

    if request.save {
        save_calibration_results(store, &resolved.config, request.profile.as_deref(), &results)?;
    }

    if !failures.is_empty() {
        println!();
        println!("以下控制点没有校准成功：");
        for failure in &failures {
            println!("  ✗ {failure}");
        }
        return Err("部分校准失败".into());
    }
    Ok(())
}

fn calibrate_via_engine(
    client: &mut CtlClient,
    targets: &[(String, String)],
    fast: bool,
    interval: Duration,
    quiet: bool,
    results: &mut Vec<(String, CalibrationOutcome)>,
    failures: &mut Vec<String>,
) {
    eprintln!("（引擎已经在运行，校准将通过它执行；期间其它控制点照常按曲线工作）");
    for (control_id, label) in targets {
        println!();
        println!("=== 校准 {label}（{control_id}）===");
        if let Err(error) = client.start_calibration(control_id, fast) {
            println!("✗ 无法开始：{error}");
            failures.push(format!("{control_id}：{error}"));
            continue;
        }
        match watch_engine_calibration(client, control_id, interval, quiet) {
            Ok(outcome) => {
                print_outcome(&outcome);
                results.push((control_id.clone(), outcome));
            }
            Err(error) => {
                println!("✗ 中止：{error}");
                failures.push(format!("{control_id}：{error}"));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn calibrate_standalone(
    settings: &SidecarSettings,
    ctl: &CtlSettings,
    config: &LimefanConfig,
    targets: &[(String, String)],
    backend: Backend,
    options: ScannerOptions,
    interval: Duration,
    quiet: bool,
    results: &mut Vec<(String, CalibrationOutcome)>,
    failures: &mut Vec<String>,
) -> AnyResult {
    if !ctl.direct {
        let _lock = ctl.take_engine_lock()?;
    }
    let (process, hardware) = open_calibration_hardware(settings, backend, config)?;
    let _process_guard = process;
    let mut engine = Engine::new(hardware, config.clone())?;
    print_issues(&engine);
    for (control_id, label) in targets {
        println!();
        println!("=== 校准 {label}（{control_id}）===");
        if let Err(error) = engine.start_calibration(control_id, options) {
            println!("✗ 无法开始：{error}");
            failures.push(format!("{control_id}：{error}"));
            continue;
        }
        match drive_calibration(&mut engine, control_id, interval, quiet) {
            Ok(outcome) => {
                print_outcome(&outcome);
                results.push((control_id.clone(), outcome));
            }
            Err(error) => {
                println!("✗ 中止：{error}");
                failures.push(format!("{control_id}：{error}"));
            }
        }
    }
    engine.restore_all();
    Ok(())
}

fn save_calibration_results(
    store: &ProfileStore,
    base_config: &LimefanConfig,
    profile_override: Option<&str>,
    results: &[(String, CalibrationOutcome)],
) -> AnyResult {
    if results.is_empty() {
        println!();
        println!("（没有成功的校准结果，配置未改动）");
        return Ok(());
    }
    let mut config = base_config.clone();
    for (control_id, outcome) in results {
        if let Some(control) = config.controls.iter_mut().find(|c| &c.id == control_id) {
            control.calibration = outcome.table();
            control.start_percent = outcome.start_percent;
            control.stop_percent = outcome.stop_percent;
        }
    }
    let name = match profile_override {
        Some(name) => name.to_string(),
        None => store.current()?.ok_or("没有当前配置档；用 --profile NAME 指定一个")?,
    };
    let path = store.save(&name, &config)?;
    println!();
    println!("已把 {} 个控制点的校准写回 {}", results.len(), path.display());
    Ok(())
}

/// 校准用的硬件：`--backend fake` 时是内存里的模拟硬件。
///
/// 模拟后端让整条校准链路（状态机 + CLI 交互 + 写回配置）能在没有风扇的机器上跑通，
/// 包括"风扇会停转 → 需要找启动点"这条真机上最难复现的路径。
/// 校准用的硬件句柄 + 可选的 sidecar 进程守卫。
type CalibrationHardware = (Option<SidecarProcess>, Box<dyn Hardware>);

pub(crate) fn open_calibration_hardware(
    settings: &SidecarSettings,
    backend: Backend,
    config: &LimefanConfig,
) -> Result<CalibrationHardware, Box<dyn std::error::Error>> {
    match backend {
        Backend::Fake => {
            let mut hardware = MockHardware::for_config(config);
            hardware.open()?;
            Ok((None, Box::new(hardware)))
        }
        Backend::Lhm => {
            let session = open_session(settings)?;
            Ok((session.process, Box::new(session.hardware)))
        }
        Backend::Pawnio => {
            let mut hardware = limefan_backend_pawnio::PawnioHardware::new();
            hardware.open()?;
            Ok((None, Box::new(hardware)))
        }
        Backend::Hwmon => {
            let mut hardware = limefan_backend_hwmon::HwmonHardware::new();
            hardware.open()?;
            Ok((None, Box::new(hardware)))
        }
        Backend::Auto if cfg!(target_os = "linux") => {
            let mut hardware = limefan_backend_hwmon::HwmonHardware::new();
            hardware.open()?;
            Ok((None, Box::new(hardware)))
        }
        Backend::Auto => match limefan_backend_pawnio::hardware::decide_backend() {
            decision if decision.choice == limefan_backend_pawnio::hardware::BackendChoice::Pawnio => {
                eprintln!("（--backend auto：{}）", decision.reason);
                let mut hardware = limefan_backend_pawnio::PawnioHardware::new();
                hardware.open()?;
                Ok((None, Box::new(hardware)))
            }
            decision => {
                eprintln!("（--backend auto：{}）", decision.reason);
                let session = open_session(settings)?;
                Ok((session.process, Box::new(session.hardware)))
            }
        },
    }
}

/// 挑出要校准的控制点：`--all` 取配置里全部启用的；否则取指定的那一个。
pub(crate) fn pick_targets(
    config: &LimefanConfig,
    request: &CalibrateRequest,
) -> Result<Vec<(String, String)>, Box<dyn std::error::Error>> {
    if let Some(id) = &request.id {
        let label = config
            .controls
            .iter()
            .find(|control| &control.id == id)
            .map_or_else(|| id.clone(), |control| control.name.clone());
        return Ok(vec![(id.clone(), label)]);
    }
    Ok(config
        .controls
        .iter()
        .filter(|control| control.enabled)
        .map(|control| {
            let label = if control.name.is_empty() { control.id.clone() } else { control.name.clone() };
            (control.id.clone(), label)
        })
        .collect())
}

/// 驱动一个控制点的完整扫描。返回结果或中止原因。
/// 通过引擎看一次校准：轮询进度，直到结束。
pub(crate) fn watch_engine_calibration(
    client: &mut CtlClient,
    control_id: &str,
    interval: Duration,
    quiet: bool,
) -> Result<CalibrationOutcome, Box<dyn std::error::Error>> {
    let mut last_phase = None;
    loop {
        let snapshot = client.snapshot()?;
        if !quiet && let Some(progress) = snapshot.calibration {
            let phase_changed = last_phase != Some(progress.phase);
            last_phase = Some(progress.phase);
            if phase_changed {
                println!();
                println!("  [{:>4}s] {}", progress.elapsed_ticks, progress.phase.label());
            }
            let rpm = snapshot
                .controls
                .iter()
                .find(|control| control.id == control_id)
                .and_then(|control| control.rpm);
            println!(
                "  [{:>4}s] {:>5.0}% → {:>6}   已记录 {} 点",
                progress.elapsed_ticks,
                progress.current_percent,
                rpm.map_or("读不到".to_string(), |value| format!("{value:.0} rpm")),
                progress.points
            );
        }

        if let Some(result) = client.take_calibration_result()? {
            return match result {
                limefan_ctl::CalibrationResultPayload::Done { outcome, .. } => Ok(outcome),
                limefan_ctl::CalibrationResultPayload::Aborted { reason, .. } => {
                    Err(reason.to_string().into())
                }
            };
        }
        std::thread::sleep(interval);
    }
}

/// 驱动引擎的 tick，直到校准任务结束。返回结果或中止原因。
pub(crate) fn drive_calibration(
    engine: &mut Engine,
    control_id: &str,
    interval: Duration,
    quiet: bool,
) -> Result<CalibrationOutcome, Box<dyn std::error::Error>> {
    let mut last_phase = None;
    for _ in 0..limefan_engine::MAX_CALIBRATION_TICKS {
        let snapshot = engine.tick();

        if !quiet && let Some(progress) = snapshot.calibration {
            let phase_changed = last_phase != Some(progress.phase);
            last_phase = Some(progress.phase);
            if phase_changed {
                println!();
                println!("  [{:>4}s] {}", progress.elapsed_ticks, progress.phase.label());
            }
            // 按 id 取，而不是按百分比去猜 —— 后者在有多个控制点时并不可靠
            let rpm = snapshot
                .controls
                .iter()
                .find(|control| control.id == control_id)
                .and_then(|control| control.rpm);
            println!(
                "  [{:>4}s] {:>5.0}% → {:>6}   已记录 {} 点",
                progress.elapsed_ticks,
                progress.current_percent,
                rpm.map_or("读不到".to_string(), |value| format!("{value:.0} rpm")),
                progress.points
            );
        }

        if let Some(result) = engine.take_calibration_result() {
            return match result {
                limefan_engine::CalibrationResult::Done { outcome, .. } => Ok(outcome),
                limefan_engine::CalibrationResult::Aborted { reason, .. } => Err(reason.to_string().into()),
            };
        }
        std::thread::sleep(interval);
    }
    engine.cancel_calibration();
    Err("校准超过上限 tick 数，已取消".into())
}

pub(crate) fn print_outcome(outcome: &CalibrationOutcome) {
    println!();
    if !outcome.is_usable() {
        println!("⚠ 这次扫描不足以组成可用的校准表（至少需要 2 个点且最高转速大于最低转速）。");
    }
    println!("扫到的表（% → RPM）：");
    for point in outcome.table() {
        println!("  {:>4}% → {:>6} rpm", point.percent, point.rpm);
    }
    println!();
    println!(
        "转速范围：{} – {} rpm；启动点 {}%；停止点 {}%",
        outcome.min_rpm, outcome.max_rpm, outcome.start_percent as i64, outcome.stop_percent as i64
    );
    for warning in &outcome.warnings {
        println!("⚠ {warning}");
    }
}

// ---------------------------------------------------------------------- sim
