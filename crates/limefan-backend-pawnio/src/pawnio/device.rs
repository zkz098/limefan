// SPDX-License-Identifier: GPL-3.0-or-later
//! 设备：持有 PawnIO 句柄与已加载的模块。
//!
//! 从 [`crate::pawnio::error`] 里拆出来单独一个文件，因为它是"有生命周期的东西"
//! （`Drop` 要关句柄），而错误类型是纯数据。

pub use super::error::PawnIoDevice;
