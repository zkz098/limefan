// SPDX-License-Identifier: GPL-3.0-or-later
//! 曲线 → SVG path 的几何。
//!
//! **纯函数**：输入是归一化的点集与像素尺寸，输出是 SVG path 的 `d` 属性。
//! 放在 Rust 而不是 `.slint` 里的理由很直接 —— 这样它能被单测，不用起窗口。
//! 而且以后换渲染器（G1 的备选方案 `SharedPixelBuffer` + tiny-skia）时，
//! 这段几何还能原样用。
//!
//! 坐标系：归一化的 `(0, 0)` 是左下角（温度最低、占空比 0），`(1, 1)` 是右上角。
//! SVG 的 y 轴朝下，所以这里要翻一次。

/// 一个归一化的曲线点。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NormPoint {
    pub x: f32,
    pub y: f32,
}

impl NormPoint {
    #[must_use]
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }

    /// 夹到 `0..=1`（NaN 变成 0，别让它污染整条 path）。
    #[must_use]
    pub fn clamped(self) -> Self {
        Self { x: clamp01(self.x), y: clamp01(self.y) }
    }
}

fn clamp01(value: f32) -> f32 {
    if value.is_nan() {
        return 0.0;
    }
    value.clamp(0.0, 1.0)
}

/// 点集 → SVG path 的 `d`。
///
/// * 点按 x 排序（曲线必须是 x 单调的，否则同一条竖线上会出现两个值）；
/// * **至少两个点**才画得出一条线；少于两个时返回空串（Slint 会画不出东西，
///   但也不会报错）—— 调用方应当自己决定显示"还没有曲线"的空状态；
/// * 尺寸为 0 时返回空串（控件还没布局完时 Slint 会先给 0）。
#[must_use]
pub fn svg_path(points: &[NormPoint], width: f32, height: f32) -> String {
    if points.len() < 2 || width <= 0.0 || height <= 0.0 || !width.is_finite() || !height.is_finite() {
        return String::new();
    }
    let mut sorted: Vec<NormPoint> = points.iter().map(|point| point.clamped()).collect();
    sorted.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal));

    let mut path = String::with_capacity(sorted.len() * 24 + 16);
    for (index, point) in sorted.iter().enumerate() {
        let x = point.x * width;
        let y = (1.0 - point.y) * height;
        if index == 0 {
            path.push_str(&format!("M {x:.1} {y:.1}"));
        } else {
            path.push_str(&format!(" L {x:.1} {y:.1}"));
        }
    }
    path
}

/// 归一化 → 真实单位（温度、占空比）。用于把点集显示成"45 °C → 30%"。
#[must_use]
pub fn to_real(point: NormPoint, temp_min: f32, temp_max: f32) -> (f32, f32) {
    let span = (temp_max - temp_min).max(f32::EPSILON);
    (temp_min + point.x * span, point.y * 100.0)
}

/// 真实单位 → 归一化。
#[must_use]
pub fn from_real(temp: f32, percent: f32, temp_min: f32, temp_max: f32) -> NormPoint {
    let span = (temp_max - temp_min).max(f32::EPSILON);
    NormPoint::new((temp - temp_min) / span, percent / 100.0).clamped()
}

/// 曲线在某个归一化 x 处的值（线性插值）。
///
/// 用于在编辑器上显示"当前温度对应多少占空比"这个工作点 —— 引擎算的是它自己的
/// 那条曲线（含迟滞等），这里只是给用户一个直观的位置感。
#[must_use]
pub fn sample(points: &[NormPoint], x: f32) -> Option<f32> {
    if points.is_empty() {
        return None;
    }
    let mut sorted: Vec<NormPoint> = points.iter().map(|point| point.clamped()).collect();
    sorted.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal));
    if x <= sorted[0].x {
        return Some(sorted[0].y);
    }
    if let Some(last) = sorted.last()
        && x >= last.x
    {
        return Some(last.y);
    }
    for pair in sorted.windows(2) {
        let (left, right) = (pair[0], pair[1]);
        if x >= left.x && x <= right.x {
            let span = right.x - left.x;
            if span <= f32::EPSILON {
                return Some(right.y);
            }
            let ratio = (x - left.x) / span;
            return Some(left.y + ratio * (right.y - left.y));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn points() -> Vec<NormPoint> {
        vec![NormPoint::new(0.0, 0.2), NormPoint::new(0.5, 0.5), NormPoint::new(1.0, 1.0)]
    }

    #[test]
    fn a_path_starts_with_move_and_continues_with_lines() {
        let path = svg_path(&points(), 100.0, 100.0);
        assert!(path.starts_with("M "), "{path}");
        assert_eq!(path.matches('M').count(), 1, "只该有一个起点：{path}");
        assert_eq!(path.matches('L').count(), 2, "三个点 → 两条线段：{path}");
    }

    /// SVG 的 y 轴朝下，而归一化的 y 朝上 —— 忘了翻转会让曲线上下颠倒。
    #[test]
    fn the_vertical_axis_is_flipped_for_svg() {
        let path = svg_path(&[NormPoint::new(0.0, 0.0), NormPoint::new(1.0, 1.0)], 100.0, 50.0);
        // (0,0) 归一化 = 左下 = SVG 的 (0, 50)
        assert!(path.contains("M 0.0 50.0"), "{path}");
        // (1,1) 归一化 = 右上 = SVG 的 (100, 0)
        assert!(path.contains("L 100.0 0.0"), "{path}");
    }

    /// 点必须按 x 排序：同一条竖线上两个值画出来是回折，SVG 会渲染成乱线。
    #[test]
    fn points_are_sorted_by_x() {
        let path = svg_path(
            &[NormPoint::new(1.0, 1.0), NormPoint::new(0.0, 0.2), NormPoint::new(0.5, 0.5)],
            100.0,
            100.0,
        );
        // 直接看 x 坐标序列：应当是递增的
        let xs: Vec<f32> = path
            .split(['M', 'L'])
            .filter_map(|piece| piece.split_whitespace().next())
            .filter_map(|x| x.parse::<f32>().ok())
            .collect();
        assert_eq!(xs, vec![0.0, 50.0, 100.0], "点必须按 x 排序：{path}");
    }

    #[test]
    fn too_few_points_or_a_zero_size_yields_no_path() {
        assert_eq!(svg_path(&[], 100.0, 100.0), "");
        assert_eq!(svg_path(&[NormPoint::new(0.5, 0.5)], 100.0, 100.0), "");
        // 控件还没布局完时 Slint 会给 0 —— 不能因此 panic 或产出非法 path
        assert_eq!(svg_path(&points(), 0.0, 100.0), "");
        assert_eq!(svg_path(&points(), 100.0, 0.0), "");
        assert_eq!(svg_path(&points(), f32::NAN, 100.0), "");
    }

    #[test]
    fn out_of_range_and_nan_points_are_clamped() {
        let path = svg_path(&[NormPoint::new(-5.0, 9.0), NormPoint::new(f32::NAN, 0.5)], 100.0, 100.0);
        // 第一个点被夹到 (0,1) → SVG (0,0)；NaN 的 x 变成 0
        assert!(path.contains("M 0.0 0.0"), "{path}");
        assert!(!path.contains("NaN"), "{path}");
    }

    #[test]
    fn real_units_round_trip() {
        let point = from_real(60.0, 50.0, 20.0, 100.0);
        assert!((point.x - 0.5).abs() < 1e-6, "{point:?}");
        assert!((point.y - 0.5).abs() < 1e-6);
        let (temp, percent) = to_real(point, 20.0, 100.0);
        assert!((temp - 60.0).abs() < 1e-3, "{temp}");
        assert!((percent - 50.0).abs() < 1e-3, "{percent}");
    }

    #[test]
    fn sampling_interpolates_and_clamps_outside_the_range() {
        let points = points();
        assert_eq!(sample(&points, 0.0), Some(0.2));
        assert_eq!(sample(&points, 1.0), Some(1.0));
        assert!((sample(&points, 0.25).unwrap() - 0.35).abs() < 1e-6);
        // 越界时取端点值（曲线是平的，不外推）
        assert_eq!(sample(&points, -1.0), Some(0.2));
        assert_eq!(sample(&points, 2.0), Some(1.0));
        assert_eq!(sample(&[], 0.5), None);
    }
}
