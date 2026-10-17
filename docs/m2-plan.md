# M2 实施方案：服务化 + 纯 Rust PawnIO 后端

> 前置：M1.5 已在真机上验证（ASUS ROG STRIX B850-G + NCT6701D，见
> [`hardware-support.md`](hardware-support.md)）。硬件通路、控制环、自动校准
> 全部跑通。M2 要解决的是**"能不能日常用"**和**"能不能不依赖 .NET"**这两件事。
>
> 两项工作**互相独立**，可以并行；但都依赖 M1.5 已经打好的地基
> （`Hardware` trait、`limefan-ipc`、`DryRunHardware`、校准状态机）。

---

## 0. 现状

```
limefan.exe（CLI）
   └─ 拉起 lhm-sidecar.exe（子进程）
        └─ LibreHardwareMonitor → PawnIO → Super I/O
   └─ 自己跑 1 Hz 控制环（进程退出即停止）
```

**问题**：

| # | 问题 | 后果 |
|---|---|---|
| 1 | 控制环活在 CLI 进程里 | 命令行一退就停止控制；没有"平时就在控" |
| 2 | sidecar 由 CLI 拉起 | 用户看不到它、也不会在开机时起来 |
| 3 | 每次运行 CLI 都可能和别的实例抢硬件 | 两个进程写同一批寄存器 = 互相判为"外部篡改" |
| 4 | 依赖 .NET 运行时（sidecar 自带，72 MB） | 体积、启动时间、第二条语言栈 |
| 5 | 芯片支持完全取决于 LHM | 新芯片要等上游；出问题只能等上游 |

---

## 1. 服务化（M2a）

### 1.1 目标与验收

**目标**：控制环常驻；UI/CLI 变成客户端；开机自动开始控；退出/崩溃都不会把风扇锁在某个转速。

| # | 验收项 |
|---|---|
| A1 | 登录后自动开始控制，不需要任何手动操作 |
| A2 | CLI/UI 全部退出后，风扇仍在被控（`limefan status` 能看到 tick 在走） |
| A3 | `limefan sim --apply` 在引擎已在运行时**通过引擎**执行，不再自己起第二个 |
| A4 | 杀掉 sidecar → 引擎在 5 秒内重启它并恢复控制（或按故障安全交还固件） |
| A5 | 杀掉引擎 → 所有控制点交还固件（BIOS 曲线接管），不会锁死 |
| A6 | 休眠恢复后传感器重建成功，不需要重启 |
| A7 | 非管理员用户**不能**改风扇配置（威胁模型见 1.6） |

### 1.2 两种运行形态，默认走计划任务

| | 计划任务（默认） | Windows 服务（可选） |
|---|---|---|
| 身份 | 当前用户 + 最高权限 | `LocalSystem` |
| 无人登录 | ❌ 不运行 | ✅ 运行 |
| 配置位置 | `%APPDATA%\limefan` | `%PROGRAMDATA%\limefan` |
| 管道 ACL | 天然按用户隔离 | 需要自己写安全描述符 |
| UAC | 登录时一次，之后不再弹 | 安装时一次 |
| 实现成本 | 低（`schtasks` / TaskScheduler COM） | 中（服务安装 + ACL + 会话 0 无桌面） |

**先做计划任务**：它覆盖绝大多数桌面用户，而且回避了服务模式最麻烦的两件事
（管道 ACL 与 `%APPDATA%` 访问）。FanControl 也是这么做的（其 changelog 里有
"Fix default elevation for the scheduled task"）。

服务模式放到 M3，届时把配置根目录抽象成一个 `ConfigRoot`（`AppData` / `ProgramData` 两种实现）。

### 1.3 进程与线程模型

```
limefan-service.exe --daemon            （计划任务：登录时启动，最高权限，无窗口）
  ├─ control 线程   1 Hz：refresh → customs → curves → controls → publish
  ├─ ipc 线程       \\.\pipe\limefan-ctl（服务端，每连接一个线程，见 M1.5 的教训）
  └─ supervisor     监督 sidecar 子进程；处理休眠/会话切换
        └─ lhm-sidecar.exe（子进程，生命周期归服务）
```

* 引擎**不再**由 CLI 拥有。CLI/UI 只是 `limefan-ctl` 的客户端。
* `limefan-service` 同时是"引擎宿主"和"sidecar 监督者" —— 这样 sidecar 挂了
  能被重启，而不是等用户发现。
* 与现有 `Engine` 的关系：`Engine` 已经是"拥有硬件 + 1 Hz tick + 快照"，
  服务化只是把它搬到一个没有 UI 的进程里，并加上 IPC 与监督。**不需要改控制逻辑。**

### 1.4 控制面 IPC：`limefan-ctl`

复用 `limefan-ipc` 的**帧编解码**（`FrameReader`/`FrameWriter`/`PipeName`），
但换一套消息（sidecar 协议是 LHM 专用的，不该混进来）。

```rust
// crates/limefan-ipc/src/ctl.rs
pub const CTL_PIPE: &str = "limefan-ctl";
pub const CTL_PROTOCOL_VERSION: u32 = 1;

pub enum CtlRequest {
    Hello { protocol: u32, client: String },
    Status,                                  // 引擎在跑吗、tick 数、后端、sidecar 状态
    Snapshot,                                // 与 Engine 的 Snapshot 同构
    Profiles,                                // 列出配置档
    CurrentProfile,
    LoadProfile { name: String },
    SaveProfile { name: String, toml: String },
    SetEnabled { control: String, enabled: bool },
    SetManual { control: String, percent: f32 },
    AssignCurve { control: String, curve: Option<String> },
    SetForceApply { control: String, force: bool },
    StartCalibration { control: String, fast: bool },
    CalibrationProgress,
    CancelCalibration,
    RefreshHardware,
    RestoreAll,                              // 交还全部控制权（临时让位给别的软件）
    Shutdown,
}

pub enum CtlResponse { ... }   // 与 sidecar 一样：扁平结构 + ok/error/errorKind
```

**要点**

* 与 sidecar 协议一样用 JSON + 长度前缀：控制面同样需要"出问题能直接看字节"。
* `Snapshot` 直接复用 `limefan_engine::Snapshot`（已经是 `Serialize`）。
* 每条连接一个线程（M1.5 的教训：客户端可能"没关连接就消失"）。
* 协议版本不匹配时在 `Hello` 阶段拒绝。

### 1.5 单一引擎不变式（最重要的一条）

**同一时刻只能有一个东西在写寄存器。** 否则两个引擎会互相判为"外部篡改"，
表现为风扇在两个值之间来回跳。

实现：

1. 全局命名互斥体 `Global\LimeFan.Engine`（现有 `FanControlMutexes` 的思路）。
   服务持有时，CLI 起不来第二个引擎。
2. **CLI 先尝试连接 `limefan-ctl`**：
   * 连上 → 所有命令**通过引擎**执行（`sim --apply` 变成"让引擎临时接管这几个控制点"，
     `calibrate` 变成"让引擎跑一次校准任务"）；
   * 连不上 → 自己起一个临时引擎（现状），并在退出时关掉。
3. `limefan status` 明确显示"引擎在跑 / 没在跑"，以及是服务还是本地临时引擎。

### 1.6 权限与威胁模型

| 操作 | 谁可以做 | 理由 |
|---|---|---|
| 读快照（温度、转速、占空比） | 同一用户的任何进程 | 无害，且 UI 需要 |
| 改配置 / 手动设占空比 / 校准 | **只有管理员** | 否则普通用户能把风扇拉到 100% 制造噪音，或拉到 0% 让机器过热 |

计划任务模式下服务本身以当前用户运行，**管道天然只对本用户可见**（Windows 命名管道
默认 DACL 是创建者 + SYSTEM）。所以：

* M2a 阶段：靠"服务以该用户运行" + 全局互斥体保证不被别的用户干扰；
* 更严格的 ACL（`Read` 给 Everyone、`Read+Write` 给 Administrators）留到 M3 的服务模式，
  届时需要用 `windows` crate 手写 `CreateNamedPipeW` 的 `SECURITY_ATTRIBUTES`
  （`interprocess` 不暴露这个）。

### 1.7 校准通过引擎进行

现在的 `calibrate` 直接自己驱动控制点。服务化之后必须改成**引擎内的一个任务**：

```rust
// limefan-engine
pub struct CalibrationJob {
    control: SensorId,
    scanner: CalibrationScanner,
    started_at: Instant,
    outcome: Option<CalibrationOutcome>,
}

impl Engine {
    pub fn start_calibration(&mut self, control: &str, options: ScannerOptions) -> Result<(), EngineError>;
    pub fn calibration_progress(&self) -> Option<CalibrationProgress>;
    pub fn cancel_calibration(&mut self);

    fn tick(&mut self) {
        // ...原有流程...
        // 校准中的控制点由扫描器驱动，而不是它的曲线
        if let Some(job) = &mut self.calibration {
            match job.step(input) { Set { percent } => hw.set_percent(...), ... }
            // 该控制点跳过正常的曲线求值
        }
    }
}
```

* 同一时刻只允许一个校准任务（占用硬件写权限）。
* 校准期间其它控制点**继续按曲线工作** —— 这是服务化的额外收益（现在 CLI 校准时
  其它风扇是没人管的）。
* 校准结束：写回配置（如果用户要求），并把该控制点交还固件直到下一 tick 正常接管。
* 超时保护：整个任务超过 10 分钟自动取消（状态机自己有每阶段超时，这是兜底）。

### 1.8 故障处理

| 故障 | 处理 |
|---|---|
| sidecar 进程死了 | supervisor 重启它（指数退避，最多 5 次/分钟）；期间引擎按"连续失败 5 次"摘除后端并交还固件 |
| sidecar 起来了但设备不可用（PawnIO 没装/没提权） | 不重启，保持后端摘除状态，把 sidecar 的 warnings 暴露给 `status` 与 UI |
| 引擎线程 panic | `catch_unwind` 包住 tick；panic 时交还全部控制权，然后重启控制线程 |
| 服务自身崩溃/被杀 | 进程退出 → sidecar 作为子进程一起退 → 寄存器保持最后写入值。**这是最糟的情况**，所以计划任务要配"失败后重启" |
| 休眠恢复 | 监听 `WM_POWERBROADCAST`（计划任务模式下可用）或轮询 tick 间隔异常 → 重建 sidecar 与传感器 |
| 别的软件抢控制权 | 现有机制：`ExternalSourceOverride` 检测 + `force_apply` 可选抢回；UI 显示 `?` |

### 1.9 工作分解

| # | 任务 | 产出 | 人日 | 状态 |
|---|---|---|---|---|
| a1 | 控制面协议 + 客户端 + 服务端 + 引擎适配 + 测试 | 新 crate `limefan-ctl`（不是塞进 `limefan-ipc`，见下） | 2 | ✅ 完成 |
| a2 | `Engine` 增加 `CalibrationJob`（1.7） | 校准从 CLI 搬进引擎 | 1.5 | ✅ 完成 |

> **a1 的一处设计修正**：协议没有放进 `limefan-ipc`，而是新开了 `limefan-ctl`。
> 因为控制面要携带 `limefan_engine::Snapshot`，放进 `limefan-ipc` 会让这个"传输层"
> 依赖整个引擎，任何只想用传输层的地方都被迫拖上引擎。
>
> 同时把 `limefan-ipc` 里那套**来之不易的传输层**抽成了通用件
> （`limefan_ipc::transport`）：带超时的连接（读线程 + channel `recv_timeout`）、
> `poisoned` 语义、每条连接一个线程的服务端、Unix 读超时 / Windows 多实例。
> 两个协议共用一份 —— 那些行为都是真机上踩出来的，重写一遍一定会再踩一次。
| a3 | `limefan-service`：守护进程 + supervisor + 信号处理 | 无窗口常驻 | 2 | ✅ 完成 |
| a4 | CLI 改造成客户端：`status` / 路由到引擎 / 单实例互斥体 | `sim`/`calibrate` 都走引擎 | 2 | ✅ 完成 |
| a5 | 计划任务安装/卸载（`schtasks` 或 TaskScheduler COM）+ 设置页开关 | 开机自启 | 1.5 | ✅ 完成（设置页开关随 UI 一起做） |
| a6 | 故障处理（1.8 的六条）+ 测试 | 健壮性 | 2 | ✅ 完成 |
| a7 | 日志：滚动文件 + `status` 里显示最近错误 | 可诊断 | 1 | ✅ 完成 |
| | **合计** | | **12 人日** |

> **a3 的三处修正**
>
> 1. **release 去掉了 `panic = "abort"`。** 1.8 要求"控制线程 panic → 交还控制权然后
>    重启控制线程"，而 `abort` 让 `catch_unwind` 失效、`Drop` 也不运行 ——
>    后者是致命的：`Engine::drop` 正是"交还固件"的最后一道保险。体积换安全，值。
> 2. **互斥体在 Unix 上是 flock 一个锁文件**，不是命名互斥体。开发与 CI 都在 Linux，
>    "跨进程互斥、进程死掉自动释放"这件事两边都要成立，所以两边都得有实现。
>    Windows 侧仍然用 `Global\LimeFan.Engine`：它跨会话可见，而且 `WAIT_ABANDONED`
>    正好表达"上一位异常退出"（a6 的看门狗要靠它）。
> 3. **监督者要统计"重启尝试"而不是"重启成功"。** 见 §9.5 的坑 15 —— 只统计成功的
>    话，一个永远起不来的 sidecar 会无限重试、把日志刷爆，而那正是这条策略最该拦住的场景。

> **a5/a6/a7 落地时的四点说明**
>
> 1. **`schtasks` 而不是 TaskScheduler COM。** 我们要建的东西很简单（登录时启动、
>    最高权限、无窗口），一行命令就够；COM 要多几百行、多一个依赖，收益只是
>    "能设置更复杂的触发器"。命令行的**构造**是纯函数，所以参数拼错这类唯一会出错的
>    地方不用真机就能测。
> 2. **看门狗是唯一挡得住 `TerminateProcess` 的机制。** 服务的所有正常退出路径都会
>    交还固件，但"任务管理器结束任务"时 `Drop` 不会运行，风扇就锁在我们最后写入的
>    转速上。看门狗靠**引擎互斥体**判断：拿不到 = 引擎活着，拿到且
>    `RecoveredFromCrash` = 引擎被硬杀 → 交还固件。两个平台都能给出这个信号
>    （Windows 是 `WAIT_ABANDONED`，Unix 是锁文件里的标记），所以整套逻辑在 Linux 上测。
> 3. **休眠恢复的判据是"这一拍远超预期"**（> 30 秒），而不是监听 `WM_POWERBROADCAST`：
>    前者不需要窗口/消息循环，也不需要平台代码，而且顺带覆盖了"系统卡了 30 秒"这种
>    同样会让传感器失效的情况。
> 4. **`status` 是用户唯一的入口。** 服务无窗口，所以"最近出过什么问题"必须出现在
>    `status.warnings` 里 —— 两个来源：引擎每 tick 报的（读失败、写失败、降级），
>    以及日志里的警告/错误（看门狗没起来、EC 空间等不到空闲、sidecar 起不来）。

### 1.10 验收清单

* A1–A7 全过；
* 连续跑 24 小时：无内存增长、tick 无堆积、sidecar 无重启；
* 手动 `taskkill` sidecar 三次 → 每次都自动恢复（或正确降级到"交还固件"并提示）；
* 手动 `taskkill` 引擎 → 占空比读回"读不到"（控制权已交还）。

---

## 2. 纯 Rust PawnIO 后端（M2b）

### 2.1 目标与验收

**目标**：不依赖 .NET / LHM 也能控主板风扇；与 LHM 后端按芯片逐步切换；出问题时能退回。

| # | 验收项 |
|---|---|
| B1 | 在本机（NCT6701D）上读到的温度/转速与 LHM 一致（温度差 < 1 °C，转速差 < 2%） |
| B2 | 写占空比后，硬件报告的占空比与 LHM 写入时一致 |
| B3 | 芯片驱动逻辑可在 Linux 上单测（不碰真硬件） |
| B4 | 探测过程可录制/回放，CI 里能跑 |
| B5 | `--backend auto` 在支持的芯片上选 PawnIO，不支持时退回 LHM 并说明原因 |
| B6 | 无 .NET 依赖的发布包可用（sidecar 不必启动） |

### 2.2 分层

```
limefan-backend-pawnio
├─ pawnio/
│  ├─ ffi.rs        libloading 加载 PawnIOLib.dll（5 个导出：version/open/load/execute/close）
│  ├─ device.rs     PawnIoDevice：open()、load_module(&[u8])、execute(ioctl, in, out)
│  ├─ modules.rs    内嵌模块字节（build.rs 从 PawnIO.Modules 取，记录来源与版本）
│  └─ error.rs      Win32 错误 → 可读消息（ERROR_ACCESS_DENIED → "需要管理员"）
├─ bus/
│  ├─ trait.rs      RegisterBus trait（见 2.3）
│  └─ pawnio.rs     RegisterBus 的真机实现（LpcIO 模块 + ISA 互斥体）
├─ superio/
│  ├─ lpc.rs        配置端口 0x2E/0x4E、enter/exit 键序列、LDN、BAR
│  ├─ probe.rs      chip id + revision → Chip 枚举
│  ├─ nct67xx.rs    Nuvoton 寄存器表与驱动
│  └─ it87xx.rs     ITE（后续）
├─ cpu/             IntelMSR / RyzenSMU（温度）
└─ lib.rs           impl Hardware for PawnioHardware
```

### 2.3 可测性设计（关键）

**把"寄存器访问"抽出来**，芯片驱动只认这个 trait：

```rust
pub trait RegisterBus {
    fn read_port(&mut self, port: u16) -> Result<u8>;
    fn write_port(&mut self, port: u16, value: u8) -> Result<()>;
    fn superio_inb(&mut self, reg: u8) -> Result<u8>;
    fn superio_outb(&mut self, reg: u8, value: u8) -> Result<()>;
    fn select_slot(&mut self, slot: u8) -> Result<()>;
    fn find_bars(&mut self) -> Result<()>;
}
```

* 真机实现走 PawnIO 的 `LpcIO` 模块；
* **测试实现**是一个内存里的寄存器映射（`MockBus`），可以从 fixture 载入；
* 于是 `nct67xx.rs` 的全部逻辑（探测、读温度、读转速、写 PWM、bank 切换）
  都能在 Linux 上跑，包括"寄存器读回 0xFF"这种真机上难以复现的路径。

**HIL 录制/回放**（这一项在 M1.5 就列进计划了，现在它终于有明确用途）：

* 录制：真机上跑一次探测，把所有寄存器访问（port/reg/value）写成 JSONL fixture；
* 回放：`MockBus` 按 fixture 应答，断言探测到的芯片型号、温度、转速与录制时一致；
* 每次支持新芯片都新增一份 fixture —— 这是芯片回归测试的核心资产。

### 2.4 芯片覆盖顺序与寄存器表来源

按"这台机器 + 普遍性"排：

| 顺序 | 芯片 | 理由 | 工作量 |
|---|---|---|---|
| 1 | **NCT6701D** | 本机就是它，能立刻与 LHM 对比验证 | 3 人日 |
| 2 | NCT6779D / 6791D / 6793D / 6795D / 6796D / 6797D / 6798D / 6799D | 同一套寄存器布局（LHM 里就是 `GetNuvotonConfigurationD` 那一支），一次做完覆盖大量 AM4/AM5 主板 | +2 人日 |
| 3 | NCT6683D / 6686D / 6687D | 很多 B550/X570 主板；布局不同（bank 化） | 2 人日 |
| 4 | IT8688E / 8689E / 8620E | 技嘉与部分华硕；布局与 Nuvoton 不同 | 3 人日 |
| 5 | 内存 SPD（SMBus）、Intel MSR | 非必需，延后 | 2 人日 |

**寄存器表来源**（合规要求，见 `NOTICE`）：

* 芯片数据手册（公开）；
* PawnIO.Modules 里的模块实现（GPL-2.0-or-later，与本项目兼容，可作为规格来源）；
* LHM 的开源实现（MPL-2.0）—— **只读作规格参考，不复制代码**；
* 真机实测（我们自己的 fixture）。

### 2.5 与 LHM 后端的对等性验收

> **B1 的一个坑（真机实测发现）**：LHM **0.9.6** 与 **master** 对同一颗芯片可能用
> **不同的寄存器表**。本机的 NCT6701D 就是：0.9.6 把它归到 6793/6795 那支（读
> `0x075` 那一组），master 有专用表（读 `0x491` 那一组），而 0.9.6 那组在本机上有
> 五路读出一模一样的 60 °C。所以 **B1 的判据不能是"和 LHM 完全一致"**，
> 而是"和真机一致" —— 用 `hardware probe --dump-temps` 看哪个寄存器给出合理的、
> 会随负载变化的值。`hardware compare` 会把这类差异单列出来，不计入容差。

可自动化的对比测试（**只允许一个后端写**）：

```
1. 两个后端同时打开（LHM 通过 sidecar，PawnIO 进程内）
2. 连续 60 秒每秒采样：温度差 < 1 °C、转速差 < 2%
3. 通过 PawnIO 后端写一组占空比（30/50/80），每一步等稳定后：
   两个后端读到的占空比必须一致
4. 通过 PawnIO 后端 restore_default，确认 LHM 侧读到"交还固件"
```

这台机器可以立刻跑，是 B1/B2 的客观判据。

### 2.6 切换与回退

```rust
pub enum BackendChoice { Auto, Lhm, Pawnio }
```

* `auto`：探测 SuperIO 芯片 → 若 `pawnio::superio::probe` 支持 → 用 PawnIO；
  否则用 LHM（sidecar），并在 `status` 里说明"芯片 XXX 暂不支持纯 Rust 后端"。
* 单个后端失败时**不影响另一个**（`CompositeHardware` 已经是这个语义）。
* 用户可以在设置里强制指定（出问题时用来对比）。

### 2.7 工作分解

| # | 任务 | 人日 |
|---|---|---|
| b1 | `pawnio` FFI + device + 模块内嵌 + 错误翻译（可先在 Linux 上把接口与 mock 写完） | 2 | ✅ 完成 |
| b2 | `RegisterBus` + `MockBus` + fixture 录制/回放框架 | 2 | ✅ 完成 |
| b3 | `superio::lpc`（端口、键序列、BAR、ISA 互斥体）+ 探测 | 2 | ✅ 完成 |
| b4 | `nct67xx` 芯片驱动（NCT6701D 优先）+ 真机对比 | 4 | ✅ 代码完成；**真机对比待做**（需要插着主板的机器） |
| b5 | 扩展到 679x / 668x 家族 + fixture | 3 | ✅ 完成（表由脚本从上游生成；NCT668x 只读） |
| b6 | `--backend auto` + 设置 + `status` 显示 | 1 | ✅ 完成（配置文件里的设置留到 M3） |
| b7 | IT87xx（可选，视用户需求） | 3 |
| | **合计（不含 b7）** | **14 人日** |

> **b1/b2 落地时的三处修正**
>
> 1. **模块字节的来源是 PawnIO.Modules 的发布包，不是 LHM 的 DLL 资源。**
>    LHM 把同样的 blob 嵌在自己的 DLL 里，但那是别人的分发渠道；我们直接取上游
>    release（0.2.11），记下 sha256，并把 LGPL-2.1 全文随附（`modules/README.md`
>    写了更新步骤）。**许可事实也要更正**：PawnIO 驱动本体是 GPL-2.0-or-later +
>    IOCTL 例外，而 PawnIO.Modules 的发布包随附的是 **LGPL-2.1**（NOTICE 已改）。
> 2. **`libloading` 而不是链接期导入。** "没装 PawnIO"必须是能优雅降级的错误
>    （退回 LHM 后端），而不是启动时崩溃。
> 3. **mock 的日志必须记"trait 调用"，不能记内部实现。** 第一版里 `superio_inw`
>    被 mock 实现成两次 `inb`，于是把两次 `inb` 也记进了日志 —— 那样 mock 录出来的
>    fixture 与真机录出来的对不上，fixture 之间就没法互相替换了。测试抓到之后
>    改成"公开方法各记一条"。
>
> 另外把真机探测顺序与 NCT6701D 的硬件事实固定了下来（见
> [`hardware-support.md`](hardware-support.md) §3）：芯片 ID `0xD8` / 版本 `0x06`、
> 硬件监控 LDN `0x0B`、**运行时基址可能只从备用地址对 `0x64/0x65` 暴露**（D8 家族，
> 也就是本机）。最后这一条是 b4 最容易踩的坑 —— 只读 `0x60` 会得到一个"无效基址"
> 然后放弃。

> **b3/b4 落地时的四点说明**
>
> 1. **进配置模式靠 `pio_outb`，不是 ioctl。** PawnIO 的 `LpcIO` 模块只提供
>    "选槽"（把寄存器端口设成 0x2E/0x4E）与"按端口读写"；解锁键序列
>    （往配置端口连写两次 `0x87`）是通过 `pio_outb` 打出去的 —— 模块的
>    `is_port_allowed` 特意放行了配置端口对。**顺序很重要**：必须先
>    `select_slot`，否则模块不知道配置端口是哪个。
> 2. **mock 必须模拟"分 bank 的索引/数据窗口"。** 第一版没模拟，于是芯片驱动
>    通过索引/数据口读到的永远只是"上一次写进数据口的字节"——所有芯片层测试
>    都成了假绿（温度读到 4 °C 而期望 45 °C）。见 §9.5 的坑 20。
> 3. **温度通道的"源"会把值重定向到别的表项上。** 探测阶段不能只记"这一路的源"，
>    必须记"这一路该从哪个寄存器读"—— 否则每 tick 重读时会读错寄存器。
> 4. **量化刻意截断而不是四舍五入**：真机驱动用 `(byte)(value * 2.55f)`，
>    而 B2 的验收是"与 LHM 写入一致"。四舍五入会在 70% 这种值上差 1 个 LSB。
>
> 5. **不经过 `PawnIOLib.dll`。** 真机上第一次跑 `hardware probe` 报
>    `LoadLibraryExW failed` —— PawnIO 装着呢，但安装程序**没把它加进 PATH**。
>    查真机驱动后发现它压根不用那个 DLL：直接 `CreateFile` 打开
>    `\\?\GLOBALROOT\Device\PawnIO`、自己发 IOCTL（`0xA1B22084` 加载模块、
>    `0xA1B22104` 执行函数）。于是默认改走设备对象：**少一个会找不到的东西**，
>    也少一层版本耦合。DLL 只作后备，并且搜索路径补上了
>    `%ProgramFiles%\PawnIO\`。
>
> 另外 b4 只做完 **NCT6701D**（本机那颗）的寄存器表。其余 NCT67xx 只做了
> **识别** —— 认出 NCT6798D 时会明确告诉用户去用 `--backend lhm`，
> 而不是给一个空后端。填那些表是 b5 的事（每颗都需要真机录一份 fixture）。

> **b5/b6 落地时的四点说明**
>
> 1. **表由脚本生成，不手抄。** `tools/gen-nuvoton-tables.py` 从上游的
>    `Nct677X.cs` 抽出温度表生成 `superio/tables.rs`。手抄寄存器地址是这一层
>    最容易犯的错，而错了会得到"能跑但读数全错"的后端 —— 自动生成 + 结构测试
>    （长度一致、主寄存器与半度位寄存器不同、传感器下标对齐）把这类错误挡在门外。
> 2. **只做能验证的。** 17 颗芯片里**只有 NCT6701D 在真机上验证过**，其余标
>    `Unverified`；NCT668x 的 PWM 写入语义没确认，所以**只实现读**（写错会转错风扇，
>    风险不对等）。NCT6771F/6776F/610XD 与 IT87xx 只做识别，不假装支持。
> 3. **`auto` 的判据是"验证过没有"，不是"我们支持吗"。** 这一条直接来自 B1 的
>    教训：LHM 0.9.6 对 NCT6701D 用错了寄存器表，而"表来自上游"不等于"表对"。
>    所以 `auto` 对未验证的芯片**主动退回 LHM**，并说明可以强制。
> 4. **配置文件里的后端设置留到 M3**（要动配置 schema 与迁移），现在用命令行
>    开关 + `hardware backend` 查看决策。

### 2.8 验收清单

* B1–B6 全过；
* 本机跑 24 小时纯 PawnIO 后端，读数无异常跳变、无寄存器访问失败；
* 与 HWiNFO 同时运行 10 分钟：双方读数都不跳变（ISA 互斥体生效）。

---

## 3. 执行顺序与依赖

```
M2a 服务化 ─────────────┐
  a1 ctl 协议            │
  a2 Engine 校准任务     │
  a3 守护进程+supervisor ├─→ 合并：服务里可以选择后端 → M3 UI
  a4 CLI 客户端化        │
  a5 计划任务            │
  a6 故障处理            │
                        │
M2b PawnIO 后端 ────────┘
  b1 FFI/device
  b2 RegisterBus + fixture
  b3 lpc/probe
  b4 NCT6701D  ← 需要真机（本机就是）
  b5 家族扩展
  b6 auto 切换
```

* **两者可以并行**：a 系列改的是进程与 IPC，b 系列加的是一个 `Hardware` 实现，
  唯一的交汇点是 `--backend auto`（b6 依赖 a1 的 `status` 通道）。
* **建议顺序**：先 a1+a2（协议与校准任务，不碰硬件、可单测）→ 再 b1+b2
  （FFI 与总线抽象，同样可单测）→ 然后 a3~a6 与 b3+b4 并行。
* b4 需要真机，而这台机器就在手边 —— 它是整个 M2 里唯一"必须插硬件"的环节。

## 4. 风险

| 风险 | 概率 | 影响 | 缓解 |
|---|---|---|---|
| 服务化后权限模型变复杂（非管理员能不能改配置） | 中 | 中 | M2a 用计划任务回避；严格 ACL 放 M3 |
| 计划任务在某些企业策略下被禁 | 中 | 中 | 保留"手动启动 `limefan-service --daemon`"路径 |
| 自研芯片驱动在某个寄存器上写错，导致风扇异常 | 中 | **高** | 只读优先（先做"只读探测"再开放写）；所有写操作先经过 `--read-only` 开关；与 LHM 对等性测试 |
| PawnIO 模块与驱动版本不匹配 | 低 | 高 | 探测时校验 `pawnio_version`；文档里记录已验证的组合 |
| 自研后端覆盖不足，用户体验倒退 | 中 | 中 | `--backend auto` 始终可退回 LHM；`status` 明示当前后端 |
| 长时间运行的内存/句柄泄漏 | 中 | 中 | 24 小时跑测作为验收项 |

## 5. 里程碑

| 里程碑 | 内容 | 估算 | 验收 |
|---|---|---|---|
| **M2.0** | a1 + a2：`limefan-ctl` 协议、`Engine` 校准任务 | 3.5 人日 | 协议测试全绿；校准能从引擎跑 |
| **M2.1** | b1 + b2：PawnIO FFI、`RegisterBus`、fixture 框架 | 4 人日 | ✅ Linux 上 mock/fixture 全绿（49 个测试） |
| **M2.2** | a3 + a4：守护进程、CLI 客户端化、单一引擎不变式 | 4 人日 | ✅ A2、A3 过（Linux 上端到端验过） |
| **M2.3** | b3 + b4：LPC/探测 + NCT6701D 驱动 | 6 人日 | 代码与 Linux 测试完成（89 个测试）；B1/B2 的真机对比待跑 |
| **M2.4** | a5 + a6 + a7：计划任务、故障处理、日志 | 4.5 人日 | A1、A4–A7 的代码与测试就位 |
| **M2.5** | b5 + b6：家族扩展 + auto 切换 | 4 人日 | 17 颗芯片的表就位；`auto` 按"验证过没有"选择 |

**合计约 26 人日**（不含 IT87xx）。两项可以并行，日历时间约 3~4 周。

## 6. 顺带要做的两件小事

1. **"像泵"的通道识别**（1 人日）：校准之后我们知道每个通道的 `% → RPM` 曲线。
   水泵的特征是**曲线很平**（转速随占空比变化很小）且**满速转速高**。
   在 `CalibrationOutcome` 上加一个 `looks_like_pump()` 判据，`adopt` 与 UI 据此
   给提示（"这一路可能是水泵，建议定速或跟随 CPU 温度"）。
   本机的 `fan/6`（2807 rpm）正好是这种。
2. **`--read-only` 全局开关**（0.5 人日）：所有后端实现都包一层
   `DryRunHardware`（已经有了）。给自研后端做真机调试时必须有这个开关。
