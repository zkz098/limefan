// SPDX-License-Identifier: GPL-3.0-or-later
//! 真正的 Windows 服务模式（SCM）。
//!
//! 相比计划任务模式，Windows 服务在系统启动、无人登录时即以 `LocalSystem` 运行，
//! 并接入 Windows Service Control Manager（SCM）的启动、停止、关机生命周期。
//!
//! * 安装 / 卸载 / 启停 / 查询的参数构造全部是纯函数，可在 Linux 上单测；
//! * 运行时通过 `StartServiceCtrlDispatcherW` 注册控制处理器，收到 `STOP` / `SHUTDOWN`
//!   时触发引擎的干净退出标志，确保风扇控制权交还主板固件。

#![allow(unsafe_code)]

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// Windows 服务注册名。
pub const SERVICE_NAME: &str = "LimeFanService";
/// 服务管理器中显示的友好名称。
pub const DISPLAY_NAME: &str = "LimeFan Fan Control Service";
/// 服务描述。
pub const DESCRIPTION: &str = "limefan 硬件风扇控制常驻服务（安全控温与固件交还）";

/// Windows 服务定义（纯数据结构，便于跨平台单测）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsServiceDefinition {
    pub name: String,
    pub display_name: String,
    pub description: String,
    pub executable: PathBuf,
    pub arguments: Vec<String>,
    pub delayed_auto_start: bool,
}

impl WindowsServiceDefinition {
    /// 为 `limefan-service.exe` 构造默认 Windows 服务定义。
    #[must_use]
    pub fn for_service(executable: impl Into<PathBuf>, extra_args: Vec<String>) -> Self {
        let mut arguments = vec!["--windows-service".to_string()];
        arguments.extend(extra_args);
        Self {
            name: SERVICE_NAME.to_string(),
            display_name: DISPLAY_NAME.to_string(),
            description: DESCRIPTION.to_string(),
            executable: executable.into(),
            arguments,
            delayed_auto_start: true,
        }
    }

    /// 供 `sc create` 使用的 `binPath=` 命令行字符串。
    #[must_use]
    pub fn bin_path(&self) -> String {
        let mut line = format!("\"{}\"", self.executable.display());
        for arg in &self.arguments {
            line.push(' ');
            if arg.contains(' ') {
                line.push('"');
                line.push_str(arg);
                line.push('"');
            } else {
                line.push_str(arg);
            }
        }
        line
    }

    /// `sc create` 参数。
    #[must_use]
    pub fn create_args(&self) -> Vec<String> {
        let start = if self.delayed_auto_start { "delayed-auto" } else { "auto" };
        vec![
            "create".to_string(),
            self.name.clone(),
            format!("binPath= {}", self.bin_path()),
            format!("DisplayName= {}", self.display_name),
            format!("start= {start}"),
        ]
    }

    /// `sc description` 参数。
    #[must_use]
    pub fn description_args(&self) -> Vec<String> {
        vec!["description".to_string(), self.name.clone(), self.description.clone()]
    }

    /// `sc failure` 参数：异常退出后自动重启。
    #[must_use]
    pub fn failure_args(&self) -> Vec<String> {
        vec![
            "failure".to_string(),
            self.name.clone(),
            "reset=".to_string(),
            "86400".to_string(),
            "actions=".to_string(),
            "restart/5000/restart/10000/restart/30000".to_string(),
        ]
    }

    /// `sc start` 参数。
    #[must_use]
    pub fn start_args(&self) -> Vec<String> {
        vec!["start".to_string(), self.name.clone()]
    }

    /// `sc stop` 参数。
    #[must_use]
    pub fn stop_args(&self) -> Vec<String> {
        vec!["stop".to_string(), self.name.clone()]
    }

    /// `sc delete` 参数。
    #[must_use]
    pub fn delete_args(&self) -> Vec<String> {
        vec!["delete".to_string(), self.name.clone()]
    }

    /// `sc query` 参数。
    #[must_use]
    pub fn query_args(&self) -> Vec<String> {
        vec!["query".to_string(), self.name.clone()]
    }

    /// 供状态打印的一行描述。
    #[must_use]
    pub fn describe(&self) -> String {
        format!("{} ({}) → {}", self.name, self.display_name, self.bin_path())
    }
}

/// 当前平台是否支持 Windows 服务模式。
#[must_use]
pub const fn is_supported() -> bool {
    cfg!(windows)
}

/// 安装 Windows 服务（并写入描述与失败自动重启策略）。
pub fn install(def: &WindowsServiceDefinition) -> Result<String, String> {
    let mut out = run_sc(&def.create_args())?;
    let _ = run_sc(&def.description_args());
    let _ = run_sc(&def.failure_args());
    if out.is_empty() {
        out = format!("已注册 Windows 服务 {}", def.name);
    }
    Ok(out)
}

/// 停止并卸载 Windows 服务。
pub fn uninstall(def: &WindowsServiceDefinition) -> Result<String, String> {
    let _ = run_sc(&def.stop_args());
    run_sc(&def.delete_args())
}

/// 启动 Windows 服务。
pub fn start(def: &WindowsServiceDefinition) -> Result<String, String> {
    run_sc(&def.start_args())
}

/// 停止 Windows 服务。
pub fn stop(def: &WindowsServiceDefinition) -> Result<String, String> {
    run_sc(&def.stop_args())
}

/// 检查 Windows 服务是否已注册。
#[must_use]
pub fn is_installed(def: &WindowsServiceDefinition) -> bool {
    run_sc(&def.query_args()).is_ok()
}

fn run_sc(args: &[String]) -> Result<String, String> {
    let mut cmd = Command::new("sc.exe");
    cmd.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let output = cmd.output().map_err(|error| format!("无法执行 sc.exe：{error}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if output.status.success() {
        Ok(stdout)
    } else {
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        Err(if detail.is_empty() { format!("sc.exe 退出码 {:?}", output.status.code()) } else { detail })
    }
}

// ------------------------------------------------------------------ SCM 运行时

/// 将引擎的退出标志挂载给 SCM 停止回调；SCM 收到 `STOP`/`SHUTDOWN` 时置位。
static SHUTDOWN_HANDLE: OnceLock<Mutex<Option<Arc<AtomicBool>>>> = OnceLock::new();

pub fn attach_shutdown_handle(handle: Arc<AtomicBool>) {
    let slot = SHUTDOWN_HANDLE.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = slot.lock() {
        *guard = Some(handle);
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn trigger_shutdown() {
    if let Some(slot) = SHUTDOWN_HANDLE.get()
        && let Ok(guard) = slot.lock()
        && let Some(flag) = guard.as_ref()
    {
        flag.store(true, Ordering::SeqCst);
    }
}

/// 在 Windows SCM 下运行服务主循环；非 Windows 平台返回明确错误。
#[cfg(not(windows))]
pub fn run_dispatcher<F>(_service_name: &str, _runner: F) -> Result<(), String>
where
    F: FnOnce() -> Result<(), String> + Send + 'static,
{
    Err("Windows 服务模式（--windows-service）仅在 Windows 平台上受支持".to_string())
}

#[cfg(windows)]
pub fn run_dispatcher<F>(service_name: &str, runner: F) -> Result<(), String>
where
    F: FnOnce() -> Result<(), String> + Send + 'static,
{
    scm::run_dispatcher(service_name, runner)
}

#[cfg(windows)]
mod scm {
    use std::ffi::c_void;
    use std::sync::Mutex;

    use windows_sys::Win32::Foundation::{ERROR_CALL_NOT_IMPLEMENTED, NO_ERROR};
    use windows_sys::Win32::System::Services::{
        RegisterServiceCtrlHandlerExW, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP,
        SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_RUNNING,
        SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_HANDLE, SERVICE_STOP_PENDING, SERVICE_STOPPED,
        SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, SetServiceStatus, StartServiceCtrlDispatcherW,
    };

    type RunnerBox = Box<dyn FnOnce() -> Result<(), String> + Send + 'static>;

    struct ScmContext {
        service_name_wide: Vec<u16>,
        runner: Option<RunnerBox>,
        status_handle: SERVICE_STATUS_HANDLE,
        result: Result<(), String>,
    }

    // SAFETY: `status_handle` 仅由 SCM 回调和 service_main 线程在互斥锁保护下读取/更新。
    unsafe impl Send for ScmContext {}

    static CONTEXT: Mutex<Option<ScmContext>> = Mutex::new(None);

    pub(super) fn run_dispatcher<F>(service_name: &str, runner: F) -> Result<(), String>
    where
        F: FnOnce() -> Result<(), String> + Send + 'static,
    {
        let mut wide: Vec<u16> = service_name.encode_utf16().collect();
        wide.push(0);

        {
            let mut guard = CONTEXT.lock().map_err(|_| "SCM 上下文锁已损坏".to_string())?;
            *guard = Some(ScmContext {
                service_name_wide: wide.clone(),
                runner: Some(Box::new(runner)),
                status_handle: std::ptr::null_mut(),
                result: Ok(()),
            });
        }

        let table = [
            SERVICE_TABLE_ENTRYW { lpServiceName: wide.as_mut_ptr(), lpServiceProc: Some(service_main) },
            SERVICE_TABLE_ENTRYW { lpServiceName: std::ptr::null_mut(), lpServiceProc: None },
        ];

        // SAFETY: `table` 以空项结尾且 `wide` 在整个 `StartServiceCtrlDispatcherW` 阻塞期间有效。
        let ok = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
        if ok == 0 {
            return Err(
                "StartServiceCtrlDispatcherW 失败：--windows-service 必须由 Windows 服务管理器 (SCM) 启动；交互运行请使用 --daemon"
                    .to_string(),
            );
        }

        let mut guard = CONTEXT.lock().map_err(|_| "SCM 上下文锁已损坏".to_string())?;
        guard.take().map_or(Ok(()), |ctx| ctx.result)
    }

    fn set_status(handle: SERVICE_STATUS_HANDLE, current_state: u32, exit_code: u32, wait_hint: u32) {
        if handle.is_null() {
            return;
        }
        let controls_accepted =
            if current_state == SERVICE_RUNNING { SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN } else { 0 };
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: current_state,
            dwControlsAccepted: controls_accepted,
            dwWin32ExitCode: exit_code,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: 0,
            dwWaitHint: wait_hint,
        };
        // SAFETY: `handle` 来自 `RegisterServiceCtrlHandlerExW`，`status` 生命周期覆盖调用。
        unsafe {
            let _ = SetServiceStatus(handle, &raw const status);
        }
    }

    unsafe extern "system" fn ctrl_handler(
        control: u32,
        _event_type: u32,
        _event_data: *mut c_void,
        _context: *mut c_void,
    ) -> u32 {
        match control {
            SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
                if let Ok(guard) = CONTEXT.lock()
                    && let Some(ctx) = guard.as_ref()
                {
                    set_status(ctx.status_handle, SERVICE_STOP_PENDING, NO_ERROR, 10_000);
                }
                super::trigger_shutdown();
                NO_ERROR
            }
            SERVICE_CONTROL_INTERROGATE => NO_ERROR,
            _ => ERROR_CALL_NOT_IMPLEMENTED,
        }
    }

    unsafe extern "system" fn service_main(_argc: u32, _argv: *mut *mut u16) {
        let (name_wide, runner) = {
            let Ok(mut guard) = CONTEXT.lock() else {
                return;
            };
            let Some(ctx) = guard.as_mut() else {
                return;
            };
            (ctx.service_name_wide.clone(), ctx.runner.take())
        };

        // SAFETY: `name_wide` 以 NUL 结尾，`ctrl_handler` 为合法 `extern "system"` 回调。
        let handle = unsafe {
            RegisterServiceCtrlHandlerExW(name_wide.as_ptr(), Some(ctrl_handler), std::ptr::null_mut())
        };
        if handle.is_null() {
            return;
        }

        if let Ok(mut guard) = CONTEXT.lock()
            && let Some(ctx) = guard.as_mut()
        {
            ctx.status_handle = handle;
        }

        set_status(handle, SERVICE_START_PENDING, NO_ERROR, 5_000);
        set_status(handle, SERVICE_RUNNING, NO_ERROR, 0);

        let run_result = match runner {
            Some(f) => f(),
            None => Err("SCM 服务入口重复调用".to_string()),
        };

        let exit_code = if run_result.is_ok() { NO_ERROR } else { 1 };
        if let Ok(mut guard) = CONTEXT.lock()
            && let Some(ctx) = guard.as_mut()
        {
            ctx.result = run_result;
        }
        set_status(handle, SERVICE_STOPPED, exit_code, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_valid_sc_commands_for_paths_with_spaces() {
        let def = WindowsServiceDefinition::for_service(
            r"C:\Program Files\LimeFan\limefan-service.exe",
            vec!["--backend".into(), "auto".into()],
        );
        assert_eq!(
            def.bin_path(),
            r#""C:\Program Files\LimeFan\limefan-service.exe" --windows-service --backend auto"#
        );
        let create = def.create_args();
        assert_eq!(create[0], "create");
        assert_eq!(create[1], SERVICE_NAME);
        assert!(create.iter().any(|a| a == "start= delayed-auto"));
        assert!(def.failure_args().contains(&"restart/5000/restart/10000/restart/30000".to_string()));
        assert_eq!(def.start_args(), vec!["start", SERVICE_NAME]);
        assert_eq!(def.stop_args(), vec!["stop", SERVICE_NAME]);
        assert_eq!(def.delete_args(), vec!["delete", SERVICE_NAME]);
    }
}
