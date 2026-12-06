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
use crate::rules_watcher::RulesWatcher;
use crate::supervisor::{Supervisor, SupervisorEvent, SupervisorState};

/// 控制环的周期。与 M1.5 的 CLI 一致：1 Hz。
pub const DEFAULT_TICK: Duration = Duration::from_secs(1);

/// 一个 tick 实际花了这么久以上，就认为机器**睡过一觉**。
///
/// 判据是"这一拍远超预期"：正常是 1 秒，休眠 8 小时醒来时是 8 小时。
/// 阈值取 30 秒 —— 比任何正常的调度抖动都大得多，又远小于任何真实的休眠。
pub const RESUME_GAP: Duration = Duration::from_secs(30);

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
    /// 一个 tick 实际花了这么久以上，就认为机器睡过一觉（见 [`RESUME_GAP`]）。
    ///
    /// 可配置是为了能在测试里把它调到几十毫秒 —— 否则验"休眠恢复"要真等 30 秒。
    pub resume_gap: Duration,
}

impl ServiceOptions {
    #[must_use]
    pub fn new(pipe: PipeName) -> Self {
        Self { pipe, tick: DEFAULT_TICK, max_ticks: 0, resume_gap: RESUME_GAP }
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
            store.clone(),
            Arc::clone(&self.notes),
            Arc::clone(&self.shutdown),
        );
        let active_rule = Arc::clone(handler.active_rule_slot());
        let auto_paused = Arc::clone(handler.auto_rules_paused());
        let rules_watcher = RulesWatcher::new(store, active_rule, auto_paused);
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
                rules_watcher,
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
    rules_watcher: RulesWatcher,
}

/// 控制环主体。
fn control_loop(context: ControlContext) {
    let ControlContext {
        engine,
        shutdown,
        ticks,
        panics,
        degraded,
        notes,
        logger,
        options,
        supervisor,
        mut rules_watcher,
    } = context;

    let mut last_summary = Instant::now();
    let mut last_tick = Instant::now();
    let mut recent_errors: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    loop {
        if shutdown.load(Ordering::Relaxed) {
            logger.info("收到收摊请求");
            break;
        }

        if last_tick.elapsed() >= options.resume_gap {
            handle_resume_gap(&engine, &logger, last_tick.elapsed());
        }
        last_tick = Instant::now();

        run_guarded_tick(&engine, &panics, &degraded, &logger);
        let count = ticks.fetch_add(1, Ordering::Relaxed) + 1;
        sync_engine_notes(&engine, &notes, &logger, &mut recent_errors);

        if let Some(shared) = supervisor.as_ref() {
            let mut supervisor = shared.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let event = supervisor.poll(Instant::now());
            handle_supervisor_event(&event, &engine, &logger, &notes, &degraded, &mut supervisor);
        }

        rules_watcher.poll(&engine, &logger);

        if last_summary.elapsed() >= Duration::from_secs(60) {
            last_summary = Instant::now();
            log_periodic_summary(&engine, &logger, count);
        }

        if options.max_ticks > 0 && count >= options.max_ticks {
            logger.info(format!("已跑满 {} 个 tick，收摊", options.max_ticks));
            break;
        }
        std::thread::sleep(options.tick);
    }

    shutdown_control_loop(&engine, supervisor.as_ref(), &logger);
}

fn handle_resume_gap(engine: &Arc<Mutex<Engine>>, logger: &Logger, elapsed: Duration) {
    logger.warn(format!("距离上一拍过去了 {elapsed:?} —— 机器可能刚休眠恢复，重新枚举硬件"));
    let issues = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut engine = engine.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        engine.reenumerate()
    }));
    match issues {
        Ok(issues) => {
            for issue in &issues {
                logger.warn(format!("重新枚举后：{issue}"));
            }
        }
        Err(_) => logger.error("重新枚举硬件时 panic"),
    }
}

fn run_guarded_tick(
    engine: &Arc<Mutex<Engine>>,
    panics: &Arc<AtomicU64>,
    degraded: &Arc<AtomicBool>,
    logger: &Logger,
) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut engine = engine.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        engine.tick();
    }));
    if result.is_err() {
        let count = panics.fetch_add(1, Ordering::Relaxed) + 1;
        logger.error(format!("控制环 panic（第 {count} 次），已交还全部控制权，继续运行"));
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut engine = engine.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            engine.restore_all();
        }));
        degraded.store(true, Ordering::Relaxed);
    }
}

fn sync_engine_notes(
    engine: &Arc<Mutex<Engine>>,
    notes: &Arc<Mutex<Vec<String>>>,
    logger: &Logger,
    recent_errors: &mut std::collections::VecDeque<String>,
) {
    let engine = engine.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let errors: Vec<String> = engine.snapshot().errors.clone();
    let degraded = engine.is_degraded();
    drop(engine);
    for error in &errors {
        if !recent_errors.contains(error) {
            logger.warn(format!("引擎：{error}"));
            recent_errors.push_back(error.clone());
            while recent_errors.len() > 8 {
                recent_errors.pop_front();
            }
        }
    }
    set_notes(notes, &errors, &logger.recent(), degraded);
}

fn log_periodic_summary(engine: &Arc<Mutex<Engine>>, logger: &Logger, count: u64) {
    let engine = engine.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    logger.info(format!(
        "tick {count} | 后端 {} | 降级 {} | 控制点 {}",
        engine.backend_name(),
        if engine.is_degraded() { "是" } else { "否" },
        engine.config().controls.len()
    ));
}

fn shutdown_control_loop(
    engine: &Arc<Mutex<Engine>>,
    supervisor: Option<&Arc<Mutex<Supervisor>>>,
    logger: &Logger,
) {
    if let Some(shared) = supervisor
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

/// 设备不可用的原因（没有就返回 `None`）。
///
/// 用 [`limefan_engine::Hardware::device_ready`] 这个**结构化信号**，而不是去
/// 匹配警告文案 —— 文案会改，而这个信号不会。
fn unusable_reason(engine: &Arc<Mutex<Engine>>) -> Option<String> {
    let engine = engine.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if engine.hardware().device_ready() {
        return None;
    }
    let warnings = engine.hardware_warnings();
    Some(if warnings.is_empty() { "后端报告设备不可用".to_string() } else { warnings.join("；") })
}

/// 把"最近出过什么问题"写进 `status` 的提示里。
///
/// 与监督者的提示分开管：监督者写的是 sidecar 的状态，这里写的是引擎这一侧
/// 报出来的问题（读失败、写失败、后端降级）。两者都出现在 `status.warnings` 里。
fn set_notes(
    notes: &Arc<Mutex<Vec<String>>>,
    engine_errors: &[String],
    log_recent: &[String],
    degraded: bool,
) {
    let Ok(mut notes) = notes.lock() else {
        return;
    };
    // 保留监督者写的那几条（它们以 "sidecar" 开头），只替换引擎/日志这一侧
    notes.retain(|note| note.starts_with("sidecar") || note.starts_with("后端已摘除"));
    if degraded {
        notes.push("后端已降级：全部控制权已交还固件".to_string());
    }
    // 引擎报的优先（"哪一路读失败"比日志里的其它警告更贴近用户的问题）
    let mut lines: Vec<String> = Vec::new();
    for error in engine_errors.iter().take(3) {
        lines.push(format!("最近的问题：{error}"));
    }
    // 日志里最近的几条（最新在后，所以倒着取）。引擎自己报的那几条已经在上面了。
    for warning in log_recent.iter().rev().take(3) {
        if engine_errors.iter().any(|error| warning.contains(error.as_str())) {
            continue;
        }
        let line = format!("最近的问题：{warning}");
        if !lines.contains(&line) {
            lines.push(line);
        }
    }
    notes.extend(lines.into_iter().take(5));
}

/// 把监督者事件翻译成引擎状态变化 + 日志 + `status` 提示。
fn handle_supervisor_event(
    event: &SupervisorEvent,
    engine: &Arc<Mutex<Engine>>,
    logger: &Logger,
    notes: &Arc<Mutex<Vec<String>>>,
    degraded: &Arc<AtomicBool>,
    supervisor: &mut Supervisor,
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
            // 进程起来了不等于设备可用（没装 PawnIO、没提权）。这种情况重启多少次
            // 都是白搭，只会把同一句警告刷五遍 —— 直接告诉监督者别再重启了。
            if let Some(reason) = unusable_reason(engine) {
                logger.error(format!("设备不可用：{reason} —— 不再重启 sidecar"));
                set_note(Some(format!("设备不可用：{reason}")));
                supervisor.note_unusable(reason);
            }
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
            // 设备又可用了（用户装好了 PawnIO）→ 允许重新拉起
            supervisor.note_usable(Instant::now());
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
