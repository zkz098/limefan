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

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, ValueEnum};
use limefan_backend_lhm::{SidecarProcess, discover_executable, missing_executable_hint};
use limefan_config::{LimefanConfig, ProfileStore};
use limefan_ctl::{CTL_PIPE, EngineLock, LockError, LockOutcome};
use limefan_engine::{DryRunHardware, Engine, Hardware, MockHardware};
use limefan_ipc::{DEFAULT_LHM_PIPE, PipeName};
use limefan_service::{ChildProcess, Logger, Service, ServiceOptions, Supervisor, signal};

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
    /// 以守护进程方式运行（无窗口、无交互）。计划任务用这个。
    #[arg(long)]
    daemon: bool,

    /// 用哪个后端。
    #[arg(long, default_value = "lhm")]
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Backend {
    /// LHM sidecar。
    Lhm,
    /// 内置模拟硬件（不需要 sidecar，不碰真实硬件）。
    Fake,
    /// 纯 Rust 后端：自己通过 PawnIO 读 Super I/O（不需要 .NET）。
    Pawnio,
    /// 自动选：能打开纯 Rust 后端、而且这颗芯片的表验证过就用它，否则用 LHM。
    Auto,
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
    let store = match &cli.config_dir {
        Some(dir) => ProfileStore::open(dir.clone()),
        None => ProfileStore::discover(),
    };
    let ctl_pipe = PipeName::new(&cli.ctl_pipe)?;
    let sidecar_pipe = PipeName::new(&cli.sidecar_pipe)?;
    let tick = Duration::from_millis(cli.tick_ms.max(10));

    if cli.dry_run {
        println!("将要：");
        println!("  后端        {:?}", cli.backend);
        println!("  控制面管道  {}", ctl_pipe.as_str());
        if cli.backend == Backend::Lhm {
            println!("  sidecar 管道 {}", sidecar_pipe.as_str());
        }
        println!("  配置目录    {}", store.root().display());
        println!("  配置档      {}", cli.profile.as_deref().unwrap_or("（当前配置档）"));
        println!("  控制环周期  {tick:?}");
        println!("  只读模式    {}", if cli.read_only { "是" } else { "否" });
        println!("  日志        {}", describe_log(&cli, &store));
        println!(
            "  退出条件    {}",
            if cli.run_for == 0 {
                "一直跑".to_string()
            } else {
                format!("跑满 {} 个 tick", cli.run_for)
            }
        );
        return Ok(());
    }
    if !cli.daemon {
        return Err("需要 --daemon（或用 --dry-run 先看看将要做什么）".into());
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
    let config = load_config(&store, cli.profile.as_deref())?;

    // ---- 3) 后端 + 引擎 + 监督者 ----
    // `auto` 先解析成具体后端，并把理由写进日志（用户应当知道"为什么它选了 LHM"）
    let backend = match cli.backend {
        Backend::Auto => {
            let decision = limefan_backend_pawnio::hardware::decide_backend();
            logger.info(format!("--backend auto：{}（{}）", decision.choice.label(), decision.reason));
            match decision.choice {
                limefan_backend_pawnio::hardware::BackendChoice::Pawnio => Backend::Pawnio,
                limefan_backend_pawnio::hardware::BackendChoice::Lhm => Backend::Lhm,
            }
        }
        other => other,
    };

    let (hardware, supervisor): (Box<dyn Hardware>, Option<Supervisor>) = match backend {
        Backend::Fake => {
            logger.info("使用模拟硬件（--backend fake）");
            (Box::new(MockHardware::for_config(&config)), None)
        }
        Backend::Pawnio => {
            let mut hardware = limefan_backend_pawnio::PawnioHardware::new();
            hardware.open()?;
            for warning in hardware.warnings() {
                logger.warn(format!("纯 Rust 后端：{warning}"));
            }
            logger.info(format!("使用纯 Rust 后端：{}", hardware.chip().unwrap_or("（未知芯片）")));
            (Box::new(hardware), None)
        }
        Backend::Auto => unreachable!("上面已经解析成具体后端"),
        Backend::Lhm => {
            let executable = discover_executable().ok_or_else(missing_executable_hint)?;
            let (process, hardware) = if cli.no_spawn_sidecar {
                // 只连接已经在跑的那个：连不上就报错，而不是偷偷再起一个。
                (None, limefan_backend_lhm::connect_existing(&sidecar_pipe, Duration::from_secs(5))?)
            } else {
                // "先连再看"：调试时经常已经手起了 sidecar，这时再拉一个会得到两个
                // 进程抢同一个管道名。`start_if_needed` 帮我们处理这件事。
                let (process, hardware) =
                    SidecarProcess::start_if_needed(&executable, &sidecar_pipe, Duration::from_secs(10))?;
                (process, hardware)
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
            (Box::new(hardware), supervisor)
        }
    };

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

    // Ctrl+C / SIGTERM → 走正常收摊路径（交还固件），而不是被直接杀掉。
    signal::install(service.shutdown_handle());

    service.start(store)?;
    logger.info(format!("引擎开始工作：{}", service.status_line()));

    service.wait();

    if let Some(supervisor) = service.supervisor_state() {
        logger.info(format!("监督者最终状态：{supervisor:?}"));
    }
    logger.info("limefan-service 退出");
    Ok(())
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

/// 读配置；配置档不存在时给一条能照着做的提示，而不是一句"找不到"。
fn load_config(
    store: &ProfileStore,
    profile: Option<&str>,
) -> Result<LimefanConfig, Box<dyn std::error::Error>> {
    let name = match profile {
        Some(name) => name.to_string(),
        None => store.current()?.ok_or_else(|| {
            format!(
                "还没有当前配置档（{}）。先跑 `limefan profile init`，或用 `--profile NAME` 指定一个。",
                store.root().display()
            )
        })?,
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
