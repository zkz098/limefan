// SPDX-License-Identifier: GPL-3.0-or-later
//! fixture 工作流的端到端演示：**建模 → 录制 → 回放 → 断言**。
//!
//! 这里刻意**没有**调用 `src/superio/` 里的东西 —— 那一层（LPC 探测与芯片驱动）
//! 是 b3/b4 的产出。本文件里的 `probe()` 是它的**模板**：它演示了 fixture 这套
//! 机制打算怎么用，并且把"探测顺序"这件事第一次固定下来。
//!
//! 顺序照抄真机探测流程（`docs/m2-plan.md` §2.4 允许把 LHM 当规格参考来读，
//! 不复制代码；下面每一行都是"读哪个寄存器"这个硬件事实）：
//!
//! ```text
//!   select_slot(0)              0x2E/0x2F
//!   inb(0x20) / inb(0x21)       芯片 ID 与版本
//!   find_bars()                 LpcIO 模块自己会去读 0x20 确认已进入配置模式
//!   outb(0x07, 0x0B)            选中硬件监控逻辑设备
//!   inb(0x30)                   该逻辑设备是否已激活（NCT6701D 固件可能把它关着）
//!   inw(0x60) ×2                运行时基址 + 复核
//!   inw(0x64) ×2                D8 家族（含 NCT6701D）的备用地址对
//!   inw(0x23)                   厂商标识（Fintek 是 0x1934）
//! ```
//!
//! 为什么要读两次 0x60：真机上第一次读可能是残值，LHM 的做法是"读、等一下、再读"，
//! 两次相同才认为是稳定值。这一点在 fixture 里表现为连续两条 `superioInw`。

use limefan_backend_pawnio::PawnioHardware;
use limefan_backend_pawnio::bus::fixture::{Fixture, FixtureHeader, Recorder, ReplayBus};
use limefan_backend_pawnio::bus::mock::MockBus;
use limefan_backend_pawnio::superio::lpc::{HARDWARE_MONITOR_LDN as LDN, reg};
use limefan_backend_pawnio::{BusError, BusOp, RegisterBus};
use limefan_engine::hardware::Hardware;

/// NCT6701D 的芯片 ID 与版本（0xD8 / 0x06）。
const NCT6701D_ID: u8 = 0xD8;
const NCT6701D_REVISION: u8 = 0x06;
/// 硬件监控逻辑设备号（与驱动里的是同一个值）。
const HARDWARE_MONITOR_LDN: u8 = 0x0B;

/// 认出来的芯片。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Chip {
    id: u8,
    revision: u8,
    /// 运行时基址（扩展寄存器的入口）。
    base: u16,
    slot: u8,
}

/// 芯片识别（b4 的 `superio::probe` 的模板）。
fn probe(bus: &mut dyn RegisterBus) -> Result<Chip, BusError> {
    // 真机上有两个 LPC 槽：0x2E/0x2F 与 0x4E/0x4F。逐个试。
    for slot in 0..2u8 {
        bus.select_slot(slot)?;
        let id = bus.superio_inb(0x20)?;
        // 空槽读回 0xFF，没进配置模式读回 0x00。
        if id == 0x00 || id == 0xFF {
            continue;
        }
        let revision = bus.superio_inb(0x21)?;
        let is_nct6701d = id == NCT6701D_ID && revision == NCT6701D_REVISION;

        bus.find_bars()?;
        bus.superio_outb(0x07, HARDWARE_MONITOR_LDN)?;
        // 有些 NCT6701D 固件把硬件监控逻辑设备关着，得先打开。
        if is_nct6701d && bus.superio_inb(0x30)? == 0 {
            bus.superio_outb(0x30, 0x01)?;
        }

        // 读两次，两次一致才认为稳定。
        let address = bus.superio_inw(0x60)?;
        let verify = bus.superio_inw(0x60)?;
        let mut base = address;
        // D8 家族（含 NCT6701D）可能只通过备用地址对暴露运行时基址。
        if is_nct6701d && address == verify && invalid_runtime_base(address) {
            base = bus.superio_inw(0x64)?;
            let _verify = bus.superio_inw(0x64)?;
        }
        // 厂商标识：Fintek 是 0x1934，其它家不是。这里只用来判别"这块是不是 Nuvoton"。
        let vendor = bus.superio_inw(0x23)?;
        if vendor == 0x1934 {
            return Err(BusError::Driver("这是 Fintek 芯片，不是 Nuvoton".into()));
        }
        if invalid_runtime_base(base) {
            return Err(BusError::Driver(format!("运行时基址无效：{base:#06X}")));
        }
        return Ok(Chip { id, revision, base, slot });
    }
    Err(BusError::Driver("两个 LPC 槽上都没有芯片".into()))
}

/// 基址是否明显不合法（照抄真机驱动的判据：太小，或者不是 8 字节对齐）。
fn invalid_runtime_base(address: u16) -> bool {
    address < 0x100 || (address & 0xF007) != 0
}

/// 一台建模成 NCT6701D 的机器。
///
/// 注意 0x60 故意是 **0x0000**（无效），于是探测会走备用地址对 0x64 ——
/// 这正是 LHM 为 D8 家族（含 NCT6701D）写的那条分支，也是本机芯片所属的家族。
fn modeled_nct6701d() -> MockBus {
    let mut bus = MockBus::new();
    bus.add_chip(0, NCT6701D_ID, NCT6701D_REVISION);
    // 硬件监控逻辑设备：已激活，基址在备用地址对里
    bus.set_register(0, HARDWARE_MONITOR_LDN, 0x30, 0x01);
    bus.set_register(0, HARDWARE_MONITOR_LDN, 0x60, 0x00);
    bus.set_register(0, HARDWARE_MONITOR_LDN, 0x61, 0x00);
    bus.set_register(0, HARDWARE_MONITOR_LDN, 0x64, 0x0A);
    bus.set_register(0, HARDWARE_MONITOR_LDN, 0x65, 0x00);
    // 厂商：不是 Fintek
    bus.set_register(0, HARDWARE_MONITOR_LDN, 0x23, 0xFF);
    bus.set_register(0, HARDWARE_MONITOR_LDN, 0x24, 0xFF);
    // BAR：真机上是 find_bars 自己发现的，这里手工登记一个
    bus.add_bar(0, LDN, 0x0A00);
    // 基址里放几个寄存器，模拟"读得到温度/转速"
    bus.set_port(0x0A00, 0x64); // 温度寄存器（0x64 = 100 °C 的原始值）
    bus.set_port(0x0A20, 0x03); // 转速高字节
    bus.set_port(0x0A21, 0xE8); // 转速低字节 → 1000 rpm
    bus
}

/// 检查用的 fixture 路径。
fn fixture_path() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/nct6701d-probe.jsonl")
}

/// 建模的机器 + 探测 = 与仓库里那份 fixture **逐条一致**。
///
/// 这是一条 golden 测试：fixture 不是"随便写的一份 JSON"，而是可以被重新生成出来的
/// 录音。谁改了探测顺序，这里就会红。
#[test]
fn recording_the_modeled_machine_reproduces_the_checked_in_fixture() {
    let mut recorder = Recorder::new(modeled_nct6701d());
    let chip = probe(&mut recorder).expect("应当认出芯片");
    assert_eq!(chip.id, NCT6701D_ID);
    assert_eq!(chip.revision, NCT6701D_REVISION);
    assert_eq!(chip.base, 0x0A00, "基址应当来自备用地址对 0x64");
    assert_eq!(chip.slot, 0);

    let recorded = recorder.into_fixture(FixtureHeader::new("nct6701d-probe", "modeled"));
    let checked_in = Fixture::read_jsonl(fixture_path()).expect("读仓库里的 fixture");
    let divergence = checked_in.first_divergence(&recorded.ops);
    assert_eq!(
        divergence,
        None,
        "探测顺序变了，或者 fixture 需要重新生成。\n实际录到：\n{}",
        recorded.ops.iter().map(|op| format!("  {}", op.describe())).collect::<Vec<_>>().join("\n")
    );
}

/// 回放真机录下来的对话 → 得到与录制时相同的结论。
#[test]
fn replaying_the_checked_in_fixture_identifies_the_chip() {
    let mut bus = ReplayBus::from_jsonl(fixture_path()).expect("读 fixture");
    assert_eq!(bus.header().chip.as_deref(), Some("NCT6701D"));
    assert_eq!(bus.header().backend, "modeled");

    let chip = probe(&mut bus).expect("回放应当成功");
    assert_eq!(chip.id, NCT6701D_ID);
    assert_eq!(chip.base, 0x0A00);
    assert!(bus.is_finished(), "录音应当被全部用到");
}

/// 回放时**读到的值**也必须来自录音，而不是被驱动凭空造出来。
#[test]
fn replay_serves_the_recorded_values() {
    let mut bus = ReplayBus::from_jsonl(fixture_path()).unwrap();
    bus.select_slot(0).unwrap();
    assert_eq!(bus.superio_inb(0x20).unwrap(), NCT6701D_ID);
    assert_eq!(bus.superio_inb(0x21).unwrap(), NCT6701D_REVISION);
}

/// 驱动被改坏（少探测一步）时必须报错，而不是"回放完了就算过"。
#[test]
fn a_driver_that_skips_a_step_fails_the_replay() {
    let mut bus = ReplayBus::from_jsonl(fixture_path()).unwrap();
    bus.select_slot(0).unwrap();
    // 跳过芯片 ID 直接去找 BAR → 与录音不符
    let error = bus.find_bars().unwrap_err();
    assert!(error.to_string().contains("第 2 条"), "{error}");
    assert!(error.to_string().contains("superio_inb"), "{error}");
}

/// 一条 fixture 至少要能回答"这是哪块芯片、哪台机器上录的"。
#[test]
fn fixtures_carry_their_provenance() {
    let fixture = Fixture::read_jsonl(fixture_path()).unwrap();
    assert_eq!(fixture.header.name, "nct6701d-probe");
    assert!(fixture.header.machine.as_deref().unwrap().contains("B850-G"));
    assert!(fixture.header.driver.is_some());
    assert!(fixture.header.notes.as_deref().unwrap().contains("b4"), "必须写清这份 fixture 还不是真机录制");
    assert!(!fixture.ops.is_empty());
}

/// 两个槽都空时，探测必须给出可读的结论。
#[test]
fn an_empty_machine_reports_no_chip() {
    let mut bus = MockBus::new();
    let error = probe(&mut bus).unwrap_err();
    assert!(error.to_string().contains("两个 LPC 槽"), "{error}");
    // 而且它确实两个槽都试过了
    assert_eq!(bus.log().iter().filter(|op| matches!(op, BusOp::SelectSlot { .. })).count(), 2);
}

/// 认错芯片比认不出芯片更危险：厂商标识是 Fintek 时必须直接报错。
#[test]
fn a_fintek_vendor_id_is_rejected() {
    let mut bus = modeled_nct6701d();
    bus.set_register(0, HARDWARE_MONITOR_LDN, 0x23, 0x19);
    bus.set_register(0, HARDWARE_MONITOR_LDN, 0x24, 0x34);
    let error = probe(&mut bus).unwrap_err();
    assert!(error.to_string().contains("Fintek"), "{error}");
}

// ---------------------------------------------------------------- 端到端

/// 一台"完整的" NCT6701D 机器：初始化要用的配置寄存器 + 温度/转速/PWM 寄存器。
///
/// 与 `src/superio/nct67xx.rs` 的单元测试用同一份建模数据 —— 这里多的是
/// **把整条链路接起来**：fixture → 回放 → `PawnioHardware` → 读数。
fn full_machine() -> MockBus {
    let mut bus = MockBus::new();
    bus.add_chip(0, NCT6701D_ID, NCT6701D_REVISION);
    bus.set_register(0, LDN, reg::DEVICE_ACTIVATE, 1);
    bus.set_register(0, LDN, reg::BASE_ADDRESS, 0x00);
    bus.set_register(0, LDN, reg::BASE_ADDRESS + 1, 0x00);
    bus.set_register(0, LDN, reg::ALTERNATE_BASE_ADDRESS, 0x0A);
    bus.set_register(0, LDN, reg::ALTERNATE_BASE_ADDRESS + 1, 0x00);
    bus.set_register(0, LDN, reg::VENDOR_ID, 0xFF);
    bus.set_register(0, LDN, reg::VENDOR_ID + 1, 0xFF);
    bus.add_bar(0, LDN, 0x0A00);

    // 温度：CPUTIN 45 °C、SYSTIN 40 °C、AUXTIN0 故障（0xA0）
    bus.set_banked(0x0A00, 0x0491, 45);
    bus.set_banked(0x0A00, 0x0490, 40);
    bus.set_banked(0x0A00, 0x0492, 0xA0);
    // 转速 0：1000 rpm（13 位计数 1350 = 0x546 → high 0x2A、low 0x06）
    bus.set_banked(0x0A00, 0x04B0, 0x2A);
    bus.set_banked(0x0A00, 0x04B1, 0x06);
    // 转速 1：没接
    bus.set_banked(0x0A00, 0x04B2, 0xFF);
    bus.set_banked(0x0A00, 0x04B3, 0xFF);
    // 占空比读数：控制点 0 = 50%
    bus.set_banked(0x0A00, 0x0001, 128);
    bus
}

/// 整条链路：建模机器 → 录制 → 写成 fixture → 回放 → 后端读数一致。
///
/// 这就是 b4 的验收形态：**回放不需要那块主板，也不需要 PawnIO**。
/// 真机上用 `limefan hardware probe --record FILE` 录一份，替换掉这里的建模版本，
/// 就得到了这块芯片的回归资产。
#[test]
fn a_recorded_session_replays_into_the_same_readings() {
    // 1) 录一段完整会话（初始化 + 探测 + 一次采样）
    let sink = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorder = Recorder::with_sink(full_machine(), std::sync::Arc::clone(&sink));
    let mut hardware = PawnioHardware::from_bus(Box::new(recorder));
    assert!(hardware.failure().is_none(), "打开失败：{:?}", hardware.failure());
    assert_eq!(hardware.chip(), Some("Nuvoton NCT6701D"));

    let snapshot = hardware.refresh().expect("采样");
    assert_eq!(snapshot.temps["/lpc/nct6701d/0/temperature/1"], Some(45.0));
    assert_eq!(snapshot.temps["/lpc/nct6701d/0/temperature/2"], Some(40.0));
    let rpm = snapshot.rpms["/lpc/nct6701d/0/fan/0"].unwrap();
    assert!((rpm - 1000.0).abs() < 1.0, "{rpm}");
    assert_eq!(snapshot.rpms["/lpc/nct6701d/0/fan/1"], Some(0.0));

    // 2) 写成 fixture
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nct6701d-session.jsonl");
    let ops = sink.lock().unwrap().clone();
    assert!(ops.len() > 50, "一次完整会话应当有几十条访问，实际 {}", ops.len());
    Fixture::new(FixtureHeader::new("nct6701d-session", "modeled"), ops).write_jsonl(&path).unwrap();

    // 3) 回放：不需要硬件，读数必须一致
    let replayed_bus = ReplayBus::from_jsonl(&path).unwrap();
    let mut replayed = PawnioHardware::from_bus(Box::new(replayed_bus));
    assert!(replayed.failure().is_none(), "回放失败：{:?}", replayed.failure());
    assert_eq!(replayed.chip(), Some("Nuvoton NCT6701D"));
    let replayed_snapshot = replayed.refresh().expect("回放采样");
    assert_eq!(replayed_snapshot.temps, snapshot.temps);
    assert_eq!(replayed_snapshot.rpms, snapshot.rpms);
    assert_eq!(replayed_snapshot.controls, snapshot.controls);
}

/// 回放时驱动被改坏（多读一个寄存器）必须被发现，而不是静默通过。
#[test]
fn a_driver_change_is_caught_by_the_replay() {
    let sink = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorder = Recorder::with_sink(full_machine(), std::sync::Arc::clone(&sink));
    let mut hardware = PawnioHardware::from_bus(Box::new(recorder));
    hardware.refresh().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let ops = sink.lock().unwrap().clone();
    Fixture::new(FixtureHeader::new("session", "modeled"), ops).write_jsonl(&path).unwrap();

    // 回放到一半就停（模拟"驱动少做了事"）：只做第一步
    let mut bus = ReplayBus::from_jsonl(&path).unwrap();
    bus.select_slot(0).unwrap();
    assert!(!bus.is_finished(), "录音还剩很多没被用到");
    assert!(bus.unconsumed().len() > 10);
    let fixture = Fixture::read_jsonl(&path).unwrap();
    let divergence = fixture.first_divergence(bus.seen()).expect("少做了事必须能被发现");
    assert!(divergence.contains("但驱动没有再访问总线"), "{divergence}");
}

// ------------------------------------------------- 真机 fixture（B1/B2 的回归资产）

/// 真机录制的 fixture 路径。
fn real_fixture_path() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/nct6701d-real.jsonl")
}

/// **回放真机录下来的对话，得到与录制时相同的读数。**
///
/// 这份 fixture 来自 ASUS ROG STRIX B850-G + NCT6701D（BIOS 1681），覆盖
/// 探测 → 初始化 → 温度通道发现 → 一次采样。CI 里回放它不需要那块主板，
/// 也不需要 PawnIO —— 这是"驱动没有被改坏"的最直接证据。
#[test]
fn the_real_machine_fixture_replays_into_the_recorded_readings() {
    let mut hardware = PawnioHardware::from_bus(Box::new(
        ReplayBus::from_jsonl(real_fixture_path()).expect("读真机 fixture"),
    ));
    assert!(hardware.failure().is_none(), "回放失败：{:?}", hardware.failure());
    assert_eq!(hardware.chip(), Some("Nuvoton NCT6701D"));

    let driver = hardware.driver().expect("有驱动实例");
    assert_eq!(driver.identified().id, 0xD8, "芯片 ID");
    assert_eq!(driver.identified().revision, 0x06, "版本");
    assert_eq!(driver.base(), 0x0290, "运行时基址（来自配置空间 0x60）");

    // 七个风扇通道：真机上有两个没接、一个是水泵。
    // 这些数字是**那一瞬间**的读数（风扇跟着 BIOS 曲线在动），
    // 所以断言的是 fixture 里录到的值，而不是"应该"的值。
    let snapshot = hardware.refresh().expect("采样");
    let rpm = |index: usize| snapshot.rpms[&format!("/lpc/nct6701d/0/fan/{index}")];
    assert!((rpm(0).unwrap() - 1005.2).abs() < 0.5, "{:?}", rpm(0));
    assert!((rpm(1).unwrap() - 602.9).abs() < 0.5, "{:?}", rpm(1));
    assert!((rpm(2).unwrap() - 600.3).abs() < 0.5, "{:?}", rpm(2));
    assert!((rpm(3).unwrap() - 780.8).abs() < 0.5, "{:?}", rpm(3));
    assert_eq!(rpm(4), Some(0.0), "没接的风扇读 0（合法的 0，不是「读不到」）");
    assert_eq!(rpm(5), Some(0.0));
    // 水泵：转速高、曲线平，`looks_like_pump` 的典型样本
    assert!((rpm(6).unwrap() - 2738.3).abs() < 0.5, "{:?}", rpm(6));

    // 温度：真机上"源寄存器"机制真的在重定向（见下面的专门测试）
    let temp = |index: usize| snapshot.temps.get(&format!("/lpc/nct6701d/0/temperature/{index}")).copied();
    assert_eq!(temp(1), Some(Some(34.0)), "CPUTIN（CPU 插座）");
    assert_eq!(temp(2), Some(Some(36.0)), "SYSTIN（主板）");
    assert_eq!(temp(3), Some(Some(26.0)), "AUXTIN0");
    assert_eq!(temp(7), Some(Some(36.0)), "AUXTIN4 —— 值来自被重定向的寄存器");
    assert_eq!(temp(26), Some(Some(44.0)), "没有源的固定通道");
    // 这两路在真机上是浮空的（读数很低），但仍然存在 —— 用户能看出"接了但没东西"
    assert_eq!(temp(4), Some(Some(6.0)));
    assert_eq!(temp(27), Some(Some(12.0)));

    // 占空比：硬件报告的值
    let duty = |index: usize| snapshot.controls[&format!("/lpc/nct6701d/0/control/{index}")].unwrap();
    assert!((duty(0) - 29.8).abs() < 0.5, "{:?}", duty(0));
    assert!((duty(1) - 26.3).abs() < 0.5, "{:?}", duty(1));
    assert!((duty(6) - 92.5).abs() < 0.5, "水泵那一路 92.5%：{:?}", duty(6));
}

/// 真机的温度表里"源寄存器"确实会把值重定向到另一个表项上。
///
/// 录制时固件说 `0xC2A`（index 11 的源寄存器）里存的是 `AUXTIN4`，
/// 于是 `0x678` 那个寄存器的值落到了**声明 AUXTIN4 的 index 7** 头上，
/// 而 index 11 自己反而是空的。这不是 bug —— 真机驱动就是这么做的，
/// 而这条测试把它固定下来。
#[test]
fn the_real_machine_redirects_a_temperature_source() {
    let mut hardware = PawnioHardware::from_bus(Box::new(
        ReplayBus::from_jsonl(real_fixture_path()).expect("读真机 fixture"),
    ));
    let snapshot = hardware.refresh().unwrap();
    let keys: Vec<&str> = snapshot.temps.keys().map(String::as_str).collect();
    assert!(keys.contains(&"/lpc/nct6701d/0/temperature/7"), "{keys:?}");
    assert!(
        !keys.contains(&"/lpc/nct6701d/0/temperature/11"),
        "index 11 声明的是 PCH_CPU_TEMP，但固件把这一路说成了 AUXTIN4：{keys:?}"
    );
    // 而 index 0（声明 PECI_0）的源寄存器说它是 PECI_0_CAL → 值落到 index 21
    assert!(!keys.contains(&"/lpc/nct6701d/0/temperature/0"), "{keys:?}");
    assert!(keys.contains(&"/lpc/nct6701d/0/temperature/21"), "{keys:?}");
}

/// fixture 里必须留着那个"顺序"证据：`findBars` 之后重新选了 LDN 0x0B。
///
/// 这一条是给未来的自己看的：真机上第一次跑就是因为顺序错了而失败
/// （基址读到 0xFFFF），而当时 mock 没模拟这个副作用。
#[test]
fn the_real_fixture_shows_the_ldn_being_reselected_after_find_bars() {
    let fixture = Fixture::read_jsonl(real_fixture_path()).unwrap();
    let find = fixture
        .ops
        .iter()
        .position(|op| matches!(op, limefan_backend_pawnio::BusOp::FindBars))
        .expect("fixture 里应当有 find_bars");
    let after: Vec<&limefan_backend_pawnio::BusOp> = fixture.ops[find..].iter().collect();
    assert!(
        after
            .iter()
            .any(|op| matches!(op, limefan_backend_pawnio::BusOp::SuperioOutb { reg: 0x07, value: 0x0B })),
        "find_bars 之后必须重新选 LDN 0x0B，否则基址会读到 0xFFFF：{after:?}"
    );
    // 而且基址就是在这个顺序下读出来的
    assert!(
        after
            .iter()
            .any(|op| matches!(op, limefan_backend_pawnio::BusOp::SuperioInw { reg: 0x60, value: 0x0290 })),
        "{after:?}"
    );
}

// --------------------------------------------------- b6：--backend auto 的判据

/// `--backend auto` 的决策必须能解释自己，而且**没验证过的芯片要用 LHM**。
///
/// 这一条是 B1 的教训换来的：LHM 0.9.6 对 NCT6701D 用错了寄存器表，而
/// "表来自上游"并不等于"表对这颗芯片是对的"。所以 auto 不能盲目相信我们自己的表。
#[test]
fn auto_prefers_verified_chips_and_explains_itself() {
    // 真机 fixture 里的那颗芯片是验证过的 → 选纯 Rust
    let decision = limefan_backend_pawnio::hardware::decide_backend();
    // 在没有 PawnIO 的机器上（CI）它会选 LHM 并说明打不开 —— 两种都是合法结果
    assert!(!decision.reason.is_empty(), "决策必须说明理由");
    match decision.choice {
        limefan_backend_pawnio::hardware::BackendChoice::Pawnio => {
            assert_eq!(decision.chip.as_deref(), Some("Nuvoton NCT6701D"));
            assert!(decision.reason.contains("验证过"), "{}", decision.reason);
        }
        limefan_backend_pawnio::hardware::BackendChoice::Lhm => {
            assert!(
                decision.reason.contains("打不开") || decision.reason.contains("没有"),
                "选了 LHM 就要说清为什么：{}",
                decision.reason
            );
        }
    }
}

/// 可信度决定 auto 的选择 —— 这是纯逻辑，可以在 Linux 上直接验。
#[test]
fn confidence_drives_the_auto_choice() {
    use limefan_backend_pawnio::superio::nct67xx::Confidence;
    // 验证过 → 可以写、而且 auto 会选它
    assert!(Confidence::Verified("测试机").can_write());
    assert!(Confidence::Verified("测试机").is_verified());
    assert!(Confidence::Verified("测试机").describe().contains("测试机"));
    // 没验证过 → 能写，但 auto 不用它
    assert!(Confidence::Unverified.can_write());
    assert!(!Confidence::Unverified.is_verified());
    assert!(Confidence::Unverified.describe().contains("尚未"));
    // 只读 → 不能写
    assert!(!Confidence::ReadOnly("测试理由").can_write());
    assert!(!Confidence::ReadOnly("测试理由").is_verified());
}
