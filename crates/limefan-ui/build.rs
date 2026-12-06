// SPDX-License-Identifier: GPL-3.0-or-later
//! 编译 `.slint` 与内置翻译目录；在 Windows 宿主构建时嵌入应用图标与非提权清单。

fn main() {
    println!("cargo:rerun-if-changed=ui");
    println!("cargo:rerun-if-changed=translations");
    println!("cargo:rerun-if-changed=assets/limefan.ico");
    println!("cargo:rerun-if-changed=assets/limefan.manifest");

    let config = slint_build::CompilerConfiguration::new()
        .with_default_translation_context(slint_build::DefaultTranslationContext::None)
        .with_bundled_translations("translations");
    slint_build::compile_with_config("ui/app.slint", config).expect("编译 ui/app.slint 失败");

    #[cfg(windows)]
    embed_windows_resources();
}

#[cfg(windows)]
fn embed_windows_resources() {
    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/limefan.ico");
    res.set_manifest_file("assets/limefan.manifest");
    res.compile().expect("嵌入 Windows 资源（图标与清单）失败");
}
