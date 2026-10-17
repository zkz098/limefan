// SPDX-License-Identifier: GPL-3.0-or-later
//! 内嵌的 PawnIO 模块。
//!
//! # 这些字节是什么
//!
//! PawnIO 的驱动不暴露任意寄存器访问，它只提供"加载一个模块，然后调用模块里的
//! 函数"。模块是编译过的 Pawn 字节码（`.bin`），由 [PawnIO.Modules] 项目提供。
//!
//! 我们不自己写模块：那意味着维护一份内核可见的、允许任意端口 I/O 的代码，
//! 而且 `LpcIO` 里那些细节（PCI 配置端口黑名单、ASUS EC 的 0x25C/0x25D、
//! BAR 去重、ISA 互斥体约定）都是别人踩出来的。**模块只做端口 I/O 的搬运**，
//! 芯片语义全在我们的 Rust 代码里 —— 那部分才能在 Linux 上测。
//!
//! # 来源与许可
//!
//! * 上游：<https://github.com/namazso/PawnIO.Modules>，版本 **0.2.11**；
//! * 许可：**LGPL-2.1-or-later**（全文见本目录的 `COPYING.LGPL-2.1`）。
//!   LGPL-2.1 允许按 GPL-2.0-or-later 的条款再许可，与本项目的
//!   GPL-3.0-or-later 兼容；
//! * 我们分发的是**上游发布的二进制字节码**，没有修改，也没有从其它项目
//!   （例如 LHM 的 DLL 资源）里提取。每个模块记下 sha256，升级时能对得上。
//!
//! [PawnIO.Modules]: https://github.com/namazso/PawnIO.Modules

/// 一个内嵌模块。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModuleBlob {
    /// 模块名（诊断用）。
    pub name: &'static str,
    /// 上游版本。
    pub version: &'static str,
    /// 字节码。
    pub bytes: &'static [u8],
    /// 上游发布包的 sha256，用来确认我们嵌入的是哪一份。
    pub sha256: &'static str,
}

/// 模块：LPC/Super I/O 端口访问。
///
/// 提供 `ioctl_select_slot`、`ioctl_find_bars`、`ioctl_superio_inb/outb/inw`、
/// `ioctl_pio_inb/outb`。契约（`in`/`out` 的条目数）抄自模块源码的
/// `DEFINE_IOCTL_SIZED`，并且被 [`crate::bus::pawnio`] 的测试逐条锁住。
pub const LPC_IO: ModuleBlob = ModuleBlob {
    name: "LpcIO",
    version: "0.2.11",
    bytes: include_bytes!("../../modules/LpcIO.bin"),
    sha256: "b3896a1cab0d808fca31fe2ebcae045d59dac690da87b17c858bb8da357eb45e",
};

/// 全部内嵌模块。
pub const ALL: &[ModuleBlob] = &[LPC_IO];

/// 按名字找一个模块。
#[must_use]
pub fn find(name: &str) -> Option<&'static ModuleBlob> {
    ALL.iter().find(|module| module.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lpc_io_module_is_embedded_and_looks_like_a_pawn_blob() {
        assert!(!LPC_IO.bytes.is_empty(), "模块字节必须是内嵌的");
        // 上游的 blob 以 4 字节的头部开始；我们不解析它，但至少要能一眼看出
        // "这不是一个空文件/错文件"。
        assert!(LPC_IO.bytes.len() > 4096, "LpcIO 大约 18 KB，收到 {}", LPC_IO.bytes.len());
        assert!(LPC_IO.bytes.starts_with(&[0x00, 0x02, 0x00, 0x00]), "{:02X?}", &LPC_IO.bytes[..4]);
    }

    #[test]
    fn the_module_declares_where_it_came_from() {
        // 分发的字节码必须能追溯到上游与许可
        assert_eq!(LPC_IO.version, "0.2.11");
        assert_eq!(LPC_IO.sha256.len(), 64);
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("modules/COPYING.LGPL-2.1");
        assert!(path.is_file(), "必须随附 LGPL-2.1 全文：{}", path.display());
    }

    #[test]
    fn modules_can_be_found_by_name() {
        assert!(find("LpcIO").is_some());
        assert!(find("NoSuchModule").is_none());
        assert_eq!(ALL.len(), 1);
    }
}
