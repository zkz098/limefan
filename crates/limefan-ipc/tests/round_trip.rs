// SPDX-License-Identifier: GPL-3.0-or-later
//!
//! 端到端测试：真的起一个 sidecar 服务端在后台线程上，真的通过管道说话。
//!
//! 这些用例覆盖的是**协议契约**——C# sidecar 必须逐条满足它们，
//! 所以这一份文件同时也是 `lhm-sidecar/README.md` 里那份契约的可执行版本。

use std::time::Duration;

use limefan_ipc::{
    ErrorKind, FakeSidecar, IpcError, PipeName, Request, Response, SidecarClient, SidecarServer,
    unique_test_pipe,
};

fn start(sidecar: FakeSidecar, label: &str) -> (PipeName, limefan_ipc::SidecarHandle) {
    let pipe = unique_test_pipe(label);
    let server = SidecarServer::new(pipe.clone(), Box::new(sidecar));
    let handle = server.spawn().expect("spawn sidecar server");
    (pipe, handle)
}

/// 把 `FakeSidecar` 放进 `Arc<Mutex<_>>`，这样测试在跑完之后还能读它的请求记录。
#[derive(Debug, Clone)]
struct SharedSidecar(std::sync::Arc<std::sync::Mutex<FakeSidecar>>);

impl limefan_ipc::SidecarHandler for SharedSidecar {
    fn handle(&mut self, request: Request) -> limefan_ipc::Response {
        limefan_ipc::SidecarHandler::handle(&mut *self.0.lock().unwrap(), request)
    }
}

fn start_shared(
    sidecar: FakeSidecar,
    label: &str,
) -> (PipeName, std::sync::Arc<std::sync::Mutex<FakeSidecar>>, limefan_ipc::SidecarHandle) {
    let shared = std::sync::Arc::new(std::sync::Mutex::new(sidecar));
    let pipe = unique_test_pipe(label);
    let server = SidecarServer::new(pipe.clone(), Box::new(SharedSidecar(std::sync::Arc::clone(&shared))));
    let handle = server.spawn().expect("spawn sidecar server");
    (pipe, shared, handle)
}

fn connect(pipe: &PipeName) -> SidecarClient {
    SidecarClient::connect(pipe, Duration::from_secs(2)).expect("connect")
}

#[test]
fn handshake_reports_protocol_and_driver() {
    let (pipe, handle) = start(FakeSidecar::with_typical_hardware(), "hello");
    let client = connect(&pipe);
    assert_eq!(client.pipe(), &pipe);
    assert!(client.driver().unwrap().starts_with("FakeLhm"));
    drop(client);
    handle.join();
}

/// 握手时的提示必须能传到客户端。
///
/// 这是把 LHM 的**静默失败**（主板传感器一个都没有、没有任何错误）变成
/// 用户能照做的一句话的唯一通道。
#[test]
fn handshake_warnings_reach_the_client() {
    let mut sidecar = FakeSidecar::with_typical_hardware();
    sidecar.set_warnings(vec!["PawnIO 未安装：主板与 CPU 的寄存器访问都不可用。".into()]);
    let (pipe, handle) = start(sidecar, "warnings");

    let client = connect(&pipe);
    assert_eq!(client.warnings().len(), 1);
    assert!(client.warnings()[0].contains("PawnIO"));
    drop(client);
    handle.join();
}

#[test]
fn list_returns_every_sensor_with_its_lhm_identifier() {
    let (pipe, handle) = start(FakeSidecar::with_typical_hardware(), "list");
    let mut client = connect(&pipe);
    let sensors = client.list().unwrap();

    assert_eq!(sensors.len(), 6, "2 温度 + 2 转速 + 2 控制");
    let cpu_temp = sensors.iter().find(|s| s.id == "/amdcpu/0/temperature/0").unwrap();
    assert!(cpu_temp.is_temperature());
    assert_eq!(cpu_temp.name, "Core (Tctl/Tdie)");
    assert_eq!(cpu_temp.hardware, "AMD Ryzen 7");
    assert!(!cpu_temp.controllable);

    let control = sensors.iter().find(|s| s.id == "/lpc/nct6687d/control/0").unwrap();
    assert!(control.is_writable_control());
    assert_eq!(control.kind, "Control");
    drop(client);
    handle.join();
}

#[test]
fn snapshot_carries_temps_rpms_and_duties() {
    let (pipe, handle) = start(FakeSidecar::with_typical_hardware(), "snapshot");
    let mut client = connect(&pipe);
    let payload = client.snapshot().unwrap();

    assert_eq!(payload.temps["/amdcpu/0/temperature/0"], Some(45.0));
    assert_eq!(payload.temps["/lpc/nct6687d/temperature/0"], Some(35.0));
    assert_eq!(payload.rpms["/lpc/nct6687d/fan/0"], Some(900.0));
    assert_eq!(payload.duties["/lpc/nct6687d/control/0"], Some(0.0));
    drop(client);
    handle.join();
}

#[test]
fn unreadable_sensor_comes_back_as_null_not_zero() {
    let mut sidecar = FakeSidecar::with_typical_hardware();
    sidecar.set_temperature("/lpc/nct6687d/temperature/0", None);
    let (pipe, handle) = start(sidecar, "null");

    let mut client = connect(&pipe);
    let payload = client.snapshot().unwrap();
    assert_eq!(payload.temps["/lpc/nct6687d/temperature/0"], None);
    assert_eq!(
        payload.temps["/lpc/nct6687d/temperature/0"], None,
        "0 °C 是合法读数，读不到必须是 null —— 曲线靠这个区分"
    );
    drop(client);
    handle.join();
}

#[test]
fn writing_a_duty_moves_the_paired_fan() {
    let (pipe, handle) = start(FakeSidecar::with_typical_hardware(), "write");
    let mut client = connect(&pipe);

    client.set_percent("/lpc/nct6687d/control/0", 50.0, false).unwrap();
    let payload = client.snapshot().unwrap();
    assert_eq!(payload.duties["/lpc/nct6687d/control/0"], Some(50.0));
    assert_eq!(payload.rpms["/lpc/nct6687d/fan/0"], Some(1550.0));
    drop(client);
    handle.join();
}

#[test]
fn force_flag_survives_the_wire_and_controls_real_writes() {
    let (pipe, shared, handle) = start_shared(FakeSidecar::with_typical_hardware(), "force");
    let mut client = connect(&pipe);

    client.set_percent("/lpc/nct6687d/control/0", 50.0, false).unwrap();
    client.set_percent("/lpc/nct6687d/control/0", 50.0, false).unwrap();
    client.set_percent("/lpc/nct6687d/control/0", 50.0, true).unwrap();
    drop(client);

    let sidecar = shared.lock().unwrap();
    let sets: Vec<bool> = sidecar
        .requests()
        .iter()
        .filter_map(|request| match request {
            Request::Set { force, percent, .. } if (*percent - 50.0).abs() < f32::EPSILON => Some(*force),
            _ => None,
        })
        .collect();
    assert_eq!(sets, vec![false, false, true], "force 标志必须原样送到另一端");
    // 值没变时只有带 force 的那一次产生了真实写入
    assert_eq!(sidecar.effective_writes(), 2);
    drop(sidecar);
    handle.join();
}

#[test]
fn restore_marks_the_duty_as_unknown() {
    let (pipe, handle) = start(FakeSidecar::with_typical_hardware(), "restore");
    let mut client = connect(&pipe);
    client.set_percent("/lpc/nct6687d/control/0", 40.0, false).unwrap();
    client.restore_default("/lpc/nct6687d/control/0").unwrap();
    let payload = client.snapshot().unwrap();
    assert_eq!(payload.duties["/lpc/nct6687d/control/0"], None);
    drop(client);
    handle.join();
}

#[test]
fn report_is_forwarded() {
    let (pipe, handle) = start(FakeSidecar::with_typical_hardware(), "report");
    let mut client = connect(&pipe);
    assert!(client.report().unwrap().contains("NCT6687D"));
    drop(client);
    handle.join();
}

#[test]
fn remote_failures_surface_as_typed_errors() {
    let (pipe, shared, handle) = start_shared(FakeSidecar::with_typical_hardware(), "remote-error");
    let mut client = connect(&pipe);
    // 握手之后再注入失败，这样测的是"业务请求失败"而不是"连不上"
    shared.lock().unwrap().fail_next(ErrorKind::Driver, "驱动掉线了");

    let error = client.snapshot().unwrap_err();
    match error {
        IpcError::Remote { kind, message } => {
            assert_eq!(kind, ErrorKind::Driver);
            assert_eq!(message, "驱动掉线了");
        }
        other => panic!("期望 Remote，实际 {other:?}"),
    }
    // 失败之后连接仍然可用
    assert!(client.snapshot().is_ok());
    drop(client);
    handle.join();
}

#[test]
fn unknown_sensor_from_the_sidecar_is_typed() {
    let (pipe, handle) = start(FakeSidecar::with_typical_hardware(), "unknown");
    let mut client = connect(&pipe);
    let error = client.set_percent("/does/not/exist", 50.0, false).unwrap_err();
    assert!(matches!(error, IpcError::Remote { kind: ErrorKind::UnknownSensor, .. }), "{error}");
    drop(client);
    handle.join();
}

#[test]
fn protocol_mismatch_is_caught_at_handshake() {
    let mut sidecar = FakeSidecar::with_typical_hardware();
    sidecar.override_protocol(limefan_ipc::PROTOCOL_VERSION + 1);
    let (pipe, handle) = start(sidecar, "protocol");

    let error = SidecarClient::connect(&pipe, Duration::from_secs(2)).unwrap_err();
    match error {
        IpcError::ProtocolMismatch { theirs, ours } => {
            assert_eq!(theirs, limefan_ipc::PROTOCOL_VERSION + 1);
            assert_eq!(ours, limefan_ipc::PROTOCOL_VERSION);
        }
        other => panic!("期望 ProtocolMismatch，实际 {other:?}"),
    }
    handle.join();
}

#[test]
fn requests_are_recorded_in_order() {
    let (pipe, shared, handle) = start_shared(FakeSidecar::with_typical_hardware(), "record");
    let mut client = connect(&pipe);

    client.list().unwrap();
    client.set_percent("/lpc/nct6687d/control/1", 25.0, false).unwrap();
    client.snapshot().unwrap();
    client.restore_default("/lpc/nct6687d/control/1").unwrap();
    drop(client);

    let ops: Vec<&str> = shared.lock().unwrap().requests().iter().map(limefan_ipc::Request::op).collect();
    assert_eq!(ops, vec!["hello", "list", "set", "snapshot", "restore"]);
    handle.join();
}

#[test]
fn server_can_be_restarted_and_the_client_reconnects() {
    let pipe = unique_test_pipe("restart");

    {
        let server = SidecarServer::new(pipe.clone(), Box::new(FakeSidecar::with_typical_hardware()));
        let handle = server.spawn().unwrap();
        let mut client = connect(&pipe);
        assert_eq!(client.list().unwrap().len(), 6);
        drop(client);
        handle.join();
    }

    // sidecar 重启后，同一个管道名应当能再次连上
    let server = SidecarServer::new(pipe.clone(), Box::new(FakeSidecar::with_typical_hardware()));
    let handle = server.spawn().unwrap();
    let mut client =
        limefan_ipc::connect_with_retry(&pipe, Duration::from_secs(1), 20, Duration::from_millis(25))
            .expect("reconnect");
    assert_eq!(client.list().unwrap().len(), 6);
    drop(client);
    handle.join();
}

#[test]
fn shutdown_request_stops_the_server() {
    let (pipe, handle) = start(FakeSidecar::with_typical_hardware(), "shutdown");
    let mut client = connect(&pipe);
    client.shutdown().unwrap();
    drop(client);
    // 服务端应当自己退出（不用我们 stop）
    handle.join();
}

/// 回归测试：**超时必须由客户端自己实现，不能依赖 socket 的读超时**。
///
/// Windows 命名管道上 `set_recv_timeout` / `set_send_timeout` 直接是
/// `Unsupported`（错误信息："named pipes do not support I/O timeouts"）。
/// 最初的实现就是那样写的 —— 在 Linux 的 unix socket 上全绿，到真机上第一句话就崩。
///
/// 所以判据是「卡住的服务端让调用方在超时后返回」，而不是「设置超时成功」。
/// 这个用例在 Linux 上无法区分两种实现，但它的存在是为了让后来者别改回去。
#[test]
fn timeout_comes_from_the_client_not_from_the_socket() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let release = Arc::new(AtomicBool::new(false));
    let handler_release = Arc::clone(&release);
    let pipe = unique_test_pipe("client-side-timeout");
    let server = SidecarServer::new(
        pipe.clone(),
        Box::new(limefan_ipc::FuncHandler(move |_: Request| {
            while !handler_release.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(5));
            }
            Response::ok()
        })),
    );
    let handle = server.spawn().unwrap();

    // 用很短的超时连接：握手会超时，而且必须在有限时间内返回
    let started = std::time::Instant::now();
    let error = SidecarClient::connect(&pipe, Duration::from_millis(150)).unwrap_err();
    assert!(matches!(error, IpcError::Timeout(_)), "{error}");
    assert!(started.elapsed() < Duration::from_secs(3), "必须在超时后返回");

    release.store(true, Ordering::Relaxed);
    handle.join();
}

#[test]
fn a_poisoned_client_reports_a_transient_error_instead_of_mispairing_responses() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    // 先正常握手，然后让服务端在收到 snapshot 时卡住。
    let stall = Arc::new(AtomicBool::new(false));
    let handler_stall = Arc::clone(&stall);
    let pipe = unique_test_pipe("poison");
    let server = SidecarServer::new(
        pipe.clone(),
        Box::new(limefan_ipc::FuncHandler(move |request: Request| {
            if handler_stall.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(400));
            }
            match request {
                Request::List => Response { ok: true, sensors: Some(Vec::new()), ..Default::default() },
                _ => Response::ok(),
            }
        })),
    );
    let handle = server.spawn().unwrap();

    // 握手用宽松超时（服务端 accept 是轮询的），握手之后再收紧到 100ms 测超时行为。
    let mut client = SidecarClient::connect(&pipe, Duration::from_secs(2)).unwrap();
    client.set_timeout(Duration::from_millis(100));
    stall.store(true, Ordering::Relaxed);

    // 第一次：超时
    let error = client.snapshot().unwrap_err();
    assert!(matches!(error, IpcError::Timeout(_)), "{error}");
    assert!(client.is_poisoned());

    // 第二次：必须报"连接已作废"，而不是拿到上一个请求迟到的响应
    // （那会把"上一次的答案"当成"这一次的答案"，是最难查的一类 bug）
    let error = client.snapshot().unwrap_err();
    assert!(matches!(error, IpcError::Poisoned(_)), "{error}");
    assert!(error.is_transient(), "调用方要靠它决定重连");

    stall.store(false, Ordering::Relaxed);
    drop(client);
    handle.join();
}

#[test]
fn a_hung_sidecar_does_not_hang_the_caller() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    // 一个"永远不回话"的服务端：直到 release 被置位才返回。
    let release = Arc::new(AtomicBool::new(false));
    let handler_release = Arc::clone(&release);
    let pipe = unique_test_pipe("hung");
    let server = SidecarServer::new(
        pipe.clone(),
        Box::new(limefan_ipc::FuncHandler(move |_: Request| {
            while !handler_release.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(5));
            }
            limefan_ipc::Response::ok()
        })),
    );
    let handle = server.spawn().unwrap();

    // 短超时的客户端必须在超时后返回，而不是被 sidecar 拖住。
    let started = std::time::Instant::now();
    let error = SidecarClient::connect(&pipe, Duration::from_millis(200)).unwrap_err();
    assert!(matches!(error, IpcError::Timeout(_)), "{error}");
    assert!(started.elapsed() < Duration::from_secs(5), "必须在超时后返回");

    release.store(true, Ordering::Relaxed);
    handle.join();
}
