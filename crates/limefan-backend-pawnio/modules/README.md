# 内嵌的 PawnIO 模块

这个目录里是**编译好的 PawnIO 模块字节码**，由 `src/pawnio/modules.rs` 用
`include_bytes!` 内嵌进二进制。运行时它们被交给已安装的 PawnIO 驱动加载。

## 为什么是二进制，而不是我们自己写

模块是内核可见的、允许任意端口 I/O 的代码。自己写意味着要维护它、审计它，
而且 `LpcIO` 里的那些细节（PCI 配置端口黑名单、ASUS EC 的 0x25C/0x25D、
BAR 去重与 8 字节对齐、ISA 互斥体约定）都是别人踩出来的。

**模块只做端口 I/O 的搬运**：`ioctl_superio_inb` 就是"读一个配置寄存器"。
芯片语义（哪个寄存器是温度、怎么写 PWM）全在我们的 Rust 代码里 —— 那部分
才能在 Linux 上测。

## 来源

| 项 | 值 |
|---|---|
| 上游 | <https://github.com/namazso/PawnIO.Modules> |
| 版本 | `0.2.11`（release tag） |
| 发布包 | `release_0_2_11.zip` |
| 许可 | **LGPL-2.1**（见 `COPYING.LGPL-2.1`，取自同一发布包） |
| 文件 | `LpcIO.bin` |
| sha256 | `b3896a1cab0d808fca31fe2ebcae045d59dac690da87b17c858bb8da357eb45e` |

我们分发的是**上游的字节码，未做任何修改**，也没有从其它项目（例如 LHM 的
DLL 资源）里提取。每个模块在 `modules.rs` 里都记了版本与 sha256。

## 更新步骤

```bash
# 1. 下载新的发布包
curl -L -o /tmp/mods.zip \
  https://github.com/namazso/PawnIO.Modules/releases/download/<版本>/release_<版本>.zip
unzip -o /tmp/mods.zip -d /tmp/mods

# 2. 替换文件并核对哈希
cp /tmp/mods/LpcIO.bin modules/
cp /tmp/mods/COPYING   modules/COPYING.LGPL-2.1
sha256sum modules/LpcIO.bin

# 3. 更新 src/pawnio/modules.rs 里的 version 与 sha256，
#    以及 NOTICE 里的版本与哈希。

# 4. 跑测试（会校验内嵌字节的头部与长度）
cargo test -p limefan-backend-pawnio
```

**升级模块前必须先确认 `LpcIO` 的 ioctl 契约没变**：`bus/pawnio.rs` 里的契约测试
逐条锁住了"哪个 ioctl、in/out 各几个条目"。上游若改了契约，那些测试会红 ——
这正是它们存在的意义。

## LGPL 合规

* 完整许可全文随附（`COPYING.LGPL-2.1`）；
* 字节码与上游发布包逐字节相同；
* 想用修改过的模块：替换 `modules/LpcIO.bin` 后重新编译即可（`include_bytes!`
  读的就是这个文件），不需要改任何代码。

如果将来需要支持"运行时替换模块"（而不是重新编译），可以把内嵌改成
"优先从磁盘读、找不到再用内嵌"——`modules.rs` 的接口已经允许这么做。
