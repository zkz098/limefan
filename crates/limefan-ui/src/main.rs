// SPDX-License-Identifier: GPL-3.0-or-later
//! `limefan-ui` —— 图形界面。
//!
//! 启动顺序：
//!
//! 1. 建窗口、装模型（空数据 + "引擎没在跑"的空状态）；
//! 2. 起桥线程连 `limefan-ctl`；
//! 3. 每次拉到新数据就 `invoke_from_event_loop` 回填模型；
//! 4. 用户操作 → 通过 `Bridge` 发给引擎。
//!
//! **UI 以普通用户运行**：它从不碰硬件，也不写注册表。写寄存器的是常驻的
//! `limefan-service`（最高权限），两者通过命名管道说话。

use std::cell::RefCell;
use std::time::Duration;

use limefan_ui::bridge::{Bridge, UiCommand};
use limefan_ui::curve_path::{NormPoint, svg_path};
use limefan_ui::ui::{MainWindow, Theme};
use limefan_ui::view_model;
use slint::{ComponentHandle, Model, ModelRc, VecModel};

/// 控制面管道名（与 CLI 一致）。
const CTL_PIPE: &str = limefan_ctl::CTL_PIPE;

fn main() -> Result<(), slint::PlatformError> {
    let window = MainWindow::new()?;

    let bridge = Bridge::spawn(
        limefan_ipc::PipeName::new(CTL_PIPE).expect("管道名"),
        Duration::from_secs(2),
        {
            // 桥在后台线程上；Slint 的模型只能在 UI 线程改，所以要转交。
            //
            // **注意**：`Rc<RefCell<Editing>>` 不是 Send，不能进这个闭包 ——
            // 编辑状态只在 UI 线程里用（`apply_update` 与各个回调都在 UI 线程）。
            // 这里只把 `Update` 送过去。
            let window = window.as_weak();
            // 编辑状态**不**进这个闭包：它是 `Rc<RefCell<_>>`，不是 Send。
            // 这里只把 Update 送到 UI 线程，编辑状态在那边由另一个闭包持有。
            move |update| {
                let window = window.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(window) = window.upgrade() else {
                        return;
                    };
                    // 编辑状态挂在窗口的一个属性上（见 `EDITING` 全局），
                    // 因为 `invoke_from_event_loop` 要求闭包 Send，而 Rc 不是。
                    with_editing(&window, |editing| apply_update(&window, &update, editing));
                });
            }
        },
        {
            let window = window.as_weak();
            move |message| {
                let window = window.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(window) = window.upgrade() {
                        // 连不上/命令失败都进提示条：用户不该靠命令行才发现问题
                        let mut notices = window.get_notices().iter().collect::<Vec<_>>();
                        notices.push(limefan_ui::ui::Notice { text: message.into(), tone: "danger".into() });
                        window.set_notices(ModelRc::new(VecModel::from(notices)));
                    }
                });
            }
        },
    );

    // ---- 用户操作 ----
    {
        let bridge = bridge.clone();
        window.on_control_toggled(move |id, enabled| {
            bridge.send(UiCommand::SetEnabled { control: id.to_string(), enabled });
        });
    }
    {
        let bridge = bridge.clone();
        window.on_control_manual(move |id, percent| {
            bridge.send(UiCommand::SetManual { control: id.to_string(), percent });
        });
    }
    {
        let bridge = bridge.clone();
        window.on_control_restore(move |id| {
            bridge.send(UiCommand::Restore { control: id.to_string() });
        });
    }
    {
        let bridge = bridge.clone();
        window.on_refresh(move || bridge.send(UiCommand::Refresh));
    }
    {
        let window = window.as_weak();
        window.unwrap().on_curve_selected(move |name| {
            if let Some(window) = window.upgrade() {
                with_editing(&window, |editing| editing.select(name.to_string()));
            }
        });
    }
    {
        let window = window.as_weak();
        window.unwrap().on_curve_point_moved(move |index, x, y| {
            if let Some(window) = window.upgrade() {
                with_editing(&window, |editing| editing.move_point(index as usize, x, y));
            }
        });
    }
    {
        let window = window.as_weak();
        window.unwrap().on_curve_point_added(move |x, y| {
            if let Some(window) = window.upgrade() {
                with_editing(&window, |editing| editing.add_point(x, y));
            }
        });
    }
    {
        let window = window.as_weak();
        window.unwrap().on_curve_point_removed(move |index| {
            if let Some(window) = window.upgrade() {
                with_editing(&window, |editing| editing.remove_point(index as usize));
            }
        });
    }
    {
        let bridge = bridge.clone();
        let window = window.as_weak();
        window.unwrap().on_curve_saved(move || {
            let Some(window) = window.upgrade() else {
                return;
            };
            if let Some((name, points)) = with_editing(&window, |editing| editing.to_save()) {
                bridge.send(UiCommand::SaveCurve { name, points });
            }
        });
    }
    {
        let bridge = bridge.clone();
        window.on_curve_created(move |name, kind, source| {
            if let Some(entry) = view_model::create_default_curve(&name, &kind, &source) {
                bridge.send(UiCommand::CreateCurve { entry });
            }
        });
    }
    {
        let bridge = bridge.clone();
        window.on_curve_deleted(move |name| {
            bridge.send(UiCommand::DeleteCurve { name: name.to_string() });
        });
    }
    {
        let bridge = bridge.clone();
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
            bridge.send(UiCommand::SaveCurveEntry { entry });
        });
    }
    {
        let bridge = bridge.clone();
        window.on_curve_saved_flat(move |name, percent| {
            let entry = limefan_config::CurveEntry::new(
                name.to_string(),
                limefan_core::CurveConfig::Flat(limefan_core::FlatConfig { percent }),
            );
            bridge.send(UiCommand::SaveCurveEntry { entry });
        });
    }
    {
        let bridge = bridge.clone();
        window.on_curve_saved_sync(move |name, control, offset, proportional| {
            let entry = limefan_config::CurveEntry::new(
                name.to_string(),
                limefan_core::CurveConfig::Sync(limefan_core::SyncConfig {
                    control: control.to_string(),
                    offset,
                    proportional,
                }),
            );
            bridge.send(UiCommand::SaveCurveEntry { entry });
        });
    }
    {
        let bridge = bridge.clone();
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
                bridge.send(UiCommand::SaveCurveEntry { entry });
            },
        );
    }
    {
        let bridge = bridge.clone();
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
            bridge.send(UiCommand::SaveCurveEntry { entry });
        });
    }
    {
        let bridge = bridge.clone();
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
            bridge.send(UiCommand::SaveCurveEntry { entry });
        });
    }
    {
        let bridge = bridge.clone();
        window.on_calibration_requested(move |id, fast| {
            bridge.send(UiCommand::StartCalibration { control: id.to_string(), fast });
        });
    }
    {
        let bridge = bridge.clone();
        window.on_calibration_cancelled(move || bridge.send(UiCommand::CancelCalibration));
    }
    {
        let window = window.as_weak();
        window.unwrap().on_theme_changed(move |mode| {
            if let Some(window) = window.upgrade() {
                let global = window.global::<Theme>();
                global.set_mode(match mode {
                    1 => limefan_ui::ui::ColorModePref::Light,
                    2 => limefan_ui::ui::ColorModePref::Dark,
                    _ => limefan_ui::ui::ColorModePref::System,
                });
            }
        });
    }
    {
        // "启动引擎"：拉起一个**临时**的引擎（与 CLI 的 `sim --apply` 同一条路径）。
        // 关掉 UI 时我们会把它停掉，于是风扇交还给 BIOS —— 这也是为什么它只适合
        // "临时试一下"，日常用应当装开机自启。
        let window = window.as_weak();
        window.unwrap().on_connect_requested(move || {
            let Some(window) = window.upgrade() else {
                return;
            };
            match spawn_temporary_engine() {
                Ok(pid) => {
                    let notices = vec![limefan_ui::ui::Notice {
                        text: format!("已启动临时引擎（pid {pid}）。关掉窗口会把它停掉并把风扇交还 BIOS；日常用请装开机自启（`limefan service install`）。").into(),
                        tone: "info".into(),
                    }];
                    window.set_notices(ModelRc::new(VecModel::from(notices)));
                }
                Err(error) => {
                    let notices = vec![limefan_ui::ui::Notice {
                        text: format!("启动引擎失败：{error}").into(),
                        tone: "danger".into(),
                    }];
                    window.set_notices(ModelRc::new(VecModel::from(notices)));
                }
            }
        });
    }

    window.run()
}

/// 曲线编辑器正在编辑的东西。
#[derive(Default)]
struct Editing {
    curve: String,
    /// 归一化点（编辑器用的坐标）。
    points: Vec<NormPoint>,
    /// 横轴范围。
    range: (f32, f32),
    /// 引擎最近一次送来的配置（保存时要在它上面改）。
    config: limefan_config::LimefanConfig,
    /// 用户改过没有。
    dirty: bool,
}

impl std::fmt::Debug for Editing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Editing")
            .field("curve", &self.curve)
            .field("points", &self.points.len())
            .field("dirty", &self.dirty)
            .finish()
    }
}

impl Editing {
    fn select(&mut self, name: String) {
        if name.is_empty() {
            self.curve.clear();
            self.points.clear();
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

    /// 要保存的（曲线名 + 真实单位的点）。
    fn to_save(&self) -> Option<(String, Vec<limefan_core::CurvePoint>)> {
        if self.curve.is_empty() || !self.dirty {
            return None;
        }
        Some((self.curve.clone(), view_model::norm_points_real(&self.points, self.range.0, self.range.1)))
    }

    /// 把点集转成 Slint 的模型。
    fn model(&self) -> Vec<limefan_ui::ui::CurvePoint> {
        self.points.iter().map(|point| limefan_ui::ui::CurvePoint { x: point.x, y: point.y }).collect()
    }
}

/// 把一次采样回填到界面上。
fn apply_update(window: &MainWindow, update: &limefan_ui::bridge::Update, editing: &mut Editing) {
    window.set_connected(true);
    window.set_backend(update.status.backend.clone().into());
    window.set_version(update.status.version.clone().into());
    window.set_ticks(update.status.ticks as i32);
    window.set_profile(update.status.current_profile.clone().unwrap_or_default().into());
    window.set_calibrating(
        update
            .status
            .calibration
            .as_ref()
            .map(|progress| format!("{}%", progress.current_percent))
            .unwrap_or_default()
            .into(),
    );

    let controls = view_model::control_rows(&update.config, &update.snapshot);
    window.set_controls(ModelRc::new(VecModel::from(controls.clone())));
    let sensors = view_model::sensor_rows(&update.snapshot, &update.config, &[]);
    window.set_sensors(ModelRc::new(VecModel::from(sensors)));
    let curves = view_model::curve_rows(&update.config, &update.snapshot);
    window.set_curves(ModelRc::new(VecModel::from(curves)));

    let mut notices = view_model::notices(&update.status);
    if let Some(error) = update.snapshot.errors.first() {
        notices.push(limefan_ui::ui::Notice {
            text: format!("最近的问题：{error}").into(),
            tone: "warning".into(),
        });
    }
    window.set_notices(ModelRc::new(VecModel::from(notices)));

    // ---- 曲线编辑器 ----
    editing.config = update.config.clone();
    if editing.curve.is_empty() {
        if let Some(first) = update.config.curves.first().map(|curve| curve.name.clone()) {
            editing.select(first);
        }
    } else if !editing.dirty {
        // 没改过就跟着引擎走（别的客户端改了配置，这里要跟上）
        let name = editing.curve.clone();
        editing.select(name);
    }
    window.set_curve_name(editing.curve.clone().into());
    window.set_curve_points(ModelRc::new(VecModel::from(editing.model())));
    window.set_curve_temp_min(editing.range.0);
    window.set_curve_temp_max(editing.range.1);
    window.set_curve_path(
        svg_path(&editing.points, window.get_editor_width(), window.get_editor_height()).into(),
    );

    // 工作点：曲线输入取"这条曲线读的那个温度"，输出取引擎算出来的曲线值
    if let Some(curve) = update.config.curves.iter().find(|curve| curve.name == editing.curve) {
        let source = match &curve.config {
            limefan_core::CurveConfig::Graph(g) => g.temperature_source.clone(),
            limefan_core::CurveConfig::Linear(l) => l.temperature_source.clone(),
            limefan_core::CurveConfig::Auto(a) => a.temperature_source.clone(),
            limefan_core::CurveConfig::Trigger(t) => t.temperature_source.clone(),
            _ => String::new(),
        };
        let temp =
            if !source.is_empty() { update.snapshot.temps.get(&source).copied().flatten() } else { None };
        let output = update.snapshot.curves.get(&editing.curve).copied().flatten();
        match temp {
            Some(temp) if temp.is_finite() => {
                window.set_curve_input(
                    limefan_ui::curve_path::from_real(temp, 0.0, editing.range.0, editing.range.1).x,
                );
            }
            _ => window.set_curve_input(-1.0),
        }
        window.set_curve_output(output.map_or(-1.0, |value| value / 100.0));
    }
    let _ = controls;
}

/// 拉起一个临时的引擎进程。
///
/// 找与本程序同目录的 `limefan-service`，用 `--daemon` 起它。**不做提权** ——
/// 如果后端需要管理员而当前不是，引擎自己会在 `status` 里报出来（用户会看到
/// 那条提示，而不是莫名其妙地没数据）。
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
    let child = std::process::Command::new(&executable)
        .arg("--daemon")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|error| error.to_string())?;
    Ok(child.id())
}

// 曲线编辑状态放在**线程局部**里（只在 UI 线程上访问）。
//
// 为什么不放在闭包捕获的 `Rc<RefCell<Editing>>` 里：`slint::invoke_from_event_loop`
// 要求闭包是 `Send`，而 `Rc` 不是。放进线程局部就绕开了这个问题 —— 而且这也正是
// Slint 期望的做法：**UI 状态属于 UI 线程**。
//
// （Slint 的 `set_*` 只接受它认识的类型，所以我们自己的结构体塞不进窗口属性。）
thread_local! {
    static EDITING: RefCell<Option<Editing>> = const { RefCell::new(None) };
}

/// 在 UI 线程上访问编辑状态。
fn with_editing<R>(window: &MainWindow, body: impl FnOnce(&mut Editing) -> R) -> R {
    EDITING.with(|slot| {
        let mut slot = slot.borrow_mut();
        // 第一次访问时把当前窗口上的曲线名接上（用户可能已经点过了）
        let editing = slot.get_or_insert_with(|| Editing {
            curve: window.get_curve_name().to_string(),
            ..Editing::default()
        });
        body(editing)
    })
}
