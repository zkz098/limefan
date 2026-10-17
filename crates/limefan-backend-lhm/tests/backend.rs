// SPDX-License-Identifier: GPL-3.0-or-later
//!
//! LHM 后端的端到端测试：真的起一个 sidecar（假的，`FakeSidecar`），
//! 真的通过管道说话，断言 [`Hardware`] 给出的东西符合引擎的期望。
//!
//! 真实的 C# sidecar 必须满足同一份契约——这也正是这一层被拆成
//! 「sidecar 忠实镜像 LHM」+「Rust 侧做全部语义判断」的原因：
//! 契约可以在 Linux 上被测穿，C# 那边只需要照抄行为。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use limefan_backend_lhm::LhmHardware;
use limefan_core::SensorKind;
use limefan_engine::hardware::{Hardware as _, HwError};
use limefan_ipc::{
    FakeSidecar, PipeName, Request, Response, SidecarHandle, SidecarHandler, SidecarServer, unique_test_pipe,
};

/// 把 `FakeSidecar` 放进 `Arc<Mutex<_>>`，这样测试还能反查它收到了什么、状态变成什么。
#[derive(Debug, Clone)]
struct Shared(Arc<Mutex<FakeSidecar>>);

impl SidecarHandler for Shared {
    fn handle(&mut self, request: Request) -> Response {
        SidecarHandler::handle(&mut *self.0.lock().unwrap(), request)
    }
}

struct Harness {
    hardware: LhmHardware,
    handle: Option<SidecarHandle>,
    pipe: PipeName,
    shared: Arc<Mutex<FakeSidecar>>,
}

impl Harness {
    fn start(sidecar: FakeSidecar, label: &str) -> Self {
        let shared = Arc::new(Mutex::new(sidecar));
        let pipe = unique_test_pipe(label);
        let server = SidecarServer::new(pipe.clone(), Box::new(Shared(Arc::clone(&shared))));
        let handle = server.spawn().unwrap();
        let mut hardware = LhmHardware::new(pipe.clone());
        hardware.open().unwrap();
        Self { hardware, handle: Some(handle), pipe, shared }
    }

    fn typical(label: &str) -> Self {
        Self::start(FakeSidecar::with_typical_hardware(), label)
    }

    fn sidecar(&self) -> std::sync::MutexGuard<'_, FakeSidecar> {
        self.shared.lock().unwrap()
    }

    /// 杀掉 sidecar 并回收它的线程。
    fn kill_sidecar(&mut self) -> PipeName {
        if let Some(handle) = self.handle.take() {
            handle.join();
        }
        self.pipe.clone()
    }
}

#[test]
fn open_builds_an_inventory_the_engine_can_use() {
    let harness = Harness::typical("open");
    let sensors = harness.hardware.sensors();
    let controls = harness.hardware.controls();

    let temps: Vec<&str> = sensors
        .iter()
        .filter(|sensor| sensor.kind == SensorKind::Temperature)
        .map(|sensor| sensor.id.as_str())
        .collect();
    let rpms: Vec<&str> = sensors
        .iter()
        .filter(|sensor| sensor.kind == SensorKind::Rpm)
        .map(|sensor| sensor.id.as_str())
        .collect();
    assert_eq!(temps, vec!["/amdcpu/0/temperature/0", "/lpc/nct6687d/temperature/0"]);
    assert_eq!(rpms, vec!["/lpc/nct6687d/fan/0", "/lpc/nct6687d/fan/1"]);

    assert_eq!(controls.len(), 2);
    assert_eq!(controls[0].id, "/lpc/nct6687d/control/0");
    assert_eq!(controls[0].paired_rpm.as_deref(), Some("/lpc/nct6687d/fan/0"));
    assert_eq!(controls[1].paired_rpm.as_deref(), Some("/lpc/nct6687d/fan/1"));
    assert!(controls.iter().all(|control| control.supports_restore));
}

#[test]
fn control_sensors_are_not_listed_as_read_only_sensors() {
    let harness = Harness::typical("no-control-sensors");
    assert!(
        !harness.hardware.sensors().iter().any(|sensor| sensor.kind == SensorKind::Control),
        "控制点应当只出现在 controls() 里，否则 UI 与配置校验会看到重复条目"
    );
}

#[test]
fn refresh_returns_every_inventory_id() {
    let mut harness = Harness::typical("refresh");
    let snapshot = harness.hardware.refresh().unwrap();

    assert_eq!(snapshot.temps.len(), 2);
    assert_eq!(snapshot.rpms.len(), 2);
    assert_eq!(snapshot.controls.len(), 2);
    assert_eq!(snapshot.temps["/amdcpu/0/temperature/0"], Some(45.0));
    assert_eq!(snapshot.rpms["/lpc/nct6687d/fan/0"], Some(900.0));
}

#[test]
fn an_unreadable_sensor_becomes_none_not_zero() {
    let mut harness = Harness::typical("unreadable");
    harness.sidecar().set_temperature("/lpc/nct6687d/temperature/0", None);
    let snapshot = harness.hardware.refresh().unwrap();
    assert_eq!(snapshot.temps["/lpc/nct6687d/temperature/0"], None);
    assert!(
        snapshot.temps.contains_key("/lpc/nct6687d/temperature/0"),
        "传感器仍然存在，只是这一 tick 读不到 —— 引擎要靠这个区分两种缺失"
    );
}

#[test]
fn a_sensor_that_vanishes_from_the_inventory_still_shows_up_as_none() {
    let mut harness = Harness::typical("vanished");
    harness.sidecar().remove_sensor("/lpc/nct6687d/temperature/0");
    // 注意：清单是 open 时缓存的，所以这里仍然按老清单补键
    let snapshot = harness.hardware.refresh().unwrap();
    assert_eq!(snapshot.temps["/lpc/nct6687d/temperature/0"], None);
}

#[test]
fn writing_a_duty_moves_the_fan() {
    let mut harness = Harness::typical("write");
    harness.hardware.set_percent(&"/lpc/nct6687d/control/0".to_string(), 50.0, false).unwrap();
    let snapshot = harness.hardware.refresh().unwrap();
    assert_eq!(snapshot.controls["/lpc/nct6687d/control/0"], Some(50.0));
    assert_eq!(snapshot.rpms["/lpc/nct6687d/fan/0"], Some(1550.0));
}

#[test]
fn force_flag_reaches_the_sidecar() {
    let mut harness = Harness::typical("force-through");
    let id = "/lpc/nct6687d/control/0".to_string();
    harness.hardware.set_percent(&id, 50.0, false).unwrap();
    harness.hardware.set_percent(&id, 50.0, false).unwrap();
    harness.hardware.set_percent(&id, 50.0, true).unwrap();
    assert_eq!(harness.sidecar().effective_writes(), 2, "只有值变化或带 force 的那一次才算真实写入");
}

#[test]
fn duty_is_clamped_before_it_leaves_the_process() {
    let mut harness = Harness::typical("clamp");
    let id = "/lpc/nct6687d/control/0".to_string();
    harness.hardware.set_percent(&id, 250.0, false).unwrap();
    assert_eq!(harness.sidecar().duty(&id), Some(100.0));

    harness.hardware.set_percent(&id, -50.0, false).unwrap();
    assert_eq!(harness.sidecar().duty(&id), Some(0.0));
}

#[test]
fn nan_duty_is_rejected_locally() {
    let mut harness = Harness::typical("nan");
    let error =
        harness.hardware.set_percent(&"/lpc/nct6687d/control/0".to_string(), f32::NAN, false).unwrap_err();
    assert!(matches!(error, HwError::Unsupported(_)), "{error}");
}

#[test]
fn unknown_sensor_is_an_unknown_sensor_error() {
    let mut harness = Harness::typical("unknown");
    let error = harness.hardware.set_percent(&"/does/not/exist".to_string(), 50.0, false).unwrap_err();
    assert!(matches!(error, HwError::UnknownSensor(_)), "{error}");
}

#[test]
fn writing_a_temperature_sensor_is_a_backend_error() {
    let mut harness = Harness::typical("unsupported");
    let error =
        harness.hardware.set_percent(&"/amdcpu/0/temperature/0".to_string(), 50.0, false).unwrap_err();
    assert!(matches!(error, HwError::Backend(_)), "{error}");
}

#[test]
fn restore_hands_control_back_instead_of_writing_zero() {
    let mut harness = Harness::typical("restore");
    let id = "/lpc/nct6687d/control/0".to_string();
    harness.hardware.set_percent(&id, 40.0, false).unwrap();
    harness.hardware.restore_default(&id).unwrap();
    let snapshot = harness.hardware.refresh().unwrap();
    assert_eq!(snapshot.controls[&id], None, "交还固件后占空比应当是未知");
    assert_eq!(harness.sidecar().duty(&id), None, "写 0% 是「停转」，交还控制权是另一回事，不能混");
}

#[test]
fn open_fails_with_a_readable_message_when_no_sidecar_is_running() {
    let pipe = unique_test_pipe("absent");
    let mut hardware = LhmHardware::new(pipe);
    let error = hardware.open().unwrap_err();
    assert!(error.to_string().contains("无法连接"), "{error}");
}

#[test]
fn refresh_before_open_is_not_open() {
    let mut hardware = LhmHardware::new(unique_test_pipe("not-open"));
    assert_eq!(hardware.refresh().unwrap_err(), HwError::NotOpen);
    assert_eq!(hardware.set_percent(&"/a".to_string(), 10.0, false).unwrap_err(), HwError::NotOpen);
}

#[test]
fn a_dead_sidecar_is_reported_and_a_restarted_one_is_picked_up() {
    let mut harness = Harness::typical("restart");
    let pipe = harness.kill_sidecar();

    let error = harness.hardware.refresh().unwrap_err();
    assert!(matches!(error, HwError::Backend(_)), "{error}");
    assert!(harness.hardware.failures() >= 1);

    // 重启同一个管道名：下一次 refresh 应当自己重连并把失败计数清零
    let server = SidecarServer::new(pipe.clone(), Box::new(FakeSidecar::with_typical_hardware()));
    let handle = server.spawn().unwrap();
    let snapshot = harness.hardware.refresh().unwrap();
    assert_eq!(snapshot.temps["/amdcpu/0/temperature/0"], Some(45.0));
    assert_eq!(harness.hardware.failures(), 0);
    handle.join();
}

#[test]
fn report_summarises_the_inventory_without_a_round_trip() {
    let harness = Harness::typical("report");
    let report = harness.hardware.report();
    assert!(report.contains("LHM sidecar"));
    assert!(report.contains("2 个温度源"));
    assert!(report.contains("/lpc/nct6687d/control/0"));
    assert!(report.contains("/lpc/nct6687d/fan/0"), "应当带上配对关系：{report}");
}

#[test]
fn fetch_report_asks_the_sidecar() {
    let mut harness = Harness::typical("fetch-report");
    let report = harness.hardware.fetch_report().unwrap();
    assert!(report.contains("fake sidecar report"));
}

#[test]
fn close_then_reopen_works() {
    let mut harness = Harness::typical("reopen");
    harness.hardware.close();
    assert_eq!(harness.hardware.refresh().unwrap_err(), HwError::NotOpen);
    harness.hardware.open().unwrap();
    assert_eq!(harness.hardware.refresh().unwrap().temps.len(), 2);
}

#[test]
fn open_is_idempotent() {
    let mut harness = Harness::typical("idempotent");
    harness.hardware.open().unwrap();
    harness.hardware.open().unwrap();
    assert_eq!(harness.hardware.controls().len(), 2);
}

#[test]
fn driver_name_is_surfaced() {
    let harness = Harness::typical("driver");
    assert!(harness.hardware.driver().unwrap().starts_with("FakeLhm"));
    assert_eq!(harness.hardware.name(), "LibreHardwareMonitor (sidecar)");
}

#[test]
fn read_only_control_sensors_are_excluded_from_the_controls_list() {
    let mut sidecar = FakeSidecar::with_typical_hardware();
    sidecar.add_read_only_control("/lpc/nct6687d/control/9", "Locked", "Nuvoton NCT6687D");
    let harness = Harness::start(sidecar, "read-only-control");
    assert_eq!(harness.hardware.controls().len(), 2, "只读的 Control 传感器不算控制点");
}

#[test]
fn inventory_change_is_flagged_after_a_reconnect() {
    let mut harness = Harness::typical("inventory-change");
    let pipe = harness.kill_sidecar();

    // 换了一块硬件：少一个风扇、少一个温度源
    let mut replacement = FakeSidecar::new();
    replacement.add_temperature("/amdcpu/0/temperature/0", "Core", "AMD Ryzen 7", 50.0);
    replacement.add_control("/lpc/nct6687d/control/0", "CPU Fan", "Nuvoton NCT6687D", None, 900.0, 2200.0);
    let server = SidecarServer::new(pipe.clone(), Box::new(replacement));
    let handle = server.spawn().unwrap();

    let _ = harness.hardware.refresh();
    assert!(
        harness.hardware.take_inventory_change(),
        "清单变了必须能被上层看到，否则 UI 会一直显示已经不存在的传感器"
    );
    assert!(!harness.hardware.take_inventory_change(), "标志读过就该清掉");
    handle.join();
}

#[test]
fn a_hung_sidecar_is_given_up_on_instead_of_stalling_forever() {
    // sidecar 每次请求都慢 300ms，而客户端超时是 120ms
    let mut hardware = LhmHardware::with_timeout(unique_test_pipe("slow"), Duration::from_millis(120));
    let pipe = hardware.pipe().clone();
    let server = SidecarServer::new(
        pipe,
        Box::new(limefan_ipc::FuncHandler(|_: Request| {
            std::thread::sleep(Duration::from_millis(300));
            Response::ok()
        })),
    );
    let handle = server.spawn().unwrap();

    let started = std::time::Instant::now();
    let error = hardware.open().unwrap_err();
    // 报什么不重要（可能是"无法连接"也可能是"没有响应"），重要的是**放弃**了：
    // 引擎把 `HwError::Backend` 当成"本 tick 采样失败"，连续 5 次就摘掉这个后端。
    assert!(matches!(error, HwError::Backend(_)), "{error}");
    assert!(started.elapsed() < Duration::from_secs(15), "必须在有限时间内放弃");
    handle.join();
}
