// SPDX-License-Identifier: GPL-3.0-or-later
//! 风扇校准表：在「占空比 %」和「转速 RPM」之间双向换算。
//!
//! 不同风扇在同样的百分比下转速差别很大（同一台机器上三种风扇可能相差
//! 数百 RPM），所以想"让所有风扇跑在 900 RPM"就必须先知道每把风扇的
//! %↔RPM 对应关系。这张表就是校准。
//!
//! 设计要点：
//!
//! * **查表，不做闭环。** RPM 模式的曲线输出是一个目标转速，控制层用本表
//!   把它换算成百分比，之后走和普通百分比模式完全相同的流程。没有任何
//!   PID 去"追"目标转速。校准足够准的前提下，1500 RPM 的风扇分辨率约
//!   ±50 RPM，对风扇控制完全够用，而且省掉了每秒一次的搜索开销。
//! * **预计算。** 构造时一次性算好 `RPM→%`（32 RPM 一格）和 `%→RPM`
//!   （1% 一格）两张表，运行时是 O(1) 数组访问。
//! * **避让区。** 有些风扇在某些转速上会共振异响。校准点为这些区间打上
//!   `avoid` 标记后，落在区间内的目标值会被推到最近的边界；如果有"上一个
//!   值"可参考，则按来向选择边界，避免在两端之间反复跳变。

use serde::{Deserialize, Serialize};

/// RPM 查表的分辨率。
pub const RESOLUTION_RPM: u32 = 32;
/// 半分辨率，用于四舍五入。
pub const HALF_RESOLUTION_RPM: u32 = RESOLUTION_RPM / 2;
/// RPM 模式的输出上限。
pub const MAX_RPM: f32 = 10_000.0;

/// 一个校准点。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct CalibrationPoint {
    /// 占空比（0..=100）。
    pub percent: u8,
    /// 该占空比下稳定后的转速。
    pub rpm: u16,
    /// 该点是否位于"避让区"内（共振 / 异响转速带）。
    #[serde(default)]
    pub avoid: bool,
}

impl CalibrationPoint {
    #[must_use]
    pub const fn new(percent: u8, rpm: u16, avoid: bool) -> Self {
        Self { percent, rpm, avoid }
    }

    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.percent <= 100
    }
}

impl std::fmt::Display for CalibrationPoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "({}%, {} rpm", self.percent, self.rpm)?;
        if self.avoid {
            write!(f, ", avoid")?;
        }
        write!(f, ")")
    }
}

/// 从 `"30,900"` / `"40,1200,true"` 这种紧凑写法解析（导入旧配置时使用）。
impl std::str::FromStr for CalibrationPoint {
    type Err = CalibrationParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut parts = s.split(',').map(str::trim);
        let percent = parts
            .next()
            .ok_or(CalibrationParseError::MissingField)?
            .parse::<f32>()
            .map_err(|_| CalibrationParseError::BadNumber)?;
        let rpm = parts
            .next()
            .ok_or(CalibrationParseError::MissingField)?
            .parse::<f32>()
            .map_err(|_| CalibrationParseError::BadNumber)?;
        let avoid = match parts.next() {
            None => false,
            Some(v) => matches!(v.to_ascii_lowercase().as_str(), "true" | "1" | "yes"),
        };
        if !(0.0..=100.0).contains(&percent) || percent.fract() != 0.0 || rpm < 0.0 || rpm.fract() != 0.0 {
            return Err(CalibrationParseError::OutOfRange);
        }
        Ok(Self { percent: percent as u8, rpm: rpm as u16, avoid })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CalibrationParseError {
    #[error("missing field")]
    MissingField,
    #[error("malformed number")]
    BadNumber,
    #[error("value out of range")]
    OutOfRange,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct AvoidRegion {
    lower: f32,
    upper: f32,
}

/// 一把风扇的校准表。
///
/// 用 [`Calibration::new`] 构造；点少于 2 个或存在非法点时构造失败（返回 `None`），
/// 调用方应当把这种情况视为"该控制点没有校准"，RPM 模式据此拒绝激活。
#[derive(Debug, Clone)]
pub struct Calibration {
    /// 按百分比升序排列、已校验的点。
    points: Vec<CalibrationPoint>,
    start_percent: f32,
    stop_percent: f32,
    min_rpm: u32,
    max_rpm: u32,
    /// `rpm >> 5` 索引。
    rpm_to_percent: Vec<f32>,
    /// 百分比（0..=100）索引。
    percent_to_rpm: Vec<f32>,
    avoid_regions: Vec<AvoidRegion>,
    /// 避让修正表：无来向 / 从下往上 / 从上往下。
    avoid_any: Vec<f32>,
    avoid_up: Vec<f32>,
    avoid_down: Vec<f32>,
}

impl Calibration {
    /// 构造校准表。`start_percent` / `stop_percent` 来自控制配置里的启停百分比。
    ///
    /// 返回 `None` 表示校准无效（点不足或越界），等价于"未校准"。
    #[must_use]
    pub fn new(points: &[CalibrationPoint], start_percent: f32, stop_percent: f32) -> Option<Self> {
        if points.len() < 2 || points.iter().any(|p| !p.is_valid()) {
            return None;
        }
        let mut sorted = points.to_vec();
        sorted.sort_by_key(|p| p.percent);
        // 同一百分比重复出现时保留**最后**一次测量（后来的测量覆盖前面的）。
        let mut deduped: Vec<CalibrationPoint> = Vec::with_capacity(sorted.len());
        for point in sorted {
            match deduped.last_mut() {
                Some(last) if last.percent == point.percent => *last = point,
                _ => deduped.push(point),
            }
        }
        let sorted = deduped;
        if sorted.len() < 2 {
            return None;
        }

        let min_rpm = u32::from(sorted[0].rpm);
        let max_rpm = u32::from(sorted[sorted.len() - 1].rpm);
        if max_rpm <= min_rpm {
            return None;
        }

        let mut this = Self {
            points: sorted,
            start_percent,
            stop_percent,
            min_rpm,
            max_rpm,
            rpm_to_percent: Vec::new(),
            percent_to_rpm: Vec::new(),
            avoid_regions: Vec::new(),
            avoid_any: Vec::new(),
            avoid_up: Vec::new(),
            avoid_down: Vec::new(),
        };

        this.rpm_to_percent = (0..(2 + this.max_rpm / RESOLUTION_RPM))
            .map(|i| this.interpolate_percent_for_rpm((i * RESOLUTION_RPM) as f32))
            .collect();
        this.percent_to_rpm = (0..=100u32).map(|pct| this.interpolate_rpm_for_percent(pct as f32)).collect();
        this.avoid_regions = this.collect_avoid_regions();
        if !this.avoid_regions.is_empty() {
            this.avoid_any = (0..=100u32).map(|p| this.compute_avoided(p as f32, None)).collect();
            this.avoid_up =
                (0..=100u32).map(|p| this.compute_avoided(p as f32, Some(p as f32 - 1.0))).collect();
            this.avoid_down =
                (0..=100u32).map(|p| this.compute_avoided(p as f32, Some(p as f32 + 1.0))).collect();
        }
        Some(this)
    }

    #[must_use]
    pub fn points(&self) -> &[CalibrationPoint] {
        &self.points
    }

    #[must_use]
    pub const fn start_percent(&self) -> f32 {
        self.start_percent
    }

    #[must_use]
    pub const fn stop_percent(&self) -> f32 {
        self.stop_percent
    }

    #[must_use]
    pub const fn min_rpm(&self) -> u32 {
        self.min_rpm
    }

    #[must_use]
    pub const fn max_rpm(&self) -> u32 {
        self.max_rpm
    }

    #[must_use]
    pub fn has_avoid_regions(&self) -> bool {
        !self.avoid_regions.is_empty()
    }

    /// 目标转速 → 占空比（0..=100）。低于最低转速给 0，高于最高转速给 100。
    #[must_use]
    pub fn percent_for_rpm(&self, rpm: f32) -> f32 {
        if !rpm.is_finite() {
            return 0.0;
        }
        if rpm < self.min_rpm as f32 {
            return 0.0;
        }
        if rpm >= self.max_rpm as f32 {
            return 100.0;
        }
        let rounded = rpm.round() as u32;
        let index = (rounded / RESOLUTION_RPM) as usize;
        if index + 1 >= self.rpm_to_percent.len() {
            return 100.0;
        }
        if rounded % RESOLUTION_RPM >= HALF_RESOLUTION_RPM {
            self.rpm_to_percent[index + 1]
        } else {
            self.rpm_to_percent[index]
        }
    }

    /// 占空比 → 预期转速。会先做避让区修正（与 [`Self::avoided_percent`] 一致）。
    #[must_use]
    pub fn rpm_for_percent(&self, percent: f32) -> f32 {
        let corrected = self.avoided_percent(percent, None);
        if corrected <= 0.0 {
            return 0.0;
        }
        if corrected >= 100.0 {
            return self.max_rpm as f32;
        }
        let index = corrected.round().clamp(0.0, 100.0) as usize;
        self.percent_to_rpm.get(index).copied().unwrap_or(self.max_rpm as f32)
    }

    /// 把落在避让区内的目标值推到边界。
    ///
    /// `previous` 是上一个实际输出，用于选择"往哪边推"：从下往上接近时推到
    /// 区间下界，从上往下接近时推到上界，于是同一个区间在升速和降速时
    /// 有不同的穿越方式，不会卡在中间来回跳。
    #[must_use]
    pub fn avoided_percent(&self, target: f32, previous: Option<f32>) -> f32 {
        if !target.is_finite() {
            return 0.0;
        }
        let clamped = target.clamp(0.0, 100.0);
        if self.avoid_regions.is_empty() {
            return clamped;
        }
        let index = clamped.round().clamp(0.0, 100.0) as usize;
        let Some(previous) = previous.filter(|p| p.is_finite()) else {
            return self.avoid_any.get(index).copied().unwrap_or(clamped);
        };
        let prev = previous.clamp(0.0, 100.0);
        if clamped > prev {
            self.avoid_up.get(index).copied().unwrap_or(clamped)
        } else if clamped < prev {
            self.avoid_down.get(index).copied().unwrap_or(clamped)
        } else {
            self.avoid_any.get(index).copied().unwrap_or(clamped)
        }
    }

    fn interpolate_percent_for_rpm(&self, rpm: f32) -> f32 {
        let mut previous: Option<CalibrationPoint> = None;
        for point in &self.points {
            if f32::from(point.rpm) > rpm {
                let Some(prev) = previous else {
                    return 0.0;
                };
                let rpm_span = f32::from(point.rpm) - f32::from(prev.rpm);
                if rpm_span.abs() < f32::EPSILON {
                    return f32::from(prev.percent);
                }
                let t = (rpm - f32::from(prev.rpm)) / rpm_span;
                return f32::from(prev.percent) + (f32::from(point.percent) - f32::from(prev.percent)) * t;
            }
            previous = Some(*point);
        }
        100.0
    }

    fn interpolate_rpm_for_percent(&self, percent: f32) -> f32 {
        let mut previous: Option<CalibrationPoint> = None;
        for point in &self.points {
            if f32::from(point.percent) > percent {
                let Some(prev) = previous else {
                    return f32::from(point.rpm);
                };
                let percent_span = f32::from(point.percent) - f32::from(prev.percent);
                if percent_span.abs() < f32::EPSILON {
                    return f32::from(prev.rpm);
                }
                let t = (percent - f32::from(prev.percent)) / percent_span;
                return f32::from(prev.rpm) + (f32::from(point.rpm) - f32::from(prev.rpm)) * t;
            }
            previous = Some(*point);
        }
        self.points.last().map_or(0.0, |p| f32::from(p.rpm))
    }

    fn collect_avoid_regions(&self) -> Vec<AvoidRegion> {
        let mut regions = Vec::new();
        let mut index = 0;
        while index < self.points.len() {
            if !self.points[index].avoid {
                index += 1;
                continue;
            }
            let start = index;
            while index + 1 < self.points.len() && self.points[index + 1].avoid {
                index += 1;
            }
            if index > start {
                regions.push(AvoidRegion {
                    lower: f32::from(self.points[start].percent),
                    upper: f32::from(self.points[index].percent),
                });
            }
            index += 1;
        }
        regions
    }

    fn compute_avoided(&self, mut value: f32, previous: Option<f32>) -> f32 {
        for region in &self.avoid_regions {
            if value <= region.lower || value >= region.upper {
                continue;
            }
            value = match previous.filter(|p| p.is_finite()) {
                None => {
                    if value - region.lower <= region.upper - value {
                        region.lower
                    } else {
                        region.upper
                    }
                }
                Some(prev) if prev >= region.upper => region.upper,
                Some(prev) if prev <= region.lower => region.lower,
                Some(prev) => {
                    if value < prev {
                        region.upper
                    } else {
                        region.lower
                    }
                }
            };
        }
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Calibration {
        Calibration::new(
            &[
                CalibrationPoint::new(20, 400, false),
                CalibrationPoint::new(30, 600, false),
                CalibrationPoint::new(50, 1000, false),
                CalibrationPoint::new(80, 1600, false),
                CalibrationPoint::new(100, 2000, false),
            ],
            0.0,
            0.0,
        )
        .expect("valid")
    }

    #[test]
    fn rejects_degenerate_input() {
        assert!(Calibration::new(&[], 0.0, 0.0).is_none());
        assert!(Calibration::new(&[CalibrationPoint::new(50, 800, false)], 0.0, 0.0).is_none());
        // 转速不随百分比增长
        assert!(
            Calibration::new(
                &[CalibrationPoint::new(50, 800, false), CalibrationPoint::new(60, 800, false)],
                0.0,
                0.0
            )
            .is_none()
        );
    }

    #[test]
    fn percent_for_rpm_saturates() {
        let cal = sample();
        assert_eq!(cal.percent_for_rpm(100.0), 0.0);
        assert_eq!(cal.percent_for_rpm(5000.0), 100.0);
        assert_eq!(cal.percent_for_rpm(f32::NAN), 0.0);
    }

    #[test]
    fn percent_for_rpm_midpoint_is_close() {
        let cal = sample();
        // 30% → 600, 50% → 1000 ⇒ 800 rpm 应接近 40%
        let pct = cal.percent_for_rpm(800.0);
        assert!((pct - 40.0).abs() <= 3.0, "pct = {pct}");
    }

    #[test]
    fn rpm_for_percent_is_inverse() {
        let cal = sample();
        for pct in [20.0, 30.0, 50.0, 80.0, 100.0] {
            let rpm = cal.rpm_for_percent(pct);
            let back = cal.percent_for_rpm(rpm);
            assert!((back - pct).abs() <= 3.0, "pct={pct} rpm={rpm} back={back}");
        }
    }

    #[test]
    fn rpm_for_percent_clamps() {
        let cal = sample();
        assert_eq!(cal.rpm_for_percent(-5.0), 0.0);
        assert_eq!(cal.rpm_for_percent(150.0), 2000.0);
    }

    #[test]
    fn without_avoid_regions_target_passes_through() {
        let cal = sample();
        assert!(!cal.has_avoid_regions());
        assert_eq!(cal.avoided_percent(45.0, Some(40.0)), 45.0);
    }

    fn with_avoid() -> Calibration {
        Calibration::new(
            &[
                CalibrationPoint::new(20, 400, false),
                CalibrationPoint::new(40, 800, true),
                CalibrationPoint::new(50, 1000, true),
                CalibrationPoint::new(60, 1200, true),
                CalibrationPoint::new(80, 1600, false),
                CalibrationPoint::new(100, 2000, false),
            ],
            0.0,
            0.0,
        )
        .expect("valid")
    }

    #[test]
    fn avoid_region_pushes_to_nearest_edge_without_direction() {
        let cal = with_avoid();
        assert!(cal.has_avoid_regions());
        // 45 落在 [40,60] 中间偏下 → 推到 40
        assert_eq!(cal.avoided_percent(45.0, None), 40.0);
        // 58 偏上 → 推到 60
        assert_eq!(cal.avoided_percent(58.0, None), 60.0);
    }

    #[test]
    fn avoid_region_respects_direction() {
        let cal = with_avoid();
        // 从下往上接近 45 → 停在区间下界
        assert_eq!(cal.avoided_percent(45.0, Some(30.0)), 40.0);
        // 从上往下接近 45 → 停在区间上界
        assert_eq!(cal.avoided_percent(45.0, Some(75.0)), 60.0);
    }

    #[test]
    fn avoid_outside_region_untouched() {
        let cal = with_avoid();
        assert_eq!(cal.avoided_percent(30.0, Some(25.0)), 30.0);
        assert_eq!(cal.avoided_percent(70.0, Some(65.0)), 70.0);
    }

    #[test]
    fn parse_compact_point() {
        assert_eq!("30,900".parse::<CalibrationPoint>().unwrap(), CalibrationPoint::new(30, 900, false));
        assert_eq!(
            "40,1200,true".parse::<CalibrationPoint>().unwrap(),
            CalibrationPoint::new(40, 1200, true)
        );
        assert!("abc".parse::<CalibrationPoint>().is_err());
        assert!("120,900".parse::<CalibrationPoint>().is_err());
    }

    #[test]
    fn duplicate_percent_keeps_last() {
        let cal = Calibration::new(
            &[
                CalibrationPoint::new(30, 500, false),
                CalibrationPoint::new(30, 600, false),
                CalibrationPoint::new(60, 1200, false),
            ],
            0.0,
            0.0,
        )
        .unwrap();
        assert_eq!(cal.points().len(), 2);
        assert_eq!(cal.points()[0].rpm, 600);
    }

    #[test]
    fn infers_unconnected_pump_and_fan_from_calibration() {
        assert_eq!(
            infer_channel_role(&[CalibrationPoint::new(10, 0, false), CalibrationPoint::new(100, 0, false)]),
            ChannelRole::Unconnected
        );
        assert_eq!(
            infer_channel_role(&[
                CalibrationPoint::new(10, 1400, false),
                CalibrationPoint::new(50, 2100, false),
                CalibrationPoint::new(100, 2800, false),
            ]),
            ChannelRole::Pump
        );
        assert_eq!(
            infer_channel_role(&[
                CalibrationPoint::new(10, 0, false),
                CalibrationPoint::new(40, 900, false),
                CalibrationPoint::new(100, 1800, false),
            ]),
            ChannelRole::Fan
        );
    }

    #[test]
    fn infers_role_from_name_and_live_rpm() {
        assert_eq!(infer_role_from_name_and_rpm("AIO Pump", None), Some(ChannelRole::Pump));
        assert_eq!(infer_role_from_name_and_rpm("Fan #5", Some(0.0)), Some(ChannelRole::Unconnected));
        assert_eq!(infer_role_from_name_and_rpm("Fan #7", Some(2800.0)), Some(ChannelRole::Pump));
        assert_eq!(infer_role_from_name_and_rpm("Chassis Fan 1", Some(1050.0)), None);
    }
}

/// 根据校准曲线或实时转速推断出的通道角色。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelRole {
    /// 未连接风扇（全量程 0 RPM）。
    Unconnected,
    /// 疑似水泵（高满载转速且低占空比段不停转）。
    Pump,
    /// 普通散热风扇。
    Fan,
}

/// 根据校准点集合推断通道角色。
#[must_use]
pub fn infer_channel_role(points: &[CalibrationPoint]) -> ChannelRole {
    let max_rpm = points.iter().map(|point| point.rpm).max().unwrap_or(0);
    if max_rpm == 0 {
        return ChannelRole::Unconnected;
    }
    let min_nonzero = points.iter().filter(|point| point.rpm > 0).map(|point| point.rpm).min().unwrap_or(0);
    let stops_at_low = points.iter().any(|point| point.percent <= 15 && point.rpm == 0);
    if (max_rpm >= 2200 && !stops_at_low && min_nonzero >= 1000)
        || (max_rpm >= 2600 && (f32::from(min_nonzero) / f32::from(max_rpm) >= 0.35 || !stops_at_low))
    {
        return ChannelRole::Pump;
    }
    ChannelRole::Fan
}

/// 在尚未校准时，结合名称与当前转速推断通道角色。
#[must_use]
pub fn infer_role_from_name_and_rpm(name: &str, current_rpm: Option<f32>) -> Option<ChannelRole> {
    let lower = name.to_ascii_lowercase();
    if lower.contains("pump") || lower.contains("aio") || name.contains("水泵") {
        return Some(ChannelRole::Pump);
    }
    match current_rpm {
        Some(0.0) => Some(ChannelRole::Unconnected),
        Some(rpm) if rpm >= 2300.0 => Some(ChannelRole::Pump),
        _ => None,
    }
}
