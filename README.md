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
| **M1 可用** | TOML 配置（读写/校验/迁移/多配置档）、配置驱动的模拟回归 | ✅ 完成 |
| **M1.5 真实硬件** | LHM sidecar、命名管道协议、真实读写、空跑模式、`hardware` 诊断、**自动校准（真机验证）** | ✅ 完成 |
| M2 纯 Rust | PawnIO 后端（Nuvoton / ITE / MSR） | ⬜ |
| M3 GPU | NVIDIA / AMD 温度（风扇控制标实验性） | ⬜ |
| M4 服务与 UI | Windows 服务、Slint UI、托盘、自动校准向导 | ⬜ |
| M5 发布 | 安装包、签名、自动更新、WASM 插件 | ⬜ |

详见 [`docs/implementation-plan.md`](docs/implementation-plan.md)。

## 试一试

不接真实硬件也能跑通全链路：内置的假 sidecar 实现了与真实 sidecar 完全相同的协议，
所以 `hardware` 命令和 `sim --backend lhm` 都能立刻用上。

### 不需要任何硬件

配置、校验、控制逻辑都是真的：

```bash
git clone https://github.com/limefan/limefan && cd limefan

# 1) 生成一份示例配置档（TOML），并设为当前
cargo run -p limefan-cli -- profile init

# 2) 看看它长什么样，以及有哪些配置档
cargo run -p limefan-cli -- profile list
cargo run -p limefan-cli -- profile show

# 3) 校验（会告诉你哪个温度源在当前硬件上不存在、哪条曲线参数矛盾……）
cargo run -p limefan-cli -- validate

# 4) 用模拟硬件跑 15 个 tick，逐 tick 看曲线、指令、实际转速
cargo run -p limefan-cli -- sim --ticks 15
```

`sim` 的输出（`指令%→实际% / RPM`；`!` = 检测到外部程序在抢写，`~` = 输出被校准避让区修正）：

```
tick  曲线输入     曲线（名字=输出）                  CPU Fan   System Fan #1
   1  45.0     CPU=26 Case=50 System=50   30%→0% /600   25%→0% /600
   2  45.0     CPU=26 Case=50 System=50   26%→30% /466   33%→25% /371
   3  45.0     CPU=26 Case=50 System=50   26%→26% /394   41%→33% /523
```

「曲线输入」一列只统计**曲线真正读的那些温度源**：一台机器上还有内存条的上限寄存器
（`Thermal Sensor Critical High Limit` = 85 °C）、没接的温度传感器（3 °C），
把它们算进来这一列就没有意义了。

喂一段温度脚本，观察风扇怎么跟随（每行一个 tick，只写数字就作用于配置里的第一个温度源）：

```bash
printf '40\n40\n55\n70\n85\n85\n60\n45\n' > temps.txt
cargo run -p limefan-cli -- sim --ticks 8 --script temps.txt

# 也可以按 id 指定多个传感器，`-` 表示"读不到"
printf '/amdcpu/0/temperature/0=80; /lpc/nct6687d/temperature/0=-\n' > temps.txt
cargo run -p limefan-cli -- sim --ticks 3 --script temps.txt --format csv
```

### 接真实硬件（Windows）

```bash
# 1) 编译 sidecar（需要 .NET SDK 8；产物自带运行时）
dotnet build lhm-sidecar -c Release

# 2) 把 lhm-sidecar.exe 放在 limefan.exe 旁边，然后自动拉起它
limefan --spawn-sidecar hardware list

# 3) 我的配置在这台机器上能用吗？（检查每个引用的 id 是否存在、控制点有没有配对转速）
limefan --spawn-sidecar hardware doctor

# 4) 空跑：算出并打印控制指令，但一个寄存器都不写
limefan --spawn-sidecar sim --backend lhm --ticks 10

# 5) 确认无误后真的开始控（退出时会把控制权交还固件）
limefan --spawn-sidecar sim --backend lhm --apply
```

写 PWM 是这套软件里唯一有物理后果的操作，所以默认只做空跑：
`sim --backend lhm` 不带 `--apply` 走 `DryRunHardware`，`hardware set` 不带 `--yes` 只打印意图。

没有 Windows 机器时，可以用假 sidecar 验证同一套链路：

```bash
cargo run -p limefan-ipc --example fake-sidecar -- --pipe limefan-lhm
limefan --sidecar-pipe limefan-lhm hardware doctor
limefan sim --backend lhm --ticks 10
```

## 配置文件

配置是 TOML，放在平台约定的目录里（`limefan profile path` 会告诉你具体位置）。
它**就是给人改的**，所以每个可选项都会写出来、每条曲线是一段独立的块：

```toml
format_version = 1

[[curves]]
name = "CPU"
mode = "percent"
type = "graph"
temperature_source = "/amdcpu/0/temperature/0"
points = [{ temp = 40.0, speed = 20.0 }, { temp = 60.0, speed = 45.0 }, { temp = 85.0, speed = 100.0 }]
hysteresis = { up_c = 2.0, down_c = 2.0, response_up_ticks = 1, response_down_ticks = 1, ignore_at_limits = true }

[[controls]]
id = "/lpc/nct6687d/control/0"
name = "CPU Fan"
enabled = true
curve = "CPU"
paired_rpm = "/lpc/nct6687d/fan/0"
start_percent = 30.0     # 起动脉冲：前 5 个 tick 输出 30%
stop_percent = 20.0      # 目标低于 20% 时直接写 0
step_up = 8.0            # 每 tick 最多涨 8%
step_down = 8.0
```

* `[[curves]]` / `[[controls]]` / `[[custom_sensors]]` 是各自的数组表，顺序即 UI 里的顺序；
* 每个字段的含义见 [`docs/control-semantics.md`](docs/control-semantics.md)；
* 写坏的配置不会让程序罢工：解析失败会告诉你哪一行，校验问题会逐条列出，
  且只影响出问题的那一条；
* 文件带 `format_version`，旧版本配置会走迁移链自动升级。

## 文档

| 文档 | 内容 |
|---|---|
| [`docs/control-semantics.md`](docs/control-semantics.md) | **控制语义规格**（编号 C-xx，与测试一一对应） |
| [`docs/configuration.md`](docs/configuration.md) | TOML 配置格式、字段速查、版本迁移与多配置档 |
| [`docs/architecture.md`](docs/architecture.md) | 分层、进程/线程模型、数据流、错误处理原则 |
| [`docs/hardware-support.md`](docs/hardware-support.md) | **实际验证过**的主板/CPU/显卡矩阵与已知限制 |
| [`docs/implementation-plan.md`](docs/implementation-plan.md) | 里程碑、工作分解、依赖清单、风险登记册 |
| [`docs/m2-plan.md`](docs/m2-plan.md) | **下一步方案**：服务化 + 纯 Rust PawnIO 后端 |
| [`docs/fancontrol-internals.md`](docs/fancontrol-internals.md) | 对标实现的内部机制分析（仅用于行为规格研究） |
| [`docs/rust-slint-feasibility.md`](docs/rust-slint-feasibility.md) | 技术选型可行性论证 |
| [`lhm-sidecar/README.md`](lhm-sidecar/README.md) | sidecar 线协议参考 + 必须满足的语义契约 |
| [`docs/adr/`](docs/adr/) | 架构决策记录（含"评估过并否掉"的结论与证据） |

## 仓库结构

```
crates/
  limefan-core/        领域层：曲线 / 控制输出级 / 迟滞 / 校准（无平台依赖，100+ 单元测试）
  limefan-config/      TOML 配置：模型 / 校验 / 版本迁移 / 多配置档
  limefan-ipc/         sidecar 协议 / 帧编解码 / 客户端与服务端 / FakeSidecar
  limefan-engine/      硬件 trait / 1 Hz 控制环 / 模拟后端 / 后端合并 / 空跑包装
  limefan-backend-lhm/ LHM sidecar 后端（纯管道客户端，无 FFI、无 .NET 依赖）
  limefan-cli/         调试 CLI：profile / validate / sim / hardware
lhm-sidecar/           .NET sidecar（LHM 的忠实镜像；协议参考在同目录 README）
docs/                  规格与设计文档（含 ADR：评估过并否掉的方案）
tools/                 辅助脚本（反编译分析、HIL 夹具）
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
