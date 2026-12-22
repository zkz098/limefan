// SPDX-License-Identifier: GPL-3.0-or-later
//! `limefan-service` —— 引擎宿主。
//!
//! ```text
//! limefan-service --daemon                  # 常驻（计划任务用这个）
//! limefan-service --daemon --read-only      # 只读：连传感器都不写寄存器
//! limefan-service --daemon --backend fake   # 用模拟硬件（开发 / 演示）
//! limefan-service --daemon --run-for 20     # 跑 20 个 tick 就退出（验收脚本用）
//! ```
//!
//! 它做四件事：
//!
//! 1. 抢到**引擎互斥体**（`Global\LimeFan.Engine`）—— 没有它就不可能有第二个引擎；
//! 2. 建引擎（拉起并连接 sidecar，或按 `--backend fake` 用模拟硬件）；
//! 3. 起控制环 + 控制面管道 + sidecar 监督者；
//! 4. 退出时交还固件。
//!
//! 刻意**不**自己实现任何控制逻辑：那些全在 `limefan-engine` 里，而且都在 Linux
//! 上测过。这个二进制只负责"把它装到一个常驻进程里"。

#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, ValueEnum};
use limefan_backend_lhm::{SidecarProcess, discover_executable, missing_executable_hint};
use limefan_config::{LimefanConfig, ProfileStore};
use limefan_ctl::{CTL_PIPE, EngineLock, LockError, LockOutcome};
use limefan_engine::{DryRunHardware, Engine, Hardware, MockHardware};
use limefan_ipc::{DEFAULT_LHM_PIPE, PipeName};
use limefan_service::{
    ChildProcess, Logger, Service, ServiceOptions, Supervisor, signal, systemd, win_service,
};

/// 默认日志文件名（放在配置目录下）。
const LOG_FILE: &str = "service.log";
/// 单份日志上限。
const LOG_MAX_BYTES: u64 = 2 * 1024 * 1024;
/// 保留几份历史。
const LOG_KEEP: usize = 3;

#[derive(Debug, Parser)]
#[command(
    name = "limefan-service",
    version,
    about = "limefan 引擎宿主（常驻控制环 + 控制面 IPC）",
    long_about = "常驻进程：拥有引擎、按曲线写寄存器、对外提供 \\\\.\\pipe\\limefan-ctl。\n\
                  CLI 与 UI 都是它的客户端。"
)]
struct Cli {
    /// 以守护进程方式运行（无窗口、无交互）。计划任务 / systemd 用这个。
    #[arg(long)]
    daemon: bool,

    /// 以真正的 Windows 服务模式运行（由 Windows SCM 调度，接收 STOP/SHUTDOWN 控制事件）。
    #[arg(long)]
    windows_service: bool,

    /// 用哪个后端（Linux 默认 `hwmon`，Windows 默认 `lhm`）。
    #[arg(long, default_value_t = default_backend())]
    backend: Backend,

    /// 控制面管道名（CLI/UI 连它）。
    #[arg(long, default_value = CTL_PIPE)]
    ctl_pipe: String,

    /// LHM sidecar 的管道名。
    #[arg(long, default_value = DEFAULT_LHM_PIPE)]
    sidecar_pipe: String,

    /// 覆盖配置目录。
    #[arg(long, value_name = "DIR")]
    config_dir: Option<PathBuf>,

    /// 用哪个配置档（默认当前配置档）。
    #[arg(long, short = 'p', value_name = "NAME")]
    profile: Option<String>,

    /// 控制环周期（毫秒）。
    #[arg(long, default_value_t = 1000)]
    tick_ms: u64,

    /// 跑满这么多 tick 后自动退出（0 = 一直跑）。
    #[arg(long, default_value_t = 0)]
    run_for: u64,

    /// 只读模式：不写任何寄存器（用 `DryRunHardware` 包一层）。
    ///
    /// 调试自研后端时必须先在这个模式下跑一遍。
    #[arg(long)]
    read_only: bool,

    /// 日志文件；省略则写到配置目录下的 `service.log`。`-` 表示只输出到 stderr。
    #[arg(long, value_name = "FILE")]
    log: Option<String>,

    /// 不拉起 sidecar，只连接已经在跑的那个。
    #[arg(long)]
    no_spawn_sidecar: bool,

    /// 打印将要做什么，然后退出（不做任何事）。
    #[arg(long)]
    dry_run: bool,

    /// 看门狗模式：守着引擎互斥体，引擎被**硬杀**时把控制权交还固件。
    ///
    /// 正常由服务自己作为子进程拉起，不需要手动跑。
    #[arg(long)]
    watchdog: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Backend {
    /// LHM sidecar。
    Lhm,
    /// 内置模拟硬件（不需要 sidecar，不碰真实硬件）。
    Fake,
    /// 纯 Rust 后端：自己通过 PawnIO 读 Super I/O（不需要 .NET）。
    Pawnio,
    /// Linux sysfs hwmon 后端。
    Hwmon,
    /// 自动选：Linux 上用 hwmon；Windows 上能打开纯 Rust 后端且表已验证就用它，否则用 LHM。
    Auto,
}

impl std::fmt::Display for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Lhm => "lhm",
            Self::Fake => "fake",
            Self::Pawnio => "pawnio",
            Self::Hwmon => "hwmon",
            Self::Auto => "auto",
        };
        f.write_str(s)
    }
}

const fn default_backend() -> Backend {
    if cfg!(target_os = "linux") { Backend::Hwmon } else { Backend::Lhm }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("错误：{error}");
            ExitCode::FAILURE
        }
    }
}

type AnyResult = Result<(), Box<dyn std::error::Error>>;

fn run(cli: Cli) -> AnyResult {
    if cli.watchdog {
        return run_watchdog(&cli);
    }
    if cli.windows_service && !cli.dry_run {
        let mut daemon_cli = cli;
        daemon_cli.daemon = true;
        return win_service::run_dispatcher(win_service::SERVICE_NAME, move || {
            run_daemon(daemon_cli).map_err(|e| e.to_string())
        })
        .map_err(Into::into);
    }
    run_daemon(cli)
}

fn run_daemon(cli: Cli) -> AnyResult {
    let store = match &cli.config_dir {
        Some(dir) => ProfileStore::open(dir.clone()),
        None => ProfileStore::discover(),
    };
    let ctl_pipe = PipeName::new(&cli.ctl_pipe)?;
    let sidecar_pipe = PipeName::new(&cli.sidecar_pipe)?;
    let tick = Duration::from_millis(cli.tick_ms.max(10));

    if cli.dry_run {
        print_dry_run(&cli, &ctl_pipe, &sidecar_pipe, &store, tick);
        return Ok(());
    }
    if !cli.daemon {
        return Err("需要 --daemon 或 --windows-service（或用 --dry-run 先看看将要做什么）".into());
    }

    // ---- 1) 抢引擎互斥体 ----
    //
    // 放在最前面：抢不到就什么都不该做，否则两个引擎会互相把对方的写入判成
    // "外部篡改"，风扇在两个值之间来回跳。
    let lock = match EngineLock::try_acquire() {
        Ok(lock) => lock,
        Err(LockError::AlreadyRunning) => {
            return Err(format!(
                "已经有一个 limefan 引擎在运行（互斥体：{}）。\n\
                 用 `limefan status` 看它是不是服务；要换后端请先停掉它。",
                limefan_ctl::singleton::describe_location()
            )
            .into());
        }
        Err(error) => return Err(error.into()),
    };

    let logger = open_logger(&cli, &store)?;
    if let Err(error) = run_daemon_with_logger(&cli, store, &lock, ctl_pipe, sidecar_pipe, tick, &logger) {
        logger.error(format!("limefan-service 启动或运行失败：{error}"));
        return Err(error);
    }
    Ok(())
}

fn run_daemon_with_logger(
    cli: &Cli,
    store: ProfileStore,
    lock: &EngineLock,
    ctl_pipe: PipeName,
    sidecar_pipe: PipeName,
    tick: Duration,
    logger: &Logger,
) -> AnyResult {
    logger.info(format!(
        "limefan-service 启动：后端 {:?}，控制面 {}，配置目录 {}",
        cli.backend,
        ctl_pipe.as_str(),
        store.root().display()
    ));
    if lock.outcome() == LockOutcome::RecoveredFromCrash {
        logger.warn(
            "上一次的引擎没有正常退出（互斥体被遗弃了）；如果风扇还停在某个转速上，这一次启动会重新接管",
        );
    }

    // ---- 2) 配置 ----
    let config = load_config(&store, cli.profile.as_deref(), logger)?;

    // ---- 3) 后端 + 引擎 + 监督者 ----
    // `auto` 先解析成具体后端，并把理由写进日志（用户应当知道"为什么它选了 LHM"）
    let backend = resolve_backend(cli.backend, logger);
    let (hardware, supervisor) = open_backend(backend, cli, &config, &sidecar_pipe, logger)?;

    // 只读模式：包一层 DryRunHardware。所有后端都必须先在这个模式下跑通。
    let hardware: Box<dyn Hardware> = if cli.read_only {
        logger.warn("只读模式：不会写任何寄存器");
        Box::new(DryRunHardware::new(hardware))
    } else {
        hardware
    };

    let engine = Engine::new(hardware, config)?;
    for warning in engine.hardware_warnings() {
        logger.warn(format!("后端提示：{warning}"));
    }

    // ---- 4) 跑起来 ----
    let mut options = ServiceOptions::new(ctl_pipe);
    options.tick = tick;
    options.max_ticks = cli.run_for;
    let mut service = Service::new(engine, options, logger.clone(), supervisor);

    // Ctrl+C / SIGTERM / Windows SCM → 走正常收摊路径（交还固件），而不是被直接杀掉。
    signal::install(service.shutdown_handle());
    if cli.windows_service {
        win_service::attach_shutdown_handle(service.shutdown_handle());
    }

    service.start(store)?;
    systemd::notify_ready();
    logger.info(format!("引擎开始工作：{}", service.status_line()));

    // 拉起看门狗子进程：它守着引擎互斥体，我们被**硬杀**时由它交还固件。
    // 子进程不会被父进程的死带走（Windows 默认不是 job object），所以这一条
    // 是唯一挡得住 TerminateProcess 的机制。
    let watchdog = spawn_watchdog(cli, logger);

    service.wait();
    systemd::notify_stopping();

    // 走到这里说明我们是正常收摊（风扇已经交还）。先在锁里留个"干净"标记，
    // 看门狗看到它就会自己退出，不会白交还一遍。
    lock.mark_clean_shutdown();
    stop_watchdog(watchdog, logger);

    if let Some(supervisor) = service.supervisor_state() {
        logger.info(format!("监督者最终状态：{supervisor:?}"));
    }
    logger.info("limefan-service 退出");
    Ok(())
}

fn print_dry_run(
    cli: &Cli,
    ctl_pipe: &PipeName,
    sidecar_pipe: &PipeName,
    store: &ProfileStore,
    tick: Duration,
) {
    println!("将要：");
    println!("  运行模式    {}", if cli.windows_service { "Windows 服务 (SCM)" } else { "守护进程" });
    println!("  后端        {:?}", cli.backend);
    println!("  控制面管道  {}", ctl_pipe.as_str());
    if cli.backend == Backend::Lhm {
        println!("  sidecar 管道 {}", sidecar_pipe.as_str());
    }
    println!("  配置目录    {}", store.root().display());
    println!("  配置档      {}", cli.profile.as_deref().unwrap_or("（当前配置档）"));
    println!("  控制环周期  {tick:?}");
    println!("  只读模式    {}", if cli.read_only { "是" } else { "否" });
    println!("  日志        {}", describe_log(cli, store));
    println!(
        "  退出条件    {}",
        if cli.run_for == 0 { "一直跑".to_string() } else { format!("跑满 {} 个 tick", cli.run_for) }
    );
}

/// 拉起看门狗子进程。
///
/// 拉不起来**不是**致命错误（比如便携版里没有那个可执行文件）—— 记一条警告继续，
/// 因为"没有看门狗"只是失去了硬杀之后的补救，服务本身照常工作。
fn spawn_watchdog(cli: &Cli, logger: &Logger) -> Option<std::process::Child> {
    let executable = std::env::current_exe().ok()?;
    let mut command = std::process::Command::new(executable);
    command.arg("--watchdog");
    if let Some(dir) = &cli.config_dir {
        command.arg("--config-dir").arg(dir);
    }
    if let Some(profile) = &cli.profile {
        command.arg("--profile").arg(profile);
    }
    command.arg("--backend").arg(match cli.backend {
        Backend::Lhm => "lhm",
        Backend::Fake => "fake",
        Backend::Pawnio => "pawnio",
        Backend::Hwmon => "hwmon",
        Backend::Auto => "auto",
    });
    if cli.sidecar_pipe != DEFAULT_LHM_PIPE {
        command.arg("--sidecar-pipe").arg(&cli.sidecar_pipe);
    }
    command.stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    match command.spawn() {
        Ok(child) => {
            logger.info(format!("看门狗已启动（pid {}）", child.id()));
            Some(child)
        }
        Err(error) => {
            logger.warn(format!("看门狗没起来（{error}）—— 引擎被硬杀时风扇不会被自动交还"));
            None
        }
    }
}

/// 停掉看门狗子进程（正常收摊时它已经该自己退了，这里只是确保不留孤儿）。
fn stop_watchdog(mut child: Option<std::process::Child>, logger: &Logger) {
    let Some(child) = child.as_mut() else {
        return;
    };
    // 给它一点时间自己退（它每秒轮询一次锁）
    for _ in 0..30 {
        match child.try_wait() {
            Ok(Some(_)) => {
                logger.info("看门狗已自行退出");
                return;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    logger.info("看门狗已停止");
}

/// 看门狗模式。
///
/// 它做两件事：等引擎互斥体被"遗弃"，然后**交还固件**。
/// 这是唯一挡得住 `TerminateProcess` 的机制（那时 `Drop` 不会运行，
/// 风扇会锁在我们最后写入的转速上）。
fn run_watchdog(cli: &Cli) -> AnyResult {
    let store = match &cli.config_dir {
        Some(dir) => ProfileStore::open(dir.clone()),
        None => ProfileStore::discover(),
    };
    let logger = open_logger(cli, &store)?;
    let config = load_config(&store, cli.profile.as_deref(), &logger)?;
    logger.info(format!("看门狗启动：守着引擎互斥体（{}）", limefan_ctl::singleton::describe_location()));

    let mut watchdog = limefan_service::Watchdog::new(logger.clone());
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_for_signal = std::sync::Arc::clone(&stop);
    limefan_service::signal::install(stop_for_signal);

    let exit = watchdog.run(&config, &mut |config| restore_everything(cli, config, &logger), &|| {
        stop.load(std::sync::atomic::Ordering::Relaxed)
    });
    logger.info(format!("看门狗退出：{}", exit.describe()));
    if exit.code() == 0 { Ok(()) } else { Err(exit.describe().into()) }
}

/// 交还固件：打开后端，把配置里**全部启用的控制点**都交还一遍。
///
/// 多交还几个是安全的（`SetDefault()` 幂等），少交还一个就是风扇锁死 ——
/// 所以这里不去猜"哪些被改过"，全部交还。
fn restore_everything(cli: &Cli, config: &LimefanConfig, logger: &Logger) -> Result<(), String> {
    let backend = resolve_backend(cli.backend, logger);
    let mut hardware: Box<dyn Hardware> = match backend {
        Backend::Fake => Box::new(MockHardware::for_config(config)),
        Backend::Pawnio => {
            let mut hardware = limefan_backend_pawnio::PawnioHardware::new();
            hardware.open().map_err(|error| error.to_string())?;
            Box::new(hardware)
        }
        Backend::Hwmon => {
            let mut hardware = limefan_backend_hwmon::HwmonHardware::new();
            hardware.open().map_err(|error| error.to_string())?;
            Box::new(hardware)
        }
        Backend::Lhm => {
            let executable = discover_executable().ok_or_else(missing_executable_hint)?;
            let pipe = PipeName::new(&cli.sidecar_pipe).map_err(|error| error.to_string())?;
            let (_process, hardware) =
                SidecarProcess::start_if_needed(&executable, &pipe, Duration::from_secs(10))
                    .map_err(|error| error.to_string())?;
            // 子进程随看门狗一起退（`_process` 的 Drop 会关掉它）
            Box::new(hardware)
        }
        Backend::Auto => unreachable!("resolve_backend 已经解析过了"),
    };

    let mut restored = 0usize;
    let mut failures = Vec::new();
    for control in &config.controls {
        if !control.enabled {
            continue;
        }
        match hardware.restore_default(&control.id) {
            Ok(()) => restored += 1,
            Err(error) => failures.push(format!("{}：{error}", control.id)),
        }
    }
    logger.info(format!("交还了 {restored} 个控制点"));
    if failures.is_empty() { Ok(()) } else { Err(failures.join("；")) }
}

type OpenedBackend = (Box<dyn Hardware>, Option<Supervisor>);

/// 把 `--backend` 解析成具体后端（`auto` 走决策）。
fn open_backend(
    backend: Backend,
    cli: &Cli,
    config: &LimefanConfig,
    sidecar_pipe: &PipeName,
    logger: &Logger,
) -> Result<OpenedBackend, Box<dyn std::error::Error>> {
    match backend {
        Backend::Fake => {
            logger.info("使用模拟硬件（--backend fake）");
            Ok((Box::new(MockHardware::for_config(config)), None))
        }
        Backend::Pawnio => {
            let mut pawnio = limefan_backend_pawnio::PawnioHardware::new();
            pawnio.open()?;
            for warning in pawnio.warnings() {
                logger.warn(format!("纯 Rust 后端：{warning}"));
            }
            logger.info(format!("使用纯 Rust 后端：{}", pawnio.chip().unwrap_or("（未知芯片）")));
            let mut native = limefan_backend_native::NativeSensorsHardware::new();
            let mut backends: Vec<Box<dyn Hardware>> = vec![Box::new(pawnio)];
            if native.open().is_ok() {
                for warning in native.warnings() {
                    logger.warn(format!("原生传感器：{warning}"));
                }
                if !native.sensors().is_empty() || !native.controls().is_empty() {
                    logger.info(format!(
                        "已挂载原生后端：{} 个传感器，{} 个控制点",
                        native.sensors().len(),
                        native.controls().len()
                    ));
                    backends.push(Box::new(native));
                }
            }
            let composite = limefan_engine::CompositeHardware::new("PawnIO + Native", backends);
            Ok((Box::new(composite), None))
        }
        Backend::Hwmon => {
            let mut hardware = limefan_backend_hwmon::HwmonHardware::new();
            hardware.open()?;
            for warning in hardware.warnings() {
                logger.warn(format!("hwmon 后端：{warning}"));
            }
            logger.info(format!("使用 Linux hwmon 后端（{} 个控制点）", hardware.controls().len()));
            Ok((Box::new(hardware), None))
        }
        Backend::Auto => unreachable!("上面已经解析成具体后端"),
        Backend::Lhm => {
            let executable = discover_executable().ok_or_else(missing_executable_hint)?;
            let (process, hardware) = if cli.no_spawn_sidecar {
                (None, limefan_backend_lhm::connect_existing(sidecar_pipe, Duration::from_secs(5))?)
            } else {
                SidecarProcess::start_if_needed(executable.as_path(), sidecar_pipe, Duration::from_secs(10))?
            };
            if let Some(process) = &process {
                logger.info(format!("sidecar 已就绪（pid {}）", process.pid()));
            } else {
                logger.info("已连接到一个已经在跑的 sidecar（不是我们拉起的，退出时也不会关掉它）");
            }
            let supervisor = process.map(|process| {
                Supervisor::start(sidecar_spawner(executable, sidecar_pipe.clone(), logger.clone()))
                    .with_initial_child(Box::new(SidecarChild(process)))
            });
            Ok((Box::new(hardware), supervisor))
        }
    }
}

fn resolve_backend(backend: Backend, logger: &Logger) -> Backend {
    match backend {
        Backend::Auto => {
            if cfg!(target_os = "linux") {
                logger.info("--backend auto：Linux 平台选择 hwmon 后端");
                return Backend::Hwmon;
            }
            let decision = limefan_backend_pawnio::hardware::decide_backend();
            logger.info(format!("--backend auto：{}（{}）", decision.choice.label(), decision.reason));
            match decision.choice {
                limefan_backend_pawnio::hardware::BackendChoice::Pawnio => Backend::Pawnio,
                limefan_backend_pawnio::hardware::BackendChoice::Lhm => Backend::Lhm,
            }
        }
        other => other,
    }
}

/// 打开日志：`--log -` → 只到 stderr；`--log FILE` → 那个文件；省略 → 配置目录下。
fn open_logger(cli: &Cli, store: &ProfileStore) -> std::io::Result<Logger> {
    match cli.log.as_deref() {
        Some("-") => Ok(Logger::to_stderr()),
        Some(path) => Logger::to_file(path, LOG_MAX_BYTES, LOG_KEEP, true),
        None => Logger::to_file(store.root().join(LOG_FILE), LOG_MAX_BYTES, LOG_KEEP, true),
    }
}

fn describe_log(cli: &Cli, store: &ProfileStore) -> String {
    match cli.log.as_deref() {
        Some("-") => "（只输出到 stderr）".to_string(),
        Some(path) => path.to_string(),
        None => store.root().join(LOG_FILE).display().to_string(),
    }
}

/// 读配置；首次运行还没有任何配置档时自动初始化一个空的 `default` 配置档
/// （不接管任何风扇，便于 GUI 顺利连接并进入引导向导）。
fn load_config(
    store: &ProfileStore,
    profile: Option<&str>,
    logger: &Logger,
) -> Result<LimefanConfig, Box<dyn std::error::Error>> {
    let name = match profile {
        Some(name) => name.to_string(),
        None => match store.current()? {
            Some(current) => current,
            None => {
                let default_name = "default";
                let empty = LimefanConfig::empty();
                store.save(default_name, &empty)?;
                store.set_current(Some(default_name))?;
                logger.info(format!(
                    "首次启动：在 {} 自动创建默认空配置档 `{default_name}`（不会接管任何风扇）",
                    store.root().display()
                ));
                return Ok(empty);
            }
        },
    };
    let path = store.profile_path(&name)?;
    if !path.exists() {
        return Err(format!(
            "找不到配置档 `{name}`（{}）。`limefan profile list` 看现有配置档。",
            path.display()
        )
        .into());
    }
    Ok(store.load(&name)?)
}

/// 构造"重启 sidecar"的闭包。
fn sidecar_spawner(executable: PathBuf, pipe: PipeName, logger: Logger) -> limefan_service::SpawnFn {
    Box::new(move || {
        SidecarProcess::start(&executable, &pipe)
            .map(|process| {
                logger.info(format!("sidecar 已启动（pid {}）", process.pid()));
                Box::new(SidecarChild(process)) as Box<dyn ChildProcess>
            })
            .map_err(|error| format!("启动 {} 失败：{error}", executable.display()))
    })
}

/// 把 `SidecarProcess` 接进监督者。
///
/// 这一层薄包装刻意放在这里（而不是让 `limefan-backend-lhm` 依赖
/// `limefan-service`）：后端不该知道"被监督"这件事，监督策略也不该知道后端是谁。
struct SidecarChild(SidecarProcess);

impl std::fmt::Debug for SidecarChild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "sidecar(pid {})", self.0.pid())
    }
}

impl ChildProcess for SidecarChild {
    fn is_alive(&mut self) -> bool {
        self.0.is_alive()
    }
    fn terminate(&mut self) {
        self.0.shutdown();
    }
    fn describe(&self) -> String {
        format!("sidecar(pid {})", self.0.pid())
    }
}
