// SPDX-License-Identifier: GPL-3.0-or-later
//! 风扇曲线：把温度（或其它曲线/控制点的值）映射成占空比或目标转速。
//!
//! 曲线是**无副作用**的纯映射，唯一的例外是需要跨 tick 记忆的两处：
//!
//! * 迟滞状态（Linear / Graph）——为了不在阈值附近抖动；
//! * `Auto` 的趋势窗口与状态机——它本身就是个闭环控制器。
//!
//! 曲线的输出是 `Option<f32>`：`None` 表示"本 tick 无法给出输出"
//! （通常是温度源读数无效）。这个 `None` 会一路传播到控制层，让控制层
//! **放弃控制权并交还固件**，这是我们的故障安全策略。

use std::collections::BTreeMap;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::hysteresis::{Hysteresis, HysteresisConfig};
use crate::tick::Ticker;
use crate::trend::{LinearRegressionTrend, Trend};
use crate::{INVALID_TEMP, SensorId, is_valid_reading};

/// 曲线输出的单位。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandMode {
    /// 0..=100 的占空比。
    #[default]
    Percent,
    /// 目标转速；由控制层用校准表换算成占空比。
    Rpm,
}

impl CommandMode {
    /// 该模式下的输出上限。
    #[must_use]
    pub const fn ceiling(self) -> f32 {
        match self {
            Self::Percent => 100.0,
            Self::Rpm => crate::calibration::MAX_RPM,
        }
    }
}

/// 混合函数（曲线之间、传感器之间共用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MixFunction {
    /// 取最大值——"跟着最热的部件走"，最常用的安全选择。
    #[default]
    Max,
    Min,
    Average,
    Sum,
    /// 第一条减去其余各条。
    Subtract,
}

impl MixFunction {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Max => "max",
            Self::Min => "min",
            Self::Average => "average",
            Self::Sum => "sum",
            Self::Subtract => "subtract",
        }
    }
}

/// 曲线上的一个控制点。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct CurvePoint {
    /// 温度（°C）。
    pub temp: f32,
    /// 输出值（% 或 RPM，取决于曲线的模式）。
    pub speed: f32,
}

impl CurvePoint {
    #[must_use]
    pub const fn new(temp: f32, speed: f32) -> Self {
        Self { temp, speed }
    }
}

impl std::fmt::Display for CurvePoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{},{}", self.temp, self.speed)
    }
}

/// 解析 `"20,0"` 这种紧凑写法（导入旧配置时使用）。
impl FromStr for CurvePoint {
    type Err = CurvePointParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (temp, speed) = s.split_once(',').ok_or(CurvePointParseError)?;
        let temp = temp.trim().parse::<f32>().map_err(|_| CurvePointParseError)?;
        let speed = speed.trim().parse::<f32>().map_err(|_| CurvePointParseError)?;
        if !temp.is_finite() || !speed.is_finite() {
            return Err(CurvePointParseError);
        }
        Ok(Self { temp, speed })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("expected \"<temperature>,<speed>\"")]
pub struct CurvePointParseError;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "snake_case")]
pub struct LinearConfig {
    pub min_temp: f32,
    pub max_temp: f32,
    pub min_speed: f32,
    pub max_speed: f32,
    /// 温度源。空字符串表示"未绑定"。
    pub temperature_source: SensorId,
    pub hysteresis: HysteresisConfig,
}

impl Default for LinearConfig {
    fn default() -> Self {
        Self {
            min_temp: 35.0,
            max_temp: 70.0,
            min_speed: 50.0,
            max_speed: 80.0,
            temperature_source: SensorId::new(),
            hysteresis: HysteresisConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct GraphConfig {
    /// 控制点。**必填**——省略它等于让软件用一条用户没写过的曲线去控风扇，
    /// 报 `missing field points` 比静默替换要诚实。
    pub points: Vec<CurvePoint>,
    #[serde(default)]
    pub temperature_source: SensorId,
    #[serde(default)]
    pub hysteresis: HysteresisConfig,
}

impl Default for GraphConfig {
    fn default() -> Self {
        Self {
            points: vec![CurvePoint::new(40.0, 20.0), CurvePoint::new(80.0, 80.0)],
            temperature_source: SensorId::new(),
            hysteresis: HysteresisConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "snake_case")]
pub struct TriggerConfig {
    pub idle_temp: f32,
    pub load_temp: f32,
    pub idle_speed: f32,
    pub load_speed: f32,
    pub temperature_source: SensorId,
    pub response_up_ticks: u32,
    pub response_down_ticks: u32,
}

impl Default for TriggerConfig {
    fn default() -> Self {
        Self {
            idle_temp: 35.0,
            load_temp: 70.0,
            idle_speed: 50.0,
            load_speed: 80.0,
            temperature_source: SensorId::new(),
            response_up_ticks: 1,
            response_down_ticks: 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "snake_case")]
pub struct MixConfig {
    pub function: MixFunction,
    /// 被混合的曲线名。
    pub curves: Vec<String>,
}

impl Default for MixConfig {
    fn default() -> Self {
        Self { function: MixFunction::Max, curves: Vec::new() }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "snake_case")]
pub struct AutoConfig {
    pub idle_temp: f32,
    pub load_temp: f32,
    pub min_speed: f32,
    pub max_speed: f32,
    /// 每次调整的步长（单位与曲线模式一致）。
    pub step: f32,
    /// 负载温度下方的一段"死区"，在这一段内不认为需要调整。
    pub deadband: f32,
    /// 响应时间（tick）。降速方向自动加倍，步长自动减半。
    pub response_ticks: u32,
    pub temperature_source: SensorId,
}

impl Default for AutoConfig {
    fn default() -> Self {
        Self {
            idle_temp: 35.0,
            load_temp: 70.0,
            min_speed: 50.0,
            max_speed: 80.0,
            step: 2.0,
            deadband: 3.0,
            response_ticks: 2,
            temperature_source: SensorId::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "snake_case")]
pub struct FlatConfig {
    pub percent: f32,
}

impl Default for FlatConfig {
    fn default() -> Self {
        Self { percent: 50.0 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "snake_case")]
pub struct SyncConfig {
    /// 被跟随的控制点 id。
    pub control: SensorId,
    pub offset: f32,
    /// `true` 时 offset 解释为百分比（`v * (1 + offset/100)`），否则解释为绝对值。
    pub proportional: bool,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self { control: SensorId::new(), offset: 0.0, proportional: false }
    }
}

/// 曲线的类型与参数。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CurveConfig {
    Linear(LinearConfig),
    Graph(GraphConfig),
    Trigger(TriggerConfig),
    Mix(MixConfig),
    Auto(AutoConfig),
    Flat(FlatConfig),
    Sync(SyncConfig),
}

/// 用于分发的轻量标签，避免在 match 分支里继续借用 `self.config`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Linear,
    Graph,
    Trigger,
    Mix,
    Auto,
    Flat,
    Sync,
}

impl CurveConfig {
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Linear(_) => "linear",
            Self::Graph(_) => "graph",
            Self::Trigger(_) => "trigger",
            Self::Mix(_) => "mix",
            Self::Auto(_) => "auto",
            Self::Flat(_) => "flat",
            Self::Sync(_) => "sync",
        }
    }

    const fn dispatch(&self) -> Kind {
        match self {
            Self::Linear(_) => Kind::Linear,
            Self::Graph(_) => Kind::Graph,
            Self::Trigger(_) => Kind::Trigger,
            Self::Mix(_) => Kind::Mix,
            Self::Auto(_) => Kind::Auto,
            Self::Flat(_) => Kind::Flat,
            Self::Sync(_) => Kind::Sync,
        }
    }

    /// 引用的其它曲线名（用于拓扑排序与配置校验）。
    #[must_use]
    pub fn referenced_curves(&self) -> &[String] {
        match self {
            Self::Mix(m) => &m.curves,
            _ => &[],
        }
    }

    /// 引用的温度源。
    #[must_use]
    pub fn temperature_source(&self) -> Option<&SensorId> {
        let id = match self {
            Self::Linear(c) => &c.temperature_source,
            Self::Graph(c) => &c.temperature_source,
            Self::Trigger(c) => &c.temperature_source,
            Self::Auto(c) => &c.temperature_source,
            Self::Mix(_) | Self::Flat(_) | Self::Sync(_) => return None,
        };
        (!id.is_empty()).then_some(id)
    }
}

/// 求值曲线时需要的外部数据。
#[derive(Debug)]
pub struct CurveInput<'a> {
    /// 本 tick 的温度读数（`None` = 读不到）。
    pub temps: &'a BTreeMap<SensorId, Option<f32>>,
    /// 本 tick 的转速读数。
    pub rpms: &'a BTreeMap<SensorId, Option<f32>>,
    /// 各控制点**硬件报告**的当前占空比（`Sync` 曲线用）。
    pub control_percent: &'a BTreeMap<SensorId, Option<f32>>,
    /// 控制点 → 配对的转速传感器 id（`Sync` 曲线在 RPM 模式下用）。
    pub control_paired_rpm: &'a BTreeMap<SensorId, SensorId>,
    /// 本 tick 已经求值完成的其它曲线（按名字）。
    pub curve_values: &'a BTreeMap<String, f32>,
}

impl CurveInput<'_> {
    fn temperature(&self, id: &str) -> Option<f32> {
        self.temps.get(id).copied().flatten().filter(|t| is_valid_reading(*t))
    }
}

/// 曲线实例：配置 + 运行状态。
#[derive(Debug, Clone)]
pub struct FanCurve {
    name: String,
    mode: CommandMode,
    config: CurveConfig,
    state: CurveState,
    last: Option<f32>,
}

#[derive(Debug, Clone, Default)]
struct CurveState {
    hysteresis: Hysteresis,
    /// Graph 用的排序后的点。
    sorted_points: Vec<CurvePoint>,
    /// Linear 预计算的斜率。
    slope: f32,
    trigger_up: Ticker,
    trigger_down: Ticker,
    previous_temp: Option<f32>,
    short_trend: Option<LinearRegressionTrend>,
    long_trend: Option<LinearRegressionTrend>,
    under_load: bool,
    load_target: Option<f32>,
}

impl FanCurve {
    #[must_use]
    pub fn new(name: impl Into<String>, mode: CommandMode, config: CurveConfig) -> Self {
        let mut this = Self { name: name.into(), mode, config, state: CurveState::default(), last: None };
        this.rebuild_state();
        this
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn set_name(&mut self, name: impl Into<String>) {
        self.name = name.into();
    }

    #[must_use]
    pub const fn mode(&self) -> CommandMode {
        self.mode
    }

    #[must_use]
    pub const fn config(&self) -> &CurveConfig {
        &self.config
    }

    /// 最近一次求值的结果（`None` 表示上一次求值失败或尚未求值）。
    #[must_use]
    pub const fn last(&self) -> Option<f32> {
        self.last
    }

    /// 换配置。参数变化后会重建派生状态（排序点、趋势窗口等）。
    pub fn apply_config(&mut self, mode: CommandMode, config: CurveConfig) {
        if self.mode == mode && self.config == config {
            return;
        }
        self.mode = mode;
        self.config = config;
        self.last = None;
        self.rebuild_state();
    }

    pub fn reset(&mut self) {
        self.last = None;
        self.rebuild_state();
    }

    fn rebuild_state(&mut self) {
        let mut state = CurveState::default();
        match &self.config {
            CurveConfig::Linear(cfg) => {
                state.hysteresis = Hysteresis::new(cfg.hysteresis);
                let span = cfg.max_temp - cfg.min_temp;
                state.slope =
                    if span.abs() < f32::EPSILON { 0.0 } else { (cfg.max_speed - cfg.min_speed) / span };
            }
            CurveConfig::Graph(cfg) => {
                state.hysteresis = Hysteresis::new(cfg.hysteresis);
                state.sorted_points = cfg.points.clone();
                state
                    .sorted_points
                    .sort_by(|a, b| a.temp.partial_cmp(&b.temp).unwrap_or(std::cmp::Ordering::Equal));
                state.sorted_points.dedup_by(|a, b| (a.temp - b.temp).abs() < f32::EPSILON);
            }
            CurveConfig::Trigger(cfg) => {
                state.trigger_up = Ticker::new(cfg.response_up_ticks.max(1), true);
                state.trigger_down = Ticker::new(cfg.response_down_ticks.max(1), true);
            }
            CurveConfig::Auto(cfg) => {
                let rt = cfg.response_ticks.max(1);
                state.short_trend = Some(LinearRegressionTrend::new((rt * 3) as usize, 1.0));
                state.long_trend = Some(LinearRegressionTrend::new((rt * 5) as usize, 1.0));
            }
            CurveConfig::Mix(_) | CurveConfig::Flat(_) | CurveConfig::Sync(_) => {}
        }
        self.state = state;
    }

    /// 求值。返回 `None` 表示本 tick 无法给出输出。
    pub fn update(&mut self, input: &CurveInput<'_>) -> Option<f32> {
        let previous = self.last;
        let kind = self.config.dispatch();
        let value = match kind {
            Kind::Linear => self.update_linear(input, previous),
            Kind::Graph => self.update_graph(input, previous),
            Kind::Trigger => self.update_trigger(input, previous),
            Kind::Mix => self.update_mix(input),
            Kind::Auto => self.update_auto(input, previous),
            Kind::Flat => {
                let percent = match &self.config {
                    CurveConfig::Flat(cfg) => cfg.percent,
                    _ => unreachable!(),
                };
                Some(sanitize(percent, self.mode))
            }
            Kind::Sync => self.update_sync(input),
        };
        self.last = value;
        value
    }

    // ---------------------------------------------------------------- linear

    fn update_linear(&mut self, input: &CurveInput<'_>, previous: Option<f32>) -> Option<f32> {
        let (source, min_temp, max_temp, min_speed, max_speed) = match &self.config {
            CurveConfig::Linear(cfg) => {
                (cfg.temperature_source.clone(), cfg.min_temp, cfg.max_temp, cfg.min_speed, cfg.max_speed)
            }
            _ => unreachable!(),
        };
        let Some(temp) = input.temperature(&source) else {
            return self.abandon();
        };

        let span = max_temp - min_temp;
        let (raw, outside) = if temp <= min_temp || span.abs() < f32::EPSILON {
            (min_speed, temp <= min_temp)
        } else if temp >= max_temp {
            (max_speed, true)
        } else {
            let slope = if span.abs() < f32::EPSILON { 0.0 } else { (max_speed - min_speed) / span };
            (min_speed + (temp - min_temp) * slope, false)
        };
        let raw = sanitize(raw, self.mode);

        // 迟滞必须**每个 tick** 都喂数据，否则它的"上一次被接受的温度"会
        // 落后于实际输出，重新激活时会误判成首次调用而放行。
        if self.state.hysteresis.allow(temp, outside) { Some(raw) } else { Some(previous.unwrap_or(raw)) }
    }

    // ----------------------------------------------------------------- graph

    fn update_graph(&mut self, input: &CurveInput<'_>, previous: Option<f32>) -> Option<f32> {
        let source = match &self.config {
            CurveConfig::Graph(cfg) => cfg.temperature_source.clone(),
            _ => unreachable!(),
        };
        let Some(temp) = input.temperature(&source) else {
            return self.abandon();
        };

        let (raw, outside) = {
            let points = &self.state.sorted_points;
            match (points.first(), points.last()) {
                (Some(first), Some(last)) => {
                    if temp <= first.temp {
                        (first.speed, true)
                    } else if temp >= last.temp {
                        (last.speed, true)
                    } else {
                        (interpolate(points, temp), false)
                    }
                }
                _ => return self.abandon(),
            }
        };
        let raw = sanitize(raw, self.mode);

        if self.state.hysteresis.allow(temp, outside) { Some(raw) } else { Some(previous.unwrap_or(raw)) }
    }

    // --------------------------------------------------------------- trigger

    fn update_trigger(&mut self, input: &CurveInput<'_>, previous: Option<f32>) -> Option<f32> {
        let (source, idle_temp, load_temp, idle_speed, load_speed) = match &self.config {
            CurveConfig::Trigger(cfg) => {
                (cfg.temperature_source.clone(), cfg.idle_temp, cfg.load_temp, cfg.idle_speed, cfg.load_speed)
            }
            _ => unreachable!(),
        };
        let Some(temp) = input.temperature(&source) else {
            return self.abandon();
        };

        if previous.is_none() {
            // 首次求值：直接按当前温度落位，不引入历史状态。
            self.state.previous_temp = Some(temp);
            self.state.trigger_up.reset();
            self.state.trigger_down.reset();
            return Some(sanitize(if temp > load_temp { load_speed } else { idle_speed }, self.mode));
        }

        let prev_temp = self.state.previous_temp;
        if temp >= load_temp && prev_temp.is_none_or(|p| p < load_temp) {
            if self.state.trigger_up.tick() {
                self.state.previous_temp = Some(temp);
                self.state.trigger_down.reset();
                return Some(sanitize(load_speed, self.mode));
            }
            self.state.trigger_down.reset();
            return previous;
        }
        if temp <= idle_temp && prev_temp.is_none_or(|p| p > idle_temp) {
            if self.state.trigger_down.tick() {
                self.state.previous_temp = Some(temp);
                self.state.trigger_up.reset();
                return Some(sanitize(idle_speed, self.mode));
            }
            self.state.trigger_up.reset();
            return previous;
        }
        self.state.trigger_up.reset();
        self.state.trigger_down.reset();
        previous
    }

    // ------------------------------------------------------------------- mix

    fn update_mix(&mut self, input: &CurveInput<'_>) -> Option<f32> {
        let CurveConfig::Mix(cfg) = &self.config else { unreachable!() };
        if cfg.curves.is_empty() {
            return None;
        }
        let ceiling = self.mode.ceiling();
        let values: Vec<Option<f32>> =
            cfg.curves.iter().map(|name| input.curve_values.get(name).copied()).collect();

        match cfg.function {
            // Max/Min 会忽略缺失项：只要还有一条可用就给出结果。
            MixFunction::Max => {
                let present: Vec<f32> = values.into_iter().flatten().collect();
                if present.is_empty() {
                    None
                } else {
                    Some(present.into_iter().fold(f32::NEG_INFINITY, f32::max).clamp(0.0, ceiling))
                }
            }
            MixFunction::Min => {
                let present: Vec<f32> = values.into_iter().flatten().collect();
                if present.is_empty() {
                    None
                } else {
                    Some(present.into_iter().fold(f32::INFINITY, f32::min).clamp(0.0, ceiling))
                }
            }
            // 求和/平均/相减只要有任意一项缺失就整体失效：部分求和会得出
            // 一个"看起来合理但偏低"的结果，比直接放弃更危险。
            MixFunction::Sum => {
                let mut sum = 0.0;
                for value in values {
                    sum += value?;
                }
                Some(sum.clamp(0.0, ceiling))
            }
            MixFunction::Average => {
                let mut sum = 0.0;
                for value in &values {
                    sum += (*value)?;
                }
                Some((sum / values.len() as f32).clamp(0.0, ceiling))
            }
            MixFunction::Subtract => {
                let mut iter = values.into_iter();
                let mut acc = iter.next()??;
                for value in iter {
                    acc -= value?;
                }
                Some(acc)
            }
        }
    }

    // ------------------------------------------------------------------ auto

    fn update_auto(&mut self, input: &CurveInput<'_>, previous: Option<f32>) -> Option<f32> {
        let (source, idle_temp, load_temp, min_speed, max_speed, step, deadband) = match &self.config {
            CurveConfig::Auto(cfg) => (
                cfg.temperature_source.clone(),
                cfg.idle_temp,
                cfg.load_temp,
                cfg.min_speed,
                cfg.max_speed,
                cfg.step,
                cfg.deadband,
            ),
            _ => unreachable!(),
        };
        let Some(temp) = input.temperature(&source) else {
            return self.abandon();
        };

        let low = min_speed.min(max_speed);
        let high = max_speed.max(min_speed);
        let clamp = |v: f32| v.clamp(low, high);

        // 首次求值：不做搜索，直接落到两端之一。
        let Some(previous) = previous else {
            self.state.load_target = Some(clamp(0.75 * (high - low) + low));
            return Some(sanitize(if temp > load_temp { high } else { low }, self.mode));
        };

        let (short_trend, long_trend) = {
            let short = self.state.short_trend.as_mut().map_or(Trend::Unknown, |t| t.update(temp));
            let long = self.state.long_trend.as_mut().map_or(Trend::Unknown, |t| t.update(temp));
            (short, long)
        };
        let deadband_floor = load_temp - deadband;

        if temp >= 0.75 * (load_temp - deadband - idle_temp) + idle_temp {
            self.state.under_load = true;
            let mut target = self.state.load_target.unwrap_or(previous);
            let want_up = temp > load_temp || (short_trend == Trend::Up && temp >= deadband_floor);
            let want_down =
                long_trend == Trend::Down || (temp <= deadband_floor && long_trend == Trend::Neutral);
            if want_up {
                self.state.trigger_down.reset();
                if self.state.trigger_up.tick() {
                    target = clamp(previous + step);
                }
            } else if want_down {
                self.state.trigger_up.reset();
                if self.state.trigger_down.tick() {
                    target = clamp(previous - step / 2.0);
                }
            } else {
                self.state.trigger_up.reset();
                self.state.trigger_down.reset();
            }
            self.state.load_target = Some(target);
            return Some(sanitize(target, self.mode));
        }

        // 退出负载态：趋势不再向上，且降速方向的计数到点。
        if self.state.under_load
            && matches!(long_trend, Trend::Neutral | Trend::Down)
            && self.state.trigger_down.tick()
        {
            self.state.under_load = false;
            self.state.trigger_up.reset();
            self.state.trigger_down.reset();
            self.state.hysteresis.reset();
        }

        if !self.state.under_load {
            if temp <= idle_temp {
                self.state.hysteresis.reset();
                return Some(sanitize(low, self.mode));
            }
            if self.state.hysteresis.allow(temp, false) {
                let span = load_temp - idle_temp;
                let value = if span.abs() < f32::EPSILON {
                    high
                } else {
                    low + (high - low) / span * (temp - idle_temp)
                };
                return Some(sanitize(value, self.mode));
            }
        }
        Some(sanitize(previous, self.mode))
    }

    // ------------------------------------------------------------------ sync

    fn update_sync(&mut self, input: &CurveInput<'_>) -> Option<f32> {
        let (control, offset, proportional) = match &self.config {
            CurveConfig::Sync(cfg) => (cfg.control.clone(), cfg.offset, cfg.proportional),
            _ => unreachable!(),
        };
        if control.is_empty() {
            return None;
        }
        let value = match self.mode {
            CommandMode::Percent => input.control_percent.get(&control).copied().flatten(),
            CommandMode::Rpm => input
                .control_paired_rpm
                .get(&control)
                .and_then(|rpm_id| input.rpms.get(rpm_id))
                .copied()
                .flatten(),
        }?;
        if !value.is_finite() {
            return None;
        }
        let out = if proportional { value * (1.0 + offset / 100.0) } else { value + offset };
        Some(sanitize(out, self.mode))
    }

    /// 输入不可用：清掉全部历史状态并返回 `None`。
    ///
    /// 这样做是刻意的——传感器掉线通常意味着硬件拓扑变了，半旧的状态没有价值；
    /// 恢复后曲线从"首次求值"重新开始，行为可预测。
    fn abandon(&mut self) -> Option<f32> {
        self.rebuild_state();
        None
    }
}

fn interpolate(points: &[CurvePoint], temp: f32) -> f32 {
    for window in points.windows(2) {
        let (a, b) = (window[0], window[1]);
        if temp <= b.temp {
            let span = b.temp - a.temp;
            if span.abs() < f32::EPSILON {
                return a.speed;
            }
            let t = (temp - a.temp) / span;
            return a.speed + (b.speed - a.speed) * t;
        }
    }
    points.last().map_or(0.0, |p| p.speed)
}

/// 非有限值归零，并按模式夹到合法区间。
fn sanitize(value: f32, mode: CommandMode) -> f32 {
    if !value.is_finite() {
        return 0.0;
    }
    value.clamp(0.0, mode.ceiling())
}

/// 判断一个温度读数是否可用（供外部调用者复用同一套规则）。
#[must_use]
pub fn temperature_is_usable(value: Option<f32>) -> bool {
    value.is_some_and(|v| v > INVALID_TEMP && v.is_finite())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temps(pairs: &[(&str, f32)]) -> BTreeMap<SensorId, Option<f32>> {
        pairs.iter().map(|(k, v)| ((*k).to_string(), Some(*v))).collect()
    }

    fn input<'a>(
        temps: &'a BTreeMap<SensorId, Option<f32>>,
        rpms: &'a BTreeMap<SensorId, Option<f32>>,
        controls: &'a BTreeMap<SensorId, Option<f32>>,
        paired: &'a BTreeMap<SensorId, SensorId>,
        curves: &'a BTreeMap<String, f32>,
    ) -> CurveInput<'a> {
        CurveInput {
            temps,
            rpms,
            control_percent: controls,
            control_paired_rpm: paired,
            curve_values: curves,
        }
    }

    #[track_caller]
    fn assert_close(actual: Option<f32>, expected: f32) {
        let actual = actual.expect("expected Some(_)");
        assert!((actual - expected).abs() < 1e-3, "expected {expected}, got {actual}");
    }

    fn graph(points: &[(f32, f32)], source: &str) -> FanCurve {
        FanCurve::new(
            "g",
            CommandMode::Percent,
            CurveConfig::Graph(GraphConfig {
                points: points.iter().map(|(t, s)| CurvePoint::new(*t, *s)).collect(),
                temperature_source: source.into(),
                ..Default::default()
            }),
        )
    }

    #[test]
    fn graph_interpolates_and_saturates() {
        let (r, c, p, cv) = Default::default();
        let mut curve = graph(&[(20.0, 0.0), (80.0, 100.0)], "cpu");
        assert_close(curve.update(&input(&temps(&[("cpu", 50.0)]), &r, &c, &p, &cv)), 50.0);
        assert_close(curve.update(&input(&temps(&[("cpu", 10.0)]), &r, &c, &p, &cv)), 0.0);
        assert_close(curve.update(&input(&temps(&[("cpu", 90.0)]), &r, &c, &p, &cv)), 100.0);
    }

    #[test]
    fn graph_sorts_points_by_temperature() {
        let (r, c, p, cv) = Default::default();
        let mut curve = graph(&[(80.0, 100.0), (20.0, 0.0), (50.0, 25.0)], "cpu");
        assert_close(curve.update(&input(&temps(&[("cpu", 65.0)]), &r, &c, &p, &cv)), 62.5);
    }

    #[test]
    fn graph_without_temperature_returns_none_and_resets() {
        let (r, c, p, cv) = Default::default();
        let mut curve = graph(&[(20.0, 0.0), (80.0, 100.0)], "cpu");
        assert_close(curve.update(&input(&temps(&[("cpu", 50.0)]), &r, &c, &p, &cv)), 50.0);
        let empty = BTreeMap::new();
        assert_eq!(curve.update(&input(&empty, &r, &c, &p, &cv)), None);
        assert_eq!(curve.last(), None);
        // 恢复后重新从"首次求值"开始
        assert_close(curve.update(&input(&temps(&[("cpu", 60.0)]), &r, &c, &p, &cv)), 66.666_664);
    }

    #[test]
    fn invalid_sentinel_is_treated_as_missing() {
        let (r, c, p, cv) = Default::default();
        let mut bad = BTreeMap::new();
        bad.insert("cpu".to_string(), Some(INVALID_TEMP));
        let mut curve = graph(&[(20.0, 0.0), (80.0, 100.0)], "cpu");
        assert_eq!(curve.update(&input(&bad, &r, &c, &p, &cv)), None);
    }

    #[test]
    fn linear_is_linear_and_saturates() {
        let (r, c, p, cv) = Default::default();
        let mut curve = FanCurve::new(
            "l",
            CommandMode::Percent,
            CurveConfig::Linear(LinearConfig {
                min_temp: 20.0,
                max_temp: 80.0,
                min_speed: 0.0,
                max_speed: 100.0,
                temperature_source: "cpu".into(),
                hysteresis: HysteresisConfig::disabled(),
            }),
        );
        assert_close(curve.update(&input(&temps(&[("cpu", 50.0)]), &r, &c, &p, &cv)), 50.0);
        assert_close(curve.update(&input(&temps(&[("cpu", 5.0)]), &r, &c, &p, &cv)), 0.0);
        assert_close(curve.update(&input(&temps(&[("cpu", 100.0)]), &r, &c, &p, &cv)), 100.0);
    }

    #[test]
    fn linear_hysteresis_holds_output() {
        let (r, c, p, cv) = Default::default();
        let mut curve = FanCurve::new(
            "l",
            CommandMode::Percent,
            CurveConfig::Linear(LinearConfig {
                min_temp: 20.0,
                max_temp: 80.0,
                min_speed: 0.0,
                max_speed: 100.0,
                temperature_source: "cpu".into(),
                hysteresis: HysteresisConfig { up_c: 4.0, down_c: 4.0, ..Default::default() },
            }),
        );
        assert_close(curve.update(&input(&temps(&[("cpu", 50.0)]), &r, &c, &p, &cv)), 50.0);
        assert_close(curve.update(&input(&temps(&[("cpu", 51.0)]), &r, &c, &p, &cv)), 50.0);
        assert_close(curve.update(&input(&temps(&[("cpu", 55.0)]), &r, &c, &p, &cv)), 58.333_33);
    }

    #[test]
    fn trigger_is_bistable() {
        let (r, c, p, cv) = Default::default();
        let mut curve = FanCurve::new(
            "t",
            CommandMode::Percent,
            CurveConfig::Trigger(TriggerConfig {
                idle_temp: 35.0,
                load_temp: 70.0,
                idle_speed: 20.0,
                load_speed: 80.0,
                temperature_source: "cpu".into(),
                ..Default::default()
            }),
        );
        assert_close(curve.update(&input(&temps(&[("cpu", 60.0)]), &r, &c, &p, &cv)), 20.0);
        assert_close(curve.update(&input(&temps(&[("cpu", 72.0)]), &r, &c, &p, &cv)), 80.0);
        // 回落到 load 之下但仍高于 idle：保持 80
        assert_close(curve.update(&input(&temps(&[("cpu", 60.0)]), &r, &c, &p, &cv)), 80.0);
        assert_close(curve.update(&input(&temps(&[("cpu", 30.0)]), &r, &c, &p, &cv)), 20.0);
    }

    #[test]
    fn trigger_respects_response_time() {
        let (r, c, p, cv) = Default::default();
        let mut curve = FanCurve::new(
            "t",
            CommandMode::Percent,
            CurveConfig::Trigger(TriggerConfig {
                idle_temp: 35.0,
                load_temp: 70.0,
                idle_speed: 20.0,
                load_speed: 80.0,
                temperature_source: "cpu".into(),
                response_up_ticks: 3,
                response_down_ticks: 1,
            }),
        );
        let cold = temps(&[("cpu", 40.0)]);
        let hot = temps(&[("cpu", 75.0)]);
        assert_close(curve.update(&input(&cold, &r, &c, &p, &cv)), 20.0);
        assert_close(curve.update(&input(&hot, &r, &c, &p, &cv)), 20.0);
        assert_close(curve.update(&input(&hot, &r, &c, &p, &cv)), 20.0);
        assert_close(curve.update(&input(&hot, &r, &c, &p, &cv)), 80.0);
    }

    #[test]
    fn mix_all_functions() {
        let (t, r, c, p) = Default::default();
        let mut values = BTreeMap::new();
        values.insert("a".to_string(), 20.0);
        values.insert("b".to_string(), 50.0);
        values.insert("c".to_string(), 30.0);
        let inp = input(&t, &r, &c, &p, &values);

        let make = |f: MixFunction| {
            FanCurve::new(
                "m",
                CommandMode::Percent,
                CurveConfig::Mix(MixConfig { function: f, curves: vec!["a".into(), "b".into(), "c".into()] }),
            )
        };
        assert_close(make(MixFunction::Max).update(&inp), 50.0);
        assert_close(make(MixFunction::Min).update(&inp), 20.0);
        assert_close(make(MixFunction::Average).update(&inp), 33.333_33);
        assert_close(make(MixFunction::Sum).update(&inp), 100.0);
        assert_close(make(MixFunction::Subtract).update(&inp), -60.0);
    }

    #[test]
    fn mix_sum_fails_when_any_input_missing() {
        let (t, r, c, p) = Default::default();
        let mut values = BTreeMap::new();
        values.insert("a".to_string(), 20.0);
        let inp = input(&t, &r, &c, &p, &values);
        let mut sum = FanCurve::new(
            "s",
            CommandMode::Percent,
            CurveConfig::Mix(MixConfig { function: MixFunction::Sum, curves: vec!["a".into(), "b".into()] }),
        );
        assert_eq!(sum.update(&inp), None);
        let mut max = FanCurve::new(
            "m",
            CommandMode::Percent,
            CurveConfig::Mix(MixConfig { function: MixFunction::Max, curves: vec!["a".into(), "b".into()] }),
        );
        assert_close(max.update(&inp), 20.0);
    }

    #[test]
    fn mix_with_no_curves_is_none() {
        let (t, r, c, p, cv) = Default::default();
        let mut mix = FanCurve::new("m", CommandMode::Percent, CurveConfig::Mix(MixConfig::default()));
        assert_eq!(mix.update(&input(&t, &r, &c, &p, &cv)), None);
    }

    #[test]
    fn sync_follows_control_with_offsets() {
        let (t, r) = Default::default();
        let mut controls = BTreeMap::new();
        controls.insert("sysfan".to_string(), Some(40.0));
        let p = BTreeMap::new();
        let cv = BTreeMap::new();
        let inp = input(&t, &r, &controls, &p, &cv);

        let mut abs = FanCurve::new(
            "s",
            CommandMode::Percent,
            CurveConfig::Sync(SyncConfig { control: "sysfan".into(), offset: 10.0, proportional: false }),
        );
        assert_close(abs.update(&inp), 50.0);

        let mut prop = FanCurve::new(
            "s",
            CommandMode::Percent,
            CurveConfig::Sync(SyncConfig { control: "sysfan".into(), offset: 50.0, proportional: true }),
        );
        assert_close(prop.update(&inp), 60.0);
    }

    fn auto_curve(min: f32, max: f32, response_ticks: u32) -> FanCurve {
        FanCurve::new(
            "a",
            CommandMode::Percent,
            CurveConfig::Auto(AutoConfig {
                idle_temp: 35.0,
                load_temp: 70.0,
                min_speed: min,
                max_speed: max,
                step: 2.0,
                deadband: 3.0,
                response_ticks,
                temperature_source: "cpu".into(),
            }),
        )
    }

    #[test]
    fn auto_first_evaluation_lands_on_an_end() {
        let (r, c, p, cv) = Default::default();
        let mut hot = auto_curve(50.0, 80.0, 1);
        assert_close(hot.update(&input(&temps(&[("cpu", 75.0)]), &r, &c, &p, &cv)), 80.0);
        let mut cold = auto_curve(50.0, 80.0, 1);
        assert_close(cold.update(&input(&temps(&[("cpu", 40.0)]), &r, &c, &p, &cv)), 50.0);
    }

    #[test]
    fn auto_backs_off_under_sustained_load_below_deadband() {
        let (r, c, p, cv) = Default::default();
        let mut curve = auto_curve(50.0, 80.0, 1);
        assert_close(curve.update(&input(&temps(&[("cpu", 75.0)]), &r, &c, &p, &cv)), 80.0);
        // 66 °C 在负载区（>= 59）但在死区下方（<= 67）且趋势平稳 → 逐步降速
        let warm = temps(&[("cpu", 66.0)]);
        let mut last = 80.0;
        for _ in 0..10 {
            last = curve.update(&input(&warm, &r, &c, &p, &cv)).unwrap();
        }
        assert!(last < 80.0, "应当开始降速，实际 {last}");
        assert!(last >= 50.0, "不得低于下限，实际 {last}");
    }

    #[test]
    fn auto_steps_up_when_above_load_temperature() {
        let (r, c, p, cv) = Default::default();
        let mut curve = auto_curve(50.0, 90.0, 1);
        assert_close(curve.update(&input(&temps(&[("cpu", 75.0)]), &r, &c, &p, &cv)), 90.0);
        // 降到 71：仍在 load 之上 → 保持最大
        let warm = temps(&[("cpu", 71.0)]);
        let mut last = 0.0;
        for _ in 0..5 {
            last = curve.update(&input(&warm, &r, &c, &p, &cv)).unwrap();
        }
        assert_close(Some(last), 90.0);
    }

    #[test]
    fn auto_never_exceeds_bounds() {
        let (r, c, p, cv) = Default::default();
        let mut curve = auto_curve(40.0, 60.0, 1);
        let hot = temps(&[("cpu", 95.0)]);
        for _ in 0..50 {
            let v = curve.update(&input(&hot, &r, &c, &p, &cv)).unwrap();
            assert!((0.0..=60.0).contains(&v), "越界输出 {v}");
        }
    }

    #[test]
    fn auto_returns_to_idle_speed_when_cold() {
        let (r, c, p, cv) = Default::default();
        let mut curve = auto_curve(45.0, 80.0, 1);
        assert_close(curve.update(&input(&temps(&[("cpu", 75.0)]), &r, &c, &p, &cv)), 80.0);
        let cold = temps(&[("cpu", 30.0)]);
        let mut last = 0.0;
        for _ in 0..12 {
            last = curve.update(&input(&cold, &r, &c, &p, &cv)).unwrap();
        }
        assert_close(Some(last), 45.0);
    }

    #[test]
    fn flat_curve_is_constant() {
        let (t, r, c, p, cv) = Default::default();
        let mut curve =
            FanCurve::new("f", CommandMode::Percent, CurveConfig::Flat(FlatConfig { percent: 37.0 }));
        for _ in 0..3 {
            assert_close(curve.update(&input(&t, &r, &c, &p, &cv)), 37.0);
        }
    }

    #[test]
    fn rpm_mode_ceiling_is_applied() {
        let (t, r, c, p, cv) = Default::default();
        let mut curve =
            FanCurve::new("f", CommandMode::Rpm, CurveConfig::Flat(FlatConfig { percent: 50_000.0 }));
        assert_close(curve.update(&input(&t, &r, &c, &p, &cv)), 10_000.0);
    }

    #[test]
    fn nan_flat_percent_becomes_zero() {
        let (t, r, c, p, cv) = Default::default();
        let mut curve =
            FanCurve::new("f", CommandMode::Percent, CurveConfig::Flat(FlatConfig { percent: f32::NAN }));
        assert_close(curve.update(&input(&t, &r, &c, &p, &cv)), 0.0);
    }

    #[test]
    fn parse_curve_point() {
        assert_eq!("20,0".parse::<CurvePoint>().unwrap(), CurvePoint::new(20.0, 0.0));
        assert_eq!(" 80 , 100 ".parse::<CurvePoint>().unwrap(), CurvePoint::new(80.0, 100.0));
        assert!("nonsense".parse::<CurvePoint>().is_err());
        assert!("a,b".parse::<CurvePoint>().is_err());
    }

    #[test]
    fn referenced_curves_only_for_mix() {
        assert!(CurveConfig::Flat(FlatConfig::default()).referenced_curves().is_empty());
        let mix = CurveConfig::Mix(MixConfig { function: MixFunction::Max, curves: vec!["a".into()] });
        assert_eq!(mix.referenced_curves(), ["a".to_string()]);
    }
}
