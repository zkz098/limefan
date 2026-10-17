# 架构

## 依赖方向

```
                    ┌──────────────────────────────────────────┐
                    │ limefan-core                             │
                    │  曲线 / 控制输出级 / 迟滞 / 校准表 / 单位  │
                    │  ⚠ 无平台依赖、无 IO、无 async            │
                    └───────────────▲──────────────────────────┘
                                    │
                    ┌───────────────┴──────────────────────────┐
                    │ limefan-config                           │
                    │  配置模型 / TOML 读写 / 校验 / 迁移 / 配置档│
                    │  ⚠ 只处理"配置是什么"，不处理"怎么用"      │
                    └───────────────▲──────────────────────────┘
                                    │
                    ┌───────────────┴──────────────────────────┐
                    │ limefan-engine                           │
                    │  Hardware trait / 1 Hz 控制环 / 后端合并  │
                    │  MockHardware（测试与 sim）               │
                    └───────────────▲──────────────────────────┘
                                    │
        ┌───────────────┬───────────┴────────┬──────────────────┐
        │               │                    │                  │
┌───────┴──────┐ ┌──────┴───────┐ ┌──────────┴───────┐ ┌────────┴──────┐
│ backend-lhm  │ │ backend-     │ │ backend-nvapi    │ │ limefan-cli   │
│ (.NET AOT    │ │ pawnio       │ │ backend-adlx     │ │ limefan-      │
│  sidecar)    │ │ (纯 Rust)    │ │ (GPU 温度)       │ │ service / ui  │
└──────────────┘ └──────────────┘ └──────────────────┘ └───────────────┘
```

`limefan-core` **绝不**依赖 Windows / Slint / 任何后端。这条规则由 code review 保证，
它带来三个好处：

1. 控制语义可以在 Linux CI 上全量测试（当前的 100+ 用例全部不碰硬件）；
2. 换硬件后端、加新平台都不需要动控制逻辑；
3. 控制逻辑可以 `no_std` 化后被将来的嵌入式/固件版本复用。

## 进程与线程模型（M4 目标形态）

```
limefan-service.exe   （Windows 服务，LocalSystem，开机自启）
   ├─ control 线程：1 Hz 控制环（唯一写硬件的地方）
   ├─ ipc 线程：\\.\pipe\limefan-ctl（ACL 只给 Interactive Users）
   └─ 持有 PawnIO 会话 + ISA 总线互斥体

limefan-ui.exe        （Slint，非提权）
   ├─ Slint event loop（Windows 上必须在主线程）
   └─ ipc client 线程：拉快照、下发配置；窗口关闭后仅托盘常驻
```

* **单一写者**：全局命名互斥体保证同一时刻只有一个引擎在写寄存器。
* 硬件后端有两种存在形式：**进程内**（自研 PawnIO，M2）与**独立进程**（LHM sidecar，M1.5）。
  为什么 LHM 走独立进程、以及为什么不复用现成的 `lhm-*` crate：
  [ADR 0001](adr/0001-lhm-integration.md)。
* **sidecar 只做 LHM 的忠实镜像**（枚举、读数、写数、交还固件），"哪些算温度源""谁和谁配对"
  这类语义全部在 Rust 侧（`limefan-backend-lhm/src/inventory.rs`）——因为那边能在 Linux 上跑测试。
  协议参考与必须满足的语义契约见 [`lhm-sidecar/README.md`](../lhm-sidecar/README.md)。
* **协议选 JSON 而不是二进制格式**：另一端是 .NET，两边零依赖能读写、出问题能直接看字节；
  1 Hz 下 10–20 KB/tick 完全无所谓。
* **写 PWM 默认是关的**：`sim --backend lhm` 不带 `--apply` 会走 [`DryRunHardware`]，
  转发全部读取、把写入记下来但不真的写；`hardware set` 不带 `--yes` 只打印意图。
* 为什么不像对标实现那样让 UI 直接持权：管理员权限的 UI 会带来 UAC 弹窗、
  拖放失效、输入法受限等问题，而且把驱动 IOCTL 暴露在交互式进程里。
* 服务只暴露**语义化操作**（`SetManual`、`AssignCurve`、`LoadConfig`…），
  不暴露任何原始端口/寄存器访问接口——即使有人拿到了管道句柄，也写不了任意寄存器。

## 进程与线程模型（M2a 已落地的部分）

```
limefan-service.exe --daemon      （计划任务：登录时启动，最高权限，无窗口）
   ├─ control 线程   1 Hz：refresh → customs → curves → 校准 → controls → 快照
   │                     每 tick 一次 catch_unwind（panic 后交还固件、继续跑）
   │                     每 tick 一次 supervisor.poll（sidecar 还活着吗）
   ├─ ipc 线程       \\.\pipe\limefan-ctl（每条连接一个线程，见 M1.5 的教训）
   ├─ supervisor     监督 lhm-sidecar.exe（退避重启、60 秒内最多 5 次、稳定运行清零）
   └─ 日志           <配置目录>/service.log（滚动，保留 3 份）
```

* **单一引擎不变式**：`Global\LimeFan.Engine`（Unix 上是 flock 一个锁文件）。
  服务持有它；CLI 起临时引擎前也要抢它。两个引擎会互相把对方的写入判成"外部篡改"，
  表现是风扇在两个值之间来回跳 —— 各自都"正确"，这是最难查的一类故障。
* **CLI 是客户端**：`status` / `sim --apply` / `calibrate` / `hardware set|restore`
  先尝试连 `limefan-ctl`，连上就走引擎；连不上才自己起一个临时的。`--direct` 强制直连。
* **退出即交还固件**：`Shutdown` 请求、Ctrl+C、跑满 `--run-for`、控制环 panic ——
  四条路都会 `restore_all()`。唯一挡不住的是 `TerminateProcess`（硬杀），
  那需要看门狗（a6）。
* **release 不用 `panic = "abort"`**：它会让 `catch_unwind` 失效、`Drop` 不运行，
  而 `Engine::drop` 正是"交还固件"的最后一道保险。

## 进程与线程模型（M1.5 已落地的部分）

```
limefan --spawn-sidecar …            （CLI 或以后的 limefan-service）
   │  SidecarProcess::start_if_needed
   ▼
lhm-sidecar.exe  ── \\.\pipe\limefan-lhm ──  limefan-ipc（同步请求/响应 + 超时）
   │                                              → limefan-backend-lhm
   └── LibreHardwareMonitorLib → PawnIO/WinRing0 → Super I/O / EC / GPU
```

* 谁需要谁拉起，谁拉起谁负责关掉（`SidecarProcess` 的 `Drop`）。
* 连接失败有重试，但**控制环里的重试必须短**（`RECONNECT_ATTEMPTS = 3`）：
  1 Hz 的 tick 预算不能被一个坏掉的 sidecar 吃掉；连续失败由引擎按"连续 5 次"摘除。
* sidecar 退出时会把全部控制权交还固件；`Engine::drop` 也会交还一次。两条路都走，
  因为"风扇锁死在某个转速"是这类软件最糟糕的失败方式。

## 一次 tick 的数据流

```
Hardware::refresh()  ─► HwSnapshot { temps, rpms, controls }
        │
        ▼
自定义传感器（Mix / TimeAverage / Offset / File，拓扑序）
        │  把派生温度插进 temps
        ▼
曲线（拓扑序，Mix 依赖先算） ─► curve_values: { name → Option<f32> }
        │
        ▼
每个控制点：ControlRuntime::step(ControlInput) ─► Step
        │        Idle / RestoreDefault / Set { percent, force }
        ▼
Hardware::set_percent / restore_default
        │
        ▼
Snapshot（含 externalOverride / inAvoid / 校准状态）─► UI / CLI / IPC
```

与对标实现的一处**有意差异**：自定义传感器在曲线之前求值，因此派生温度在本 tick
内就生效，而不是滞后一拍。1 Hz 下用户无感，但"时间平均 + 曲线"这类组合的响应
更符合直觉。差异记录在 `docs/control-semantics.md`。

## 键的选取

传感器和控制点用**字符串标识**（例如 `/lpc/nct6687d/control/0`、`/amdcpu/0/temperature/2`）
作为配置里的主键。这是与外部工具（以及未来的插件）兼容的关键：

* 从别的风扇控制软件导入配置时可以直接沿用；
* 不同后端可以有完全不同的内部寻址方式；
* 用户重命名不影响绑定关系（改名只改 `sensorOverrides`）。

## 配置

* **TOML**，因为它是给人和 git 看的：可以写注释、方便 diff、贴到论坛上还能读。
* 配置模型**同时就是文件结构**，刻意不做 DTO 层。代价是字段名一旦发布就要靠迁移链演进，
  换来的是"文件里出现的字段一定有人用"。
* `format_version` + 迁移函数链；迁移作用在原始 TOML 表上，因此可以改名/拆字段/加默认值。
  缺失 `format_version` 时按当前版本处理（手写的片段多半是当下格式）。
* 写入是原子的（临时文件 + rename），不会留下半个配置文件。
* 校验永不阻止启动：坏条目只影响自己，其余照常工作，问题以 `ConfigIssue` 列表反馈给 UI。
* 多配置档放在 `profiles/` 下，`state.toml` 记住"当前用哪套"——
  后者是**应用状态**，复制 profiles 目录到另一台机器时不该跟着走。
* profile 名会参与路径拼接，所以校验很严（拒绝分隔符、控制字符、Windows 保留名、
  首尾点号），宁可拒绝也不"过滤后静默改名"。

## 错误处理原则

| 层 | 策略 |
|---|---|
| `limefan-core` | 不用 `Result`；无效输入被 sanitize（`NaN → 0`、越界 → clamp），因为控制输出必须是"总有一个值" |
| `limefan-engine` | 单次采样失败只影响本 tick；连续失败 5 次才摘除后端 |
| 后端 | 硬件错误向上返回 `HwError`，不在后端里重试 |
| 服务/UI | 崩溃时必须交还固件（`Engine::drop` 保证） |
