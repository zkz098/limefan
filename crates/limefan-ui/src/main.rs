// SPDX-License-Identifier: GPL-3.0-or-later
//! `limefan-ui` —— 图形界面（Slint，非提权）。
//!
//! 启动顺序：
//! 1. 建窗口并初始化空模型（"特权服务未运行"状态）；
//! 2. 起桥线程连 `limefan-ctl` 命名管道；
//! 3. 每次拉到新快照就 `invoke_from_event_loop` 回填模型；
//! 4. 所有用户操作通过 `Bridge` 发给引擎，曲线点位拖拽即时重绘 `curve_path`。

#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

use std::cell::RefCell;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use limefan_ctl::{LockError, UiLock};
use limefan_ui::actions;
use limefan_ui::bridge::{Bridge, UiCommand, Update};
use limefan_ui::curve_path::{NormPoint, svg_path};
use limefan_ui::service_mgr;
use limefan_ui::ui::{MainWindow, Notice, SensorRow, Theme, TrayIcon};
use limefan_ui::updater::{self, CheckOutcome};
use limefan_ui::view_model;
use slint::{CloseRequestResponse, ComponentHandle, Model, ModelRc, VecModel};

/// 控制面管道名（与 CLI 一致）。
const CTL_PIPE: &str = limefan_ctl::CTL_PIPE;

fn main() -> Result<(), slint::PlatformError> {
    let _ui_lock = match UiLock::try_acquire() {
        Ok(lock) => lock,
        Err(LockError::AlreadyRunning) => {
            eprintln!("limefan-ui 已在运行（单实例模式）。");
            return Ok(());
        }
        Err(error) => {
            eprintln!("无法获取 UI 单实例锁：{error}");
            return Ok(());
        }
    };

    let window = MainWindow::new()?;
    window.set_app_version(env!("CARGO_PKG_VERSION").into());
    let tray = TrayIcon::new()?;
    let _ = tray.show();

    let rules_cache = Arc::new(Mutex::new(Vec::new()));
    let snapshot_cache = Arc::new(Mutex::new(None));
    let bridge = Bridge::spawn(
        limefan_ipc::PipeName::new(CTL_PIPE).expect("管道名"),
        Duration::from_secs(2),
        {
            let window = window.as_weak();
            let tray = tray.as_weak();
            let rules_cache = Arc::clone(&rules_cache);
            let snapshot_cache = Arc::clone(&snapshot_cache);
            move |update| {
                if let Ok(mut guard) = rules_cache.lock() {
                    *guard = update.rules.clone();
                }
                if let Ok(mut guard) = snapshot_cache.lock() {
                    *guard = Some(update.snapshot.clone());
                }
                let window = window.clone();
                let tray = tray.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(window) = window.upgrade() {
                        with_ui_state(&window, |state| apply_update(&window, &update, state));
                    }
                    if let Some(tray) = tray.upgrade() {
                        tray.set_status_tooltip(view_model::engine_summary(&update.status).into());
                        tray.set_emergency_mode(update.status.emergency_mode);
                    }
                });
            }
        },
        {
            let window = window.as_weak();
            move |message| {
                let window = window.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(window) = window.upgrade() {
                        let mut notices = window.get_notices().iter().collect::<Vec<_>>();
                        notices.push(Notice { text: message.into(), tone: "danger".into() });
                        window.set_notices(ModelRc::new(VecModel::from(notices)));
                    }
                });
            }
        },
    );

    wire_control_callbacks(&window, &bridge);
    wire_curve_callbacks(&window, &bridge);
    wire_settings_callbacks(&window, &bridge);
    service_mgr::wire_service_callbacks(&window, &bridge);
    actions::wire_feature_callbacks(&window, &tray, &bridge, rules_cache, snapshot_cache);
    wire_tray_callbacks(&window, &tray, &bridge);

    window.show()?;
    slint::run_event_loop_until_quit()
}

fn wire_tray_callbacks(window: &MainWindow, tray: &TrayIcon, bridge: &Bridge) {
    let w = window.as_weak();
    tray.on_show_requested(move || {
        if let Some(window) = w.upgrade() {
            let _ = window.show();
        }
    });

    let b = bridge.clone();
    tray.on_restore_all_requested(move || {
        b.send(UiCommand::RestoreAll);
    });

    let t = tray.as_weak();
    tray.on_quit_requested(move || {
        if let Some(tray) = t.upgrade() {
            let _ = tray.hide();
        }
        let _ = slint::quit_event_loop();
    });

    let w = window.as_weak();
    let t = tray.as_weak();
    window.window().on_close_requested(move || {
        let minimize = w.upgrade().is_some_and(|win| win.get_minimize_to_tray());
        if minimize {
            CloseRequestResponse::HideWindow
        } else {
            if let Some(tray) = t.upgrade() {
                let _ = tray.hide();
            }
            let _ = slint::quit_event_loop();
            CloseRequestResponse::HideWindow
        }
    });
}

fn wire_control_callbacks(window: &MainWindow, bridge: &Bridge) {
    let b = bridge.clone();
    window.on_control_toggled(move |id, enabled| {
        b.send(UiCommand::SetEnabled { control: id.to_string(), enabled });
    });

    let b = bridge.clone();
    window.on_control_manual(move |id, percent| {
        b.send(UiCommand::SetManual { control: id.to_string(), percent });
    });

    let b = bridge.clone();
    window.on_control_restore(move |id| {
        b.send(UiCommand::Restore { control: id.to_string() });
    });

    let b = bridge.clone();
    window.on_restore_all(move || {
        b.send(UiCommand::RestoreAll);
    });

    let b = bridge.clone();
    let w = window.as_weak();
    window.on_refresh(move || {
        b.send(UiCommand::Refresh);
        if let Some(window) = w.upgrade() {
            service_mgr::refresh_installed_state(&window);
        }
    });
}

fn wire_curve_callbacks(window: &MainWindow, bridge: &Bridge) {
    let w = window.as_weak();
    window.on_curve_selected(move |name| {
        if let Some(window) = w.upgrade() {
            with_ui_state(&window, |state| {
                state.editing.select(name.to_string());
                sync_curve_editor(&window, state);
            });
        }
    });

    let w = window.as_weak();
    window.on_curve_point_moved(move |index, x, y| {
        if let Some(window) = w.upgrade() {
            with_ui_state(&window, |state| {
                state.editing.move_point(index as usize, x, y);
                sync_curve_editor(&window, state);
            });
        }
    });

    let w = window.as_weak();
    window.on_curve_point_added(move |x, y| {
        if let Some(window) = w.upgrade() {
            with_ui_state(&window, |state| {
                state.editing.add_point(x, y);
                sync_curve_editor(&window, state);
            });
        }
    });

    let w = window.as_weak();
    window.on_curve_point_removed(move |index| {
        if let Some(window) = w.upgrade() {
            with_ui_state(&window, |state| {
                state.editing.remove_point(index as usize);
                sync_curve_editor(&window, state);
            });
        }
    });

    let w = window.as_weak();
    window.on_editor_resized(move |_, _| {
        if let Some(window) = w.upgrade() {
            with_ui_state(&window, |state| sync_curve_editor(&window, state));
        }
    });

    let b = bridge.clone();
    let w = window.as_weak();
    window.on_curve_saved(move || {
        let Some(window) = w.upgrade() else {
            return;
        };
        if let Some((name, points)) = with_ui_state(&window, |state| {
            let res = state.editing.to_save();
            if res.is_some() {
                state.editing.dirty = false;
                window.set_curve_dirty(false);
            }
            res
        }) {
            b.send(UiCommand::SaveCurve { name, points });
        }
    });

    let b = bridge.clone();
    window.on_curve_created(move |name, kind, source| {
        if let Some(entry) = view_model::create_default_curve(&name, &kind, &source) {
            b.send(UiCommand::CreateCurve { entry });
        }
    });

    let b = bridge.clone();
    window.on_curve_deleted(move |name| {
        b.send(UiCommand::DeleteCurve { name: name.to_string() });
    });

    let b = bridge.clone();
    window.on_curve_saved_linear(move |name, source, min_temp, max_temp, min_speed, max_speed| {
        let entry = limefan_config::CurveEntry::new(
            name.to_string(),
            limefan_core::CurveConfig::Linear(limefan_core::LinearConfig {
                min_temp,
                max_temp,
                min_speed,
                max_speed,
                temperature_source: source.to_string(),
                hysteresis: limefan_core::HysteresisConfig::default(),
            }),
        );
        b.send(UiCommand::SaveCurveEntry { entry });
    });

    let b = bridge.clone();
    window.on_curve_saved_flat(move |name, percent| {
        let entry = limefan_config::CurveEntry::new(
            name.to_string(),
            limefan_core::CurveConfig::Flat(limefan_core::FlatConfig { percent }),
        );
        b.send(UiCommand::SaveCurveEntry { entry });
    });

    let b = bridge.clone();
    window.on_curve_saved_sync(move |name, control, offset, proportional| {
        let entry = limefan_config::CurveEntry::new(
            name.to_string(),
            limefan_core::CurveConfig::Sync(limefan_core::SyncConfig {
                control: control.to_string(),
                offset,
                proportional,
            }),
        );
        b.send(UiCommand::SaveCurveEntry { entry });
    });

    let b = bridge.clone();
    window.on_curve_saved_auto(
        move |name, source, idle_temp, load_temp, min_speed, max_speed, step, deadband| {
            let entry = limefan_config::CurveEntry::new(
                name.to_string(),
                limefan_core::CurveConfig::Auto(limefan_core::AutoConfig {
                    idle_temp,
                    load_temp,
                    min_speed,
                    max_speed,
                    step,
                    deadband,
                    response_ticks: 2,
                    temperature_source: source.to_string(),
                }),
            );
            b.send(UiCommand::SaveCurveEntry { entry });
        },
    );

    let b = bridge.clone();
    window.on_curve_saved_trigger(move |name, source, idle_temp, load_temp, idle_speed, load_speed| {
        let entry = limefan_config::CurveEntry::new(
            name.to_string(),
            limefan_core::CurveConfig::Trigger(limefan_core::TriggerConfig {
                idle_temp,
                load_temp,
                idle_speed,
                load_speed,
                temperature_source: source.to_string(),
                response_up_ticks: 1,
                response_down_ticks: 1,
            }),
        );
        b.send(UiCommand::SaveCurveEntry { entry });
    });

    let b = bridge.clone();
    window.on_curve_saved_mix(move |name, function, curves_str| {
        let func = match function.as_str() {
            "min" => limefan_core::MixFunction::Min,
            "average" => limefan_core::MixFunction::Average,
            "sum" => limefan_core::MixFunction::Sum,
            "subtract" => limefan_core::MixFunction::Subtract,
            _ => limefan_core::MixFunction::Max,
        };
        let curves: Vec<String> =
            curves_str.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        let entry = limefan_config::CurveEntry::new(
            name.to_string(),
            limefan_core::CurveConfig::Mix(limefan_core::MixConfig { function: func, curves }),
        );
        b.send(UiCommand::SaveCurveEntry { entry });
    });
}

fn wire_settings_callbacks(window: &MainWindow, bridge: &Bridge) {
    let w = window.as_weak();
    window.on_sensor_search_changed(move |query| {
        if let Some(window) = w.upgrade() {
            with_ui_state(&window, |state| {
                let filtered = view_model::filter_sensor_rows(state.all_sensors.clone(), &query);
                window.set_sensors(ModelRc::new(VecModel::from(filtered)));
            });
        }
    });

    let b = bridge.clone();
    window.on_calibration_requested(move |id, fast| {
        b.send(UiCommand::StartCalibration { control: id.to_string(), fast });
    });

    let b = bridge.clone();
    window.on_calibration_cancelled(move || b.send(UiCommand::CancelCalibration));

    let b = bridge.clone();
    window.on_profile_loaded(move |name| {
        b.send(UiCommand::LoadProfile { name: name.to_string() });
    });

    let b = bridge.clone();
    window.on_profile_saved(move |name| {
        b.send(UiCommand::SaveProfile { name: name.to_string() });
    });

    let w = window.as_weak();
    window.on_theme_changed(move |mode| {
        if let Some(window) = w.upgrade() {
            let global = window.global::<Theme>();
            global.set_mode(match mode {
                1 => limefan_ui::ui::ColorModePref::Light,
                2 => limefan_ui::ui::ColorModePref::Dark,
                _ => limefan_ui::ui::ColorModePref::System,
            });
        }
    });

    window.on_language_changed(move |lang| {
        let code = if lang == "en" { "en" } else { "" };
        let _ = slint::select_bundled_translation(code);
    });

    let w = window.as_weak();
    window.on_connect_requested(move || {
        let Some(window) = w.upgrade() else {
            return;
        };
        match spawn_temporary_engine() {
            Ok(pid) => {
                let notices = vec![Notice {
                    text: format!(
                        "已启动临时引擎（pid {pid}）。关掉窗口会把它停掉并把风扇交还 BIOS；日常用请装开机自启（`limefan service install`）。"
                    )
                    .into(),
                    tone: "info".into(),
                }];
                window.set_notices(ModelRc::new(VecModel::from(notices)));
            }
            Err(error) => {
                let notices = vec![Notice {
                    text: format!("启动引擎失败：{error}").into(),
                    tone: "danger".into(),
                }];
                window.set_notices(ModelRc::new(VecModel::from(notices)));
            }
        }
    });

    let b = bridge.clone();
    window.on_shutdown_requested(move || {
        b.send(UiCommand::Shutdown);
    });

    wire_update_callbacks(window);
}

fn wire_update_callbacks(window: &MainWindow) {
    let pending_update: Arc<Mutex<Option<sigilup::manifest::AvailableUpdate<serde_json::Value>>>> =
        Arc::new(Mutex::new(None));
    wire_check_update(window, &pending_update);
    wire_install_update(window, &pending_update);
}

fn wire_check_update(
    window: &MainWindow,
    pending_update: &Arc<Mutex<Option<sigilup::manifest::AvailableUpdate<serde_json::Value>>>>,
) {
    let w = window.as_weak();
    let pending = Arc::clone(pending_update);
    window.on_check_update_requested(move || {
        let Some(win) = w.upgrade() else {
            return;
        };
        if win.get_update_busy() {
            return;
        }
        win.set_update_busy(true);
        win.set_update_status("正在检查更新清单并校验签名…".into());

        let w_bg = w.clone();
        let pending_bg = Arc::clone(&pending);
        std::thread::spawn(move || {
            let outcome = updater::check_for_installer_update();
            let _ = slint::invoke_from_event_loop(move || {
                apply_check_outcome(&w_bg, &pending_bg, outcome);
            });
        });
    });
}

fn apply_check_outcome(
    w: &slint::Weak<MainWindow>,
    pending: &Arc<Mutex<Option<sigilup::manifest::AvailableUpdate<serde_json::Value>>>>,
    outcome: Result<CheckOutcome, updater::UpdateError>,
) {
    let Some(win) = w.upgrade() else {
        return;
    };
    win.set_update_busy(false);
    match outcome {
        Ok(CheckOutcome::UpToDate) => {
            if let Ok(mut slot) = pending.lock() {
                *slot = None;
            }
            win.set_update_available(false);
            win.set_update_latest_version("".into());
            win.set_update_status("当前已是最新版本。".into());
        }
        Ok(CheckOutcome::UpdateAvailable(avail)) => {
            let ver = avail.version.to_string();
            if let Ok(mut slot) = pending.lock() {
                *slot = Some(*avail);
            }
            win.set_update_available(true);
            win.set_update_latest_version(ver.clone().into());
            win.set_update_status(format!("发现新版本 v{ver}（已通过混合签名与防回滚校验）。").into());
        }
        Err(err) => {
            win.set_update_status(format!("检查失败：{err}").into());
        }
    }
}

fn wire_install_update(
    window: &MainWindow,
    pending_update: &Arc<Mutex<Option<sigilup::manifest::AvailableUpdate<serde_json::Value>>>>,
) {
    let w = window.as_weak();
    let pending = Arc::clone(pending_update);
    window.on_install_update_requested(move || {
        let Some(win) = w.upgrade() else {
            return;
        };
        if win.get_update_busy() {
            return;
        }
        let Some(avail) = pending.lock().ok().and_then(|slot| slot.clone()) else {
            win.set_update_status("请先检查更新。".into());
            return;
        };

        win.set_update_busy(true);
        win.set_update_status("正在下载并校验安装程序…".into());

        let w_bg = w.clone();
        std::thread::spawn(move || {
            let mut last_pct: u64 = 0;
            let result = updater::download_verified_installer(&avail, |downloaded, total| {
                let Some(total) = total.filter(|&t| t > 0) else {
                    return;
                };
                let pct = downloaded.saturating_mul(100) / total;
                if pct >= last_pct + 2 || pct == 100 {
                    last_pct = pct;
                    let w_prog = w_bg.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(win) = w_prog.upgrade() {
                            win.set_update_status(format!("正在下载并校验… {pct}%").into());
                        }
                    });
                }
            })
            .and_then(|path| updater::launch_installer(&path));

            let _ = slint::invoke_from_event_loop(move || {
                let Some(win) = w_bg.upgrade() else {
                    return;
                };
                win.set_update_busy(false);
                match result {
                    Ok(()) => {
                        win.set_update_status("安装程序已启动，正在退出界面以完成更新…".into());
                        let _ = slint::quit_event_loop();
                    }
                    Err(err) => {
                        win.set_update_status(format!("更新失败：{err}").into());
                    }
                }
            });
        });
    });
}

/// UI 线程本地状态（曲线编辑副本 + 完整传感器缓存）。
#[derive(Default)]
struct UiState {
    editing: Editing,
    all_sensors: Vec<SensorRow>,
    last_curves: Vec<limefan_ui::ui::CurveRow>,
    last_calibration_notice: Option<Notice>,
    onboarding_prompted: bool,
    notifier: limefan_ui::notify::NotificationTracker,
}

/// 曲线编辑器正在编辑的点集。
#[derive(Default)]
struct Editing {
    curve: String,
    points: Vec<NormPoint>,
    range: (f32, f32),
    config: limefan_config::LimefanConfig,
    dirty: bool,
}

impl Editing {
    fn select(&mut self, name: String) {
        if name.is_empty() {
            self.curve.clear();
            self.points.clear();
            self.dirty = false;
            return;
        }
        if let Some(points) = view_model::curve_visual_points(&self.config, &name) {
            self.range = view_model::editor_range(&points);
            self.points = points
                .iter()
                .map(|point| {
                    limefan_ui::curve_path::from_real(point.temp, point.speed, self.range.0, self.range.1)
                })
                .collect();
        } else {
            self.range = (20.0, 100.0);
            self.points.clear();
        }
        self.curve = name;
        self.dirty = false;
    }

    fn move_point(&mut self, index: usize, x: f32, y: f32) {
        self.points = limefan_ui::curve_edit::move_point(&self.points, index, x, y);
        self.dirty = true;
    }

    fn add_point(&mut self, x: f32, y: f32) {
        self.points = limefan_ui::curve_edit::add_point(&self.points, x, y);
        self.dirty = true;
    }

    fn remove_point(&mut self, index: usize) {
        self.points = limefan_ui::curve_edit::remove_point(&self.points, index);
        self.dirty = true;
    }

    fn to_save(&self) -> Option<(String, Vec<limefan_core::CurvePoint>)> {
        if self.curve.is_empty() || !self.dirty {
            return None;
        }
        Some((self.curve.clone(), view_model::norm_points_real(&self.points, self.range.0, self.range.1)))
    }

    fn model(&self) -> Vec<limefan_ui::ui::CurvePoint> {
        self.points.iter().map(|point| limefan_ui::ui::CurvePoint { x: point.x, y: point.y }).collect()
    }
}

/// 立即把当前正在编辑的曲线状态同步到 Slint 窗口（保证拖拽 60fps 响应）。
fn sync_curve_editor(window: &MainWindow, state: &UiState) {
    window.set_curve_name(state.editing.curve.clone().into());
    window.set_curve_dirty(state.editing.dirty);
    window.set_curve_points(ModelRc::new(VecModel::from(state.editing.model())));
    window.set_curve_temp_min(state.editing.range.0);
    window.set_curve_temp_max(state.editing.range.1);
    window.set_curve_path(
        svg_path(&state.editing.points, window.get_editor_width(), window.get_editor_height()).into(),
    );
    if let Some(row) = state.last_curves.iter().find(|c| c.name.as_str() == state.editing.curve) {
        window.set_active_curve(row.clone());
    }
}

/// 把一次采样回填到界面上。
fn apply_update(window: &MainWindow, update: &Update, state: &mut UiState) {
    window.set_connected(true);
    window.set_backend(update.status.backend.clone().into());
    window.set_version(update.status.version.clone().into());
    window.set_ticks(update.status.ticks as i32);
    window.set_profile(update.status.current_profile.clone().unwrap_or_default().into());
    window.set_emergency_mode(update.status.emergency_mode);
    window.set_calibration(view_model::calibration_banner(&update.status));

    window.set_auto_rules(ModelRc::new(VecModel::from(view_model::auto_rule_rows(
        &update.rules,
        update.status.active_rule.as_deref(),
    ))));
    window.set_custom_sensors(ModelRc::new(VecModel::from(view_model::custom_sensor_rows(
        &update.config,
        &update.snapshot,
    ))));

    if let Some(result) = &update.calibration_result {
        state.last_calibration_notice = actions::calibration_role_notice(result);
    }
    state.notifier.process(update, window.get_desktop_notifications());

    let controls = view_model::control_rows(&update.config, &update.snapshot);
    window.set_controls(ModelRc::new(VecModel::from(controls)));

    let all_sensors = view_model::sensor_rows(&update.snapshot, &update.config, &[]);
    window.set_hidden_sensor_count(view_model::hidden_or_suspect_count(&all_sensors));
    state.all_sensors = all_sensors.clone();
    let query = window.get_sensor_search().to_string();
    let filtered_sensors = view_model::filter_sensor_rows(all_sensors, &query);
    window.set_sensors(ModelRc::new(VecModel::from(filtered_sensors)));

    window.set_onboarding_summary(limefan_ui::onboarding::summarize_onboarding(&update.snapshot));
    if !state.onboarding_prompted && update.config.controls.is_empty() && update.config.curves.is_empty() {
        state.onboarding_prompted = true;
        window.set_show_onboarding_wizard(true);
    }

    let curves = view_model::curve_rows(&update.config, &update.snapshot);
    state.last_curves = curves.clone();
    window.set_curves(ModelRc::new(VecModel::from(curves)));

    let profiles = view_model::profile_rows(&update.profiles);
    window.set_profiles(ModelRc::new(VecModel::from(profiles)));

    let mut notices = view_model::notices(&update.status);
    notices.extend(view_model::alert_notices(&update.snapshot));
    if let Some(cal_notice) = &state.last_calibration_notice {
        notices.push(cal_notice.clone());
    }
    if let Some(error) = update.snapshot.errors.first() {
        notices.push(Notice { text: format!("最近的问题：{error}").into(), tone: "warning".into() });
    }
    window.set_notices(ModelRc::new(VecModel::from(notices)));

    // ---- 曲线编辑器 ----
    state.editing.config = update.config.clone();
    if state.editing.curve.is_empty() {
        if let Some(first) = update.config.curves.first().map(|curve| curve.name.clone()) {
            state.editing.select(first);
        }
    } else if !state.editing.dirty {
        let name = state.editing.curve.clone();
        state.editing.select(name);
    }
    sync_curve_editor(window, state);

    // 工作点：实时输入温度与曲线输出
    if let Some(curve) = update.config.curves.iter().find(|curve| curve.name == state.editing.curve) {
        let source = match &curve.config {
            limefan_core::CurveConfig::Graph(g) => g.temperature_source.clone(),
            limefan_core::CurveConfig::Linear(l) => l.temperature_source.clone(),
            limefan_core::CurveConfig::Auto(a) => a.temperature_source.clone(),
            limefan_core::CurveConfig::Trigger(t) => t.temperature_source.clone(),
            _ => String::new(),
        };
        let temp =
            if !source.is_empty() { update.snapshot.temps.get(&source).copied().flatten() } else { None };
        let output = update.snapshot.curves.get(&state.editing.curve).copied().flatten();
        match temp {
            Some(temp) if temp.is_finite() => {
                window.set_curve_input(
                    limefan_ui::curve_path::from_real(
                        temp,
                        0.0,
                        state.editing.range.0,
                        state.editing.range.1,
                    )
                    .x,
                );
            }
            _ => window.set_curve_input(-1.0),
        }
        window.set_curve_output(output.map_or(-1.0, |value| value / 100.0));
    }
}

fn spawn_temporary_engine() -> Result<u32, String> {
    let mut directory = std::env::current_exe().map_err(|error| error.to_string())?;
    directory.pop();
    let mut executable = directory.join("limefan-service");
    if cfg!(windows) {
        executable.set_extension("exe");
    }
    if !executable.is_file() {
        return Err(format!(
            "找不到 {}。用 `limefan service install` 装开机自启，或者手动跑 `limefan-service --daemon`。",
            executable.display()
        ));
    }
    let mut cmd = std::process::Command::new(&executable);
    cmd.arg("--daemon")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let child = cmd.spawn().map_err(|error| error.to_string())?;
    Ok(child.id())
}

thread_local! {
    static UI_STATE: RefCell<Option<UiState>> = const { RefCell::new(None) };
}

fn with_ui_state<R>(window: &MainWindow, body: impl FnOnce(&mut UiState) -> R) -> R {
    UI_STATE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let state = slot.get_or_insert_with(|| {
            let mut s = UiState::default();
            s.editing.curve = window.get_curve_name().to_string();
            s
        });
        body(state)
    })
}
