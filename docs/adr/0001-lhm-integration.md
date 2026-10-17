# ADR 0001：LibreHardwareMonitor 的接入方式

* **状态**：已接受
* **日期**：2026-10
* **决策**：**自研独立进程 sidecar**（自有命名管道协议）；**不复用** `lhm-sys` / `lhm-client` / `lhm-server` / `lhm-service`
* **影响**：M1.5 / M2 的硬件接入路线

---

## 背景

WinRing0 被 Defender 拉黑之后，访问 Super I/O / EC 寄存器只能走 PawnIO 或复用别人的
成熟实现。LibreHardwareMonitor（LHM）在芯片覆盖率上积累了十年，是最现实的第一步。
我们已经在可行性报告里把「先复用 LHM、再逐芯片替换为纯 Rust PawnIO」定为路线 C，
所以问题变成：**复用 LHM 时，是直接用现成的 Rust 封装，还是自己写一薄层 sidecar？**

需要评估的候选是 `jacobtread/lhm-service` 仓库里的 `lhm-*` 一族：

| crate | 版本 | 说明 |
|---|---|---|
| `lhm-sys` | 0.2.0 | 把 LHM 用 C# 桥 + NativeAOT 静态链接进 Rust 进程 |
| `lhm-server` / `lhm-service` | 0.3.0 / 0.3.0 | 独立 Windows 服务，命名管道 `\\.\pipe\LHMLibreHardwareMonitorService` |
| `lhm-client` | 0.4.0 | 命名管道客户端（带 `service` feature 可安装服务） |
| `lhm-shared` | 0.2.0 | 双方的协议类型（serde + MsgPack 风格） |

许可 MIT，2025-05 起，最近一次提交 2026-06（评估时 4 个月前），7 star。

---

## 评估结论：它**不能**用于风扇控制

`lhm-*` 全族是**只读**的。这一点不是从文档推断的，是逐个核对接口得到的：

**1. C# 桥的 `Sensor.cs` 只暴露读操作**

```csharp
public Utf8Ptr getIdentifier()   // sensor.Identifier.ToString()
public Utf8Ptr getName()         // sensor.Name
public int     getType()         // sensor.SensorType
public float?  getValue()        // sensor.Value
public float?  getMin()  /  getMax()
public void    Update()          // sensor.Hardware.Update()
```

LHM 的写入口是 `sensor.Control.SetSoftware(value)` / `sensor.Control.SetDefault()`，
而这个桥**连 `sensor.Control` 都没有碰过**——它能看到 `SensorType.Control` 的传感器，
但拿不到它的 `IControl`。

**2. FFI 导出清单里没有任何写函数**

`FFI.cs` 的 `UnmanagedCallersOnly` 条目：`free_string`、`free_shared_array`、
`create_computer`、`update_computer`、`free_computer`、`set_computer_options`、
`get_computer_hardware`、`get_hardware_*`、`get_sensor_*`、`update_*`、`free_*`。
唯一的 `set_` 是 `set_computer_options`（开哪些硬件组）。

**3. 服务协议同样只读**

```rust
pub enum PipeRequest {
    SetOptions { .. }, UpdateAll, GetHardwareById { .. }, QueryHardware { .. },
    UpdateHardwareById { .. }, UpdateHardwareByIndex { .. },
    GetSensorById { .. }, GetSensorValueById { .. }, GetSensorValueByIndex { .. },
    QuerySensors { .. }, UpdateSensorById { .. }, UpdateSensorByIndex { .. },
}
```

**4. 全仓库 grep 证实**

```bash
$ grep -rn "SetSoftware\|\.Control\b\|SetDefault\|SetControl\|SetPercent\|SetPwm\|ControlMode" \
      lhm-service-master --include=*.cs --include=*.rs
（无输出）
```

也就是说：它可以给我们**温度与转速**（约占我们需求的 50%），
但给不了**占空比写入**——而那正是这个项目存在的理由。

---

## 另外三条独立的不采用理由

即使上游明天补上写接口，`lhm-sys` 这条**静态链接**路线仍然不适合我们：

### 1. 它会让构建依赖 .NET SDK，并破坏我们的 CI

`lhm-sys` 的 `build.rs` 会调 `dotnet publish`（README 明确要求 .NET SDK 8.0）。
我们是 `#[forbid(unsafe_code)]` 的纯 Rust 工作区，CI 里有三个 job 会因此挂掉：

| CI job | 现状 | 引入 `lhm-sys` 后 |
|---|---|---|
| `test`（Linux） | `cargo test --workspace` | 构建失败（Linux 上没有 AOT 目标） |
| `windows-check` | `cargo check --target x86_64-pc-windows-gnu` | build.rs 要跑 `dotnet publish`，失败 |
| `clippy` | 零告警 | 同上 |

只能靠 `feature = "lhm"` + `#[cfg(windows)]` 把整个后端藏起来——但那样我们 CI 里
**唯一**能验证 Windows 目标的手段就再也覆盖不到硬件层了。

### 2. 静态链接与「非提权 UI + 特权服务」的架构冲突

把 LHM 静态链进进程，意味着**谁链接谁就必须提权**：

* 链进 UI 进程 → 回到对标实现的老路（UAC 每次弹窗、拖放失效、IOCTL 暴露在交互式进程）；
* 链进服务进程 → CLI 和 `sim` 就用不了它，本地开发与 HIL 回放全部失效。

### 3. 协议语义与我们的模型不吻合

它的 RPC 是「按 id / 索引逐项查询与更新」。我们需要的是：

* **整机一次性快照**（同一时刻的温度/转速/占空比必须相互一致，否则曲线求值的输入来自不同瞬间）；
* `SetPercent { percent, force }`——`force` 表示"即使值与硬件缓存相同也必须产生一次真实寄存器写"；
* `RestoreDefault`——把控制权交还固件（BIOS 曲线 / GPU zero-RPM），**不是**写 0%。

这三件事都要改它的协议与 C# 桥，改完之后我们维护的是一个 7 star 项目的 fork。

---

## 决策

**保持原计划：自研 sidecar。**

```
limefan-service.exe ──┐
                      ├── 命名管道 \\.\pipe\limefan-ctl ── 语义化操作（白名单）
limefan-ui.exe ───────┘                                  + 整机快照
        │
        └── limefan-backend-lhm（Rust，纯管道客户端，无 FFI、无 .NET 依赖）
                    │
                    └── lhm-sidecar.exe（.NET 控制台 / AOT，独立进程，出问题时只影响自己）
```

* Rust 侧**不依赖 .NET、不做 FFI**：`cargo test` 在 Linux 上跑协议与引擎，
  协议用「Rust 写的假 sidecar」做端到端测试（真 sidecar 只是一个 pipe server）；
* sidecar 崩了/驱动挂了只影响它自己，服务侧照常走「连续失败 5 次 → 摘除后端 → 交还固件」；
* Windows 目标检查不依赖 `dotnet`，`dotnet publish` 放在独立的 CI job 里。

### 工作量对比

| 方案 | 一次性成本 | 长期成本 |
|---|---|---|
| 自研 sidecar | ~400 行 C# + ~300 行 Rust + 协议测试 | 我们掌控协议演进 |
| fork `lhm-service` 加写支持 | 改 C# 桥 + 协议 + 客户端 + 上游同步 | 维护一个外部项目的 fork |
| 等 M2 纯 Rust PawnIO | 0（本来就要做） | 首发只支持少数芯片 |

---

## 可以复用的东西（不引入依赖，只借鉴）

MIT 许可，可以合法地抄进我们自己的 sidecar，只要在 `NOTICE` 里记一笔：

1. **传感器主键方案**：`get_sensor_identifier()` 直接返回 LHM 原生的
   `sensor.Identifier.ToString()`（例如 `/lpc/nct6687d/control/0`）。
   这**证实**了我们「用 LHM identifier 当配置主键」的设计是对的——任何基于 LHM 的后端
   都天然对得上，从别的工具导入配置时也不用做映射。
2. **C# 侧的 LHM 用法**：`Computer.cs`（`IsMotherboardEnabled` 等开关）、
   `UpdateVisitor.cs`（递归 `hardware.Update()`）、以及"用缓存索引避免每 tick 重新枚举"
   的做法。这部分正是我们要写的那 400 行里最容易踩坑的地方。
3. **打包与服务化**：他们的 `lhm-service.wxs`（WiX）、服务注册与 bundle 工作流，
   可以直接对着抄。
4. **他们没用到但我们需要补上的**：`sensor.Control.SetSoftware` / `SetDefault`，
   以及 FanControl 做过的那几件事（`Control.IsValid` 检查、`ControlMode == Software`
   才 `ForceValueChange`、NVIDIA 的 zero-RPM 交还）。

**不需要借鉴的**：`GCHandle` 指针包装、`Utf8Ptr`、`SharedFfiArray`、`rd.xml`、
`NativeAOT_StaticInitialization` 强制符号——这些纯粹是"静态链接进 Rust 进程"的产物，
我们是独立进程，用不上。

---

## 如果日后想改这一决定

触发条件（任一）：

* 上游在 `lhm-shared` 的 `PipeRequest` 里加了写操作，**并且**提供整机原子快照；
* 我们自己的 PawnIO 后端覆盖度长期不足，而 sidecar 的维护成本反而更高。

届时需要重新评估的是「复用上游 vs fork」，而不是「要不要提权 UI」——
后者已经是架构约束，不在讨论范围内。
