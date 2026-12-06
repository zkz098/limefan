// SPDX-License-Identifier: GPL-3.0-or-later
//! 把 [`Engine`] 适配成控制面处理器。
//!
//! 这是"协议"与"引擎"之间唯一的胶水层。它做三件事：
//!
//! * 用一把 [`Mutex`] 把引擎共享给控制线程与 IPC 线程（两者都是短临界区）；
//! * 把控制面请求翻译成 [`Engine`] 的公开 API；
//! * 把 [`limefan_config::ProfileStore`] 挂上去，让 UI/CLI 能列/载/存配置档。
//!
//! 它**不驱动 tick** —— 那是引擎宿主的时钟线程的事（服务模式由 `limefan-service`
//! 起一个线程，CLI 的临时引擎模式则由 CLI 自己驱动）。这样同一套处理器既能在
//! 服务里跑，也能在测试里被手动 tick。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use limefan_config::ProfileStore;
use limefan_core::ScannerOptions;
use limefan_engine::{CalibrationResult, Engine};

use crate::protocol::{
    CTL_PROTOCOL_VERSION, CalibrationResultPayload, CtlErrorKind, CtlRequest, CtlResponse, ProfileDto,
    StatusPayload,
};
use crate::server::{CtlHandler, CtlOutcome};

/// 由引擎支撑的控制面处理器。
pub struct EngineHandler {
    engine: Arc<Mutex<Engine>>,
    store: ProfileStore,
    started: Instant,
    version: String,
    shutdown: bool,
    /// 宿主附加的提示（例如"sidecar 已重启 3 次"）。会拼到 `status.warnings` 后面。
    notes: Arc<Mutex<Vec<String>>>,
    /// 共享的收摊标志：宿主用它知道"某个客户端要求退出"。
    ///
    /// 处理器被移进服务端线程里，宿主拿不到它的 `is_shutting_down()`，
    /// 所以用一个两边都能看见的原子量。
    shutdown_flag: Arc<AtomicBool>,
    active_rule: Arc<Mutex<Option<String>>>,
    auto_rules_paused: Arc<AtomicBool>,
}

impl std::fmt::Debug for EngineHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineHandler")
            .field("store", &self.store.root().display())
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

impl EngineHandler {
    #[must_use]
    pub fn new(engine: Arc<Mutex<Engine>>, store: ProfileStore) -> Self {
        Self::shared(engine, store, Arc::new(Mutex::new(Vec::new())), Arc::new(AtomicBool::new(false)))
    }

    /// 带共享通道构造：宿主可以往里写提示、并观察到"要收摊了"。
    #[must_use]
    pub fn shared(
        engine: Arc<Mutex<Engine>>,
        store: ProfileStore,
        notes: Arc<Mutex<Vec<String>>>,
        shutdown_flag: Arc<AtomicBool>,
    ) -> Self {
        Self {
            engine,
            store,
            started: Instant::now(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            shutdown: false,
            notes,
            shutdown_flag,
            active_rule: Arc::new(Mutex::new(None)),
            auto_rules_paused: Arc::new(AtomicBool::new(false)),
        }
    }

    #[must_use]
    pub fn active_rule_slot(&self) -> &Arc<Mutex<Option<String>>> {
        &self.active_rule
    }

    #[must_use]
    pub fn auto_rules_paused(&self) -> &Arc<AtomicBool> {
        &self.auto_rules_paused
    }

    /// 宿主写提示的通道（写进去会出现在 `status.warnings` 里）。
    #[must_use]
    pub fn notes(&self) -> &Arc<Mutex<Vec<String>>> {
        &self.notes
    }

    /// 共享的收摊标志。
    #[must_use]
    pub fn shutdown_flag(&self) -> &Arc<AtomicBool> {
        &self.shutdown_flag
    }

    /// 共享的引擎句柄（宿主用它来驱动 tick）。
    #[must_use]
    pub fn engine(&self) -> &Arc<Mutex<Engine>> {
        &self.engine
    }

    #[must_use]
    pub fn store(&self) -> &ProfileStore {
        &self.store
    }

    /// 宿主是否收到了 `Shutdown`。
    #[must_use]
    pub const fn is_shutting_down(&self) -> bool {
        self.shutdown
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Engine> {
        self.engine.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn status(&self) -> CtlResponse {
        let engine = self.lock();
        let snapshot = engine.snapshot();
        let config = engine.config();
        // 控制点数量取自**配置**而不是快照：快照在第一个 tick 之前是空的，
        // 用它会让状态页在刚启动时显示 0 个控制点。
        let control_count = config.controls.len();
        let enabled = config.controls.iter().filter(|control| control.enabled).count();
        let payload = StatusPayload {
            version: self.version.clone(),
            ticks: snapshot.seq,
            uptime_seconds: self.started.elapsed().as_secs(),
            backend: engine.backend_name().to_string(),
            warnings: {
                let mut warnings = engine.hardware_warnings().to_vec();
                // 宿主的提示（监督者状态之类）排在后面：后端的警告更重要。
                if let Ok(notes) = self.notes.lock() {
                    warnings.extend(notes.iter().cloned());
                }
                warnings
            },
            control_count,
            enabled_controls: enabled,
            calibration: engine.calibration_status(),
            current_profile: self.store.current().ok().flatten(),
            emergency_mode: engine.emergency_mode(),
            active_rule: self.active_rule.lock().ok().and_then(|guard| guard.clone()),
        };
        CtlResponse::succeed().with(|response| response.status = Some(payload))
    }

    fn profiles(&self) -> CtlResponse {
        match self.store.list() {
            Ok(profiles) => {
                let dtos: Vec<ProfileDto> = profiles
                    .into_iter()
                    .map(|profile| ProfileDto {
                        name: profile.name,
                        curves: profile.curves,
                        controls: profile.controls,
                        custom_sensors: profile.custom_sensors,
                        current: profile.current,
                        error: profile.error,
                    })
                    .collect();
                CtlResponse::succeed().with(|response| response.profiles = Some(dtos))
            }
            Err(error) => CtlResponse::failure(CtlErrorKind::Internal, error.to_string()),
        }
    }

    fn load_profile(&self, name: &str) -> CtlResponse {
        let config = match self.store.load(name) {
            Ok(config) => config,
            Err(error) => {
                return CtlResponse::failure(
                    CtlErrorKind::UnknownProfile,
                    format!("找不到配置档 `{name}`：{error}"),
                );
            }
        };
        let mut engine = self.lock();
        match engine.apply_config(config) {
            Ok(issues) => {
                // 载入成功也把"校验提示"带上，让 UI 能显示。
                if let Err(error) = self.store.set_current(Some(name)) {
                    return CtlResponse::failure(CtlErrorKind::Internal, error.to_string());
                }
                CtlResponse::succeed().with(|response| response.warnings = issues)
            }
            Err(error) => CtlResponse::failure(CtlErrorKind::Engine, error.to_string()),
        }
    }

    fn save_profile(&self, name: &str, toml: &str) -> CtlResponse {
        let config = match limefan_config::parse(toml) {
            Ok(config) => config,
            Err(error) => {
                return CtlResponse::failure(CtlErrorKind::InvalidRequest, error.to_string());
            }
        };
        match self.store.save(name, &config) {
            Ok(path) => CtlResponse::succeed()
                .with(|response| response.warnings = vec![format!("已写入 {}", path.display())]),
            Err(error) => CtlResponse::failure(CtlErrorKind::Internal, error.to_string()),
        }
    }

    fn assign_curve(&self, control: &str, curve: Option<String>) -> CtlResponse {
        let mut engine = self.lock();
        if let Some(name) = &curve
            && engine.config().curve(name).is_none()
        {
            return CtlResponse::failure(CtlErrorKind::UnknownCurve, format!("没有这条曲线：{name}"));
        }
        if engine.assign_curve(control, curve) {
            CtlResponse::succeed()
        } else {
            CtlResponse::failure(CtlErrorKind::UnknownControl, format!("没有这个控制点：{control}"))
        }
    }

    fn start_calibration(&self, control: &str, fast: bool) -> CtlResponse {
        let options = if fast { ScannerOptions::fast() } else { ScannerOptions::default() };
        let mut engine = self.lock();
        match engine.start_calibration(control, options) {
            Ok(()) => CtlResponse::succeed(),
            Err(error) => {
                let kind = match error {
                    limefan_engine::EngineError::UnknownControl(_) => CtlErrorKind::UnknownControl,
                    limefan_engine::EngineError::NoPairedSensor { .. } => CtlErrorKind::InvalidRequest,
                    limefan_engine::EngineError::CalibrationInProgress => CtlErrorKind::Calibration,
                    _ => CtlErrorKind::Engine,
                };
                CtlResponse::failure(kind, error.to_string())
            }
        }
    }

    fn take_calibration_result(&self) -> CtlResponse {
        let mut engine = self.lock();
        let payload = engine.take_calibration_result().map(|result| match result {
            CalibrationResult::Done { control, outcome } => {
                CalibrationResultPayload::Done { control, outcome }
            }
            CalibrationResult::Aborted { control, reason } => {
                CalibrationResultPayload::Aborted { control, reason }
            }
        });
        CtlResponse::succeed().with(|response| response.result = payload)
    }

    fn snapshot(&self) -> CtlResponse {
        let engine = self.lock();
        let snapshot = engine.snapshot().clone();
        let calibration = engine.calibration_status();
        CtlResponse::succeed().with(|response| {
            response.snapshot = Some(snapshot);
            response.calibration = calibration;
        })
    }
}

impl CtlHandler for EngineHandler {
    fn handle(&mut self, request: CtlRequest) -> CtlOutcome {
        let response = match request {
            CtlRequest::Hello { protocol, .. } => self.handle_hello(protocol),
            CtlRequest::Status => self.status(),
            CtlRequest::Snapshot => self.snapshot(),
            CtlRequest::TakeCalibrationResult => self.take_calibration_result(),
            CtlRequest::Profiles => self.profiles(),
            CtlRequest::Config => self.handle_get_config(),
            CtlRequest::ApplyConfig { toml } => self.handle_apply_config(&toml),
            CtlRequest::LoadProfile { name } => self.load_profile(&name),
            CtlRequest::SaveProfile { name, toml } => self.save_profile(&name, &toml),
            CtlRequest::AssignCurve { control, curve } => self.assign_curve(&control, curve),
            CtlRequest::SetEnabled { control, enabled } => self.handle_set_enabled(&control, enabled),
            CtlRequest::SetManual { control, percent } => self.handle_set_manual(&control, percent),
            CtlRequest::SetForceApply { control, force } => self.handle_set_force_apply(&control, force),
            CtlRequest::StartCalibration { control, fast } => self.start_calibration(&control, fast),
            CtlRequest::CancelCalibration => self.handle_cancel_calibration(),
            CtlRequest::RestoreAll => {
                self.lock().restore_all();
                CtlResponse::succeed()
            }
            CtlRequest::SetEmergencyMode { active } => {
                self.lock().set_emergency_mode(active);
                CtlResponse::succeed()
            }
            CtlRequest::Rules => match limefan_config::load_rules(self.store.root()) {
                Ok(cfg) => CtlResponse::succeed().with(|response| response.rules = Some(cfg.rules)),
                Err(error) => CtlResponse::failure(CtlErrorKind::Internal, error.to_string()),
            },
            CtlRequest::SaveRules { rules } => {
                let cfg = limefan_config::RulesConfig { rules };
                match limefan_config::save_rules(self.store.root(), &cfg) {
                    Ok(_) => CtlResponse::succeed(),
                    Err(error) => CtlResponse::failure(CtlErrorKind::Internal, error.to_string()),
                }
            }
            CtlRequest::SetAutoRulesPaused { paused } => {
                self.auto_rules_paused.store(paused, Ordering::Relaxed);
                if paused && let Ok(mut guard) = self.active_rule.lock() {
                    *guard = None;
                }
                CtlResponse::succeed()
            }
            CtlRequest::RestoreControl { control } => self.handle_restore_control(&control),
            CtlRequest::Shutdown => {
                self.shutdown = true;
                self.shutdown_flag.store(true, Ordering::Relaxed);
                CtlResponse::succeed()
            }
        };
        CtlOutcome::reply(response)
    }
}

impl EngineHandler {
    fn handle_hello(&self, protocol: u32) -> CtlResponse {
        if protocol != CTL_PROTOCOL_VERSION {
            return CtlResponse::failure(
                CtlErrorKind::InvalidRequest,
                format!("协议版本不匹配：客户端是 v{protocol}，本程序需要 v{CTL_PROTOCOL_VERSION}"),
            );
        }
        let mut response = self.status();
        response.protocol = Some(CTL_PROTOCOL_VERSION);
        response
    }

    fn handle_get_config(&self) -> CtlResponse {
        match limefan_config::to_toml_string(&self.lock().config()) {
            Ok(toml) => CtlResponse::succeed().with(|response| response.config = Some(toml)),
            Err(error) => CtlResponse::failure(CtlErrorKind::Internal, error.to_string()),
        }
    }

    fn handle_apply_config(&self, toml: &str) -> CtlResponse {
        match limefan_config::parse(toml) {
            Ok(config) => match self.lock().apply_config(config) {
                Ok(issues) => CtlResponse::succeed().with(|response| response.warnings = issues),
                Err(error) => CtlResponse::failure(CtlErrorKind::Engine, error.to_string()),
            },
            Err(error) => {
                CtlResponse::failure(CtlErrorKind::InvalidRequest, format!("配置解析失败：{error}"))
            }
        }
    }

    fn handle_set_enabled(&self, control: &str, enabled: bool) -> CtlResponse {
        if self.lock().set_enabled(control, enabled) {
            CtlResponse::succeed()
        } else {
            CtlResponse::failure(CtlErrorKind::UnknownControl, format!("没有这个控制点：{control}"))
        }
    }

    fn handle_set_manual(&self, control: &str, percent: f32) -> CtlResponse {
        if !(0.0..=100.0).contains(&percent) || !percent.is_finite() {
            return CtlResponse::failure(
                CtlErrorKind::InvalidRequest,
                format!("占空比必须落在 0..=100，收到 {percent}"),
            );
        }
        if self.lock().set_manual(control, percent) {
            CtlResponse::succeed()
        } else {
            CtlResponse::failure(CtlErrorKind::UnknownControl, format!("没有这个控制点：{control}"))
        }
    }

    fn handle_set_force_apply(&self, control: &str, force: bool) -> CtlResponse {
        if self.lock().set_force_apply(control, force) {
            CtlResponse::succeed()
        } else {
            CtlResponse::failure(CtlErrorKind::UnknownControl, format!("没有这个控制点：{control}"))
        }
    }

    fn handle_cancel_calibration(&self) -> CtlResponse {
        if self.lock().cancel_calibration() {
            CtlResponse::succeed()
        } else {
            CtlResponse::failure(CtlErrorKind::Calibration, "当前没有正在进行的校准")
        }
    }

    fn handle_restore_control(&self, control: &str) -> CtlResponse {
        if self.lock().restore_control(control) {
            CtlResponse::succeed()
        } else {
            CtlResponse::failure(CtlErrorKind::UnknownControl, format!("没有这个控制点：{control}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use limefan_engine::{LimefanConfig, MockHardware};

    fn handler() -> (EngineHandler, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = ProfileStore::open(dir.path().join("limefan"));
        let hardware = MockHardware::typical();
        // `Engine::new` 自己会 open()，这里不用手动调
        let engine = Engine::new(Box::new(hardware), LimefanConfig::empty()).unwrap();
        (EngineHandler::new(Arc::new(Mutex::new(engine)), store), dir)
    }

    fn status_of(handler: &mut EngineHandler) -> StatusPayload {
        let outcome = handler.handle(CtlRequest::Status);
        assert!(outcome.response.ok);
        outcome.response.status.unwrap()
    }

    #[test]
    fn status_reports_the_engine_and_the_backend() {
        let (mut handler, _dir) = handler();
        let status = status_of(&mut handler);
        assert_eq!(status.backend, "mock-nct6687", "后端名应当透传出来");
        assert_eq!(status.control_count, 2, "典型模拟硬件有两个控制点");
        assert_eq!(status.enabled_controls, 0, "空配置里没有启用的控制点");
        assert!(status.warnings.is_empty());
        assert!(status.calibration.is_none());
        assert_eq!(status.version, env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn hello_checks_the_protocol_version() {
        let (mut handler, _dir) = handler();
        let ok = handler.handle(CtlRequest::Hello { protocol: CTL_PROTOCOL_VERSION, client: "x".into() });
        assert!(ok.response.ok);
        assert_eq!(ok.response.protocol, Some(CTL_PROTOCOL_VERSION));

        let bad = handler.handle(CtlRequest::Hello { protocol: 99, client: "x".into() });
        assert!(!bad.response.ok);
        assert!(bad.response.error.unwrap().contains("协议版本不匹配"));
    }

    #[test]
    fn unknown_controls_are_typed_errors() {
        let (mut handler, _dir) = handler();
        for request in [
            CtlRequest::SetEnabled { control: "/nope".into(), enabled: true },
            CtlRequest::SetManual { control: "/nope".into(), percent: 50.0 },
            CtlRequest::SetForceApply { control: "/nope".into(), force: true },
            CtlRequest::AssignCurve { control: "/nope".into(), curve: None },
        ] {
            let outcome = handler.handle(request);
            assert!(!outcome.response.ok);
            assert_eq!(
                outcome.response.error_kind.as_deref(),
                Some("unknownControl"),
                "{:?}",
                outcome.response
            );
        }
    }

    #[test]
    fn an_out_of_range_manual_percent_is_rejected() {
        let (mut handler, _dir) = handler();
        let outcome = handler.handle(CtlRequest::SetManual { control: "/a".into(), percent: 250.0 });
        assert_eq!(outcome.response.error_kind.as_deref(), Some("invalidRequest"));
    }

    #[test]
    fn assigning_an_unknown_curve_is_typed() {
        let (mut handler, _dir) = handler();
        let outcome = handler.handle(CtlRequest::AssignCurve {
            control: "/lpc/nct6687d/control/0".into(),
            curve: Some("不存在".into()),
        });
        assert_eq!(outcome.response.error_kind.as_deref(), Some("unknownCurve"));
    }

    #[test]
    fn profile_round_trip_through_the_handler() {
        let (mut handler, _dir) = handler();
        let toml = limefan_config::to_toml_string(&LimefanConfig::empty()).unwrap();

        let saved = handler.handle(CtlRequest::SaveProfile { name: "测试".into(), toml });
        assert!(saved.response.ok, "{:?}", saved.response);

        let listed = handler.handle(CtlRequest::Profiles);
        let profiles = listed.response.profiles.unwrap();
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].name, "测试");

        let loaded = handler.handle(CtlRequest::LoadProfile { name: "测试".into() });
        assert!(loaded.response.ok, "{:?}", loaded.response);

        let missing = handler.handle(CtlRequest::LoadProfile { name: "没有".into() });
        assert_eq!(missing.response.error_kind.as_deref(), Some("unknownProfile"));
    }

    #[test]
    fn calibration_errors_are_typed() {
        let (mut handler, _dir) = handler();
        // 空配置里没有控制点 → unknownControl
        let outcome = handler.handle(CtlRequest::StartCalibration { control: "/nope".into(), fast: true });
        assert_eq!(outcome.response.error_kind.as_deref(), Some("unknownControl"));

        // 没有校准时取消 → calibration
        let outcome = handler.handle(CtlRequest::CancelCalibration);
        assert_eq!(outcome.response.error_kind.as_deref(), Some("calibration"));
    }

    #[test]
    fn shutdown_asks_the_host_to_stop() {
        let (mut handler, _dir) = handler();
        assert!(!handler.is_shutting_down());
        let outcome = handler.handle(CtlRequest::Shutdown);
        assert!(outcome.response.ok);
        assert!(handler.is_shutting_down());
    }
}
