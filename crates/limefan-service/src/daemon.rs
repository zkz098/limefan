// SPDX-License-Identifier: GPL-3.0-or-later
//! 守护进程：把引擎搬到一个没有 UI 的常驻进程里。
//!
//! ```text
//! limefan-service --daemon
//!   ├─ 控制线程   每 tick：引擎 tick（catch_unwind 包住）
//!   │              每 tick：监督 sidecar，按事件调整引擎状态
//!   ├─ IPC 线程   \\.\pipe\limefan-ctl（每条连接一个线程）
//!   └─ 日志       滚动文件
//! ```
//!
//! # 三条必须守住的性质
//!
//! 1. **退出即交还固件。** 无论是收到 `Shutdown`、跑够了 tick、还是控制线程 panic，
//!    都会调用 `Engine::shutdown()`（它内部先 `restore_all`）。风扇绝不会被锁在
//!    我们最后写入的值上 —— 除非进程被**硬杀**（那是 a6 的看门狗要解决的问题）。
//! 2. **panic 不能带走控制环。** `catch_unwind` 包住每一次 tick：一次 panic 之后
//!    交还全部控制权、记日志，然后**继续跑**。注意这要求 release 用 `panic = "unwind"`，
//!    见工作区 `Cargo.toml` 里的说明。
//! 3. **后端降级之后要能恢复。** sidecar 被重启成功时清掉引擎的 `degraded`，
//!    否则风扇会永久停在"已交还固件"的状态里。
//!
//! 这个模块刻意不认识任何具体后端：它只拿一个已经建好的 `Engine` 和一个可选的
//! [`Supervisor`]。于是"服务化"这件事的全部逻辑都能在 Linux 上用 `MockHardware`
//! 跑测试。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use limefan_config::ProfileStore;
use limefan_ctl::{CtlServer, EngineHandler, ServerHandle};
use limefan_engine::Engine;
use limefan_ipc::PipeName;

use crate::log::Logger;
use crate::supervisor::{Supervisor, SupervisorEvent, SupervisorState};

/// 控制环的周期。与 M1.5 的 CLI 一致：1 Hz。
pub const DEFAULT_TICK: Duration = Duration::from_secs(1);

/// 服务的运行参数。
#[derive(Debug, Clone)]
pub struct ServiceOptions {
    /// 控制面管道名。
    pub pipe: PipeName,
    /// 控制环周期。
    pub tick: Duration,
    /// 跑满这么多 tick 后自动退出；`0` = 一直跑。
    ///
    /// 存在的理由是验收脚本：`--run-for 20` 让"启动→观察→退出"变成一条可自动化的
    /// 命令，不用 `sleep` + `kill`。
    pub max_ticks: u64,
}

impl ServiceOptions {
    #[must_use]
    pub fn new(pipe: PipeName) -> Self {
        Self { pipe, tick: DEFAULT_TICK, max_ticks: 0 }
    }
}

/// 一个运行中的服务。
pub struct Service {
    engine: Arc<Mutex<Engine>>,
    options: ServiceOptions,
    /// 实际使用的管道名（从 options 复制一份，方便调用方查询）。
    pipe: PipeName,
    logger: Logger,
    /// 监督者与状态查询共享（控制线程每 tick 用它，`status_line` 读它）。
    supervisor: Option<Arc<Mutex<Supervisor>>>,
    notes: Arc<Mutex<Vec<String>>>,
    shutdown: Arc<AtomicBool>,
    ticks: Arc<AtomicU64>,
    panics: Arc<AtomicU64>,
    /// 控制点是否因为后端降级而被交还（用来避免重复上报）。
    degraded: Arc<AtomicBool>,
    server: Option<ServerHandle>,
    control: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for Service {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Service")
            .field("pipe", &self.server.as_ref().map(|server| server.pipe().as_str().to_string()))
            .field("ticks", &self.ticks.load(Ordering::Relaxed))
            .field("supervisor", &self.supervisor)
            .finish()
    }
}

impl Service {
    /// 组装一个服务（还没启动）。
    #[must_use]
    pub fn new(
        engine: Engine,
        options: ServiceOptions,
        logger: Logger,
        supervisor: Option<Supervisor>,
    ) -> Self {
        Self {
            engine: Arc::new(Mutex::new(engine)),
            pipe: options.pipe.clone(),
            options,
            logger,
            supervisor: supervisor.map(|supervisor| Arc::new(Mutex::new(supervisor))),
            notes: Arc::new(Mutex::new(Vec::new())),
            shutdown: Arc::new(AtomicBool::new(false)),
            ticks: Arc::new(AtomicU64::new(0)),
            panics: Arc::new(AtomicU64::new(0)),
            degraded: Arc::new(AtomicBool::new(false)),
            server: None,
            control: None,
        }
    }

    /// 启动：监听管道 + 起控制线程。返回时管道已经可以连接。
    pub fn start(&mut self, store: ProfileStore) -> std::io::Result<()> {
        let handler = EngineHandler::shared(
            Arc::clone(&self.engine),
            store,
            Arc::clone(&self.notes),
            Arc::clone(&self.shutdown),
        );
        let server = CtlServer::new(self.options.pipe.clone(), Box::new(handler));
        let handle = server.spawn()?;
        self.logger.info(format!("控制面已就绪：{}", handle.pipe().as_str()));
        self.server = Some(handle);

        let engine = Arc::clone(&self.engine);
        let shutdown = Arc::clone(&self.shutdown);
        let ticks = Arc::clone(&self.ticks);
        let panics = Arc::clone(&self.panics);
        let degraded = Arc::clone(&self.degraded);
        let notes = Arc::clone(&self.notes);
        let logger = self.logger.clone();
        let options = self.options.clone();
        let supervisor = self.supervisor.clone();

        let control = std::thread::Builder::new().name("limefan-control".into()).spawn(move || {
            control_loop(ControlContext {
                engine,
                shutdown,
                ticks,
                panics,
                degraded,
                notes,
                logger,
                options,
                supervisor,
            });
        })?;
        self.control = Some(control);
        Ok(())
    }

    /// 控制面管道名。
    #[must_use]
    pub fn pipe(&self) -> &PipeName {
        &self.pipe
    }

    /// 引擎句柄（测试与诊断用）。
    #[must_use]
    pub fn engine(&self) -> &Arc<Mutex<Engine>> {
        &self.engine
    }

    /// 已跑过的 tick 数。
    #[must_use]
    pub fn ticks(&self) -> u64 {
        self.ticks.load(Ordering::Relaxed)
    }

    /// 控制线程 panic 过几次。
    #[must_use]
    pub fn panics(&self) -> u64 {
        self.panics.load(Ordering::Relaxed)
    }

    /// 收摊标志的共享句柄（信号处理器用它触发正常退出路径）。
    #[must_use]
    pub fn shutdown_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shutdown)
    }

    /// 监督者的当前状态（诊断用；没有监督者时是 `None`）。
    #[must_use]
    pub fn supervisor_state(&self) -> Option<SupervisorState> {
        self.supervisor.as_ref().map(|supervisor| {
            supervisor.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).state().clone()
        })
    }

    /// 要求收摊（等价于收到 `Shutdown` 请求）。
    pub fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::Relaxed);
    }

    /// 阻塞到控制线程结束。
    pub fn wait(&mut self) {
        if let Some(control) = self.control.take() {
            let _ = control.join();
        }
        if let Some(server) = self.server.take() {
            server.join();
        }
    }

    /// 要求收摊并等待。
    pub fn stop(&mut self) {
        self.request_shutdown();
        self.wait();
    }

    /// 一行状态（前台运行时打到日志里）。
    #[must_use]
    pub fn status_line(&self) -> String {
        let engine = self.engine.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let supervisor = match &self.supervisor {
            Some(supervisor) => {
                match supervisor.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).state() {
                    SupervisorState::Running => "sidecar 正常".to_string(),
                    SupervisorState::WaitingToRestart { attempt, .. } => {
                        format!("sidecar 重启中（第 {attempt} 次）")
                    }
                    SupervisorState::GaveUp { reason } => format!("sidecar 已放弃：{reason}"),
                    SupervisorState::Stopped => "sidecar 已停止".to_string(),
                }
            }
            None => "无子进程".to_string(),
        };
        format!(
            "tick {} | 后端 {} | {supervisor} | 控制点 {}",
            self.ticks.load(Ordering::Relaxed),
            engine.backend_name(),
            engine.config().controls.len()
        )
    }
}

/// 控制线程需要的全部东西（一个结构体，避免 9 个参数的函数）。
struct ControlContext {
    engine: Arc<Mutex<Engine>>,
    shutdown: Arc<AtomicBool>,
    ticks: Arc<AtomicU64>,
    panics: Arc<AtomicU64>,
    degraded: Arc<AtomicBool>,
    notes: Arc<Mutex<Vec<String>>>,
    logger: Logger,
    options: ServiceOptions,
    supervisor: Option<Arc<Mutex<Supervisor>>>,
}

/// 控制环主体。
fn control_loop(context: ControlContext) {
    let ControlContext { engine, shutdown, ticks, panics, degraded, notes, logger, options, supervisor } =
        context;

    let mut last_summary = Instant::now();
    loop {
        if shutdown.load(Ordering::Relaxed) {
            logger.info("收到收摊请求");
            break;
        }

        // ---- 1) 一个 tick ----
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut engine = engine.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            engine.tick();
        }));
        if result.is_err() {
            let count = panics.fetch_add(1, Ordering::Relaxed) + 1;
            logger.error(format!("控制环 panic（第 {count} 次），已交还全部控制权，继续运行"));
            // 交还固件：宁可让 BIOS 接管，也不要让风扇锁在一个我们不再维护的值上。
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut engine = engine.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                engine.restore_all();
            }));
            degraded.store(true, Ordering::Relaxed);
        }
        let count = ticks.fetch_add(1, Ordering::Relaxed) + 1;

        // ---- 2) 监督 sidecar ----
        if let Some(shared) = supervisor.as_ref() {
            let mut supervisor = shared.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let event = supervisor.poll(Instant::now());
            handle_supervisor_event(&event, &engine, &logger, &notes, &degraded, &supervisor);
        }

        // ---- 3) 周期性的状态摘要 ----
        if last_summary.elapsed() >= Duration::from_secs(60) {
            last_summary = Instant::now();
            let engine = engine.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            logger.info(format!(
                "tick {count} | 后端 {} | 降级 {} | 控制点 {}",
                engine.backend_name(),
                if engine.is_degraded() { "是" } else { "否" },
                engine.config().controls.len()
            ));
        }

        if options.max_ticks > 0 && count >= options.max_ticks {
            logger.info(format!("已跑满 {} 个 tick，收摊", options.max_ticks));
            break;
        }
        std::thread::sleep(options.tick);
    }

    // ---- 收尾：停监督者 + 交还固件 ----
    if let Some(shared) = supervisor.as_ref()
        && let Ok(mut supervisor) = shared.lock()
    {
        supervisor.stop();
    }
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut engine = engine.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        engine.shutdown();
    }));
    logger.info("已交还全部控制权，退出");
}

/// 把监督者事件翻译成引擎状态变化 + 日志 + `status` 提示。
fn handle_supervisor_event(
    event: &SupervisorEvent,
    engine: &Arc<Mutex<Engine>>,
    logger: &Logger,
    notes: &Arc<Mutex<Vec<String>>>,
    degraded: &Arc<AtomicBool>,
    supervisor: &Supervisor,
) {
    let set_note = |text: Option<String>| {
        if let Ok(mut guard) = notes.lock() {
            guard.clear();
            if let Some(text) = text {
                guard.push(text);
            }
        }
    };
    match event {
        SupervisorEvent::None => {}
        SupervisorEvent::Started => {
            logger.info("sidecar 已启动");
        }
        SupervisorEvent::Died { next_attempt_in } => {
            logger.warn(format!("sidecar 不在了，{next_attempt_in:?} 后重启"));
            set_note(Some("sidecar 进程不在了，正在重启".to_string()));
        }
        SupervisorEvent::Restarted { attempt } => {
            logger.warn(format!("sidecar 已重启（第 {attempt} 次），等待后端恢复"));
            set_note(Some(format!("sidecar 已重启 {attempt} 次")));
        }
        SupervisorEvent::SpawnFailed { error, next_attempt_in } => {
            logger.error(format!("sidecar 起不来：{error}（{next_attempt_in:?} 后再试）"));
            set_note(Some(format!("sidecar 起不来：{error}")));
        }
        SupervisorEvent::GaveUp { reason } => {
            logger.error(format!("放弃重启 sidecar：{reason}"));
            set_note(Some(format!("后端已摘除：{reason}")));
            // 引擎自己也会在连续失败后降级，这里主动做一遍：用户要的是"风扇回到
            // BIOS 手上"，不是"等引擎数到第 5 次失败"。
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut engine = engine.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                engine.restore_all();
            }));
            degraded.store(true, Ordering::Relaxed);
        }
        SupervisorEvent::Recovered => {
            logger.info("sidecar 稳定运行，恢复控制");
            set_note(None);
            let mut engine = engine.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if engine.clear_degraded() {
                logger.info("引擎已从降级状态恢复，控制点将重新接管");
            }
            degraded.store(false, Ordering::Relaxed);
        }
    }
    // 窗口内重启次数是个值得暴露的诊断量
    if supervisor.restarts_in_window() > 0
        && let Ok(mut guard) = notes.lock()
    {
        let line = format!("sidecar 最近 60 秒重启了 {} 次", supervisor.restarts_in_window());
        if !guard.iter().any(|note| note.starts_with("sidecar 最近")) {
            guard.push(line);
        }
    }
}
