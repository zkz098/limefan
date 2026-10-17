// SPDX-License-Identifier: GPL-3.0-or-later
//! 守护进程的端到端测试：真的起一个服务、真的通过管道说话、真的等 tick。
//!
//! 这一份守住 [`limefan_service::daemon`] 声明的三条性质：
//!
//! 1. 退出即交还固件（`Shutdown` 之后所有控制点都是"未激活"）；
//! 2. panic 不带走控制环（panic 之后服务继续 tick，控制权已交还）；
//! 3. 后端恢复要能清掉降级状态（监督者事件 → 引擎状态）。
//!
//! 以及 supervisor 与 `status.warnings` 的接线。

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use limefan_config::ProfileStore;
use limefan_ctl::{CtlClient, CtlServer, EngineHandler, connect_with_retry};
use limefan_engine::{
    Engine, LimefanConfig, MockHardware, demo_config,
    hardware::{ControlInfo, Hardware, HwError, HwSnapshot, SensorInfo},
};
use limefan_ipc::{PipeName, unique_test_pipe};
use limefan_service::{ChildProcess, Logger, RestartPolicy, Service, ServiceOptions, Supervisor};

/// 快速策略：让"死→重启→恢复"在几十毫秒内跑完，而不是等 60 秒。
fn fast_policy() -> RestartPolicy {
    RestartPolicy {
        window: Duration::from_secs(2),
        max_in_window: 3,
        base_backoff: Duration::from_millis(10),
        max_backoff: Duration::from_millis(40),
        healthy_after: Duration::from_millis(50),
    }
}

/// 可控的假子进程。
struct FakeChild {
    alive: Arc<AtomicBool>,
}

impl ChildProcess for FakeChild {
    fn is_alive(&mut self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }
    fn terminate(&mut self) {
        self.alive.store(false, Ordering::Relaxed);
    }
    fn describe(&self) -> String {
        "假 sidecar".into()
    }
}

/// 一个把 `MockHardware` 包起来的后端：
///
/// * 记下每一次 `restore_default`（用来验证"退出即交还固件"）；
/// * 可以在第 N 次 `refresh` 时 panic（用来验证"panic 不带走控制环"）。
#[derive(Debug)]
struct Recorder {
    inner: MockHardware,
    /// 还剩几次 refresh 就 panic（`None` = 永不 panic）。
    refresh_left: Option<u32>,
    restores: Arc<Mutex<Vec<String>>>,
}

impl Recorder {
    fn new(inner: MockHardware, panic_after: Option<u32>, restores: Arc<Mutex<Vec<String>>>) -> Self {
        Self { inner, refresh_left: panic_after, restores }
    }
}

impl Hardware for Recorder {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn open(&mut self) -> Result<(), HwError> {
        self.inner.open()
    }
    fn close(&mut self) {
        self.inner.close();
    }
    fn sensors(&self) -> Vec<SensorInfo> {
        self.inner.sensors()
    }
    fn controls(&self) -> Vec<ControlInfo> {
        self.inner.controls()
    }
    fn refresh(&mut self) -> Result<HwSnapshot, HwError> {
        if let Some(left) = self.refresh_left.as_mut() {
            *left = left.saturating_sub(1);
            if *left == 0 {
                self.refresh_left = None;
                panic!("测试用：后端在 refresh 里 panic");
            }
        }
        self.inner.refresh()
    }
    fn set_percent(&mut self, id: &String, percent: f32, force: bool) -> Result<(), HwError> {
        self.inner.set_percent(id, percent, force)
    }
    fn restore_default(&mut self, id: &String) -> Result<(), HwError> {
        if let Ok(mut log) = self.restores.lock() {
            log.push(id.clone());
        }
        self.inner.restore_default(id)
    }
    fn warnings(&self) -> &[String] {
        self.inner.warnings()
    }
    fn report(&self) -> String {
        self.inner.report()
    }
}

/// 一份"启用了一个控制点"的配置。
fn enabled_config() -> LimefanConfig {
    let mut config = demo_config();
    if let Some(control) = config.controls.first_mut() {
        control.enabled = true;
    }
    config
}

struct Harness {
    pipe: PipeName,
    service: Service,
    _dir: tempfile::TempDir,
}

impl Harness {
    /// 起一个服务。`hardware` 为 `None` 时用典型的模拟硬件。
    fn start(label: &str, hardware: Option<Box<dyn Hardware>>, tick: Duration) -> Self {
        Self::start_with_supervisor(label, hardware, tick, None)
    }

    fn start_with_supervisor(
        label: &str,
        hardware: Option<Box<dyn Hardware>>,
        tick: Duration,
        supervisor: Option<Supervisor>,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = ProfileStore::open(dir.path().join("limefan"));
        let config = enabled_config();
        let hardware = hardware.unwrap_or_else(|| Box::new(MockHardware::for_config(&config)));
        let engine = Engine::new(hardware, config).unwrap();
        let mut options = ServiceOptions::new(unique_test_pipe(label));
        options.tick = tick;
        let mut service = Service::new(engine, options, Logger::silent(), supervisor);
        service.start(store).expect("服务应当能启动");
        let pipe = service.pipe().clone();
        Self { pipe, service, _dir: dir }
    }

    fn client(&self) -> CtlClient {
        connect_with_retry(&self.pipe, Duration::from_secs(2), 20, Duration::from_millis(50))
            .expect("连接控制面")
    }

    /// 收摊（`Service::stop` 需要 `&mut`，测试里 harness 是共享的）。
    fn stop(&self) {
        self.service.request_shutdown();
    }

    fn engine(&self) -> std::sync::MutexGuard<'_, Engine> {
        self.service.engine().lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 等到条件成立，或超时。
    fn wait_until(&self, what: &str, timeout: Duration, mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if condition() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("等待「{what}」超时（{timeout:?}）");
    }
}

#[test]
fn the_service_ticks_on_its_own() {
    let harness = Harness::start("ticks", None, Duration::from_millis(10));
    let mut client = harness.client();
    let first = client.status().unwrap();
    assert_eq!(first.backend, "mock");
    assert!(first.enabled_controls >= 1);

    harness.wait_until("tick 增长", Duration::from_secs(2), || {
        client.status().map(|status| status.ticks > first.ticks + 3).unwrap_or(false)
    });
    let later = client.status().unwrap();
    assert!(later.ticks > first.ticks, "引擎应当自己在跑");
    harness.stop();
}

#[test]
fn clients_can_control_through_the_service() {
    let harness = Harness::start("control", None, Duration::from_millis(10));
    let mut client = harness.client();
    let control = harness.engine().config().controls[0].id.clone();

    client.set_manual(&control, 70.0).unwrap();
    harness.wait_until("手动指令生效", Duration::from_secs(2), || {
        harness.engine().snapshot().controls.iter().any(|c| c.id == control && c.manual)
    });
    harness.stop();
}

#[test]
fn shutdown_hands_the_controls_back() {
    let config = enabled_config();
    let restores = Arc::new(Mutex::new(Vec::new()));
    let hardware = Box::new(Recorder::new(MockHardware::for_config(&config), None, Arc::clone(&restores)));
    let mut harness = Harness::start("shutdown", Some(hardware), Duration::from_millis(10));
    let mut client = harness.client();
    let control = harness.engine().config().controls[0].id.clone();
    client.set_manual(&control, 80.0).unwrap();
    harness.wait_until("控制点被接管", Duration::from_secs(2), || {
        harness.engine().snapshot().controls.iter().any(|c| c.id == control && c.activated)
    });
    let before = restores.lock().unwrap().len();

    client.shutdown().unwrap();
    drop(client);
    harness.stop();
    harness.service.wait();

    // 收摊必须真的把控制权写回硬件（不是只把内部状态标成"未激活"）
    let after = restores.lock().unwrap().clone();
    assert!(
        after.len() > before,
        "收摊时应当对每个控制点调用 restore_default（之前 {before} 次，现在 {} 次）",
        after.len()
    );
    assert!(after.contains(&control), "至少要把手动接管过的那个交还：{after:?}");
}

#[test]
fn a_panic_does_not_take_the_control_loop_with_it() {
    // 第 3 次 refresh 时 panic
    let config = enabled_config();
    let restores = Arc::new(Mutex::new(Vec::new()));
    let hardware = Box::new(Recorder::new(MockHardware::for_config(&config), Some(3), restores));
    let harness = Harness::start("panic", Some(hardware), Duration::from_millis(10));

    // 服务应当继续跑：panic 之后 tick 还在涨
    let mut client = harness.client();
    harness.wait_until("panic 之后继续 tick", Duration::from_secs(3), || {
        client.status().map(|status| status.ticks >= 8).unwrap_or(false)
    });
    assert!(harness.service.panics() >= 1, "应当记录到 panic");
    harness.stop();
}

#[test]
fn the_supervisor_state_is_visible_in_status_warnings() {
    let alive = Arc::new(AtomicBool::new(true));
    let spawn_alive = Arc::clone(&alive);
    let supervisor = Supervisor::with_policy(
        Box::new(move || {
            spawn_alive.store(true, Ordering::Relaxed);
            Ok(Box::new(FakeChild { alive: Arc::clone(&spawn_alive) }) as Box<dyn ChildProcess>)
        }),
        fast_policy(),
        Instant::now(),
    );
    let harness =
        Harness::start_with_supervisor("supervisor", None, Duration::from_millis(10), Some(supervisor));
    let mut client = harness.client();

    // 一开始是正常的：不该有 sidecar 相关的提示
    harness.wait_until("监督者就绪", Duration::from_secs(2), || {
        client.status().map(|status| status.warnings.iter().all(|w| !w.contains("sidecar"))).unwrap_or(false)
    });

    // 杀掉子进程 → 状态里应当出现提示
    alive.store(false, Ordering::Relaxed);
    harness.wait_until("出现重启提示", Duration::from_secs(2), || {
        client.status().map(|status| status.warnings.iter().any(|w| w.contains("sidecar"))).unwrap_or(false)
    });

    // 让它稳定下来 → 提示消失
    harness.wait_until("提示消失", Duration::from_secs(3), || {
        client.status().map(|status| status.warnings.iter().all(|w| !w.contains("sidecar"))).unwrap_or(false)
    });
    harness.stop();
}

#[test]
fn the_supervisor_gives_up_and_the_service_says_so() {
    let spawns = Arc::new(AtomicU32::new(0));
    let counter = Arc::clone(&spawns);
    // 永远起不来
    let supervisor = Supervisor::with_policy(
        Box::new(move || {
            counter.fetch_add(1, Ordering::Relaxed);
            Err("测试用：起不来".to_string())
        }),
        fast_policy(),
        Instant::now(),
    );
    let harness = Harness::start_with_supervisor("giveup", None, Duration::from_millis(5), Some(supervisor));
    let mut client = harness.client();

    harness.wait_until("监督者放弃", Duration::from_secs(3), || {
        client
            .status()
            .map(|status| status.warnings.iter().any(|w| w.contains("后端已摘除")))
            .unwrap_or(false)
    });
    assert!(spawns.load(Ordering::Relaxed) <= 4, "不该无限重启：{}", spawns.load(Ordering::Relaxed));
    harness.stop();
}

#[test]
fn max_ticks_stops_the_service_on_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let store = ProfileStore::open(dir.path().join("limefan"));
    let config = enabled_config();
    let restores = Arc::new(Mutex::new(Vec::new()));
    let hardware = Recorder::new(MockHardware::for_config(&config), None, Arc::clone(&restores));
    let engine = Engine::new(Box::new(hardware), config).unwrap();
    let mut options = ServiceOptions::new(unique_test_pipe("max-ticks"));
    options.tick = Duration::from_millis(5);
    options.max_ticks = 6;
    let mut service = Service::new(engine, options, Logger::silent(), None);
    service.start(store).unwrap();
    service.wait();
    assert!(service.ticks() >= 6, "应当跑满 6 个 tick：{}", service.ticks());
    assert!(!restores.lock().unwrap().is_empty(), "收摊时应当交还控制权");
}

#[test]
fn a_second_service_cannot_take_the_same_pipe() {
    // 服务端已经占着管道时，第二个服务端应当起不来（而不是两个都以为自己在服务）
    let dir = tempfile::tempdir().unwrap();
    let dir2 = tempfile::tempdir().unwrap();
    let pipe = unique_test_pipe("conflict");
    let config = enabled_config();
    let engine = Engine::new(Box::new(MockHardware::for_config(&config)), config.clone()).unwrap();
    let handler =
        EngineHandler::new(Arc::new(Mutex::new(engine)), ProfileStore::open(dir.path().join("limefan")));
    let server = CtlServer::new(pipe.clone(), Box::new(handler)).spawn().unwrap();
    let _ = server;
    // 第二次应当失败
    let engine = Engine::new(Box::new(MockHardware::for_config(&config)), config).unwrap();
    let handler =
        EngineHandler::new(Arc::new(Mutex::new(engine)), ProfileStore::open(dir2.path().join("limefan")));
    let second = CtlServer::new(pipe, Box::new(handler)).spawn();
    assert!(second.is_err(), "同一个管道名不该能起两个服务端");
}
