// SPDX-License-Identifier: GPL-3.0-or-later

use crate::*;

/// 一个已连接的 sidecar 会话。`process` 存在时表示 sidecar 是我们拉起来的，
/// 析构时会把它关掉。
pub(crate) struct Session {
    pub(crate) process: Option<SidecarProcess>,
    pub(crate) hardware: LhmHardware,
}

pub(crate) fn open_session(settings: &SidecarSettings) -> Result<Session, Box<dyn std::error::Error>> {
    let pipe = PipeName::new(settings.pipe.clone())?;
    if settings.spawn {
        let Some(executable) = discover_executable() else {
            return Err(missing_executable_hint().into());
        };
        let (process, hardware) =
            SidecarProcess::start_if_needed(&executable, &pipe, Duration::from_secs(15))?;
        Ok(Session { process, hardware })
    } else {
        Ok(Session { process: None, hardware: connect_existing(&pipe, settings.timeout)? })
    }
}

/// 已知的「LHM 版本差异」：这些 id 上两个后端读的是**不同的寄存器**，
/// 所以值不一样是预期的，不该判成失败。
///
/// 只列已经用 `hardware probe --dump-temps` 实测确认过的。宁可少列（多报几条失败）
/// 也不要错列（把真的读错当成"版本差异"糊过去）。
pub(crate) fn known_lhm_divergence(id: &str, register: &str) -> Option<String> {
    const NCT6701D_TEMPERATURES: [(&str, &str); 6] = [
        ("/lpc/nct6701d/0/temperature/1", "0x491"),
        ("/lpc/nct6701d/0/temperature/2", "0x490"),
        ("/lpc/nct6701d/0/temperature/3", "0x492"),
        ("/lpc/nct6701d/0/temperature/4", "0x493"),
        ("/lpc/nct6701d/0/temperature/5", "0x494"),
        ("/lpc/nct6701d/0/temperature/6", "0x495"),
    ];
    NCT6701D_TEMPERATURES
        .iter()
        .find(|(known_id, known_register)| *known_id == id && *known_register == register)?;
    Some(format!(
        "{id}：我们读 {register}（LHM master 的 NCT6701D 专用表），\
         LHM 0.9.6 读 0x075 那一组（6793/6795 的旧表）"
    ))
}

/// 逐条对比两个后端的读数。
///
/// 为什么按 **id** 配对：`limefan-backend-pawnio` 刻意沿用了 LHM 的传感器命名
/// （`/lpc/<芯片>/0/temperature/<下标>`），所以两边的 id 可以直接对上。
/// 这也正是"换后端时配置不失效"的前提。
struct BackendSamples {
    ours_temps: BTreeMap<String, Vec<f32>>,
    ours_rpms: BTreeMap<String, Vec<f32>>,
    theirs_temps: BTreeMap<String, Vec<f32>>,
    theirs_rpms: BTreeMap<String, Vec<f32>>,
    theirs_ids: std::collections::BTreeSet<String>,
}

fn collect_backend_samples(
    pawnio: &mut limefan_backend_pawnio::PawnioHardware,
    lhm: &mut LhmHardware,
    samples: u32,
) -> Result<BackendSamples, Box<dyn std::error::Error>> {
    use std::collections::BTreeSet;
    let mut out = BackendSamples {
        ours_temps: BTreeMap::new(),
        ours_rpms: BTreeMap::new(),
        theirs_temps: BTreeMap::new(),
        theirs_rpms: BTreeMap::new(),
        theirs_ids: BTreeSet::new(),
    };
    for _ in 0..samples {
        let ours = pawnio.refresh()?;
        record_values(&ours.temps, &mut out.ours_temps, None);
        record_values(&ours.rpms, &mut out.ours_rpms, None);
        let theirs = lhm.refresh()?;
        record_values(&theirs.temps, &mut out.theirs_temps, Some(&mut out.theirs_ids));
        record_values(&theirs.rpms, &mut out.theirs_rpms, Some(&mut out.theirs_ids));
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(out)
}

fn record_values(
    source: &BTreeMap<String, Option<f32>>,
    dest: &mut BTreeMap<String, Vec<f32>>,
    mut ids: Option<&mut std::collections::BTreeSet<String>>,
) {
    for (id, value) in source {
        if let Some(set) = ids.as_mut() {
            set.insert(id.clone());
        }
        if let Some(v) = value {
            dest.entry(id.clone()).or_default().push(*v);
        }
    }
}

fn average_vec(values: &[f32]) -> f32 {
    values.iter().sum::<f32>() / values.len() as f32
}

pub(crate) fn compare_backends(
    settings: &SidecarSettings,
    temp_tolerance: f32,
    rpm_tolerance: f32,
    samples: u32,
) -> AnyResult {
    let mut pawnio = limefan_backend_pawnio::PawnioHardware::new();
    println!("纯 Rust 后端：{}", limefan_backend_pawnio::hardware::BACKEND_NAME);
    pawnio.open()?;
    for warning in pawnio.warnings() {
        println!("  · {warning}");
    }

    println!();
    let session = open_session(settings)?;
    let _process_guard = session.process;
    let mut lhm = session.hardware;
    println!("LHM 后端：{}", lhm.pipe());

    let data = collect_backend_samples(&mut pawnio, &mut lhm, samples)?;
    let chip_name = pawnio.chip_id_name().unwrap_or("unknown").to_string();
    let registers: BTreeMap<String, u16> = pawnio
        .temperature_registers()
        .into_iter()
        .map(|(index, register)| (format!("/lpc/{chip_name}/0/temperature/{index}"), register))
        .collect();

    let mut failures = Vec::new();
    let mut known = Vec::new();
    report_temp_comparison(&data, &registers, samples, temp_tolerance, &mut known, &mut failures);
    report_rpm_comparison(&data, samples, rpm_tolerance, &mut failures);
    report_missing_and_known(&data, &known);
    finish_comparison(&failures, &known)
}

fn report_temp_comparison(
    data: &BackendSamples,
    registers: &BTreeMap<String, u16>,
    samples: u32,
    temp_tolerance: f32,
    known: &mut Vec<String>,
    failures: &mut Vec<String>,
) {
    println!();
    println!("温度（{samples} 次平均）：");
    println!("  {:<38} {:>8} {:>10} {:>10} {:>7}", "id", "寄存器", "纯 Rust", "LHM", "差");
    for (id, values) in &data.ours_temps {
        let ours = average_vec(values);
        let register = registers.get(id).map_or_else(|| "—".to_string(), |r| format!("{r:#05X}"));
        let Some(theirs_vals) = data.theirs_temps.get(id) else {
            println!("  {id:<38} {register:>8} {ours:>9.1}° {:>10}   LHM 没有这一路", "（无）");
            continue;
        };
        let theirs = average_vec(theirs_vals);
        let delta = (ours - theirs).abs();
        if delta <= temp_tolerance {
            println!("  {id:<38} {register:>8} {ours:>9.1}° {theirs:>9.1}° {delta:>6.1} ✓");
        } else if let Some(reason) = known_lhm_divergence(id, register.as_str()) {
            println!("  {id:<38} {register:>8} {ours:>9.1}° {theirs:>9.1}° {delta:>6.1} ⚠");
            known.push(format!("{id}：{reason}"));
        } else {
            println!("  {id:<38} {register:>8} {ours:>9.1}° {theirs:>9.1}° {delta:>6.1} ✗");
            failures.push(format!("温度 {id} 差 {delta:.1} °C（上限 {temp_tolerance}）"));
        }
    }
}

fn report_rpm_comparison(
    data: &BackendSamples,
    samples: u32,
    rpm_tolerance: f32,
    failures: &mut Vec<String>,
) {
    println!();
    println!("转速（{samples} 次平均）：");
    println!("  {:<38} {:>10} {:>10} {:>8}", "id", "纯 Rust", "LHM", "相对差");
    for (id, values) in &data.ours_rpms {
        let ours = average_vec(values);
        let Some(theirs_vals) = data.theirs_rpms.get(id) else {
            println!("  {id:<38} {ours:>9.0}  {:>10}   LHM 没有这一路", "（无）");
            continue;
        };
        let theirs = average_vec(theirs_vals);
        let relative = if theirs.abs() < 1.0 { 0.0 } else { (ours - theirs).abs() / theirs.abs() * 100.0 };
        let mark = if relative <= rpm_tolerance { "✓" } else { "✗" };
        println!("  {id:<38} {ours:>9.0}  {theirs:>9.0}  {relative:>6.1}% {mark}");
        if relative > rpm_tolerance {
            failures.push(format!("转速 {id} 差 {relative:.1}%（上限 {rpm_tolerance}%）"));
        }
    }
}

fn report_missing_and_known(data: &BackendSamples, known: &[String]) {
    let missing: Vec<&String> = data
        .theirs_ids
        .iter()
        .filter(|id| !data.ours_temps.contains_key(*id) && !data.ours_rpms.contains_key(*id))
        .collect();
    if !missing.is_empty() {
        println!();
        println!("LHM 有、纯 Rust 后端没有的（{} 路）：", missing.len());
        for id in missing.iter().take(20) {
            println!("  {id}");
        }
    }
    if !known.is_empty() {
        println!();
        println!("以下 {} 路**不计入容差**，因为两个后端读的不是同一个寄存器：", known.len());
        for reason in known {
            println!("  ⚠ {reason}");
        }
        println!();
        println!("这不是「谁错了」的问题：LHM **0.9.6** 把 NCT6701D 归到 6793/6795 的寄存器表上");
        println!("（它自己的注释写着 Defaulting to this group if map is less feature-rich），");
        println!("而 LHM master 有 NCT6701D 的专用表 —— 我们用的是后者。");
        println!(
            "判据在 `hardware probe --dump-temps`：0.9.6 的主寄存器在本机上有 5 路读出一模一样的 60 °C。"
        );
    }
}

fn finish_comparison(failures: &[String], known: &[String]) -> AnyResult {
    println!();
    if failures.is_empty() {
        if known.is_empty() {
            println!("结论：通过 —— 所有配得上的读数都在容差内。");
        } else {
            println!("结论：通过 —— 配得上的读数都在容差内；另有 {} 路是 LHM 版本差异。", known.len());
        }
        Ok(())
    } else {
        println!("结论：{} 条超出容差：", failures.len());
        for failure in failures {
            println!("  ✗ {failure}");
        }
        Err("两个后端的读数不一致".into())
    }
}

pub(crate) fn hardware(
    settings: &SidecarSettings,
    engine: Option<&mut CtlClient>,
    store: &ProfileStore,
    command: HardwareCommand,
) -> AnyResult {
    match command {
        HardwareCommand::List => hardware_list(settings),
        HardwareCommand::Snapshot => {
            let mut session = open_session(settings)?;
            let snapshot = session.hardware.refresh()?;
            print_snapshot(&snapshot);
            Ok(())
        }
        HardwareCommand::Watch { interval_ms, count } => hardware_watch(settings, interval_ms, count),
        HardwareCommand::Set { id, percent, force, yes } => {
            hardware_set(settings, engine, &id, percent, force, yes)
        }
        HardwareCommand::Restore { id, yes } => hardware_restore(settings, engine, &id, yes),
        HardwareCommand::Backend => hardware_backend(),
        HardwareCommand::Compare { temp_tolerance, rpm_tolerance, samples } => {
            compare_backends(settings, temp_tolerance, rpm_tolerance, samples.max(1))
        }
        HardwareCommand::Probe { record, slot, trace, dump_temps } => {
            hardware_probe(record.as_deref(), slot, trace, dump_temps)
        }
        HardwareCommand::Report => {
            let mut session = open_session(settings)?;
            println!("{}", session.hardware.fetch_report()?);
            Ok(())
        }
        HardwareCommand::Adopt { name, force, dry_run, include_gpu } => {
            hardware_adopt(settings, store, &name, force, dry_run, include_gpu)
        }
        HardwareCommand::Doctor { source } => doctor(settings, store, &source),
    }
}

fn hardware_list(settings: &SidecarSettings) -> AnyResult {
    let session = open_session(settings)?;
    println!("管道：{}", session.hardware.pipe());
    match session.hardware.driver() {
        Some(driver) => println!("sidecar：{driver}"),
        None => println!("sidecar：（未自述版本）"),
    }
    println!();
    print_sensor_table(&session.hardware.sensors(), &session.hardware.controls());
    let (temps, rpms, controls) = session.hardware.inventory().counts();
    println!();
    println!("共 {temps} 个温度源、{rpms} 个转速传感器、{controls} 个可写控制点。");
    for warning in session.hardware.warnings() {
        println!();
        println!("⚠ {warning}");
    }
    Ok(())
}

fn hardware_watch(settings: &SidecarSettings, interval_ms: u64, count: Option<u64>) -> AnyResult {
    let mut session = open_session(settings)?;
    let interval = Duration::from_millis(interval_ms.max(50));
    let mut tick = 0u64;
    loop {
        if let Some(limit) = count
            && tick >= limit
        {
            break;
        }
        tick += 1;
        let snapshot = session.hardware.refresh()?;
        println!("--- 第 {tick} 次（{} ms 间隔）---", interval.as_millis());
        print_snapshot(&snapshot);
        if count.is_none_or(|limit| tick < limit) {
            std::thread::sleep(interval);
        }
    }
    Ok(())
}

fn hardware_set(
    settings: &SidecarSettings,
    engine: Option<&mut CtlClient>,
    id: &SensorId,
    percent: f32,
    force: bool,
    yes: bool,
) -> AnyResult {
    if !(0.0..=100.0).contains(&percent) || !percent.is_finite() {
        return Err(format!("占空比必须落在 0..=100，收到 {percent}").into());
    }
    if let Some(client) = engine {
        if !yes {
            println!("将要执行：通过引擎把 {id} 设为 {percent}%（进入手动模式）");
            println!("没有实际写入。确认无误后加 --yes。");
            return Ok(());
        }
        client.set_manual(id, percent)?;
        println!("已通过引擎设置：{id} → {percent}%（手动模式）");
        if force {
            client.set_force_apply(id, true)?;
            println!("（并打开了 force_apply：检测到外部篡改时会抢回控制权）");
        }
        println!("（引擎会在后续 tick 里按步进限幅逐步到达）");
        return Ok(());
    }
    let mut session = open_session(settings)?;
    if !yes {
        println!("将要执行：把 {id} 设为 {percent}%{}", if force { "（强制写一次）" } else { "" });
        println!("没有实际写入。确认无误后加 --yes。");
        println!("（写 PWM 是这套软件里唯一有物理后果的操作，所以默认只做空跑。）");
        return Ok(());
    }
    session.hardware.set_percent(id, percent, force)?;
    println!("已写入：{id} → {percent}%");
    let snapshot = session.hardware.refresh()?;
    print_snapshot(&snapshot);
    Ok(())
}

fn hardware_restore(
    settings: &SidecarSettings,
    engine: Option<&mut CtlClient>,
    id: &SensorId,
    yes: bool,
) -> AnyResult {
    if let Some(client) = engine {
        if !yes {
            println!("将要执行：通过引擎把 {id} 交还固件。");
            println!("没有实际写入。确认无误后加 --yes。");
            return Ok(());
        }
        client.restore_control(id)?;
        println!("已通过引擎交还固件：{id}");
        return Ok(());
    }
    let mut session = open_session(settings)?;
    if !yes {
        println!("将要执行：把 {id} 交还固件（BIOS 曲线 / 显卡 zero-RPM）。");
        println!("没有实际写入。确认无误后加 --yes。");
        return Ok(());
    }
    session.hardware.restore_default(id)?;
    println!("已交还固件：{id}");
    Ok(())
}

fn hardware_backend() -> AnyResult {
    let decision = limefan_backend_pawnio::hardware::decide_backend();
    println!("--backend auto 的选择：{}", decision.choice.label());
    match &decision.chip {
        Some(chip) => println!("认出来的芯片：{chip}"),
        None => println!("认出来的芯片：（没有 —— 纯 Rust 后端没打开成功）"),
    }
    println!("理由：{}", decision.reason);
    println!();
    println!("强制指定：");
    println!("  --backend pawnio    纯 Rust（不需要 .NET；表没验证过时自己承担风险）");
    println!("  --backend lhm        LHM sidecar（需要 .NET）");
    println!("  --backend fake       模拟硬件（不碰真硬件）");
    Ok(())
}

fn hardware_probe(record: Option<&Path>, slot: Option<u8>, trace: bool, dump_temps: bool) -> AnyResult {
    let mut hardware = limefan_backend_pawnio::PawnioHardware::new();
    println!("后端：{}", limefan_backend_pawnio::hardware::BACKEND_NAME);
    let opened = match record {
        Some(path) => {
            let mut header = limefan_backend_pawnio::bus::fixture::FixtureHeader::new(
                path.file_stem().map_or_else(|| "pawnio-probe".into(), |s| s.to_string_lossy().to_string()),
                "pawnio",
            );
            header.notes =
                Some(format!("由 `limefan hardware probe --record` 在真机上录制（LPC 槽 {slot:?}）"));
            hardware.open_recording(header)
        }
        None => hardware.open(),
    };
    if let Err(error) = opened {
        print_probe_failure(&hardware, &error);
        return Err("PawnIO 后端不可用".into());
    }
    for warning in hardware.warnings() {
        println!("  · {warning}");
    }
    let Some(driver) = hardware.driver() else {
        return Err("打开成功但没有驱动实例（不该发生）".into());
    };
    println!("  连接方式：{}", hardware.library_path().unwrap_or("（未知）"));
    println!();
    println!("{}", driver.report());

    println!("一次采样：");
    let snapshot = hardware.refresh()?;
    print_probe_snapshot(&snapshot);

    if let Some(path) = record {
        let fixture = hardware.take_fixture().expect("录制中应当有 fixture");
        fixture.write_jsonl(path)?;
        println!();
        println!("已录制 {} 条寄存器访问 → {}", fixture.ops.len(), path.display());
        println!("把它放进 crates/limefan-backend-pawnio/tests/fixtures/ 就是回归资产：");
        println!("  回放它不需要这块主板，也不需要 PawnIO。");
    }
    if trace {
        println!();
        println!("（--trace：本次没有单独记录端口访问；fixture 里是完整的对话）");
    }
    if dump_temps {
        dump_candidate_temps(&mut hardware)?;
    }
    Ok(())
}

fn print_probe_failure(hardware: &limefan_backend_pawnio::PawnioHardware, error: &dyn std::fmt::Display) {
    println!("✗ 打开失败：{error}");
    for warning in hardware.warnings() {
        println!("  · {warning}");
    }
    println!();
    println!("常见原因：");
    println!("  · 没以管理员身份运行 —— 打开 PawnIO 设备需要管理员权限");
    println!("  · PawnIO 驱动没安装 —— 从 https://pawnio.eu 装（装完要重开终端）");
    println!("  · 设备被别的程序独占 —— 关掉 HWiNFO / AIDA64 之类的再试");
    println!("  · 芯片不支持 —— 用 `limefan hardware list` 看 LHM 认出了什么");
    println!();
    println!("上面「打开失败」那一条里写清了试过哪些路径 —— 把它一起发出来。");
}

fn print_probe_snapshot(snapshot: &limefan_engine::HwSnapshot) {
    fn sorted(map: &BTreeMap<String, Option<f32>>) -> Vec<(&String, &Option<f32>)> {
        let mut items: Vec<(&String, &Option<f32>)> = map.iter().collect();
        items.sort_by_key(|(id, _)| {
            id.rsplit('/').next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(u32::MAX)
        });
        items
    }
    println!("  温度：");
    for (id, value) in sorted(&snapshot.temps) {
        println!("    {:<40} {}", id, format_reading(*value, "%.1 °C"));
    }
    println!("  转速：");
    for (id, value) in sorted(&snapshot.rpms) {
        println!("    {:<40} {}", id, format_reading(*value, "%.0 rpm"));
    }
    println!("  占空比（硬件报告）：");
    for (id, value) in sorted(&snapshot.controls) {
        println!("    {:<40} {}", id, format_reading(*value, "%.1 %"));
    }
}

fn dump_candidate_temps(hardware: &mut limefan_backend_pawnio::PawnioHardware) -> AnyResult {
    let layout_a = [
        (0x075u16, "CPUTIN 主"),
        (0x077, "SYSTIN 主"),
        (0x079, "AUXTIN0 主"),
        (0x07B, "AUXTIN1 主"),
        (0x07D, "AUXTIN2 主"),
        (0x4A0, "AUXTIN3 主"),
        (0x073, "PECI_0"),
        (0x027, "AUXTIN4"),
    ];
    let layout_b = [
        (0x491u16, "CPUTIN"),
        (0x490, "SYSTIN"),
        (0x492, "AUXTIN0"),
        (0x493, "AUXTIN1"),
        (0x494, "AUXTIN2"),
        (0x495, "AUXTIN3"),
        (0x409, "CPU Package?"),
        (0x4A2, "TEMP14?"),
    ];
    println!();
    println!("候选温度寄存器（原始值 → 两种解码）：");
    println!("  {:<26} {:>6} {:>8} {:>10}", "寄存器", "原始", "有符号", "半度位/2");
    let mut all: Vec<u16> =
        layout_a.iter().map(|(a, _)| *a).chain(layout_b.iter().map(|(a, _)| *a)).collect();
    all.sort_unstable();
    all.dedup();
    let values = hardware.driver_mut().ok_or("没有驱动实例")?.dump_registers(&all)?;
    let raw_of = |address: u16| values.iter().find(|(a, _)| *a == address).map(|(_, v)| *v);
    for (address, label) in layout_a.iter().chain(layout_b.iter()) {
        let Some(raw) = raw_of(*address) else { continue };
        let signed = raw as i8;
        let half = (i16::from(signed) * 2) as f32 / 2.0;
        println!("  {address:#05X} {label:<16} {raw:>6} {signed:>8} {half:>10.1}");
    }
    println!();
    println!("（0x00 / 0xA0 / 0x7E..0x80 是无效值；浮空输入会给出很小的数）");
    Ok(())
}

fn hardware_adopt(
    settings: &SidecarSettings,
    store: &ProfileStore,
    name: &str,
    force: bool,
    dry_run: bool,
    include_gpu: bool,
) -> AnyResult {
    let mut session = open_session(settings)?;
    let adopted = adopt_config(&mut session.hardware, include_gpu);
    let config = adopted.config;
    if dry_run {
        print!("{}", limefan_config::to_toml_string(&config)?);
        return Ok(());
    }
    let path = store.profile_path(name)?;
    if path.exists() && !force {
        return Err(
            format!("{} 已存在；加 --force 覆盖它（当前内容会丢），或换 --name", path.display()).into()
        );
    }
    store.save(name, &config)?;
    store.set_current(Some(name))?;
    println!("已按本机硬件生成配置：{}", path.display());
    println!();
    println!("挑到的温度源：");
    match &adopted.cpu_source {
        Some(id) => println!("  CPU  → {id}"),
        None => println!("  CPU  → （没找到像 CPU 的温度源）"),
    }
    match &adopted.board_source {
        Some(id) => println!("  主板 → {id}"),
        None => println!("  主板 → （没找到像主板的温度源）"),
    }
    if !adopted.pump_controls.is_empty() {
        println!();
        println!("检测到疑似水泵通道（已单独绑定到安全的 `Pump` 曲线，不停转）：");
        for id in &adopted.pump_controls {
            println!("  * {id}");
        }
    }
    if !adopted.unconnected_controls.is_empty() {
        println!();
        println!("检测到 0 RPM 未接通道（已默认禁用）：");
        for id in &adopted.unconnected_controls {
            println!("  * {id}");
        }
    }
    println!();
    println!("注意：LHM 对不在它主板表里的板子只会给通用名字（`Temperature #1`…），");
    println!("所以上面两个 id 是否真的对应 CPU 与主板，请用 `limefan hardware snapshot` 看数值确认。");
    println!();
    let enabled = config.controls.iter().filter(|control| control.enabled).count();
    let skipped: Vec<&str> = config
        .controls
        .iter()
        .filter(|control| !control.enabled)
        .map(|control| control.id.as_str())
        .collect();
    println!(
        "{} 条曲线、{} 个控制点（全部绑到 `Case`，请按实际接线调整）",
        config.curves.len(),
        config.controls.len()
    );
    println!("其中 {enabled} 个已启用。");
    if !skipped.is_empty() {
        println!();
        println!("以下控制点**没有启用**（显卡风扇的通路还没在真机上验证过，想带上用 --include-gpu）：");
        for id in skipped {
            println!("  {id}");
        }
    }
    println!();
    println!("下一步：`limefan hardware doctor` 检查，然后 `limefan sim --backend lhm` 空跑。");
    Ok(())
}

pub(crate) fn doctor(settings: &SidecarSettings, store: &ProfileStore, source: &ConfigSource) -> AnyResult {
    println!("== sidecar 连通性 ==");
    let session = match open_session(settings) {
        Ok(session) => session,
        Err(error) => {
            println!("✗ {error}");
            println!();
            println!("排查建议：");
            println!("  1. sidecar 需要能加载 LHM 的驱动（首次运行可能要装 PawnIO），并且需要管理员权限；");
            println!(
                "  2. `--spawn-sidecar` 会自动拉起，但可执行文件必须在本程序旁边或用 LIMEFAN_LHM_SIDECAR 指定；"
            );
            println!("  3. 用 `--sidecar-pipe NAME` 确认管道名与 sidecar 启动时用的一致。");
            return Err(error);
        }
    };
    println!("✓ 已连接（管道 {}）", session.hardware.pipe());
    if let Some(driver) = session.hardware.driver() {
        println!("  sidecar：{driver}");
    }
    for warning in session.hardware.warnings() {
        println!("  ⚠ {warning}");
    }

    let sensors = session.hardware.sensors();
    let controls = session.hardware.controls();
    let (temps, rpms, control_count) = session.hardware.inventory().counts();
    println!();
    println!("== 硬件清单 ==");
    println!("  {temps} 个温度源、{rpms} 个转速传感器、{control_count} 个可写控制点");
    for control in &controls {
        match &control.paired_rpm {
            Some(fan) => println!("  ✓ {} → {}", control.id, fan),
            None => println!(
                "  ⚠ {} 没有配对的转速传感器（起动脉冲会退化成「用步进硬爬」，功能仍可用）",
                control.id
            ),
        }
    }

    println!();
    println!("== 配置检查 ==");
    let resolved = match resolve(store, source) {
        Ok(resolved) => resolved,
        Err(error) => {
            println!("（跳过：读不到配置 —— {error}）");
            return Ok(());
        }
    };
    println!("配置：{}", describe(&resolved));
    let inventory = inventory_of(&session.hardware);
    let mut problems = 0usize;
    for curve in &resolved.config.curves {
        if let Some(source_id) = curve.config.temperature_source()
            && !inventory.temps.contains(source_id)
            && resolved.config.custom_sensor(source_id).is_none()
        {
            println!("  ✗ 曲线 `{}` 的温度源 `{source_id}` 在本机不存在", curve.name);
            problems += 1;
        }
    }
    for control in &resolved.config.controls {
        if !inventory.controls.contains(&control.id) {
            println!("  ✗ 控制点 `{}` 在本机不存在", control.id);
            problems += 1;
        }
        if let Some(paired) = &control.paired_rpm
            && !inventory.rpms.contains(paired)
        {
            println!("  ✗ 控制点 `{}` 配对的转速传感器 `{paired}` 在本机不存在", control.id);
            problems += 1;
        }
    }
    if problems == 0 {
        println!(
            "  ✓ 检查了 {} 条曲线的温度源与 {} 个控制点，id 在本机全部存在",
            resolved.config.curves.len(),
            resolved.config.controls.len()
        );
        println!();
        println!("可以先用空跑确认行为：`limefan sim --backend lhm --ticks 10`");
        println!("确认无误后再加 `--apply` 真的开始控。");
    } else {
        println!();
        println!("有 {problems} 处不匹配。用 `limefan hardware list` 抄正确的 id 进配置。");
        println!("（{sensors_count} 个只读传感器可用）", sensors_count = sensors.len());
    }
    Ok(())
}

pub(crate) fn print_snapshot(snapshot: &limefan_engine::HwSnapshot) {
    println!("温度：");
    for (id, value) in &snapshot.temps {
        println!("  {id:<44} {}", format_reading(*value, "%.1 °C"));
    }
    println!("转速：");
    for (id, value) in &snapshot.rpms {
        println!("  {id:<44} {}", format_reading(*value, "%.0 rpm"));
    }
    println!("占空比（硬件报告）：");
    for (id, value) in &snapshot.controls {
        println!("  {id:<44} {}", format_reading(*value, "%.0 %"));
    }
}

/// 读不到时打印"读不到"而不是 `0`——这两件事在语义上完全不同。
pub(crate) fn format_reading(value: Option<f32>, format: &str) -> String {
    match value {
        Some(value) if value.is_finite() => {
            let precision = format
                .trim_start_matches('%')
                .trim_end_matches(|c: char| !c.is_ascii_digit())
                .parse::<usize>()
                .unwrap_or(1);
            let _ = precision;
            let digits = format
                .split('.')
                .nth(1)
                .and_then(|rest| rest.chars().next())
                .and_then(|c| c.to_digit(10))
                .unwrap_or(1) as usize;
            let unit = format.rsplit(' ').next().unwrap_or("");
            format!("{value:.digits$} {unit}")
        }
        _ => "读不到".to_string(),
    }
}

// ---------------------------------------------------------------- adopt
