// SPDX-License-Identifier: GPL-3.0-or-later
//! 与引擎之间的桥。
//!
//! # 为什么是"拉"而不是"推"
//!
//! 控制面是请求/响应式的（`limefan-ctl`）。推送要引入订阅状态、断线重连、背压，
//! 而 UI 每 500ms 拉一次快照的开销完全可以忽略（JSON 几 KB）。
//! 等真有"多窗口同步"这类需求时再说。
//!
//! # 线程模型
//!
//! [`CtlClient`] 不是 `Sync`，所以**一个后台线程独占它**：
//!
//! ```text
//!   UI 线程（Slint）                后台线程
//!   回调 → mpsc 发命令  ──────►  收命令 → 发给引擎
//!   invoke_from_event_loop ◄──  拉快照 → 回填模型
//! ```
//!
//! 这样"所有网络/管道调用都在一个线程上"这条约束一直成立，而且 UI 永远不会
//! 因为引擎卡住而卡住（超时由客户端负责）。

use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use limefan_ctl::{CtlClient, StatusPayload};
use limefan_engine::Snapshot;

/// 拉快照的间隔。比引擎的 tick（1 秒）快一倍：界面上的数字不会"隔一拍才动"，
/// 而 500ms 的管道往返对一个每秒写几次寄存器的程序毫无压力。
pub const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// 界面发下来的命令。
#[derive(Debug, Clone, PartialEq)]
pub enum UiCommand {
    SetEnabled {
        control: String,
        enabled: bool,
    },
    SetManual {
        control: String,
        percent: f32,
    },
    Restore {
        control: String,
    },
    /// 保存一条曲线的点（写回配置档）。
    SaveCurve {
        name: String,
        points: Vec<limefan_core::CurvePoint>,
    },
    /// 保存/更新一条完整曲线定义。
    SaveCurveEntry {
        entry: limefan_config::CurveEntry,
    },
    /// 新增一条曲线。
    CreateCurve {
        entry: limefan_config::CurveEntry,
    },
    /// 删除一条曲线。
    DeleteCurve {
        name: String,
    },
    StartCalibration {
        control: String,
        fast: bool,
    },
    CancelCalibration,
    RestoreAll,
    SetEmergencyMode {
        active: bool,
    },
    CreateCustomSensor {
        entry: limefan_config::CustomSensorEntry,
    },
    DeleteCustomSensor {
        name: String,
    },
    SetSensorHidden {
        id: String,
        hidden: bool,
    },
    ApplyOnboardingConfig {
        config: limefan_config::LimefanConfig,
    },
    ImportFancontrol {
        path: String,
        profile_name: String,
    },
    SaveRules {
        rules: Vec<limefan_config::AutoProfileRule>,
    },
    LoadProfile {
        name: String,
    },
    SaveProfile {
        name: String,
    },
    Shutdown,
    /// 立刻拉一次（用户点了刷新）。
    Refresh,
}

/// 一次成功的采样。
#[derive(Debug, Clone)]
pub struct Update {
    pub status: StatusPayload,
    pub snapshot: Snapshot,
    /// 当前生效的配置（曲线定义从这里来）。
    pub config: limefan_config::LimefanConfig,
    /// 可用配置档列表。
    pub profiles: Vec<limefan_ctl::ProfileDto>,
    /// 场景联动规则列表。
    pub rules: Vec<limefan_config::AutoProfileRule>,
    /// 刚刚结束的校准结果（一次性取走）。
    pub calibration_result: Option<limefan_ctl::CalibrationResultPayload>,
}

/// 桥的发送端（UI 线程持有）。
#[derive(Debug, Clone)]
pub struct Bridge {
    commands: Sender<UiCommand>,
}

impl Bridge {
    /// 起一个后台线程连引擎。
    ///
    /// `on_update` 在**后台线程**上被调用；调用方负责把它转交给 UI 线程
    /// （`slint::invoke_from_event_loop`）。这样桥本身不依赖 Slint，能被单测。
    pub fn spawn(
        pipe: limefan_ipc::PipeName,
        timeout: Duration,
        mut on_update: impl FnMut(Update) + Send + 'static,
        on_error: impl Fn(String) + Send + 'static,
    ) -> Self {
        let (commands, receiver) = channel();
        std::thread::Builder::new()
            .name("limefan-ui-bridge".into())
            .spawn(move || worker(pipe, timeout, receiver, &mut on_update, on_error))
            .expect("起桥线程");
        Self { commands }
    }

    /// 发一条命令。发送失败（桥线程已经退出）只记一条警告 —— UI 不该因此崩。
    pub fn send(&self, command: UiCommand) {
        if self.commands.send(command).is_err() {
            eprintln!("桥线程已经不在了，命令被丢弃");
        }
    }
}

fn worker(
    pipe: limefan_ipc::PipeName,
    timeout: Duration,
    receiver: Receiver<UiCommand>,
    on_update: &mut impl FnMut(Update),
    on_error: impl Fn(String),
) {
    let mut client: Option<CtlClient> = None;
    // 上一次成功拉到的配置：只在配置变化时重新拉（SaveProfile/LoadProfile 之后）
    let mut config = limefan_config::LimefanConfig::empty();
    let mut profiles = Vec::new();
    let mut rules = Vec::new();
    let mut was_calibrating = false;
    let mut dirty = true;

    loop {
        // 1) 没有连接就先连（连不上不是错误：引擎可能还没起来）
        if client.is_none() {
            client = CtlClient::connect(&pipe, timeout).ok();
            if client.is_some() {
                dirty = true;
            }
        }

        // 2) 收命令（不阻塞：处理完就回去拉快照）
        while let Ok(command) = receiver.try_recv() {
            let Some(active) = client.as_mut() else {
                if !matches!(command, UiCommand::Refresh) {
                    on_error("引擎没在跑，命令没发出去".to_string());
                }
                continue;
            };
            match apply(active, &command, &mut config, &mut dirty) {
                Ok(()) => dirty = true,
                Err(error) => {
                    // 命令失败（超时、引擎重启、对面拒绝）→ 连接可能已经不可用，
                    // 丢掉它，下一轮重连。
                    on_error(format!("{error}"));
                    client = None;
                }
            }
        }

        // 3) 拉一次快照
        if let Some(active) = client.as_mut() {
            match sample_all(active, &mut config, &mut profiles, &mut rules, &mut was_calibrating, &mut dirty)
            {
                Ok(update) => on_update(update),
                Err(error) => {
                    on_error(format!("{error}"));
                    client = None;
                }
            }
        }

        std::thread::sleep(POLL_INTERVAL);
    }
}

/// 拉一次（状态 + 快照 + 配置）。
#[cfg_attr(not(test), allow(dead_code))]
fn sample(
    client: &mut CtlClient,
    config: &mut limefan_config::LimefanConfig,
    profiles: &mut Vec<limefan_ctl::ProfileDto>,
    dirty: &mut bool,
) -> Result<Update, limefan_ipc::IpcError> {
    let mut rules = Vec::new();
    let mut was_calibrating = false;
    sample_all(client, config, profiles, &mut rules, &mut was_calibrating, dirty)
}

fn sample_all(
    client: &mut CtlClient,
    config: &mut limefan_config::LimefanConfig,
    profiles: &mut Vec<limefan_ctl::ProfileDto>,
    rules: &mut Vec<limefan_config::AutoProfileRule>,
    was_calibrating: &mut bool,
    dirty: &mut bool,
) -> Result<Update, limefan_ipc::IpcError> {
    let status = client.status()?;
    let snapshot = client.snapshot()?;
    let is_calibrating = status.calibration.is_some();
    let calibration_result = if *was_calibrating && !is_calibrating {
        client.take_calibration_result().ok().flatten()
    } else {
        None
    };
    *was_calibrating = is_calibrating;
    if *dirty {
        // 配置只改一次拉一次：它有几 KB，没必要每 500ms 拉
        if let Ok(toml) = client.config_toml()
            && let Ok(parsed) = limefan_config::parse(&toml)
        {
            *config = parsed;
        }
        if let Ok(list) = client.profiles() {
            *profiles = list;
        }
        if let Ok(list) = client.rules() {
            *rules = list;
        }
        *dirty = false;
    }
    Ok(Update {
        status,
        snapshot,
        config: config.clone(),
        profiles: profiles.clone(),
        rules: rules.clone(),
        calibration_result,
    })
}

/// 把一条界面命令发给引擎。
fn apply(
    client: &mut CtlClient,
    command: &UiCommand,
    config: &mut limefan_config::LimefanConfig,
    dirty: &mut bool,
) -> Result<(), limefan_ipc::IpcError> {
    match command {
        UiCommand::SetEnabled { control, enabled } => client.set_enabled(control, *enabled),
        UiCommand::SetManual { control, percent } => client.set_manual(control, *percent),
        UiCommand::Restore { control } => client.restore_control(control),
        UiCommand::StartCalibration { control, fast } => client.start_calibration(control, *fast),
        UiCommand::CancelCalibration => client.cancel_calibration(),
        UiCommand::RestoreAll => client.restore_all(),
        UiCommand::SetEmergencyMode { active } => client.set_emergency_mode(*active),
        UiCommand::CreateCustomSensor { entry } => {
            if !config.custom_sensors.iter().any(|s| s.name == entry.name) {
                config.custom_sensors.push(entry.clone());
                let toml = limefan_config::to_toml_string(config).unwrap_or_default();
                client.apply_config(&toml)?;
                *dirty = true;
            }
            Ok(())
        }
        UiCommand::DeleteCustomSensor { name } => {
            config.custom_sensors.retain(|s| s.name != *name);
            let toml = limefan_config::to_toml_string(config).unwrap_or_default();
            client.apply_config(&toml)?;
            *dirty = true;
            Ok(())
        }
        UiCommand::SetSensorHidden { id, hidden } => {
            config.set_sensor_hidden(id, *hidden);
            let toml = limefan_config::to_toml_string(config).unwrap_or_default();
            client.apply_config(&toml)?;
            *dirty = true;
            Ok(())
        }
        UiCommand::ApplyOnboardingConfig { config: new_cfg } => {
            *config = new_cfg.clone();
            let toml = limefan_config::to_toml_string(config).unwrap_or_default();
            client.apply_config(&toml)?;
            *dirty = true;
            Ok(())
        }
        UiCommand::ImportFancontrol { path, profile_name } => {
            let report =
                limefan_config::import_fancontrol_file(std::path::Path::new(path)).map_err(|msg| {
                    limefan_ipc::IpcError::Remote { kind: limefan_ipc::ErrorKind::Other, message: msg }
                })?;
            let toml = limefan_config::to_toml_string(&report.config).unwrap_or_default();
            client.save_profile(profile_name, &toml)?;
            client.load_profile(profile_name)?;
            *config = report.config;
            *dirty = true;
            Ok(())
        }
        UiCommand::SaveRules { rules } => {
            client.save_rules(rules.clone())?;
            *dirty = true;
            Ok(())
        }
        UiCommand::LoadProfile { name } => {
            client.load_profile(name)?;
            *dirty = true;
            Ok(())
        }
        UiCommand::SaveProfile { name } => {
            let toml = limefan_config::to_toml_string(config).unwrap_or_default();
            client.save_profile(name, &toml)?;
            *dirty = true;
            Ok(())
        }
        UiCommand::Shutdown => client.shutdown(),
        UiCommand::Refresh => {
            *dirty = true;
            Ok(())
        }
        UiCommand::SaveCurve { name, points } => {
            // 曲线改的是**配置**：先在本地那份副本上改，再整份推回引擎。
            if !crate::view_model::set_graph_points(config, name, points.clone()) {
                return Ok(()); // 不是图形曲线：界面上那个按钮本来就该是灰的
            }
            let toml = limefan_config::to_toml_string(config).unwrap_or_default();
            client.apply_config(&toml)?;
            *dirty = true;
            Ok(())
        }
        UiCommand::SaveCurveEntry { entry } => {
            if let Some(existing) = config.curves.iter_mut().find(|c| c.name == entry.name) {
                *existing = entry.clone();
            } else {
                config.curves.push(entry.clone());
            }
            let toml = limefan_config::to_toml_string(config).unwrap_or_default();
            client.apply_config(&toml)?;
            *dirty = true;
            Ok(())
        }
        UiCommand::CreateCurve { entry } => {
            if !config.curves.iter().any(|c| c.name == entry.name) {
                config.curves.push(entry.clone());
                let toml = limefan_config::to_toml_string(config).unwrap_or_default();
                client.apply_config(&toml)?;
                *dirty = true;
            }
            Ok(())
        }
        UiCommand::DeleteCurve { name } => {
            config.curves.retain(|c| c.name != *name);
            let toml = limefan_config::to_toml_string(config).unwrap_or_default();
            client.apply_config(&toml)?;
            *dirty = true;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use limefan_config::ProfileStore;
    use limefan_ctl::{CtlServer, EngineHandler, connect_with_retry};
    use limefan_engine::{Engine, MockHardware, demo_config};
    use std::sync::{Arc, Mutex};

    /// 起一个真的引擎 + 真的管道，然后直连上去。
    ///
    /// 与 `limefan-service` 的测试同一个套路：**不 mock 协议**，跑真东西。
    /// 这里不跑桥的线程（那是 UI 线程的事），而是直接验 `sample` / `apply` ——
    /// 它们才是"界面动作 → 引擎状态"的全部逻辑。
    struct Harness {
        client: CtlClient,
        _server: limefan_ipc::ServerHandle,
        engine: Arc<Mutex<Engine>>,
        _dir: tempfile::TempDir,
    }

    impl Harness {
        fn start(label: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let store = ProfileStore::open(dir.path().join("limefan"));
            let engine =
                Arc::new(Mutex::new(Engine::new(Box::new(MockHardware::typical()), demo_config()).unwrap()));
            let handler = EngineHandler::new(Arc::clone(&engine), store);
            let pipe = limefan_ipc::unique_test_pipe(label);
            let server = CtlServer::new(pipe.clone(), Box::new(handler)).spawn().unwrap();
            let client = connect_with_retry(&pipe, Duration::from_secs(2), 20, Duration::from_millis(20))
                .expect("连上控制面");
            Self { client, _server: server, engine, _dir: dir }
        }

        fn tick(&self, count: u32) {
            let mut engine = self.engine.lock().unwrap();
            for _ in 0..count {
                engine.tick();
            }
        }
    }

    #[test]
    fn sampling_returns_status_snapshot_and_config() {
        let mut harness = Harness::start("ui-sample");
        harness.tick(3);
        let mut config = limefan_config::LimefanConfig::empty();
        let mut dirty = true;
        let update = sample(&mut harness.client, &mut config, &mut Vec::new(), &mut dirty).unwrap();
        assert_eq!(update.status.backend, "mock-nct6687");
        assert_eq!(update.snapshot.seq, 3);
        assert!(!update.config.curves.is_empty(), "配置也要拉到（曲线页要用）");
        assert!(!dirty, "拉过一次之后不该再标脏");

        // 再拉一次：配置不该重复拉（dirty 已经是 false）
        let mut dirty = false;
        let update = sample(&mut harness.client, &mut config, &mut Vec::new(), &mut dirty).unwrap();
        assert!(!update.config.curves.is_empty(), "本地那份副本还在");
    }

    #[test]
    fn the_ui_can_toggle_and_hand_back_a_control() {
        let mut harness = Harness::start("ui-toggle");
        let mut config = limefan_config::LimefanConfig::empty();
        let mut dirty = false;
        let control = harness.engine.lock().unwrap().config().controls[0].id.clone();

        apply(
            &mut harness.client,
            &UiCommand::SetEnabled { control: control.clone(), enabled: true },
            &mut config,
            &mut dirty,
        )
        .unwrap();
        harness.tick(1);
        {
            // 注意作用域：拿着引擎锁再去 apply 会**死锁**（处理器也要锁引擎），
            // 表现是 apply 超时。所有 `lock()` 都放在自己的块里。
            let engine = harness.engine.lock().unwrap();
            assert!(engine.config().controls.iter().any(|entry| entry.id == control && entry.enabled));
        }

        apply(
            &mut harness.client,
            &UiCommand::SetManual { control: control.clone(), percent: 70.0 },
            &mut config,
            &mut dirty,
        )
        .unwrap();
        harness.tick(20);
        {
            let engine = harness.engine.lock().unwrap();
            let snapshot = engine.snapshot();
            let row = snapshot.controls.iter().find(|row| row.id == control).unwrap();
            assert!(row.manual);
            assert_eq!(row.command, Some(70.0), "步进限幅之后应当到达 70%");
        }

        apply(&mut harness.client, &UiCommand::Restore { control: control.clone() }, &mut config, &mut dirty)
            .unwrap();
    }

    /// 改曲线走的是 `ApplyConfig`（与 CLI 的 `profile use` 同一条路），
    /// 而不是另搞一套 —— 否则两边的语义会漂移。
    #[test]
    fn saving_a_curve_pushes_the_whole_config_back() {
        let mut harness = Harness::start("ui-curve");
        let mut config = limefan_config::LimefanConfig::empty();
        // 标脏才会去拉配置（界面第一次连上时就是脏的）
        let mut dirty = true;

        // 先从引擎拉一份配置过来（界面就是这么拿到曲线定义的）
        let _ = sample(&mut harness.client, &mut config, &mut Vec::new(), &mut dirty).unwrap();
        assert!(!config.curves.is_empty());

        let new_points =
            vec![limefan_core::CurvePoint::new(50.0, 50.0), limefan_core::CurvePoint::new(80.0, 100.0)];
        apply(
            &mut harness.client,
            &UiCommand::SaveCurve { name: "CPU".into(), points: new_points.clone() },
            &mut config,
            &mut dirty,
        )
        .unwrap();
        assert!(dirty, "改完配置要标脏，下一轮重新拉");

        {
            let engine = harness.engine.lock().unwrap();
            let config = engine.config();
            let curve = config.curves.iter().find(|curve| curve.name == "CPU").unwrap();
            match &curve.config {
                limefan_core::CurveConfig::Graph(graph) => assert_eq!(graph.points, new_points),
                other => panic!("CPU 应当是图形曲线：{other:?}"),
            }
        }
    }

    /// 不是图形曲线时静默不动 —— 界面上那个按钮本来就该是灰的。
    #[test]
    fn saving_a_non_graph_curve_is_a_no_op() {
        let mut harness = Harness::start("ui-curve-noop");
        let mut config = limefan_config::LimefanConfig::empty();
        let mut dirty = true;
        let _ = sample(&mut harness.client, &mut config, &mut Vec::new(), &mut dirty).unwrap();
        let before = config.curves.len();
        apply(
            &mut harness.client,
            &UiCommand::SaveCurve { name: "不存在的曲线".into(), points: vec![] },
            &mut config,
            &mut dirty,
        )
        .unwrap();
        assert_eq!(config.curves.len(), before, "不该凭空多出一条曲线");
    }

    #[test]
    fn create_and_delete_curve_lifecycle() {
        let mut harness = Harness::start("ui-curve-create-del");
        let mut config = limefan_config::LimefanConfig::empty();
        let mut dirty = true;
        let _ = sample(&mut harness.client, &mut config, &mut Vec::new(), &mut dirty).unwrap();

        let initial_count = config.curves.len();
        let entry = crate::view_model::create_default_curve("MyLinearFan", "linear", "CPU").unwrap();

        // 1) 创建曲线
        apply(&mut harness.client, &UiCommand::CreateCurve { entry: entry.clone() }, &mut config, &mut dirty)
            .unwrap();
        assert!(dirty, "创建后应标脏");
        assert_eq!(config.curves.len(), initial_count + 1);

        {
            let engine = harness.engine.lock().unwrap();
            let engine_config = engine.config();
            assert!(engine_config.curves.iter().any(|c| c.name == "MyLinearFan"));
        }

        // 2) 保存修改现有曲线
        let mut updated = entry.clone();
        if let limefan_core::CurveConfig::Linear(ref mut l) = updated.config {
            l.max_speed = 95.0;
        }
        apply(&mut harness.client, &UiCommand::SaveCurveEntry { entry: updated }, &mut config, &mut dirty)
            .unwrap();

        {
            let engine = harness.engine.lock().unwrap();
            let engine_config = engine.config();
            let curve = engine_config.curves.iter().find(|c| c.name == "MyLinearFan").unwrap();
            if let limefan_core::CurveConfig::Linear(l) = &curve.config {
                assert_eq!(l.max_speed, 95.0);
            } else {
                panic!("应为 Linear 曲线");
            }
        }

        // 3) 删除曲线
        apply(
            &mut harness.client,
            &UiCommand::DeleteCurve { name: "MyLinearFan".into() },
            &mut config,
            &mut dirty,
        )
        .unwrap();

        assert_eq!(config.curves.len(), initial_count);
        {
            let engine = harness.engine.lock().unwrap();
            let engine_config = engine.config();
            assert!(!engine_config.curves.iter().any(|c| c.name == "MyLinearFan"));
        }
    }
}
