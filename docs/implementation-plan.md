# limefan 实施计划

> **项目**：limefan —— Windows 风扇控制软件（对标 Fan Control / Rem0o）
> **许可**：`GPL-3.0-or-later`
> **技术栈**：Rust 2024 / Slint 1.18+
> **目标平台**：Windows 10 1809+ / 11，x86_64（后期考虑 aarch64）
> **关联文档**：[`fancontrol-internals.md`](./fancontrol-internals.md)（对标实现剖析）、[`rust-slint-feasibility.md`](./rust-slint-feasibility.md)（可行性论证）

---

## 1. 项目定位与范围

### 1.1 一句话

用 Rust 写一个**非提权 UI + 特权服务**、**可直接导入 FanControl 配置**、**插件运行在 WASM 沙箱**内的风扇控制软件。

### 1.2 MVP 范围（1.0）

**必须**
- 主板风扇：Nuvoton NCT668x / NCT67xx、ITE IT86xx/IT87xx 的 PWM 写 + Tacho 读 + 温度读
- GPU 温度作为曲线输入（NVIDIA 走 NVAPI；AMD 走 ADLX 或 WMI 兜底）
- CPU 温度（PawnIO `IntelMSR` / `RyzenSMU`；兜底 ACPI thermal zone）
- 硬盘温度（Storage API / SMART）
- 7 种曲线 + 混合；迟滞/响应时间/步进/Start%/Stop%/Offset/Minimum%
- 自定义传感器：Mix / TimeAverage / Offset / File
- 风扇校准（自动扫描 + 手动编辑 + RPM 模式 + 共振避让带）
- 外部篡改检测 + `?` 指示 + ForceApply
- 配置文件（原生 JSON）+ **FanControl `userConfig.json` 导入**
- Windows 服务（无人登录也控风扇）+ 托盘 + 开机自启 + 单实例
- 引导式初始设置（自动配对 + 自动校准）
- CLI（`list-sensors` / `sample` / `set-duty` / `sim`）—— 也是主要调试入口
- 中文 / 英文 UI

**非目标（1.x 再说）**
- 自研内核驱动（永远不做）
- 笔记本 EC（Dell/Lenovo/ASUS 的 `IsaBridgeEC` 路径）
- RGB / 超频 / 电压
- 内存 SPD 温度
- macOS / Linux（core 保持可移植，但不做后端；Linux 的 hwmon 后端留接口）
- GPU 风扇闭环校准

### 1.3 成功指标

| 指标 | 目标 |
|---|---|
| 硬件在环测试覆盖 | ≥ 5 台不同主板（Nuvoton ×3、ITE ×2）通过全部 HIL 用例 |
| 控制语义一致性 | 与 FanControl 在 1000 组随机输入下的输出逐 tick 一致（见 §8.1 金标准表） |
| 空闲开销 | CPU < 0.3%、常驻内存（UI 隐藏）< 40 MB、服务 < 15 MB |
| 从零到控制成功 | 新用户 ≤ 3 次点击 |
| 冷启动到开始控制 | < 3 s |

---

## 2. 许可与合规

### 2.1 本项目许可

* `GPL-3.0-or-later`，SPDX 头：`// SPDX-License-Identifier: GPL-3.0-or-later`
* 每个源文件加 SPDX 头；仓库根放 `LICENSE`（GPL-3.0 全文）+ `COPYING.NOTES`（说明为何是 "or later"）。
* 贡献流程：**DCO**（`Signed-off-by`），不要求 CLA —— 保持与 GPL 社区惯例一致。
* 若日后需要闭源商业版，因为版权分散在贡献者手里，必须回到 AGPL/GPL 之外重新授权 → **本项目明确不做闭源商业版**。

### 2.2 第三方依赖许可核查

| 依赖 | 许可 | 与本项目兼容性 | 处置 |
|---|---|---|---|
| **PawnIO / PawnIOLib** | `GPL-2.0-or-later` + **IOCTL 接口例外** | ✅ 完全兼容 | 例外条款明确允许「仅通过 device IO control 接口通信的独立模块」。我们通过 `libloading` 动态加载 `PawnIOLib.dll` 并发 IOCTL，属于例外覆盖范围 |
| PawnIO 模块（`LpcIO.p` 等） | `GPL-2.0-or-later` | ✅ | 随 PawnIO 安装，不随我们分发；若内置则一并遵守 GPL |
| **LibreHardwareMonitor**（sidecar 路径） | `MPL-2.0` | ✅ 与 GPL-3.0 兼容 | 独立进程调用，无链接；如需修改其源码，把修改部分以 MPL 发布 |
| **Slint** | `GPL-3.0-only` / Royalty-free / Commercial | ✅ **直接用 GPLv3 分支** | 因为是 GPL 项目，**无需 `AboutSlint` 组件、无需徽章**，只要整体 GPL 化 |
| `fancontrol-rs`（参考/借鉴） | `Apache-2.0` | ✅ 与 GPL-3.0 单向兼容 | 若借鉴代码：保留 `NOTICE` + 在原文件注明来源与 Apache-2.0 许可 |
| `nvapi-sys` / `nvapi-hi` | MIT/Apache-2.0（绑定）+ NVIDIA 专有 SDK | ⚠️ | 只动态加载系统 `nvapi64.dll`，**不再分发** NVIDIA SDK 二进制 |
| `adlx` | MIT/Apache-2.0（绑定）+ AMD 专有 | ⚠️ | 同上；ADLX 运行时由驱动提供 |
| Windows 系统库 | — | ✅ | `windows` crate 只是绑定 |

> **Gate G0**：每次引入新依赖前跑 `cargo deny check licenses`（见 §8.4）。CI 必须绿。

### 2.3 Clean-room 声明

`fancontrol-internals.md` 的内容来自对 **闭源软件公开发布二进制** 的反编译，仅用于**行为规格**研究。
本项目代码：

* 只依据「**公开文档 + 可观测行为 + 独立推导的控制语义**」编写；
* **不复制**任何反编译产物中的代码、字符串常量、注释；
* 曲线/控制参数的**语义**（如 `Stop%` 的含义）属于功能规格，不受版权保护；
* 上述语义以 §8.1 的「金标准表」形式固化，作为独立实现的规格来源。

在仓库 `NOTICE` 中记录这一声明，并保留 `tools/` 下的分析脚本（本身也是我们自己的代码）。

---

## 3. 技术栈与依赖清单

### 3.1 Workspace 依赖（版本在实施时 pin 到当前最新兼容版）

| crate | 版本 | 用途 | 许可 | 备注 |
|---|---|---|---|---|
| `slint` | 1.18 | UI | GPL-3.0-only（选此分支） | features: `system-tray`, `renderer-femtovg`, `compat-1-2` |
| `slint-build` | 1.18 | build.rs 编译 `.slint` | 同上 | |
| `serde` / `serde_json` | 1 | 配置 | MIT/Apache-2.0 | |
| `toml` | 0.9 | 人可读配置（可选） | MIT/Apache-2.0 | |
| `thiserror` | 2 | 错误 | MIT/Apache-2.0 | |
| `tracing` / `tracing-subscriber` / `tracing-appender` | 0.1 / 0.3 / 0.2 | 日志 | MIT | 滚动文件 |
| `clap` | 4.5 | CLI | MIT/Apache-2.0 | derive |
| `libloading` | 0.9 | `PawnIOLib.dll` / `nvapi64.dll` 动态加载 | ISC | |
| `windows` | 0.62 | Win32 API（服务、提权、互斥体、Storage、WMI 兜底） | MIT/Apache-2.0 | 只开需要的 feature，控制编译时间 |
| `windows-service` | 0.8 | 服务宿主 | MIT/Apache-2.0 | |
| `interprocess` | 2.4 | 命名管道 | MIT/Apache-2.0 | 或自制 `windows` + `CreateNamedPipeW` |
| `postcard` 或 `bincode` | 1 / 2 | IPC 报文 | MIT/Apache-2.0 | 优先 `postcard`（no_std、紧凑） |
| `wmi` | 0.18 | 进程监听 / ACPI 温度兜底 | MIT | 仅 Windows |
| `once_cell` / `parking_lot` | 1 / 0.12 | | MIT/Apache-2.0 | |
| `proptest` | 1 | 属性测试 | MIT/Apache-2.0 | dev |
| `insta` | 1 | 快照测试（配置迁移） | Apache-2.0 | dev |
| `wasmtime` | 3x | 插件沙箱 | Apache-2.0 WITH LLVM-exception | Phase 5 才引入 |
| `self_update` | 0.42 | 自动更新 | MIT | 或自研（更可控） |

### 3.2 明确不引入

* `nvapi-sys` / `adlx` 在 M3 之前不引入（先做温度，不做 GPU 控制）。
* 不收 `libc`/`nix` 之外的 POSIX 依赖：core 保持 `#![cfg_attr(not(windows), allow(dead_code))]` 可编译。
* 不引入 `tokio`：1 Hz 控制环用 `std::thread` + `Condvar` 足够，避免 async 复杂度污染领域层。
  （服务侧的 IPC 用一进程一线程 + 阻塞 IO 即可，量级完全够。）

---

## 4. 仓库结构

```
limefan/
├─ Cargo.toml                    # workspace
├─ LICENSE                       # GPL-3.0 全文
├─ COPYING.NOTES / NOTICE        # 许可说明 + clean-room 声明
├─ CONTRIBUTING.md               # DCO
├─ README.md / README.zh-CN.md
├─ deny.toml                     # cargo-deny 许可与安全策略
├─ rustfmt.toml / clippy.toml
├─ docs/
│  ├─ fancontrol-internals.md
│  ├─ rust-slint-feasibility.md
│  ├─ implementation-plan.md     # 本文
│  ├─ control-semantics.md       # §8.1 金标准表（规格）
│  ├─ architecture.md
│  ├─ hardware-support.md        # 芯片支持矩阵 + 贡献指南
│  └─ testing.md                 # HIL 手册
├─ tools/
│  ├─ decompile-fancontrol.sh
│  └─ hil/                       # 硬件在环测试脚本 / 报告采集
├─ .github/workflows/ci.yml
├─ crates/
│  ├─ limefan-core/              # 领域层：曲线、控制输出级、迟滞、校准（无平台依赖）
│  ├─ limefan-config/            # TOML 配置：模型 / 校验 / 迁移 / 多配置档
│  ├─ limefan-ipc/               # sidecar 协议 / 帧编解码 / 客户端与服务端 / FakeSidecar
│  ├─ limefan-engine/            # Hardware trait + 1 Hz 控制环 + MockHardware + 后端合并 + 空跑包装
│  ├─ limefan-backend-lhm/       # LHM sidecar 后端（纯管道客户端，无 FFI、无 .NET 依赖）
│  ├─ limefan-backend-pawnio/    # M2：PawnIO FFI + LpcIO/EC + 芯片驱动
│  ├─ limefan-backend-nvapi/     # M3：NVIDIA 温度（+后期风扇）
│  ├─ limefan-backend-adlx/      # M3：AMD 温度
│  ├─ limefan-sensors/           # 硬盘 SMART / ACPI / FileSensor
│  ├─ limefan-plugin/            # 插件 trait + WASM host（M5）
│  ├─ limefan-service/           # windows-service 宿主（M4）
│  ├─ limefan-ipc/               # 报文定义 + 编解码（服务与 UI 共用，M4）
│  ├─ limefan-ui/                # Slint UI（.slint + view-models，M4）
│  └─ limefan-cli/               # 调试 CLI
├─ lhm-sidecar/                  # 路线 B：.NET AOT 小 exe（MPL-2.0）
└─ ui/                           # .slint 文件（供 slint-lsp / viewer / Figma 插件）
```

**依赖方向（严格单向，用 `cargo-deny` 的 bans 或自定义 CI 脚本检查）：**

```
limefan-core  ←  limefan-backend  ←  limefan-backend-*  ←  limefan-engine  ←  {cli, service, ui}
      ↑                                                                              ↓
      └──────────────────────── limefan-ipc（仅消息类型）──────────────────────────────┘
limefan-core 绝不依赖 slint / windows / 任何 backend
```

---

## 5. 架构与契约

### 5.1 进程模型

```
limefan-service.exe   （Windows 服务，LocalSystem，开机自启，会话 0）
   ├─ control thread：1 Hz 引擎（唯一写硬件者）
   ├─ ipc server thread：\\.\pipe\limefan-ctl（ACL：Interactive Users 可读写）
   └─ 持有 PawnIO 会话 + ISA 总线互斥体

limefan-ui.exe        （Slint，**非提权**，普通用户）
   ├─ Slint event loop（主线程，Windows 上必须在主线程）
   ├─ ipc client thread：每秒拉快照；下发配置/手动指令
   └─ 托盘常驻；窗口可关闭（UI 退出不影响控制）

limefan-cli.exe       （调试/脚本，可与前两者共存）
```

* 单一写者：`Global\LimeFan.Engine` 命名互斥体。UI 只发指令，**不**直接碰硬件。
* 服务崩溃/退出：引擎 `Drop` 时对所有控制 `restore_default()`（交还 BIOS），并在 panic hook 里做同样的事。
* 无服务时（便携模式）：CLI 或 UI 可以自己加载引擎（同进程），但需提权。用于开发与支援。

### 5.2 线程模型（服务内）

| 线程 | 职责 | 同步 |
|---|---|---|
| `control` | 1 Hz tick：`refresh → customs → curves → controls → publish` | 拥有全部可变状态，无锁 |
| `ipc` | 阻塞读管道帧，写入 `mpsc::Sender<Command>`；从 `Arc<Mutex<Snapshot>>` 读快照 | 单 Mutex 护快照 |
| `refresh` | 传感器重建（休眠恢复、热插拔），期间 `Clock::hold()` 暂停 tick | 通过 `Command` 通道请求 |

* Clock 用 `Condvar::wait_timeout` 实现，`hold()` 在刷新期间阻止 tick（对齐 FanControl 的"暂停时钟"语义）。
* tick 抢不到"硬件锁"就跳过本 tick（200 ms 超时），绝不死等。

### 5.3 IPC 契约（`limefan-ipc`）

```rust
#[derive(Serialize, Deserialize)]
pub enum Request {
    Hello { proto: u16, app_version: String },
    GetSnapshot,
    ListConfigs,
    LoadConfig { path: String },
    SaveConfig { path: String, toml: String },
    SetManual { control: String, percent: f32 },
    SetEnabled { control: String, enabled: bool },
    AssignCurve { control: String, curve: Option<String> },
    StartCalibration { control: String },
    CalibrationProgress,
    CancelCalibration,
    RefreshHardware,
    RestoreDefault { control: Option<String> },
    Shutdown,
}

#[derive(Serialize, Deserialize)]
pub struct Snapshot {
    pub seq: u64,
    pub tick_ms: u64,
    pub temps: Vec<(String, Option<f32>)>,
    pub rpms: Vec<(String, Option<f32>)>,
    pub controls: Vec<ControlSnapshot>,
    pub curves: Vec<(String, Option<f32>)>,
    pub errors: Vec<EngineError>,
}

pub struct ControlSnapshot {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub percent: Option<f32>,        // 硬件实际报告值
    pub target: Option<f32>,         // 本 tick 计算出的目标
    pub rpm: Option<f32>,
    pub paired_rpm: Option<String>,
    pub external_override: bool,     // UI 的 "?"
    pub in_avoid: bool,
    pub calibration_valid: bool,
}
```

* 编解码：`postcard`（紧凑、无分配、版本友好）。前置 4 字节长度帧。
* 协议版本：`Request::Hello` 协商；不匹配时 UI 提示升级，服务拒绝。
* 管道 ACL：`SDDL` 只给 `Interactive Users` 读 + 写请求，**不给** 远程访问。
* 安全性：服务侧对每条请求做校验（路径规范化、百分比 clamp、control id 白名单），
  不信任 UI —— 拿到管道句柄的普通进程也不能让它写任意寄存器。**服务只暴露语义化操作，不暴露原始端口/寄存器访问。**

### 5.4 配置契约

主格式：**原生 JSON**（`limefan.json`），字段名对齐 FanControl 以便迁移（camelCase 或 PascalCase？→ 用 `PascalCase` 与 FanControl 一致，减少映射代码）。

导入路径：`limefan --import-fancontrol <userConfig.json>`，规则：

| FanControl | limefan | 处理 |
|---|---|---|
| `Identifier` (`/lpc/nct6687d/control/0`) | `id` | 直接沿用（后端 id 采用同样的命名法） |
| `Points: ["20,0","80,100"]` | `points: [{t:20,p:0},...]` | 解析字符串元组 |
| `SelectedFanCurve`（内联） | `curve`（按名字引用） | 抽出为独立曲线表 |
| `SelectedHysteresis/SelectedResponseTime` | `hysteresis: {...}` | 旧字段 → `HysteresisConfig`（另加 `OneWayHysteresis` 迁移） |
| `SelectedStart/SelectedStop/SelectedOffset/MinimumPercent` | 同名 | 见金标准表 |
| `SelectedCommandStepUp/Down` | 同名 | |
| `Calibration: ["30,900","40,1200,true"]` | `calibration: [{pct,rpm,avoid}]` | 解析含 `avoid` 的三元组 |
| `__VERSION__` | `formatVersion` | 只支持 ≥ 200；更旧版本提示先用 FanControl 保存一次 |
| GPU `Identifier` 归一化（`gpu-nvidia`/`gpu-amd` → `gpu`） | 同规则 | 复刻 `IsEquivalentTo` 的等价规则，保证跨版本配置仍能匹配 |

写回：保存为原生格式（不覆盖用户原始的 FanControl 配置）。

### 5.5 后端 trait（`limefan-backend`）

```rust
pub type SensorId = String;
pub const INVALID_TEMP: f32 = -999.0;   // 与硬件生态约定一致

/// 一次采样快照（1 Hz）
#[derive(Debug, Default, Clone)]
pub struct HwSnapshot {
    pub temps: BTreeMap<SensorId, Option<f32>>,
    pub rpms:  BTreeMap<SensorId, Option<f32>>,
    pub controls: BTreeMap<SensorId, Option<f32>>,   // 硬件报告的实际占空比
}

pub struct ControlInfo {
    pub id: SensorId,
    pub name: String,
    pub origin: String,
    pub paired_rpm: Option<SensorId>,
    pub supports_zero: bool,      // 支持 0% 停转 / 支持交还固件
}

#[derive(Debug, Clone)]
pub struct SensorInfo { pub id: SensorId, pub name: String, pub origin: String, pub kind: SensorKind }

pub enum SensorKind { Temperature, Rpm, Control, Other }

pub trait Hardware: Send {
    fn name(&self) -> &str;
    fn open(&mut self) -> Result<(), HwError>;
    fn close(&mut self);
    fn sensors(&self) -> Vec<SensorInfo>;
    fn controls(&self) -> Vec<ControlInfo>;
    /// 采样；允许部分失败（用 None 表示"本 tick 读不到"）
    fn refresh(&mut self) -> Result<HwSnapshot, HwError>;
    /// 写占空比（0..=100）。实现方负责 clamp + 量化（如 byte 的 1/255）
    fn set_percent(&mut self, id: &SensorId, percent: f32) -> Result<(), HwError>;
    /// 交还固件默认（BIOS 曲线 / GPU zero-RPM）
    fn restore_default(&mut self, id: &SensorId) -> Result<(), HwError>;
    /// 硬件报告：用于"导出诊断报告"
    fn report(&self) -> String { String::new() }
}
```

**为什么用「快照式」trait**：Mock 实现 40 行即可；LHM sidecar 与 PawnIO 实现都很自然；
引擎不需要知道传感器是怎么来的；HIL 测试可以录制/回放快照。

`CompositeHardware` 把多个后端合并，任一后端 `refresh` 失败只影响它自己（连续 5 次失败则摘除，对齐 FanControl）。

---

## 6. 领域语义规范（实现即规格）

> 这些是**我们自己的**规格（依据公开文档与可观测行为独立表述），全部编码为单元测试。

### 6.1 时钟

* 控制环固定 **1 Hz**（`TICK = 1000ms`）。所有 `*_ticks` 参数单位都是 tick。
* 自定义传感器与本 tick 的温度在本 tick 生效（**故意优于** 对标实现的滞后一拍，属有意的行为改进，记录在 `docs/control-semantics.md`）。

### 6.2 曲线（7 种）

| 类型 | 语义 |
|---|---|
| Linear | `minTemp/maxTemp/minSpeed/maxSpeed`；区间外饱和到端点值；区间内线性插值 |
| Graph | 点按温度升序；区间外饱和到首/末点 Y；区间内线性插值；**越界时置 `outside_limits=true`（影响迟滞）** |
| Trigger | 双稳态；`t ≥ loadTemp` 且上次在 load 之下 → `loadSpeed`；`t ≤ idleTemp` 且上次在 idle 之上 → `idleSpeed`；否则保持；上下各有独立的响应时间计数 |
| Mix | `Max / Min / Average / Sum / Subtract`(首项减其余)；RPM 模式上限 10000、百分模式上限 100 |
| Auto | 见 §6.3 |
| Flat | 常量 |
| Sync | 跟随目标 control 的实际值（或其在 RPM 模式下的配对转速），再套 `offset`（`proportional` 时按百分比缩放） |

**通用**：任何曲线在**温度源不可用**（缺失或 < -999）时返回 `None`。
`None` 会传播到控制层，导致该控制"未激活"。

### 6.3 Auto 曲线

```
短趋势 = 线性回归（窗口 = rt*3 tick，容差 1.0）
长趋势 = 线性回归（窗口 = rt*5 tick，容差 1.0）
进入 load 态：t ≥ 0.75*(loadTemp - deadband - idleTemp) + idleTemp
load 态中：
  升速条件：(trend_up 且 t ≥ loadTemp - deadband) 或 t > loadTemp
     触发：连续 rt tick（自动复位）→ +step
  降速条件：trend_down 或 (t ≤ loadTemp - deadband 且 trend_neutral)
     触发：连续 2*rt tick（自动复位）→ -step/2
  结果 clamp 到 [minSpeed, maxSpeed]
退出 load 态：长趋势为 neutral/down 且连续 2*rt tick
idle 态中：t ≤ idleTemp → minSpeed；否则 idleTemp..loadTemp 线性插值，受迟滞(rt,rt)门控
首次求值（无历史）：t > loadTemp ? maxSpeed : minSpeed
```

### 6.4 迟滞（Hysteresis）

```
若 prev 未初始化 → 接受并返回 true
if outside_limits && ignore_at_limits:
    up = up_ticker.tick();  down = down_ticker.tick()
elif t - prev >= hyst_up:
    up = up_ticker.tick();  down_ticker.reset()
elif prev - t >= hyst_down:
    down = down_ticker.tick(); up_ticker.reset()
else:
    up_ticker.reset(); down_ticker.reset()
if up || down { prev = t; true } else { false }
```

返回 `false` ⇒ 曲线沿用上一次输出（**输出保持不动**）。默认 `2.0°C / 1 tick / ignore_at_limits = true`。

### 6.5 控制输出链（顺序不可变）

```
0. 曲线输出 None / Enable=false / RPM 模式无有效校准 ⇒ 未激活，Reset()（交还固件），本 tick 结束
1. 外部篡改检测：
     stuck   = |硬件报告% - 上次指令%| > 1.0，连续 10 tick
     discrep = |实测RPM - 校准表反推RPM| / 满量程RPM > 0.25，连续 7 tick
     external_override = stuck || discrep
   若 force_apply 且 external_override：last_command = None；
     有硬件读数则 set(硬件读数)（"顶"一次强迫产生寄存器写），否则 restore_default()
2. target = clamp(curve_value + offset, minimum_percent, 100)
3. 若有校准：target = clamp(calibration.avoided_command(target, last_command), minimum_percent, 100)
     in_avoid = |修正前后差| >= 1.0
4. 若 last_command 为 None：last_command = 硬件报告的当前% ?? target
5. threshold 计算：
     若 start == 0            → 0        （说明：此时 stop 逻辑失效）
     否则若 stop == 0 或 stop == start → start - 1
     否则                     → stop
   若 threshold > 0 且 target > threshold
      且 (last_command <= threshold
          或 配对转速 == 0
          或 (无配对转速 且 last_command == start))：
        若 kickstart_ticker(6, 不自动复位) 未触发 → 输出 start（起动脉冲，前 5 tick）
        否则若配对转速 == 0 → 输出 clamp(last_command + 3, 0, 100)（硬爬）
   否则 kickstart_ticker.reset()
6. delta = clamp(target - last_command, -step_down, +step_up)
   next  = clamp(last_command + delta, 0, 100)
   若 next <= threshold → next = 0
7. last_command = next；写入硬件（每个 tick 无条件重写）
```

默认值：`step_up = step_down = 8.0`、`start = stop = offset = minimum = 0`、
`kickstart_ticks = 6`、`override_stuck_ticks = 10`、`cal_discrepancy_ticks = 7`。

### 6.6 故障安全

| 情况 | 行为 | 理由 |
|---|---|---|
| 曲线拿不到温度 | 控制未激活 → 交还 BIOS | 硬件缺省曲线一定安全 |
| 控制被禁用 / 程序退出 | `restore_default()` | 同上 |
| 后端连续 5 次 refresh 失败 | 摘除后端，UI 提示 | 避免坏驱动拖死 |
| 控制线程 panic | panic hook 里 `restore_default()` 全部控制，然后退出进程 | 风扇不能锁死在某个转速 |
| `failsafe_percent`（可选，默认关） | 连续 3 tick 无温度 → 强制该百分比 | 给"绝不降级"的用户选择 |

### 6.7 校准表

* 点：`{percent: u8, rpm: u16, avoid: bool}`，按 percent 升序。
* 预计算四张表（O(1) 查询，不做 PID）：RPM→%（32 RPM 分辨率，四舍五入到 ±16）、%→RPM、
  以及避让区修正表三张（无来向 / 升向 / 降向）。
* 避让区：连续的 `avoid=true` 点构成区间 `[lower, upper]`；落在区间内时推到边界；
  带来向时按"从哪里来"选边界（避免在边界间跳变）。
* 自动校准状态机（`CalibrationScanner`，纯状态机，可单测）：
  1. 100% → 等转速稳定（回归斜率≈0 连续 3 tick，容差 32 RPM，最多 80 s）→ 记录 maxRPM
  2. 每步 -10%（10→1→0）→ 每步等稳定 → 记录；仅在 RPM 递减时记录；
     `%` 变化 > 2.5% 而 RPM 变化 < 2.5% 时沿用上一 RPM（平台区）
  3. 若到 0 RPM：每步 +3% 找启动点（等 3 tick / 最多 4 s）
     `stop = clamp(cur+6)`, `start = clamp(cur+6)`
  4. 结束还原到 70%

---

## 7. 里程碑与工作分解

> 人周估算按 1 名熟悉 Rust + Win32 的全职工程师。括号内为主题（用于 GitHub milestone）。

### M0 — 地基（1 周）`m0-foundation`
* [x] workspace 骨架、`LICENSE`、`NOTICE`、`CONTRIBUTING`、`deny.toml`、CI
* [x] `docs/control-semantics.md`（§6 固化为规格）
* [x] `limefan-core`：`tick` / `hysteresis` / `trend` / `curve` / `control` / `calibration`
* [x] `limefan-backend`：`Hardware` trait + `MockHardware`
* [x] `limefan-cli`：`list-sensors` / `sample` / `set-duty` / `sim`
* **验收**：`cargo test` 全绿（§8.1 金标准用例全过）；`cargo check --target x86_64-pc-windows-gnu` 通过

### M1 — 自有 TOML 配置（2 周）`m1-config` —— **已完成**

* [x] `limefan-config`：配置模型（**同时就是 TOML 文件结构**，刻意不做 DTO 层）
* [x] TOML 读写：原子替换、带说明头、未知字段容忍、可选字段省略、
      小嵌套表折叠成内联表（一条 4 点曲线占 3 行而不是 13 行）
* [x] 校验：曲线形状 / 引用完整性 / 环检测 / 传感器存在性 / 控制点合理性，分 error 与 warning
* [x] 版本迁移框架（迁移作用在原始 TOML 表上）+ 迁移链本身有测试
* [x] 多配置档：`profiles/*.toml` + `state.toml`，profile 名严格校验（防目录穿越）
* [x] `limefan-engine`：后端合并（`CompositeHardware`）、`MockHardware::for_config`
      （按配置推导模拟硬件，风扇响应直接取自校准表）
* [x] CLI 改版：`profile init|list|use|rename|delete|path`、`validate`、`show`、`sim`、`list-sensors`
* **验收**：`profile init → validate → sim --script` 全流程无警告；
  配置 Round-trip 无损；`.gitignore` 不再有 JSON

**有意推迟**：FanControl `userConfig.json` 导入器。
它属于"迁就别人的格式"，而我们自己的格式还没有稳定到值得为迁移写快照测试。
导入器会在 M1.6 单独做，那时只需一个 `import::fancontrol` 模块把 camelCase/PascalCase 的
JSON 映射到我们的模型（包括 `"20,0"` 形式的点、内联曲线、`OneWayHysteresis`、GPU 标识归一化）。

### M1.5 — 真实硬件（3 周）`m1.5-hardware` —— **已完成（待真机验收）**

> 接入方式：**自研独立进程 sidecar**。为什么不复用现成的 `lhm-sys` / `lhm-client`
> （结论：它们全族只读，没有 PWM 写入口），见 [ADR 0001](adr/0001-lhm-integration.md)。

* [x] `limefan-ipc`：协议（JSON + 长度前缀帧）、同步客户端、服务端、
      **`FakeSidecar`**（含占空比→转速模型与 `force` 语义）
* [x] `lhm-sidecar/`：.NET 小 exe（`LibreHardwareMonitorLib` 0.9.6），四个操作
      `list` / `snapshot`（整机快照）/ `set { percent, force }` / `restore`；
      协议契约写在 `lhm-sidecar/README.md`，由 Rust 侧测试盯着
* [x] `limefan-backend-lhm`：`Hardware` 实现 + 配对推导 + 失败重连；
      纯管道客户端，无 FFI、无 .NET 依赖，Linux 上可全量测试
* [x] `limefan-engine`：`CompositeHardware`（多后端合并）、
      **`DryRunHardware`**（空跑：转发读取、拦下写入）
* [x] CLI：`hardware list|snapshot|watch|set|restore|report|doctor`，
      以及 `sim --backend lhm [--apply]`
* [x] CI：`sidecar` job（`dotnet build` 在 Linux 上编译 C# —— 不能跑，但能挡住笔误）
* [x] **`CalibrationScanner`**：自动校准状态机（纯状态机，无硬件可单测）
* [x] `hardware adopt`：按本机真实硬件生成配置模板（省掉手工抄 id）
* [x] CLI `calibrate`：驱动扫描 + 打印结果 + `--save` 写回配置；`--backend fake` 可无硬件演练
* [x] Windows 交叉构建：`cargo xwin build --target x86_64-pc-windows-msvc`（静态 CRT，无依赖）
      与 `dotnet publish -p:PublishSingleFile=true`（单文件 sidecar）
* [ ] `limefan-sensors`：硬盘温度（走 sidecar 的 `--storage`，独立 crate 暂不需要）
* [ ] HIL 录制/回放夹具（把真机的一次扫描录成 fixture，之后在 CI 里回放）
* **验收**：`profile init → hardware doctor → sim --backend lhm → sim --apply` 全流程通过；
  **真机验收（≥2 台主板）进行中**

**这一轮特意做的两件安全设计**

1. **写 PWM 需要显式确认**：`hardware set` 不带 `--yes` 只打印"将要做什么"；
   `sim --backend lhm` 不带 `--apply` 走 `DryRunHardware`，一次寄存器都不写。
2. **退出即交还固件**：`Engine::drop → restore_all()`，sidecar 退出时也会再交还一次。
   实测验证：`sim --apply` 退出后占空比读回来是"读不到"（= 控制权已不在我们手上），
   而不是 0%。

### M2 — 自研硬件层（5 周）`m2-pawnio`
* `limefan-backend-pawnio`：`libloading` FFI + `LpcIO` / `LpcACPIEC` + ISA 总线互斥 + 芯片探测
* 芯片：NCT668x（含 EC 路径）、NCT677x/679x、IT86xx/IT87xx
* 温度：`IntelMSR` / `RyzenSMU`
* `HIL` 测试夹具：`tools/hil/`（记录/回放 + 硬件报告导出）
* **验收**：≥ 2 台真机（Nuvoton + ITE 各一）通过全部 HIL 用例；
  与 HWiNFO 共存 10 分钟读数不跳变

### M3 — GPU 与传感器扩展（2.5 周）`m3-gpu`
* `limefan-backend-nvapi`：NVIDIA 温度（+ 后期风扇/zero-RPM 交还）
* `limefan-backend-adlx`：AMD 温度（风扇标实验性）
* WMI/ACPI 温度兜底；进程监听自动切 profile
* **验收**：NVIDIA 显卡温度可作曲线输入；AMD 温度可用

### M4 — 服务与 UI（4 周）`m4-ui`
* `limefan-ipc` 完整协议 + `limefan-service`（`windows-service`，会话 0）
* 提权安装/卸载、单实例、接管、开机自启（计划任务，最高权限避 UAC）
* `limefan-ui`（Slint）：卡片列表、曲线编辑器（`Path` + SVG 字符串绑定）、实时温度图、
  设置页、托盘、工具提示、i18n（zh-CN / en）
* **Spike 前置（Gate G1）**：`Path.commands` 绑定验证；失败则退到 `SharedPixelBuffer` + `tiny-skia`
* **验收**：普通用户运行 UI、服务持权；锁屏 30 分钟后风扇仍在被控

### M5 — 可发布（2 周）`m5-release`
* WiX/Inno 安装包、EV 签名、自动更新（`version.json` 风格清单 + 校验和）
* winget / scoop 清单
* 插件系统（WASM 沙箱 + trait 内置扩展点）
* 文档：README（中英）、`hardware-support.md`、`testing.md`、troubleshooting
* **验收**：干净 Windows 11 机器上从下载到控制成功 ≤ 3 次点击

### 后续 `1.x`
* 笔记本 EC、内存 SPD、Linux hwmon 后端、GPU 风扇闭环、多语言扩展

---

## 8. 测试策略

### 8.1 金标准表（`docs/control-semantics.md`）

对每个语义点给出「输入 → 期望输出」的表，直接翻译成 `#[test]`：

| ID | 场景 | 期望 |
|---|---|---|
| C-01 | 曲线 `None` | 未激活、`restore_default` 被调用一次、不写任何 % |
| C-02 | 首次激活，硬件报告 42%，目标 60%，step=8 | 输出 50（不是 60，也不是 0） |
| C-03 | 目标 60，上次 30，step_up=8 | 输出 38 |
| C-04 | 目标 5，上次 30，step_down=8 | 输出 22 |
| C-05 | start=40, stop=25, 上次 0, 目标 50 | 前 5 tick 输出 40，第 6 tick 起走步进 |
| C-06 | start=40, stop=25, 上次 0, 目标 20 | 输出 0（20 ≤ threshold? 否 → threshold=25, next=0 ≤ 25 → 0） |
| C-07 | start=0, stop=25, 目标 10 | 输出 10（stop 逻辑失效，记录为已知行为） |
| C-08 | start=stop=40, 目标 50, 上次 39 | 阈值 = 39；50 > 39 且 39 ≤ 39 → 起动脉冲 40 |
| C-09 | offset=10, minimum=30, 曲线值 25 | 输出 35（clamp 后仍 ≥ minimum） |
| C-10 | 曲线值 -20 且 minimum=30 | 输出 30 |
| C-11 | 迟滞死区内温度变化 0.5°C | 曲线输出不变 |
| C-12 | 迟滞 up=2 下降 1.9°C | 曲线输出不变 |
| C-13 | 温度越出曲线上界（ignore_at_limits=true） | 立即跟随，不等迟滞 |
| C-14 | 硬件报告与指令差 2% 持续 10 tick | `external_override = true` |
| C-15 | force_apply 且 external_override | 用硬件读数"顶"一次，之后 last_command=None |
| C-16 | RPM 模式但无校准 | 未激活 |
| C-17 | 校准表 {30→600, 50→1000}，请求 700 RPM | 输出 35% |
| C-18 | 避让区 [40,60]，target 45 从下方来 | 输出 40 |
| C-19 | 避让区 [40,60]，target 45 从上方来 | 输出 60 |
| C-20 | Auto：恒温 71°C，load=70，step=2，rt=2 | 每 2 tick +2，直到 maxSpeed |
| C-21 | Auto：恒温 69°C deadband=3 | 不降速（69 ≥ 70-3 且趋势 neutral 不满足 ≤ 67） |
| C-22 | Trigger：70 以上 → 80%，回落到 69 且 idle=35 | 保持 80% |
| C-23 | Mix(Max) 三条曲线 20/50/30 | 50 |
| C-24 | Mix(Subtract) 50 减 20 减 10 | 20 |
| C-25 | TimeAverage 窗口 3，输入 10/20/30 | 20 |

### 8.2 属性测试（`proptest`）

* 输出恒在 `[0, 100]`、永不为 NaN。
* 单 tick 变化量 ≤ `max(step_up, step_down)`。
* `stop > 0 && start > 0` 时，任何输入下 `output == 0 || output > threshold`。
* 曲线在温度单调递增时输出单调不减（除迟滞保持外）。
* 校准表往返：`rpm_to_percent(percent_to_rpm(p)) ≈ p`（容差 32 RPM 对应的 %）。

### 8.3 集成与回放

* `MockHardware` + 脚本化温度序列 → 断言完整 tick 序列（`insta` 快照）。
* **录制/回放**：HIL 录制的 `HwSnapshot` 序列存为 `*.snap.jsonl`，在 CI 里回放，
  断言引擎输出与录制时一致 → 硬件回归测试无需真机。
* 端到端：`limefan-cli sim --config tests/data/xxx.json --script tests/data/xxx.temps`。

### 8.4 CI

| Job | 内容 |
|---|---|
| `fmt` | `cargo fmt --check` |
| `clippy` | `cargo clippy --all-targets -- -D warnings`（Linux，core 部分） |
| `test` | `cargo test --workspace`（Linux，跳过 Windows-only crate） |
| `check-windows` | `cargo check --workspace --target x86_64-pc-windows-gnu` |
| `deny` | `cargo deny check licenses advisories bans sources` |
| `sidecar` | .NET AOT 构建 + 冒烟（M1 起） |
| `ui-build` | Slint 构建 + `slint-viewer` 截图对比（M4 起） |

---

## 9. 发布与运维

* **版本**：`0.x` 开发期（`0.1.0` = M1 结束），`1.0.0` = M5 结束。语义化版本。
* **产物**：`limefan-<ver>-x64.zip`（便携）+ `limefan-setup-<ver>.exe`（安装包）+ `SHA256SUMS`。
* **签名**：EV 代码签名证书（预算项）。未签名的 exe 碰驱动 IOCTL 几乎必然被 AV 启发式标记。
* **更新**：`version.json`（版本号 + 说明 + 各产物校验和 + 签名），服务检查、下载、校验、替换、重启。
  与安装包解耦（便携版也能自更新）。
* **隐私**：**零遥测**。日志只落本地，"导出诊断报告"由用户主动点击。这是 GPL 桌面软件的信任基础。
* **运维**：日志滚动保留 7 天；"关于"页有"打开日志目录"和"导出硬件报告"两个按钮。

---

## 9.5 踩过的坑（以及锁住它们的测试）

记录这些不是为了自责，而是因为它们的共同点是"在 Linux 上全绿、到真机上才炸" ——
每一个都配了一个回归测试，避免以后被改回去。

| # | 坑 | 表现 | 锁住它的测试 |
|---|---|---|---|
| 1 | 迟滞状态与输出脱节：在"上一次没有输出"时短路掉了 `hysteresis.allow()`，导致迟滞的"上一次被接受的温度"落后于实际输出，重新激活时会误判成首次调用而放行一次抖动 | 温度回到阈值附近时风扇抽一下 | `linear_hysteresis_holds_output`、`c11_c12_...` |
| 2 | `ResponseTime` 的语义是 **tick 计数**不是秒；写成时间戳会让参数含义随 tick 频率漂移 | 参数"看起来一样但效果不同" | `ticker` 全部用例 + `default_options_match_the_documented_constants` |
| 3 | 校准表去重方向：`Vec::dedup_by_key` 保留**第一个**，而规格要求保留**最后一次**测量 | 同一百分比下的新测量被旧值盖掉 | `duplicate_percent_keeps_last` |
| 4 | **Windows 命名管道不支持读超时**（`interprocess` 把 `set_recv_timeout` 实现成 `Unsupported`，报 "named pipes do not support I/O timeouts"）。最初的客户端依赖 socket 超时，Linux 的 unix socket 上全绿，到真机上第一句话就崩 | `hardware list` 直接失败，连不上 sidecar | `timeout_comes_from_the_client_not_from_the_socket` |
| 5 | 上面那条的连带问题：非阻塞写下可能只写出去一半，**重试整帧会把帧头重发**，从此每一帧都错位 | 长连接跑一会儿之后响应全部对不上 | `frame_writer_resumes_across_would_block_without_duplicating` |
| 6 | 超时后连接状态未知：迟到的响应会留在 channel 里被下一次调用当成自己的答案 | 最难查的一类 bug：拿到"上一次的答案" | `a_poisoned_client_reports_a_transient_error_instead_of_mispairing_responses` |
| 7 | 重连失败后 `client` 变 `None` 但"这个后端应该在工作"的意图没变；只用 `client.is_some()` 判断会让一次抖动把后端**永久**打掉 | 一次 sidecar 重启之后再也不恢复 | `a_dead_sidecar_is_reported_and_a_restarted_one_is_picked_up` |
| 8 | "GPU Core" 里的 `core` 会被"CPU 温度"的打分规则加分，于是显卡温度被当成 CPU 温度源 | 曲线跟着显卡走 | `adopt_returns_nothing_when_no_temperature_looks_like_the_role` |
| 9 | 为了"让读线程能被叫停"而把流设成非阻塞：Windows 命名管道的非阻塞是 `PIPE_NOWAIT`，而 interprocess 的读写走 overlapped I/O —— MSDN 明确说两者不能混用 | 帧头 4 字节写出去了、载荷写入返回 0 字节，对面读到半个帧报 `Unable to read beyond the end of the stream` | `frame_writer_resumes_across_would_block_without_duplicating`（写 0 字节是硬错误，不会静默错位） |
| 10 | 客户端"没关连接就消失"（读线程还阻塞在 read 上）时，服务端会一直阻塞在 read 上：单连接的服务端因此**再也接不了新连接**，表现是"客户端重启之后连不上" | 重连永远失败 | 服务端每条连接一个线程 + 多管道实例；`a_dead_sidecar_is_reported_and_a_restarted_one_is_picked_up` |
| 11 | **枚举传感器前没有先 `Update()`**：LHM 的 `IHardware.Sensors` 只返回**已激活**的传感器，而 SuperIO 的温度/风扇是在 `Update()` 里才激活的（构造函数只激活 Control） | 主板只列出控制点、温度和转速全空，于是"配对转速"全是 `—`；而 GPU 传感器在构造函数里就读了值，所以"GPU 有、主板没有"。**模拟后端永远测不出来** | 构造函数里先 `RefreshSensors()` 再 `RebuildIndex()`；`Snapshot()` 里按"关心的传感器数"判断索引是否过期 |
| 12 | LHM 的 `PawnIo.Execute` 在模块没加载时**静默返回全 0**；`PawnIo.IsInstalled` 只读注册表、不代表设备能打开；SuperIO 检测被 `WaitIsaBus(100)` 包着、拿不到互斥体就整段跳过 Detect | 主板传感器凭空消失、CPU 温度读成 0，全程没有任何错误 | sidecar 握手时自报「已提权 / 未提权」「设备可用 / 不可用」+ Win32 错误码，并把"主板组一个传感器都没有"翻译成三条可操作的原因 |
| 13 | 传输层把 `errorKind` 字符串按**侧车协议**的词汇表解析，于是控制面的分类（`unknownCurve`/`unknownProfile`/`calibration`）全被解析成 `other` | 客户端只能靠解析文案判断错误类型 —— 而文案是会改的 | 两个协议**共用一套错误词汇**（`limefan_ipc::protocol::ErrorKind`）；控制面不再有自己的 `CtlErrorKind` |
| 14 | 引擎里「校准中的控制点指令」取自 step **之前**的进度，而快照里发布的 `calibration` 取自 step **之后** —— 同一个快照里两个字段差一拍 | CLI 按指令百分比去匹配控制点会间歇性匹配不上（日志里表现为"读不到 rpm"） | 校准步骤挪到控制循环**之前**，两个字段出自同一次 step；CLI 改成按控制点 id 取转速而不是按百分比猜 |
| 15 | 监督者只把**成功**的重启记进"60 秒内最多 5 次"的窗口，失败的重启不计 | 一个永远起不来的 sidecar 会无限重试、把日志刷爆 —— 而这正是这条策略最该拦住的场景 | `a_child_that_never_starts_gives_up` |
| 16 | 引擎的 `degraded` 只置位、从不清除 | sidecar 被重启、后端重新可用之后，引擎**永久**停在"已交还固件"状态：表现为"风扇再也不受控了，重启服务才好" | `the_supervisor_state_is_visible_in_status_warnings`（恢复后提示消失）+ `Engine::clear_degraded` |
| 17 | release profile 用 `panic = "abort"` | `catch_unwind` 失效（"panic 后交还控制权再继续跑"变成不可能），而且 `Drop` 不运行 —— `Engine::drop` 是"交还固件"的最后一道保险，风扇会锁在我们最后写入的转速上 | 工作区 `Cargo.toml` 里的注释 + `a_panic_does_not_take_the_control_loop_with_it` |
| 18 | 守护进程先起 sidecar 并连上（引擎构造需要清单），再把子进程交给监督者 | 监督者以为"还没有子进程"而再起一个：两个 sidecar 抢同一个管道名，其中一个必然失败 | `Supervisor::with_initial_child` |
| 19 | mock 总线把 `superio_inw` 实现成两次 `superio_inb`，于是**把内部实现也记进了访问日志** | mock 录出来的 fixture 与真机录出来的对不上（真机是一次 ioctl），fixture 之间没法互相替换 —— 而"用 mock 生成的 fixture 校验真机格式"正是这套机制的意义 | `recording_the_modeled_machine_reproduces_the_checked_in_fixture`（golden 文件测试） |
| 20 | `MockBus` 只模拟"一个地址一个字节"，没有模拟 BAR 里**分 bank 的索引/数据窗口** | 芯片驱动通过索引/数据口读到的永远是"上一次写进数据口的字节"，于是所有芯片层测试都是假绿（温度读到 4 °C 而期望 45 °C）—— mock 不忠实的代价是整层测试失去意义 | `superio::nct67xx` 的全部测试 + `a_recorded_session_replays_into_the_same_readings` |
| 21 | 温度探测只记下"这一路的源"，没记"这一路该从哪个寄存器读" | 真机的"源寄存器"会把值**重定向**到另一个表项上；每 tick 重读时按声明寄存器读，就会读到另一个通道的温度 | `a_source_is_only_claimed_once` |
| 22 | `find_bars` 会遍历 LDN 0..0xFE 找基址，**遍历完把 LDN 留在 0xFE 上**；而我把"选 LDN"排在 `find_bars` 之前 | 读基址时读的是 0xFE 那个逻辑设备的寄存器，`0x60` 与 `0x64` 都得到 `0xFFFF`，整个后端打不开。真机上第一次跑就是这样（`hardware probe` 报"运行时基址无效"）。**mock 当时没模拟这个副作用**，所以 92 个测试全绿而真机直接失败 | `the_ldn_is_reselected_after_finding_bars` + `finding_bars_after_selecting_the_ldn_breaks_the_base_read` + `find_bars_leaves_the_ldn_where_the_real_module_does` |
| 23 | 看门狗要靠"上一位持有者是不是异常退出"做判断，而 `flock` 没有 `WAIT_ABANDONED` 那种语义 | 分不清"引擎干净退出"（风扇已交还，什么都不用做）和"引擎被硬杀"（风扇还锁着，必须交还）—— 分不清就只能每次都交还，那会平白打断 BIOS 曲线 | `the_engine_lock_is_exclusive_and_tells_clean_exits_from_crashes` + 看门狗那 5 个场景 |
| 24 | 半度位解码只写了分支没写实现（`HalfByte` 直接返回整数字节） | 679x 家族的温度**永远差 0.5 °C**，而且不报任何错 —— 最难发现的那种。新建模的 6797D 测试期望 45.5 得到 45.0 才抓到 | `the_half_bit_actually_changes_the_value` |
| 25 | 测试用了**全局**资源（引擎互斥体、管道名）却按 `#[test]` 拆成多个 | 并行跑时互相干扰（一个持有锁，另一个就以为"引擎在跑"），表现为随机的假失败 | 看门狗与互斥体的测试都合并成**一个**测试函数，并写清"这不是测试写法问题，而是被测试的性质本身" |

## 10. 风险登记册

| ID | 风险 | 概率 | 影响 | 缓解 | 触发条件 |
|---|---|---|---|---|---|
| R1 | SuperIO 芯片覆盖不足 | 高 | 高 | M1 用 LHM sidecar 兜底；M2 逐芯片替换 | HIL 通过率 < 80% |
| R2 | Slint `Path` 无法绑定 `commands` | 中 | 中 | Gate G1 spike（M4 前）；退到 `SharedPixelBuffer` 渲染 | spike 失败 |
| R3 | AV 误报 / 无法安装 | 高 | 中 | EV 签名；不捆绑驱动；开源提高信任 | 用户报错率 > 5% |
| R4 | 服务 + 非提权 UI 的 IPC 成为攻击面 | 中 | 高 | 只暴露语义化操作；ACL；id 白名单；fuzz 解码器 | 安全审计发现 |
| R5 | 反编译研究的 clean-room 争议 | 低 | 中 | 只实现行为规格；不复用代码；`NOTICE` 声明 | 收到异议 |
| R6 | 自动校准不收敛 | 中 | 中 | 手动校准 UI；失败不阻断；超时保护 | HIL 用例失败 |
| R7 | 提权/服务在部分企业环境被策略禁用 | 中 | 中 | 提供便携（同进程提权）模式 | 用户报错 |
| R8 | PawnIO 上游变更/停更 | 低 | 高 | 抽象 `PawnIoApi`；保留 LHM sidecar 路径 | 上游 12 个月无更新 |

**Gates**
* **G0**（持续）：`cargo deny` 绿。
* **G1**（M4 前）：Slint `Path.commands` 绑定 spike 通过，否则改渲染方案。
* **G2**（M2 结束）：≥ 2 台真机 HIL 全绿，否则不发布 M2 能力（回退到只用 LHM sidecar 发版）。

---

## 11. 待决策项

| # | 问题 | 建议 | 何时定 |
|---|---|---|---|
| Q1 | 配置主格式 JSON 还是 TOML | JSON（利于导入导出与 UI 直接读写） | 已定 |
| Q2 | IPC 用 postcard 还是 gRPC | postcard（无依赖、够用） | 已定 |
| Q3 | 便携模式是否需要 | 需要（企业环境 + 开发调试） | 已定 |
| Q4 | 是否做 x86(32 位) 构建 | 不做（PawnIO 32 位支持有限） | 已定 |
| Q5 | 是否内置 PawnIO 安装包 | 内置官方 `PawnIO_setup.exe` 并显式征得用户同意 | M2 |
| Q8 | LHM 接入用现成的 `lhm-*` crate 还是自研 sidecar | **自研 sidecar**；`lhm-*` 全族只读，没有 PWM 写入口（见 [ADR 0001](adr/0001-lhm-integration.md)） | 已定 |
| Q6 | WASM 插件是否进 1.0 | 不进，M5 才做 | 已定 |
| Q7 | GPU 风扇控制是否进 1.0 | 不进（只做温度输入） | 已定 |

---

## 12. 实施进度

### M0 —— 已完成（本文档所在提交）

```
Cargo.toml / Cargo.lock           workspace（resolver 3，edition 2024）
LICENSE                           GPL-3.0 全文
NOTICE                            许可兼容性说明 + clean-room 声明
CONTRIBUTING.md                   DCO、语义变更流程、新增后端流程
deny.toml                         cargo-deny：许可白名单 + 永久禁用 WinRing0
rustfmt.toml / .gitignore
.github/workflows/ci.yml          fmt / clippy / test / windows-check / deny
README.md

docs/control-semantics.md         控制语义规格（编号 C-01..C-25、INV-1）
docs/architecture.md              分层、进程线程模型、数据流、错误处理原则
docs/implementation-plan.md       本文件
docs/fancontrol-internals.md      对标实现剖析
docs/rust-slint-feasibility.md    技术选型论证

tools/decompile-fancontrol.sh     反编译分析脚本（仅用于行为规格研究）

crates/limefan-core/              领域层
  scanner.rs     CalibrationScanner + ValueStability（自动校准状态机）
  tick.rs        Ticker（tick 计数器，ResponseTime 语义）
  trend.rs       滑动窗口最小二乘回归 → Trend
  hysteresis.rs  上/下独立迟滞 + 响应时间
  curve.rs       7 种曲线 + 混合 + CurveInput
  control.rs     控制输出链：篡改检测 / offset / clamp / 避让 / 步进 / 启停 / 兜底
  calibration.rs 校准表 + O(1) 查询 + 避让区
  custom.rs      Mix / TimeAverage / Offset / File 自定义传感器
  tests/semantics.rs  金标准测试（C-01..C-25 + 不变量）

crates/limefan-engine/            引擎层
  hardware.rs    Hardware trait / HwSnapshot / HwError
  mock.rs        MockHardware（含占空比→转速的物理响应、温度脚本、抢写模拟）
  config.rs      LimefanConfig / 校验 / 拓扑排序
  engine.rs      1 Hz 控制环 / 快照 / 手动控制 / 崩溃时交还固件

crates/limefan-cli/               调试 CLI：list-sensors / demo / validate / sim
```

**验收结果（全部满足）**

```
cargo test --workspace                          → 122 个测试全绿
cargo clippy --workspace --all-targets -D warnings → 0 告警
cargo check --workspace --target x86_64-pc-windows-gnu → 通过
limefan sim --ticks 20                          → 曲线/步进/启停按规格收敛
```

### M1 —— 已完成

```
crates/limefan-config/             新增
  model.rs       配置模型 + 校验 + 环检测 + 拓扑排序 + 硬件清单
  toml_format.rs TOML 读写（原子替换、说明头、内联表折叠）
  migrate.rs      版本迁移链（作用在原始 TOML 表上）
  profiles.rs     多配置档 + state.toml + profile 名校验

crates/limefan-engine/             重构
  hardware.rs    新增 inventory_of()（校验与运行时看到同一份硬件清单）
  composite.rs   新增：多后端合并、按 id 路由写入、冲突与失败上报
  mock.rs        新增：for_config() 按配置推导硬件；风扇响应改为分段线性（可直接取校准表）
  config.rs      删除（模型搬到 limefan-config）

crates/limefan-cli/                重写
  profile init|list|use|rename|delete|path / validate / show / sim / list-sensors

crates/limefan-core/               微调
  serde 风格改为 snake_case；可选字段加 skip_serializing_if

docs/configuration.md              新增：配置格式、字段速查、迁移、多配置档
```

**验收结果**

```
cargo test --workspace                                176 个测试全绿
cargo clippy --workspace --all-targets -D warnings    0 告警
cargo check --workspace --target x86_64-pc-windows-gnu 通过
profile init → validate → sim --script                全流程无警告
```

### M1.5 —— 已完成

```
crates/limefan-ipc/                 新增
  protocol.rs    请求/响应/错误分类/快照载荷（JSON；与 C# 侧逐字段对应）
  framing.rs     4 字节小端长度 + 载荷；管道名校验
  client.rs      同步请求/响应 + 收发超时 + 瞬时错误分类 + 带重试连接
  server.rs      服务端（accept 循环 + 处理器 trait），spawn 返回时监听器已就绪
  fake.rs        FakeSidecar：内存硬件模型、占空比→分段线性转速、force 语义、脚本化温度
  examples/fake-sidecar.rs   可执行演示/联调用的假 sidecar

crates/limefan-backend-lhm/         新增
  inventory.rs   传感器种类映射 + 控制点↔转速传感器配对（纯函数，全部可单测）
  hardware.rs    Hardware 实现、失败重连、清单变化标记、按清单补齐快照键
  process.rs     拉起/结束 sidecar 子进程、start_if_needed、discover_executable

crates/limefan-engine/
  dry_run.rs     DryRunHardware：转发读取、拦下写入（`--apply` 的开关）
  composite.rs   CompositeHardware：多后端合并、按 id 路由写入

crates/limefan-cli/
  hardware list|snapshot|watch|set|restore|report|doctor
  sim --backend fake|lhm [--apply]

lhm-sidecar/                        新增（C#，net8.0-windows）
  src/Protocol.cs   扁平 DTO + 帧编解码 + 错误分类常量
  src/Hardware.cs   LHM 封装、UpdateVisitor、传感器索引、force 实现、退出时交还固件
  README.md         协议参考 + 必须满足的 8 条语义契约

docs/adr/0001-lhm-integration.md    为什么不用 lhm-sys（只读）以及为什么是独立进程
```

**验收结果**

```
cargo test --workspace                                259 个测试全绿
cargo clippy --workspace --all-targets -D warnings    0 告警
cargo check --workspace --target x86_64-pc-windows-gnu 通过
dotnet build lhm-sidecar -c Release                   0 警告 0 错误（在 Linux 上）
fake-sidecar + hardware list/snapshot/doctor/set      端到端通过
sim --backend lhm（空跑）                             硬件占空比不变
sim --backend lhm --apply                             写入生效；退出后控制权已交还固件
```

### 自动校准状态机（`limefan-core/src/scanner.rs`）

刻意做成**纯状态机**：自己不碰硬件、不睡觉、不看时钟，调用方每 tick 喂一次当前转速，
拿到一个动作再执行。收益很实在 —— 12 个降速台阶、稳定性判定、高原处理、启动点搜索、
各种超时（含"风扇卡住不转"这种真机上极难复现的路径）全都能在没有风扇的机器上跑完。

```
CalibrationScanner::start(options) -> (state_machine, 第一个动作 Set{100})
每 tick：step(CalibrationInput { rpm, cancelled }) -> Wait | Set{percent} | Done | Aborted
```

* 稳定性判据是**窗口内最小二乘斜率≈0 且连续 N 次**，而不是"相邻两点差很小" ——
  风扇转速有几十 RPM 的噪声，差分会被噪声淹没；
* 记录规则写得更明确：转速不高于上一点就记录；高出不到 2.5% 当作"高原"沿用上一点
  （降了占空比转速反而涨一点几乎一定是噪声）；高出更多就**跳过并警告**，
  不让反常读数污染 `% → RPM` 换算；
* 中止原因区分"读不到转速"（传感器/配对问题）与"读到 0"（风扇真的不转）——
  这两种情况用户要做的事完全不同。

### M2 —— 下一步

1. **真机验收**：Nuvoton（进行中）与 ITE 各一台主板；
2. HIL 录制/回放夹具：把真机的一次扫描录成 fixture，之后在 CI 里回放；
3. 纯 Rust PawnIO 后端（`limefan-backend-pawnio`），与 LHM 后端按芯片逐步切换；
4. `limefan-service`：把 sidecar 的生命周期交给服务管理（现在由 CLI 拉起）。
