// SPDX-License-Identifier: GPL-3.0-or-later

pub use super::*;
use crate::bus::mock::MockBus;
use crate::superio::lpc::{HARDWARE_MONITOR_LDN as LDN, reg};

/// 一台建模成某颗芯片的机器（走 banked 访问）。
fn banked_machine(id: u8, revision: u8, base: u16) -> MockBus {
    let mut bus = MockBus::new();
    bus.add_chip(0, id, revision);
    bus.set_register(0, LDN, reg::DEVICE_ACTIVATE, 1);
    bus.set_register(0, LDN, reg::BASE_ADDRESS, (base >> 8) as u8);
    bus.set_register(0, LDN, reg::BASE_ADDRESS + 1, (base & 0xFF) as u8);
    bus.set_register(0, LDN, reg::VENDOR_ID, 0xFF);
    bus.set_register(0, LDN, reg::VENDOR_ID + 1, 0xFF);
    bus.add_bar(0, LDN, base);
    bus
}

/// 一台建模成 NCT668x 的机器（走 EC 空间）。
pub fn ec_machine(id: u8, revision: u8, base: u16) -> MockBus {
    let mut bus = MockBus::new();
    bus.add_chip(0, id, revision);
    bus.set_register(0, LDN, reg::DEVICE_ACTIVATE, 1);
    bus.set_register(0, LDN, reg::BASE_ADDRESS, (base >> 8) as u8);
    bus.set_register(0, LDN, reg::BASE_ADDRESS + 1, (base & 0xFF) as u8);
    bus.set_register(0, LDN, reg::VENDOR_ID, 0xFF);
    bus.set_register(0, LDN, reg::VENDOR_ID + 1, 0xFF);
    bus.add_ec_bar(0, LDN, base);
    bus
}

/// 6797D：半度位解码 + 7 路控制点。
#[test]
fn a_modeled_6797d_decodes_half_degrees() {
    let mut bus = banked_machine(0xD4, 0x51, 0x0A00);
    // CPUTIN：主寄存器 0x075 = 45，半度位寄存器 0x076 的 bit 7 = 1 → 45.5
    bus.set_banked(0x0A00, 0x0075, 45);
    bus.set_banked(0x0A00, 0x0076, 0x80);
    // SYSTIN：0x077 = 30，半度位 0
    bus.set_banked(0x0A00, 0x0077, 30);
    // 转速 0：1000 rpm
    bus.set_banked(0x0A00, 0x04B0, 0x2A);
    bus.set_banked(0x0A00, 0x04B1, 0x06);
    // 占空比：控制点 0 = 50%
    bus.set_banked(0x0A00, 0x0001, 128);

    let mut driver = Nct67xx::probe(Box::new(bus)).expect("应当认出 NCT6797D");
    assert_eq!(driver.identified().chip, Chip::Nct6797D);
    assert_eq!(driver.spec().control_count(), 7);
    driver.open().unwrap();
    let snapshot = driver.refresh().unwrap();

    // 源寄存器机制：0x200 没设 → 读到 0xFF → 不是已知源 → 这一路被跳过，
    // 于是 0x075 的值不会被采纳。这正是真机的行为（见真机 fixture 那几条测试）。
    let prefix = "/lpc/nct6797d/0/temperature";
    assert!(!snapshot.temps.contains_key(&format!("{prefix}/1")), "{:?}", snapshot.temps);
    assert!((snapshot.rpms["/lpc/nct6797d/0/fan/0"].unwrap() - 1000.0).abs() < 1.0);
    assert!((snapshot.controls["/lpc/nct6797d/0/control/0"].unwrap() - 50.2).abs() < 0.5);
}

/// 半度位**确实**参与解码：给一个完整的源寄存器，值应当是 x.5。
#[test]
fn the_half_bit_actually_changes_the_value() {
    let mut bus = banked_machine(0xD4, 0x51, 0x0A00);
    // 0x200 是 CPUTIN 这一路的源寄存器：值 2 = CPUTIN
    bus.set_banked(0x0A00, 0x0200, 2);
    bus.set_banked(0x0A00, 0x0075, 45);
    bus.set_banked(0x0A00, 0x0076, 0x80); // bit 7 = 1 → +0.5

    let mut driver = Nct67xx::probe(Box::new(bus)).unwrap();
    driver.open().unwrap();
    let snapshot = driver.refresh().unwrap();
    assert_eq!(
        snapshot.temps[&"/lpc/nct6797d/0/temperature/1".to_string()],
        Some(45.5),
        "半度位必须参与解码"
    );
}

/// 6779D：用上游的 default 表（7 路），5 个控制点。
#[test]
fn a_modeled_6779d_uses_the_default_table() {
    let mut bus = banked_machine(0xC5, 0x60, 0x0A00);
    bus.set_banked(0x0A00, 0x0100, 2); // CPUTIN 的源寄存器
    bus.set_banked(0x0A00, 0x0073, 40);
    bus.set_banked(0x0A00, 0x0074, 0x00); // 半度位：0 → 40.0 而不是 40.5

    let mut driver = Nct67xx::probe(Box::new(bus)).expect("应当认出 NCT6779D");
    assert_eq!(driver.identified().chip, Chip::Nct6779D);
    assert_eq!(driver.spec().temperature_count(), 7, "default 表是 7 路");
    assert_eq!(driver.spec().control_count(), 6, "6779D 有 6 个控制点");
    driver.open().unwrap();
    let snapshot = driver.refresh().unwrap();
    // default 表的 index 1 声明 CPUTIN（寄存器 0x073），源寄存器说它是 CPUTIN
    assert_eq!(snapshot.temps[&"/lpc/nct6779d/0/temperature/1".to_string()], Some(40.0));
}

/// NCT6687D：EC 空间读温度与转速；**拒绝写**。
#[test]
fn a_modeled_6687d_reads_over_ec_space_but_refuses_to_write() {
    let mut bus = ec_machine(0xD5, 0x92, 0x0A00);
    // 温度：0x100 = 42，半度位在 0x101 的 bit 7
    bus.set_ec(0x0A00, 0x0100, 42);
    bus.set_ec(0x0A00, 0x0101, 0x80); // +0.5
    // 转速 0：直接就是 1200（16 位小端 → 0x04B0）
    bus.set_ec(0x0A00, 0x0140, 0x04);
    bus.set_ec(0x0A00, 0x0141, 0xB0);
    // 占空比读数：0x160 = 128 → 50.2%，上游会取整成 50
    bus.set_ec(0x0A00, 0x0160, 128);

    let mut driver = Nct67xx::probe(Box::new(bus)).expect("应当认出 NCT6687D");
    assert_eq!(driver.identified().chip, Chip::Nct6687D);
    assert_eq!(driver.spec().access, Access::EcSpace);
    assert_eq!(driver.spec().control_count(), 0, "只读芯片没有控制点");
    driver.open().unwrap();

    let snapshot = driver.refresh().unwrap();
    assert_eq!(
        snapshot.temps[&"/lpc/nct6687d/0/temperature/0".to_string()],
        Some(42.5),
        "EC 空间的温度也是半度位解码"
    );
    assert_eq!(
        snapshot.rpms["/lpc/nct6687d/0/fan/0"],
        Some(1200.0),
        "EC 空间的风扇转速是直接的 16 位小端值：{:?}",
        snapshot.rpms
    );
    assert!(
        !snapshot.controls.contains_key("/lpc/nct6687d/0/control/0"),
        "只读芯片不报占空比：{:?}",
        snapshot.controls
    );

    // 写必须被拒绝，而且要说清为什么
    let error = driver.set_percent(&"/lpc/nct6687d/0/control/0".to_string(), 50.0, false).unwrap_err();
    let text = error.to_string();
    assert!(text.contains("只支持读"), "{text}");
    assert!(text.contains("--backend lhm"), "要告诉用户怎么办：{text}");
}

/// EC 空间被别人占着时，驱动必须**等**（不能直接写）。
///
/// 超时之后强行取用（上游也是这么做的），并留下一条警告 —— 让一次读数
/// 把整个控制环卡住更糟。
#[test]
fn ec_access_waits_for_the_bus_to_be_free() {
    let mut bus = ec_machine(0xD5, 0x92, 0x0A00);
    bus.set_ec(0x0A00, 0x0100, 42);
    bus.set_ec_busy(0x0A00, true);

    // 初始化就会碰 EC 空间（那几笔初始化写），所以等待发生在 probe 里
    let started = std::time::Instant::now();
    let mut driver = Nct67xx::probe(Box::new(bus)).unwrap();
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(400),
        "应当等过 EC 空间，实际 {:?}",
        started.elapsed()
    );
    driver.open().unwrap();
    let _ = driver.refresh();
    assert!(
        driver.warnings().iter().any(|w| w.contains("强行取用")),
        "超时后必须留下警告：{:?}",
        driver.warnings()
    );
}

/// 668x 的初始化写必须真的发生（不然 EC 空间的读数可能全是 0xFF）。
#[test]
fn the_ec_family_applies_its_init_sequence() {
    let mut bus = ec_machine(0xD5, 0x92, 0x0A00);
    bus.set_ec(0x0A00, 0x0100, 42);
    let mut driver = Nct67xx::probe(Box::new(bus)).unwrap();
    driver.open().unwrap();
    // 0x180 的 bit 7 应当被置上，0x1BB..0x1BF 应当被写成 0x61..0x65
    let log: Vec<String> =
        driver.lpc.bus().access_log().expect("mock 记录日志").iter().map(|op| op.describe()).collect();
    // 0x180 的 bit 7（页 1、索引 0x80）
    assert!(log.iter().any(|op| op.contains("0x0A05, 0x80")), "应当写 0x180：{log:?}");
    // 0x1BB..0x1BF = 0x61..0x65（页 1、索引 0xBB..0xBF）
    for value in [0x61u8, 0x62, 0x63, 0x64, 0x65] {
        assert!(
            log.iter().any(|op| op.contains(&format!("0x0A06, 0x{value:02X}"))),
            "应当写 {value:#04X}：{log:?}"
        );
    }
    assert!(driver.warnings().iter().any(|w| w.contains("初始化写")), "{:?}", driver.warnings());
}

/// 没验证过的芯片必须如实说明 —— 这是 `--backend auto` 做决定的依据。
#[test]
fn unverified_chips_say_so() {
    let bus = banked_machine(0xD4, 0x2B, 0x0A00); // NCT6798D
    let mut driver = Nct67xx::probe(Box::new(bus)).unwrap();
    driver.open().unwrap();
    assert_eq!(driver.spec().confidence, Confidence::Unverified);
    let report = driver.report();
    assert!(report.contains("可信度"), "{report}");
    assert!(report.contains("尚未在真机上验证"), "{report}");
    // 对比：真机验证过的那颗要写清是哪台机器
    let bus = banked_machine(0xD8, 0x06, 0x0A00);
    let verified = Nct67xx::probe(Box::new(bus)).unwrap();
    assert!(verified.report().contains("B850-G"), "{}", verified.report());
}
