// SPDX-License-Identifier: GPL-3.0-or-later
//! 开机自启：把服务装成计划任务。
//!
//! # 为什么是计划任务，不是 Windows 服务
//!
//! 见 `docs/m2-plan.md` §1.2。简单说：计划任务以**当前用户 + 最高权限**运行，
//! 于是
//!
//! * 管道天然按用户隔离（命名管道的默认 DACL 就是创建者 + SYSTEM），
//!   不用自己写安全描述符；
//! * 配置还在 `%APPDATA%` 里，不用把配置根目录换成 `%PROGRAMDATA%`；
//! * 登录时一次性授权，之后不再弹 UAC。
//!
//! 代价是"没人登录时不运行"。对桌面风扇控制来说这不是问题；服务模式留到 M3。
//!
//! # 用 `schtasks.exe` 而不是 TaskScheduler COM
//!
//! 我们要建的东西非常简单（登录时启动、最高权限、无窗口），`schtasks` 一行就够。
//! 用 COM 要多几百行、多一个依赖，而收益只是"能设置更复杂的触发器"——
//! 那是 UI 将来才需要的东西。
//!
//! # 可测性
//!
//! 命令行的**构造**是纯函数（[`TaskDefinition::create_args`]），单独测；
//! 真正执行只有三行。参数拼错是这一层唯一会出错的地方，而它恰好不用真机就能测。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// 计划任务的名字。
pub const TASK_NAME: &str = "LimeFan";

/// 登录后延迟多久再启动。
///
/// 不延迟的话，服务会和登录时的其它启动项抢 Super I/O —— 那正是 BIOS、
/// 风扇工具、各家驱动都在初始化硬件的时刻。30 秒足够系统安定下来，
/// 而用户在这半分钟里听到的是 BIOS 曲线，本来就正常。
pub const DEFAULT_DELAY: Duration = Duration::from_secs(30);

/// 一个计划任务的定义。
///
/// 纯数据 + 纯函数：怎么描述、怎么建、怎么删都能在 Linux 上测。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskDefinition {
    pub name: String,
    pub executable: PathBuf,
    pub arguments: Vec<String>,
    pub delay: Duration,
    /// 以最高权限运行（`/RL HIGHEST`）。写风扇寄存器必须要它。
    pub highest_privileges: bool,
}

impl TaskDefinition {
    /// 给 `limefan-service.exe` 建一个"登录时启动"的任务。
    #[must_use]
    pub fn for_service(executable: impl Into<PathBuf>, arguments: Vec<String>) -> Self {
        Self {
            name: TASK_NAME.to_string(),
            executable: executable.into(),
            arguments,
            delay: DEFAULT_DELAY,
            highest_privileges: true,
        }
    }

    /// `/TR` 要的那一整条命令行。
    ///
    /// 可执行文件路径**总是**加引号：程序目录里有空格（`C:\Program Files\...`）
    /// 是常态，不加引号时 schtasks 会把路径截在第一个空格处。
    #[must_use]
    pub fn command_line(&self) -> String {
        let mut line = format!("\"{}\"", self.executable.display());
        for argument in &self.arguments {
            line.push(' ');
            // 参数里有空格时也要引起来（例如 --config-dir "C:\My Config"）
            if argument.contains(' ') {
                line.push('"');
                line.push_str(argument);
                line.push('"');
            } else {
                line.push_str(argument);
            }
        }
        line
    }

    /// `schtasks /Create` 的参数。
    #[must_use]
    pub fn create_args(&self) -> Vec<String> {
        let mut args = vec![
            "/Create".to_string(),
            "/TN".to_string(),
            self.name.clone(),
            "/TR".to_string(),
            self.command_line(),
            // 登录时启动（计划任务模式下这是我们要的触发器）
            "/SC".to_string(),
            "ONLOGON".to_string(),
            // 延迟，避开登录时各家驱动的初始化高峰
            "/DELAY".to_string(),
            format_delay(self.delay),
            // 已存在就覆盖：用户改了配置再装一次应当生效，而不是报错
            "/F".to_string(),
        ];
        if self.highest_privileges {
            // 关键：写风扇寄存器要管理员权限。装成任务之后**登录时不再弹 UAC**。
            args.push("/RL".to_string());
            args.push("HIGHEST".to_string());
        }
        args
    }

    /// `schtasks /Delete` 的参数。
    #[must_use]
    pub fn delete_args(&self) -> Vec<String> {
        vec!["/Delete".to_string(), "/TN".to_string(), self.name.clone(), "/F".to_string()]
    }

    /// `schtasks /Query` 的参数。
    #[must_use]
    pub fn query_args(&self) -> Vec<String> {
        vec![
            "/Query".to_string(),
            "/TN".to_string(),
            self.name.clone(),
            "/FO".to_string(),
            "LIST".to_string(),
        ]
    }

    /// `schtasks /Run` 的参数（立即运行已注册的计划任务）。
    #[must_use]
    pub fn run_args(&self) -> Vec<String> {
        vec!["/Run".to_string(), "/TN".to_string(), self.name.clone()]
    }

    /// `schtasks /End` 的参数（停止正在运行的计划任务）。
    #[must_use]
    pub fn end_args(&self) -> Vec<String> {
        vec!["/End".to_string(), "/TN".to_string(), self.name.clone()]
    }

    /// 给人看的一行（`status` 与日志）。
    #[must_use]
    pub fn describe(&self) -> String {
        format!("{} → {}", self.name, self.command_line())
    }
}

/// `schtasks` 的 `/DELAY` 格式：`mmmm:ss`（微软文档里的写法）。
#[must_use]
pub fn format_delay(delay: Duration) -> String {
    let minutes = delay.as_secs() / 60;
    let seconds = delay.as_secs() % 60;
    format!("{minutes:04}:{seconds:02}")
}

/// 装（或更新）这个任务。
///
/// 返回 `schtasks` 的输出，便于出错时展示给用户。
pub fn install(task: &TaskDefinition) -> Result<String, String> {
    run("schtasks", &task.create_args())
}

/// 立即运行这个已安装的任务。
pub fn start(task: &TaskDefinition) -> Result<String, String> {
    run("schtasks", &task.run_args())
}

/// 停止这个任务。
pub fn stop(task: &TaskDefinition) -> Result<String, String> {
    run("schtasks", &task.end_args())
}

/// 卸载这个任务。
pub fn uninstall(task: &TaskDefinition) -> Result<String, String> {
    run("schtasks", &task.delete_args())
}

/// 装了吗？
///
/// 只跑 `schtasks /Query` 看退出码 —— 解析它的输出（本地化过的文本）既脆弱
/// 又没必要。
#[must_use]
pub fn is_installed(task: &TaskDefinition) -> bool {
    run("schtasks", &task.query_args()).is_ok()
}

/// 这个平台支持计划任务吗？
#[must_use]
pub fn is_supported() -> bool {
    cfg!(windows)
}

/// 找到要装进任务里的可执行文件。
///
/// 优先用**和当前程序同目录**的那个：用户可能是从别处跑的 CLI，而任务里
/// 应当指向"服务"自己所在的位置。
#[must_use]
pub fn discover_service_executable() -> Option<PathBuf> {
    let mut directory = std::env::current_exe().ok()?;
    directory.pop();
    let mut candidate = directory.join("limefan-service");
    if cfg!(windows) {
        candidate.set_extension("exe");
    }
    candidate.is_file().then_some(candidate)
}

/// 找一个"看起来像服务可执行文件"的路径（诊断用）。
#[must_use]
pub fn describe_expected_executable() -> String {
    let mut candidate = Path::new("limefan-service");
    if cfg!(windows) {
        candidate = Path::new("limefan-service.exe");
    }
    candidate.display().to_string()
}

fn run(program: &str, args: &[String]) -> Result<String, String> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let output = cmd.output().map_err(|error| format!("跑 {program} 失败：{error}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if output.status.success() {
        Ok(if stdout.is_empty() { stderr } else { stdout })
    } else {
        Err(if stderr.is_empty() {
            format!("{program} 退出码 {}", output.status.code().unwrap_or(-1))
        } else {
            stderr
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service_task() -> TaskDefinition {
        TaskDefinition::for_service(
            r"C:\Program Files\LimeFan\limefan-service.exe",
            vec!["--daemon".to_string()],
        )
    }

    /// 带空格的路径**必须**加引号：不加的话 schtasks 会把路径截在第一个空格处，
    /// 于是任务指向一个不存在的程序 —— 而用户看到的只是"任务跑了但什么都没发生"。
    #[test]
    fn the_program_path_is_always_quoted() {
        let task = service_task();
        assert_eq!(task.command_line(), r#""C:\Program Files\LimeFan\limefan-service.exe" --daemon"#);
        // 路径里没有空格时也加引号：统一比"看情况"更不容易错
        let simple = TaskDefinition::for_service(r"C:\limefan-service.exe", vec![]);
        assert_eq!(simple.command_line(), r#""C:\limefan-service.exe""#);
    }

    #[test]
    fn arguments_with_spaces_are_quoted_too() {
        let task = TaskDefinition::for_service(
            r"C:\limefan-service.exe",
            vec!["--config-dir".to_string(), r"C:\My Config".to_string()],
        );
        assert_eq!(task.command_line(), r#""C:\limefan-service.exe" --config-dir "C:\My Config""#);
    }

    /// 建任务的参数：登录时启动 + 最高权限 + 覆盖。
    #[test]
    fn the_create_arguments_say_what_we_need() {
        let args = service_task().create_args();
        let joined = args.join(" ");
        assert!(joined.contains("/Create"), "{joined}");
        assert!(joined.contains("/TN LimeFan"), "{joined}");
        assert!(joined.contains("/SC ONLOGON"), "必须登录时启动：{joined}");
        assert!(joined.contains("/RL HIGHEST"), "必须最高权限，否则写不了风扇：{joined}");
        assert!(joined.contains("/F"), "已存在时要覆盖：{joined}");
        assert!(joined.contains("/DELAY 0000:30"), "要延迟避开登录高峰：{joined}");
        // `/TR` 后面那一条必须是完整命令行（含引号）
        let index = args.iter().position(|arg| arg == "/TR").expect("/TR");
        assert_eq!(args[index + 1], r#""C:\Program Files\LimeFan\limefan-service.exe" --daemon"#);
    }

    #[test]
    fn the_delay_is_formatted_the_way_schtasks_wants() {
        assert_eq!(format_delay(Duration::from_secs(30)), "0000:30");
        assert_eq!(format_delay(Duration::from_secs(90)), "0001:30");
        assert_eq!(format_delay(Duration::from_secs(0)), "0000:00");
        assert_eq!(format_delay(Duration::from_secs(3661)), "0061:01");
        assert_eq!(format_delay(Duration::from_secs(5)), "0000:05");
    }

    #[test]
    fn delete_and_query_use_the_same_task_name() {
        let task = service_task();
        assert_eq!(task.delete_args(), vec!["/Delete", "/TN", "LimeFan", "/F"]);
        let query = task.query_args();
        assert_eq!(query[0], "/Query");
        assert_eq!(query[2], "LimeFan");
        assert_eq!(task.run_args(), vec!["/Run", "/TN", "LimeFan"]);
        assert_eq!(task.end_args(), vec!["/End", "/TN", "LimeFan"]);
        // 删除与建用的是同一个名字 —— 名字不一致会删不掉、留下一个孤儿任务
        assert_eq!(task.create_args()[2], task.delete_args()[2]);
    }

    #[test]
    fn a_definition_describes_itself_for_status() {
        let task = service_task();
        let text = task.describe();
        assert!(text.contains("LimeFan"), "{text}");
        assert!(text.contains("--daemon"), "{text}");
    }

    #[test]
    fn installing_without_the_executable_present_is_a_clean_error() {
        // 这条在 CI 上验的是"错误是干净的"，而不是"能装上"
        let task = TaskDefinition::for_service("/definitely/not/here/limefan-service", vec![]);
        if is_supported() {
            // Windows 上 schtasks 会报错（程序不存在/没权限）—— 不该 panic
            let _ = install(&task);
        } else {
            let error = install(&task).unwrap_err();
            assert!(error.contains("schtasks"), "{error}");
        }
    }

    #[test]
    fn the_platform_support_flag_is_honest() {
        assert_eq!(is_supported(), cfg!(windows));
        if !is_supported() {
            // 非 Windows 上要能说清"这不是给这个平台的"
            assert!(install(&service_task()).is_err());
        }
    }
}
