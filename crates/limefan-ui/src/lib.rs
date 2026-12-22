// SPDX-License-Identifier: GPL-3.0-or-later
//! limefan 的图形界面（Slint，**非提权**）。
//!
//! 它只做一件事：把引擎的状态画出来，把用户的操作变成 `CtlRequest` 发出去。
//! **从不碰硬件**，也不写注册表。
//!
//! # 分工
//!
//! | 逻辑 | 在哪 | 怎么测 |
//! |---|---|---|
//! | 曲线 → SVG path 的几何 | [`curve_path`] | 单元测试 |
//! | 拖点/加点/删点 | [`curve_edit`] | 单元测试 |
//! | 引擎数据 → 界面模型 | [`view_model`] | 单元测试 |
//! | 与引擎的往返 | [`bridge`] | 集成测试（真 `CtlServer` + `MockHardware`） |
//! | 布局与绘制 | `ui/*.slint` | 编译期检查 |
//!
//! 这条分工与项目其它部分一致：**能被单测的东西不放进 `.slint`**。

#![deny(unsafe_code)]
#![warn(missing_debug_implementations, rust_2018_idioms)]

pub mod actions;
pub mod bridge;
pub mod curve_edit;
pub mod curve_path;
pub mod notify;
pub mod onboarding;
pub mod service_mgr;
pub mod updater;
pub mod view_model;

/// Slint 编译出来的组件与结构体。
///
/// `build.rs` 编译 `ui/app.slint`；这里把生成的东西放进一个模块，于是
/// [`view_model`] 可以直接产出这些结构体（它们是普通 Rust 结构体，
/// 在测试里能直接构造与断言）。
// Slint 生成的结构体没有 `Debug`，而这整个 crate 开着 `missing_debug_implementations`
// —— 生成代码不该按我们自己的规范要求，这里放行。
#[allow(missing_debug_implementations)]
pub mod ui {
    slint::include_modules!();
}
