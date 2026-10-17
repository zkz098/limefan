// SPDX-License-Identifier: GPL-3.0-or-later
//! 曲线编辑的**逻辑**：拖点、加点、删点。
//!
//! 纯函数，全部可单测。`.slint` 只负责把鼠标位置报上来。
//!
//! 这里定的几条规则是"编辑器不会把自己弄坏"的保证：
//!
//! * 拖动时**不能越过相邻点**（越过之后 x 不再单调，曲线会回折）；
//! * 端点固定住 x（只让它上下动）—— 曲线的两端代表"最低温度"和"最高温度"，
//!   让它们左右跑会让用户莫名其妙地丢掉一端；
//! * 加点时如果附近已经有点，就**移动那个点**而不是叠一个上去
//!   （叠上去之后两个点 x 相同，拖动时会互相挡住）。

use crate::curve_path::NormPoint;

/// 两个点在 x 上靠得比这个近就算"同一个点"。
pub const MIN_X_GAP: f32 = 0.02;

/// 拖动第 `index` 个点到 `(x, y)`。
///
/// `y` 会夹到 `0..=1`；`x` 会夹在相邻两点之间（端点则锁住 x）。
#[must_use]
pub fn move_point(points: &[NormPoint], index: usize, x: f32, y: f32) -> Vec<NormPoint> {
    let mut next = points.to_vec();
    if index >= next.len() {
        return next;
    }
    let y = if y.is_nan() { next[index].y } else { y.clamp(0.0, 1.0) };
    let x = if x.is_nan() { next[index].x } else { x };

    let last = next.len() - 1;
    let new_x = if index == 0 {
        // 左端点：x 固定，只让它上下动
        next[0].x
    } else if index == last {
        next[last].x
    } else {
        let lower = next[index - 1].x + MIN_X_GAP;
        let upper = next[index + 1].x - MIN_X_GAP;
        // 相邻两点太近时（用户自己拖出来的），退化成一个夹紧的区间
        if lower > upper { (lower + upper) / 2.0 } else { x.clamp(lower, upper) }
    };
    next[index] = NormPoint::new(new_x, y).clamped();
    next
}

/// 在 `(x, y)` 处加一个点。
///
/// 附近已经有点（`MIN_X_GAP` 之内）时就移动它 —— 见模块头。
#[must_use]
pub fn add_point(points: &[NormPoint], x: f32, y: f32) -> Vec<NormPoint> {
    let candidate = NormPoint::new(x, y).clamped();
    if let Some(index) = points.iter().position(|point| (point.x - candidate.x).abs() < MIN_X_GAP) {
        return move_point(points, index, candidate.x, candidate.y);
    }
    let mut next = points.to_vec();
    next.push(candidate);
    next.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal));
    next
}

/// 删掉第 `index` 个点。
///
/// **少于两个点时拒绝删**：一个点画不出曲线，而"曲线不见了"比"删不掉"更让人困惑。
#[must_use]
pub fn remove_point(points: &[NormPoint], index: usize) -> Vec<NormPoint> {
    if points.len() <= 2 || index >= points.len() {
        return points.to_vec();
    }
    let mut next = points.to_vec();
    next.remove(index);
    next
}

/// 把一组点规范化：夹紧、按 x 排序、去掉挨得太近的。
///
/// 从配置里读进来的点可能来自别的程序（FanControl 迁移、手工编辑的 TOML），
/// 所以**不能**假定它们已经排好序、没有重复。
#[must_use]
pub fn normalize(points: &[NormPoint]) -> Vec<NormPoint> {
    let mut sorted: Vec<NormPoint> = points.iter().map(|point| point.clamped()).collect();
    sorted.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal));
    let mut out: Vec<NormPoint> = Vec::with_capacity(sorted.len());
    for point in sorted {
        match out.last() {
            Some(last) if (point.x - last.x).abs() < MIN_X_GAP => {
                // 挨得太近：保留后一个（用户新写的那条更可能是意图）
                out.pop();
                out.push(point);
            }
            _ => out.push(point),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn points() -> Vec<NormPoint> {
        vec![NormPoint::new(0.0, 0.2), NormPoint::new(0.5, 0.5), NormPoint::new(1.0, 1.0)]
    }

    #[test]
    fn dragging_a_middle_point_changes_both_axes() {
        let next = move_point(&points(), 1, 0.6, 0.8);
        assert!((next[1].x - 0.6).abs() < 1e-6);
        assert!((next[1].y - 0.8).abs() < 1e-6);
        assert_eq!(next.len(), 3, "拖动不该增减点");
    }

    /// 拖过相邻点会让 x 不再单调，曲线回折 —— 必须挡住。
    #[test]
    fn dragging_cannot_cross_a_neighbour() {
        let next = move_point(&points(), 1, 0.99, 0.5);
        assert!(next[1].x < next[2].x, "不能越过右边的点：{next:?}");
        assert!((next[1].x - (1.0 - MIN_X_GAP)).abs() < 1e-6, "{next:?}");

        let next = move_point(&points(), 1, -1.0, 0.5);
        assert!(next[1].x > next[0].x, "不能越过左边的点：{next:?}");
        assert!((next[1].x - MIN_X_GAP).abs() < 1e-6, "{next:?}");
    }

    /// 端点锁 x：它们代表"最低温度"和"最高温度"，让它们左右跑会让用户莫名丢掉一端。
    #[test]
    fn the_endpoints_keep_their_x() {
        let next = move_point(&points(), 0, 0.4, 0.9);
        assert_eq!(next[0].x, 0.0, "左端点不该左右移动");
        assert!((next[0].y - 0.9).abs() < 1e-6, "但它要能上下动");

        let next = move_point(&points(), 2, 0.4, 0.1);
        assert_eq!(next[2].x, 1.0);
        assert!((next[2].y - 0.1).abs() < 1e-6);
    }

    #[test]
    fn dragging_clamps_the_vertical_axis() {
        assert_eq!(move_point(&points(), 1, 0.5, 5.0)[1].y, 1.0);
        assert_eq!(move_point(&points(), 1, 0.5, -5.0)[1].y, 0.0);
        // NaN 不该污染点集
        assert_eq!(move_point(&points(), 1, f32::NAN, f32::NAN)[1], points()[1]);
    }

    #[test]
    fn dragging_an_unknown_index_is_a_no_op() {
        assert_eq!(move_point(&points(), 9, 0.5, 0.5), points());
    }

    #[test]
    fn adding_a_point_keeps_the_order() {
        let next = add_point(&points(), 0.25, 0.3);
        assert_eq!(next.len(), 4);
        for pair in next.windows(2) {
            assert!(pair[0].x < pair[1].x, "加点之后必须仍然有序：{next:?}");
        }
    }

    /// 附近已经有点时移动它，而不是叠一个上去 —— 叠上去之后两个点 x 相同，
    /// 拖动时会互相挡住。
    #[test]
    fn adding_near_an_existing_point_moves_it_instead() {
        let next = add_point(&points(), 0.505, 0.9);
        assert_eq!(next.len(), 3, "不该多出一个点");
        assert!((next[1].y - 0.9).abs() < 1e-6, "应当把原来那个点挪过去：{next:?}");
    }

    #[test]
    fn removing_keeps_at_least_two_points() {
        let two = vec![NormPoint::new(0.0, 0.2), NormPoint::new(1.0, 1.0)];
        assert_eq!(remove_point(&two, 0).len(), 2, "只剩两个点时不该再删");
        assert_eq!(remove_point(&points(), 1).len(), 2);
        assert_eq!(remove_point(&points(), 9).len(), 3, "越界是空操作");
    }

    /// 从配置读进来的点可能乱序、重复、越界 —— 都要能收拾干净。
    #[test]
    fn normalize_cleans_up_foreign_data() {
        let messy = vec![
            NormPoint::new(1.0, 1.0),
            NormPoint::new(0.0, 0.2),
            NormPoint::new(0.501, 0.6),
            NormPoint::new(0.505, 0.7), // 与上一个挨得太近
            NormPoint::new(2.0, -1.0),  // 越界
        ];
        let clean = normalize(&messy);
        for pair in clean.windows(2) {
            assert!(pair[0].x < pair[1].x, "{clean:?}");
        }
        assert!(clean.iter().all(|point| (0.0..=1.0).contains(&point.x)));
        assert!(clean.iter().all(|point| (0.0..=1.0).contains(&point.y)));
        // 夹紧之后 x=1.0 上有两个点（1,1 与 2,-1），它们也挨太近 → 一起并掉。
        // 所以 5 个点进去、3 个点出来。
        assert_eq!(clean.len(), 3, "挨太近的都该并掉：{clean:?}");
        assert!((clean.last().unwrap().x - 1.0).abs() < 1e-6);
    }
}
