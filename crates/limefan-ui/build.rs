// SPDX-License-Identifier: GPL-3.0-or-later
//! 编译 `.slint`。
//!
//! 刻意**不**内嵌字体（`limedl` 内嵌 MiSans VF，靠 `cargo xtask fetch-font` 拉取，
//! 缺了就 panic）。这里用系统字体，于是 CI 与首次构建不需要先下载 15 MB。
//! 要内嵌的话是后续一步，做法照抄 `limedl`。

fn main() {
    println!("cargo:rerun-if-changed=ui");
    slint_build::compile("ui/app.slint").expect("编译 ui/app.slint 失败");
}
