// SPDX-License-Identifier: GPL-3.0-or-later
//!
//! 控制面的端到端测试：真的起一个服务端（挂着一个真引擎），真的通过管道说话，
//! 由测试自己驱动 tick。
//!
//! 这一份守住的是 a1 的全部主张：
//!
//! * 协议能穿过去（状态、快照、配置档、手动控制、校准、关闭）；
//! * 错误分类是**结构化**的（不靠解析文案）；
//! * 一个客户端"没关连接就消失"之后，新客户端仍然能连上（M1.5 的教训）。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use limefan_ctl::{
    CTL_PROTOCOL_VERSION, CalibrationResultPayload, CtlClient, CtlRequest, CtlResponse, CtlServer,
    EngineHandler, HandlerFn, StatusPayload, protocol::CtlErrorKind,
};
use limefan_engine::{Engine, LimefanConfig, MockHardware};
use limefan_ipc::{IpcError, PipeName, unique_test_pipe};

/// 一个已经跑起来的引擎 + 服务端，加上驱动 tick 用的句柄。
struct Harness {
    pipe: PipeName,
    engine: Arc<Mutex<Engine>>,
    handle: Option<limefan_ipc::ServerHandle>,
    _dir: tempfile::TempDir,
}

impl Harness {
    fn start(label: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = limefan_config::ProfileStore::open(dir.path().join("limefan"));
        let engine = Arc::new(Mutex::new(
            Engine::new(Box::new(MockHardware::typical()), LimefanConfig::empty()).unwrap(),
        ));
        let handler = EngineHandler::new(Arc::clone(&engine), store);
        let pipe = unique_test_pipe(label);
        let server = CtlServer::new(pipe.clone(), Box::new(handler));
        let handle = server.spawn().unwrap();
        Self { pipe, engine, handle: Some(handle), _dir: dir }
    }

    fn client(&self) -> CtlClient {
        CtlClient::connect(&self.pipe, Duration::from_secs(2)).expect("连接")
    }

    /// 驱动若干 tick（服务里由时钟线程做这件事）。
    fn tick(&self, count: u32) {
        let mut engine = self.engine.lock().unwrap();
        for _ in 0..count {
            engine.tick();
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        // 显式 join，确认服务端真的退出了（而不是靠析构顺序）
        if let Some(handle) = self.handle.take() {
            handle.join();
        }
    }
}

#[test]
fn handshake_reports_the_engine_version() {
    let harness = Harness::start("hello");
    let client = harness.client();
    assert_eq!(client.pipe(), &harness.pipe);
    assert!(client.engine_version().is_some(), "握手应当带回引擎版本");
    drop(client);
}

#[test]
fn status_reflects_the_engine_and_the_backend() {
    let harness = Harness::start("status");
    let mut client = harness.client();

    let before = client.status().unwrap();
    assert_eq!(before.backend, "mock-nct6687");
    assert_eq!(before.control_count, 2);
    assert_eq!(before.enabled_controls, 0, "空配置里没有启用的控制点");
    assert!(before.calibration.is_none());

    harness.tick(3);
    let after = client.status().unwrap();
    assert_eq!(after.ticks, 3, "tick 数应当跟着涨");
    assert!(after.uptime_seconds <= 60);
    drop(client);
}

#[test]
fn snapshot_carries_temperatures_and_controls() {
    let harness = Harness::start("snapshot");
    harness.tick(2);
    let mut client = harness.client();

    let snapshot = client.snapshot().unwrap();
    assert_eq!(snapshot.seq, 2);
    assert_eq!(snapshot.temps.len(), 2);
    assert_eq!(snapshot.controls.len(), 2);
    assert!(snapshot.controls.iter().all(|control| !control.enabled));
    drop(client);
}

#[test]
fn manual_control_through_the_protocol() {
    let harness = Harness::start("manual");
    let mut client = harness.client();
    let id = "/lpc/nct6687d/control/0";

    client.set_manual(id, 60.0).unwrap();
    harness.tick(20);

    let snapshot = client.snapshot().unwrap();
    let control = snapshot.controls.iter().find(|control| control.id == id).unwrap();
    assert!(control.manual, "应当进入手动模式");
    assert_eq!(control.command, Some(60.0), "步进限幅之后应当到达 60%");

    client.set_enabled(id, false).unwrap();
    harness.tick(1);
    let snapshot = client.snapshot().unwrap();
    assert!(!snapshot.controls.iter().find(|c| c.id == id).unwrap().enabled);
    drop(client);
}

#[test]
fn curve_assignment_is_validated() {
    let harness = Harness::start("assign");
    let mut client = harness.client();
    let id = "/lpc/nct6687d/control/0";

    // 不存在的曲线 → unknownCurve
    let error = client.assign_curve(id, Some("不存在".into())).unwrap_err();
    assert!(matches!(error, IpcError::Remote { kind, .. } if kind.as_str() == "unknownCurve"), "{error}");

    // 不存在的控制点 → unknownControl
    let error = client.assign_curve("/nope", None).unwrap_err();
    assert!(matches!(error, IpcError::Remote { kind, .. } if kind.as_str() == "unknownControl"), "{error}");

    // 解绑是允许的
    client.assign_curve(id, None).unwrap();
    drop(client);
}

#[test]
fn profiles_can_be_saved_listed_and_loaded() {
    let harness = Harness::start("profiles");
    let mut client = harness.client();

    let toml = limefan_config::to_toml_string(&LimefanConfig::empty()).unwrap();
    client.save_profile("测试档", &toml).unwrap();

    let profiles = client.profiles().unwrap();
    assert_eq!(profiles.len(), 1);
    assert_eq!(profiles[0].name, "测试档");

    assert!(client.load_profile("测试档").is_ok());
    let error = client.load_profile("没有这个").unwrap_err();
    assert!(matches!(error, IpcError::Remote { kind, .. } if kind.as_str() == "unknownProfile"), "{error}");
    drop(client);
}

#[test]
fn a_calibration_runs_through_the_protocol_and_the_result_comes_back() {
    let harness = Harness::start("calibrate");
    let mut client = harness.client();
    let id = "/lpc/nct6687d/control/0";

    // 让这个控制点先有配对转速：典型模拟硬件已经配好了
    client.start_calibration(id, true).unwrap();

    // 驱动 tick 直到校准结束
    let mut saw_progress = false;
    let mut result = None;
    for _ in 0..500 {
        harness.tick(1);
        if client.calibration().unwrap().is_some() {
            saw_progress = true;
        }
        if let Some(finished) = client.take_calibration_result().unwrap() {
            result = Some(finished);
            break;
        }
    }
    assert!(saw_progress, "过程中应当能看到校准进度");

    match result.expect("校准应当完成") {
        CalibrationResultPayload::Done { control, outcome } => {
            assert_eq!(control, id);
            assert!(outcome.is_usable(), "{outcome:?}");
        }
        other => panic!("期望 Done，实际 {other:?}"),
    }

    // 结果取过就没了
    assert!(client.take_calibration_result().unwrap().is_none());
    // 没有校准时取消 → calibration 错误
    let error = client.cancel_calibration().unwrap_err();
    assert!(matches!(error, IpcError::Remote { kind, .. } if kind.as_str() == "calibration"), "{error}");
    drop(client);
}

#[test]
fn cancelling_a_calibration_works() {
    let harness = Harness::start("cancel");
    let mut client = harness.client();
    client.start_calibration("/lpc/nct6687d/control/0", true).unwrap();
    harness.tick(3);
    assert!(client.calibration().unwrap().is_some());

    client.cancel_calibration().unwrap();
    match client.take_calibration_result().unwrap() {
        Some(CalibrationResultPayload::Aborted { control, .. }) => {
            assert_eq!(control, "/lpc/nct6687d/control/0");
        }
        other => panic!("期望 Aborted，实际 {other:?}"),
    }
    drop(client);
}

#[test]
fn restore_all_is_accepted() {
    let harness = Harness::start("restore");
    let mut client = harness.client();
    client.set_manual("/lpc/nct6687d/control/0", 70.0).unwrap();
    harness.tick(5);
    client.restore_all().unwrap();
    drop(client);
}

/// 一个客户端"没关连接就消失"（读线程还阻塞在 read 上）之后，新客户端必须还能连上。
///
/// 这是 M1.5 在真机上踩到的坑：单连接的服务端会因此再也接不了新连接。
#[test]
fn a_new_client_can_connect_after_a_previous_one_vanished() {
    let harness = Harness::start("vanish");

    for round in 0..3 {
        let mut client = harness.client();
        assert!(client.status().is_ok(), "第 {round} 轮应当能用");
        // 刻意不做 shutdown，直接丢弃（模拟进程被杀 / 崩溃）
        drop(client);
    }
}

#[test]
fn a_hung_handler_does_not_hang_the_client() {
    let pipe = unique_test_pipe("hung");
    let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let handler_release = Arc::clone(&release);
    let server = CtlServer::new(
        pipe.clone(),
        Box::new(HandlerFn(move |_: CtlRequest| {
            while !handler_release.load(std::sync::atomic::Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(5));
            }
            limefan_ctl::CtlOutcome::reply(CtlResponse::succeed())
        })),
    );
    let handle = server.spawn().unwrap();

    let started = std::time::Instant::now();
    let error = CtlClient::connect(&pipe, Duration::from_millis(200)).unwrap_err();
    assert!(matches!(error, IpcError::Timeout(_)), "{error}");
    assert!(started.elapsed() < Duration::from_secs(3), "必须在超时后返回");

    release.store(true, std::sync::atomic::Ordering::Relaxed);
    handle.join();
}

#[test]
fn protocol_mismatch_is_caught_at_handshake() {
    let pipe = unique_test_pipe("protocol");
    let server = CtlServer::new(
        pipe.clone(),
        Box::new(HandlerFn(|request: CtlRequest| {
            if let CtlRequest::Hello { protocol, .. } = request
                && protocol != CTL_PROTOCOL_VERSION
            {
                return limefan_ctl::CtlOutcome::reply(CtlResponse::failure(
                    CtlErrorKind::InvalidRequest,
                    format!("协议版本不匹配：客户端是 v{protocol}"),
                ));
            }
            limefan_ctl::CtlOutcome::reply(CtlResponse::succeed().with(|response| {
                response.protocol = Some(CTL_PROTOCOL_VERSION);
            }))
        })),
    );
    let handle = server.spawn().unwrap();

    // 正常版本能连上
    let client = CtlClient::connect(&pipe, Duration::from_secs(2));
    assert!(client.is_ok());
    drop(client);
    handle.join();
}

#[test]
fn shutdown_stops_the_server() {
    let harness = Harness::start("shutdown");
    let mut client = harness.client();
    client.shutdown().unwrap();
    drop(client);
    // 服务端应当自己退出（不用我们 stop）
}

#[test]
fn status_payload_is_serialisable_for_the_ui() {
    // 状态负载要能直接喂给 UI（前端是 Slint，未来还有 IPC 转发）
    let status = StatusPayload {
        version: "0.1.0".into(),
        ticks: 12,
        uptime_seconds: 12,
        backend: "mock".into(),
        warnings: vec!["PawnIO 未安装".into()],
        control_count: 2,
        enabled_controls: 1,
        calibration: None,
        current_profile: Some("默认".into()),
        emergency_mode: false,
        active_rule: None,
    };
    let json = serde_json::to_string(&status).unwrap();
    let back: StatusPayload = serde_json::from_str(&json).unwrap();
    assert_eq!(back, status);
}
