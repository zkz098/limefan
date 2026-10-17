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
                    │ limefan-engine                           │
                    │  Hardware trait / 配置模型 / 1 Hz 控制环  │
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
* 为什么不像对标实现那样让 UI 直接持权：管理员权限的 UI 会带来 UAC 弹窗、
  拖放失效、输入法受限等问题，而且把驱动 IOCTL 暴露在交互式进程里。
* 服务只暴露**语义化操作**（`SetManual`、`AssignCurve`、`LoadConfig`…），
  不暴露任何原始端口/寄存器访问接口——即使有人拿到了管道句柄，也写不了任意寄存器。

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

* JSON，字段名与主流工具保持一致，便于导入；
* `formatVersion` + 迁移函数链（M1）；
* 校验永不阻止启动：坏条目只影响自己，其余照常工作，问题以 `ConfigIssue` 列表反馈给 UI。

## 错误处理原则

| 层 | 策略 |
|---|---|
| `limefan-core` | 不用 `Result`；无效输入被 sanitize（`NaN → 0`、越界 → clamp），因为控制输出必须是"总有一个值" |
| `limefan-engine` | 单次采样失败只影响本 tick；连续失败 5 次才摘除后端 |
| 后端 | 硬件错误向上返回 `HwError`，不在后端里重试 |
| 服务/UI | 崩溃时必须交还固件（`Engine::drop` 保证） |
