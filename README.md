<div align="center">

# limefan

**Windows 风扇控制软件 —— Rust + Slint 重写，非提权 UI + 特权服务**

[![License: GPL-3.0-or-later](https://img.shields.io/badge/license-GPL--3.0--or--later-blue.svg)](LICENSE)
[![CI](https://github.com/limefan/limefan/actions/workflows/ci.yml/badge.svg)](../../actions)

</div>

---

## 这是什么

limefan 是一个 Windows 风扇控制软件：读温度、按曲线算占空比、写 Super-I/O / EC 寄存器。
它的目标不是"再造一个同类工具"，而是把这类工具长期存在的三个问题解决掉：

| 问题 | 现有工具 | limefan |
|---|---|---|
| UI 必须以管理员运行，UAC 每次弹窗、拖放/输入法受限，驱动 IOCTL 暴露在交互进程里 | ✅ 常见 | **特权服务 + 非提权 UI**，安装时一次提权 |
| 内核驱动用的是已被 Defender 拉黑的 WinRing0 | 部分仍在使用 | 只支持 **PawnIO**（签名驱动 + 校验过的字节码模块），并在 `deny.toml` 里永久禁用 WinRing0 |
| 插件是"丢一个 dll 进目录"，与主程序共享地址空间 | 常见 | 内置扩展点用 Rust trait，第三方插件跑在 **WASM 沙箱**里（M5） |

同时它直接兼容从其它风扇控制软件迁移过来的配置文件，迁移成本近乎为零。

## 当前状态

**M0（地基）已完成** —— 控制语义可用、可测试，但**还不能控制真实风扇**。

| 里程碑 | 内容 | 状态 |
|---|---|---|
| **M0 地基** | 领域层（曲线/控制/校准）、引擎骨架、模拟后端、CLI 调试台、CI | ✅ 完成 |
| M1 可用 | 配置文件 + 导入器、LibreHardwareMonitor sidecar、真实硬件读写 | 🚧 进行中 |
| M2 纯 Rust | PawnIO 后端（Nuvoton / ITE / MSR） | ⬜ |
| M3 GPU | NVIDIA / AMD 温度（风扇控制标实验性） | ⬜ |
| M4 服务与 UI | Windows 服务、Slint UI、托盘、自动校准向导 | ⬜ |
| M5 发布 | 安装包、签名、自动更新、WASM 插件 | ⬜ |

详见 [`docs/implementation-plan.md`](docs/implementation-plan.md)。

## 试一试（M0）

现在只有模拟后端，但控制逻辑是真的——可以完整跑一遍闭环：

```bash
git clone https://github.com/limefan/limefan && cd limefan

# 看看后端提供了什么
cargo run -p limefan-cli -- list-sensors

# 生成一份示例配置（和模拟硬件匹配）
cargo run -p limefan-cli -- demo --out limefan.json

# 校验配置
cargo run -p limefan-cli -- validate limefan.json

# 用模拟硬件跑 20 个 tick，逐 tick 看曲线、指令、实际转速
cargo run -p limefan-cli -- sim --ticks 20
```

`sim` 的输出长这样（`指令%→实际% / RPM`，`!` 表示检测到外部程序在抢写）：

```
tick  CPU°C      曲线           控制点 → 指令%（实际% / RPM）
   1  45.0       26/30/30     CPU Fan 30%→0% /900   System Fan #1 25%→0% /600
   2  45.0       26/30/30     CPU Fan 26%→30% /1290 System Fan #1 30%→25% /825
   3  45.0       26/30/30     CPU Fan 26%→26% /1241 System Fan #1 30%→30% /870
```

还可以喂一段温度脚本，观察风扇怎么跟随：

```bash
cat > temps.txt <<'EOF'
40
40
55
70
85
85
60
45
EOF
cargo run -p limefan-cli -- sim --ticks 8 --script temps.txt
```

## 文档

| 文档 | 内容 |
|---|---|
| [`docs/control-semantics.md`](docs/control-semantics.md) | **控制语义规格**（编号 C-xx，与测试一一对应） |
| [`docs/architecture.md`](docs/architecture.md) | 分层、进程/线程模型、数据流、错误处理原则 |
| [`docs/implementation-plan.md`](docs/implementation-plan.md) | 里程碑、工作分解、依赖清单、风险登记册 |
| [`docs/fancontrol-internals.md`](docs/fancontrol-internals.md) | 对标实现的内部机制分析（仅用于行为规格研究） |
| [`docs/rust-slint-feasibility.md`](docs/rust-slint-feasibility.md) | 技术选型可行性论证 |

## 仓库结构

```
crates/
  limefan-core/      领域层：曲线 / 控制输出级 / 迟滞 / 校准（无平台依赖，100+ 单元测试）
  limefan-engine/    硬件 trait / 配置模型 / 1 Hz 控制环 / 模拟后端
  limefan-cli/       调试 CLI：list-sensors / demo / validate / sim
docs/                规格与设计文档
tools/               辅助脚本（反编译分析、HIL 夹具）
```

## 开发

```bash
cargo test --workspace                                    # 全部测试
cargo clippy --workspace --all-targets -- -D warnings      # 必须零告警
cargo fmt --all
rustup target add x86_64-pc-windows-gnu
cargo check --workspace --target x86_64-pc-windows-gnu     # 目标平台交叉检查
```

改控制行为时请先读 [`CONTRIBUTING.md`](CONTRIBUTING.md)：语义规格与测试必须同步更新。

## 许可

`GPL-3.0-or-later`。选择 "or later" 是为了与 PawnIO（`GPL-2.0-or-later` + IOCTL 接口例外）
保持兼容。第三方组件的许可、以及本项目与第三方闭源软件之间的 clean-room 关系，
见 [`NOTICE`](NOTICE)。

limefan 与 Rem0o 的 "Fan Control" 无任何隶属或派生关系；
本项目仅以行为规格的方式参考了该类工具的公开文档与用户可见行为，以便用户迁移。
