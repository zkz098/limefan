// SPDX-License-Identifier: GPL-3.0-or-later
//! 控制面客户端：UI/CLI 用它跟引擎说话。

use std::time::Duration;

use limefan_core::CalibrationProgress;
use limefan_engine::Snapshot;
use limefan_ipc::transport::Connection;
use limefan_ipc::{IpcError, PipeName};

use crate::protocol::{
    CTL_PROTOCOL_VERSION, CalibrationResultPayload, CtlRequest, CtlResponse, ProfileDto, StatusPayload,
};

/// 默认超时。控制面的请求都是"改配置 / 读快照"，不该慢；
/// 只有 `StartCalibration` 之类的会立刻返回，所以不需要长超时。
pub const CTL_TIMEOUT: Duration = Duration::from_millis(3000);

/// 控制面客户端。
#[derive(Debug)]
pub struct CtlClient {
    connection: Connection<CtlResponse>,
    engine_version: Option<String>,
    warnings: Vec<String>,
}

impl CtlClient {
    /// 连接并握手。
    pub fn connect(pipe: &PipeName, timeout: Duration) -> Result<Self, IpcError> {
        let mut connection = Connection::<CtlResponse>::connect(pipe, timeout)?;
        let response = connection.request(&CtlRequest::Hello {
            protocol: CTL_PROTOCOL_VERSION,
            client: format!("limefan/{}", env!("CARGO_PKG_VERSION")),
        })?;
        if let Some(version) = response.protocol
            && version != CTL_PROTOCOL_VERSION
        {
            return Err(IpcError::ProtocolMismatch { theirs: version, ours: CTL_PROTOCOL_VERSION });
        }
        let engine_version = response.status.as_ref().map(|status| status.version.clone());
        let warnings = response.warnings;
        Ok(Self { connection, engine_version, warnings })
    }

    #[must_use]
    pub fn pipe(&self) -> &PipeName {
        self.connection.pipe()
    }

    /// 引擎版本（握手时拿到的，可能为空）。
    #[must_use]
    pub fn engine_version(&self) -> Option<&str> {
        self.engine_version.as_deref()
    }

    /// 握手时引擎给出的提示。
    #[must_use]
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    pub fn set_timeout(&mut self, timeout: Duration) {
        self.connection.set_timeout(timeout);
    }

    fn call(&mut self, request: CtlRequest) -> Result<CtlResponse, IpcError> {
        self.connection.request(&request)
    }

    pub fn status(&mut self) -> Result<StatusPayload, IpcError> {
        let response = self.call(CtlRequest::Status)?;
        response.status.ok_or(IpcError::Incomplete("status"))
    }

    pub fn snapshot(&mut self) -> Result<Snapshot, IpcError> {
        let response = self.call(CtlRequest::Snapshot)?;
        response.snapshot.ok_or(IpcError::Incomplete("snapshot"))
    }

    pub fn calibration(&mut self) -> Result<Option<CalibrationProgress>, IpcError> {
        let response = self.call(CtlRequest::Snapshot)?;
        Ok(response.calibration)
    }

    /// 取走已结束的校准结果（`None` 表示还没有结果）。
    pub fn take_calibration_result(&mut self) -> Result<Option<CalibrationResultPayload>, IpcError> {
        let response = self.call(CtlRequest::TakeCalibrationResult)?;
        Ok(response.result)
    }

    /// 取当前生效的配置（TOML 文本）。
    pub fn config_toml(&mut self) -> Result<String, IpcError> {
        let response = self.call(CtlRequest::Config)?;
        response.config.ok_or(IpcError::Incomplete("config"))
    }

    /// 临时应用一份配置（不落盘）。返回校验提示。
    pub fn apply_config(&mut self, toml: &str) -> Result<Vec<String>, IpcError> {
        let response = self.call(CtlRequest::ApplyConfig { toml: toml.to_string() })?;
        Ok(response.warnings)
    }

    pub fn profiles(&mut self) -> Result<Vec<ProfileDto>, IpcError> {
        let response = self.call(CtlRequest::Profiles)?;
        response.profiles.ok_or(IpcError::Incomplete("profiles"))
    }

    pub fn load_profile(&mut self, name: &str) -> Result<Vec<String>, IpcError> {
        let response = self.call(CtlRequest::LoadProfile { name: name.to_string() })?;
        Ok(response.warnings)
    }

    pub fn save_profile(&mut self, name: &str, toml: &str) -> Result<(), IpcError> {
        self.call(CtlRequest::SaveProfile { name: name.to_string(), toml: toml.to_string() })?;
        Ok(())
    }

    pub fn set_enabled(&mut self, control: &str, enabled: bool) -> Result<(), IpcError> {
        self.call(CtlRequest::SetEnabled { control: control.to_string(), enabled })?;
        Ok(())
    }

    pub fn set_manual(&mut self, control: &str, percent: f32) -> Result<(), IpcError> {
        self.call(CtlRequest::SetManual { control: control.to_string(), percent })?;
        Ok(())
    }

    pub fn assign_curve(&mut self, control: &str, curve: Option<String>) -> Result<(), IpcError> {
        self.call(CtlRequest::AssignCurve { control: control.to_string(), curve })?;
        Ok(())
    }

    pub fn set_force_apply(&mut self, control: &str, force: bool) -> Result<(), IpcError> {
        self.call(CtlRequest::SetForceApply { control: control.to_string(), force })?;
        Ok(())
    }

    pub fn start_calibration(&mut self, control: &str, fast: bool) -> Result<(), IpcError> {
        self.call(CtlRequest::StartCalibration { control: control.to_string(), fast })?;
        Ok(())
    }

    pub fn cancel_calibration(&mut self) -> Result<(), IpcError> {
        self.call(CtlRequest::CancelCalibration)?;
        Ok(())
    }

    /// 把一个控制点交还固件。
    pub fn restore_control(&mut self, control: &str) -> Result<(), IpcError> {
        self.call(CtlRequest::RestoreControl { control: control.to_string() })?;
        Ok(())
    }

    pub fn restore_all(&mut self) -> Result<(), IpcError> {
        self.call(CtlRequest::RestoreAll)?;
        Ok(())
    }

    pub fn set_emergency_mode(&mut self, active: bool) -> Result<(), IpcError> {
        self.call(CtlRequest::SetEmergencyMode { active })?;
        Ok(())
    }

    pub fn rules(&mut self) -> Result<Vec<limefan_config::AutoProfileRule>, IpcError> {
        let response = self.call(CtlRequest::Rules)?;
        Ok(response.rules.unwrap_or_default())
    }

    pub fn save_rules(&mut self, rules: Vec<limefan_config::AutoProfileRule>) -> Result<(), IpcError> {
        self.call(CtlRequest::SaveRules { rules })?;
        Ok(())
    }

    pub fn set_auto_rules_paused(&mut self, paused: bool) -> Result<(), IpcError> {
        self.call(CtlRequest::SetAutoRulesPaused { paused })?;
        Ok(())
    }

    pub fn shutdown(&mut self) -> Result<(), IpcError> {
        self.call(CtlRequest::Shutdown)?;
        Ok(())
    }
}

/// 带重试的连接（等引擎宿主启动用）。
pub fn connect_with_retry(
    pipe: &PipeName,
    timeout: Duration,
    attempts: u32,
    delay: Duration,
) -> Result<CtlClient, IpcError> {
    let mut last = None;
    for attempt in 0..attempts.max(1) {
        match CtlClient::connect(pipe, timeout) {
            Ok(client) => return Ok(client),
            Err(error) => {
                last = Some(error);
                if attempt + 1 < attempts {
                    std::thread::sleep(delay);
                }
            }
        }
    }
    Err(last.unwrap_or_else(|| IpcError::Connect {
        pipe: pipe.to_string(),
        source: std::io::Error::new(std::io::ErrorKind::NotFound, "no attempt was made"),
    }))
}
