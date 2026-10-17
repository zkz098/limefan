# lhm-sidecar

把 [LibreHardwareMonitor](https://github.com/LibreHardwareMonitor/LibreHardwareMonitor) 通过
命名管道暴露给 limefan 的一个小 .NET 进程。

**它只做四件事：枚举传感器、读值、写占空比、交还固件。** 不做任何判断 ——
哪些算温度源、哪个控制点和哪个转速传感器配对、什么时候该写 0% 而不是交还固件，
全部是 Rust 侧的决定（`crates/limefan-backend-lhm/src/inventory.rs`）。
这样"我们的语义"能在 Linux 上跑测试，而这边只有能被眼睛审完的几百行。

## 为什么是独立进程

完整论证见 [`docs/adr/0001-lhm-integration.md`](../../docs/adr/0001-lhm-integration.md)。三句话：

1. **构建**：把 LHM 静态链接进主进程需要 .NET SDK + NativeAOT，会让我们的 Linux
   `test` / `clippy` 与 `cargo check --target x86_64-pc-windows-gnu` 三个 CI job 一起挂掉；
2. **权限**：链接进主进程意味着"谁链接谁提权"，与「非提权 UI + 特权服务」的架构冲突；
3. **可测**：独立进程 + 纯管道客户端，意味着整套协议和这一层语义都能在 Linux 上用
   `limefan_ipc::FakeSidecar` 端到端验证。

## 构建

```bash
# 普通构建（产物自带运行时，用户不需要装 .NET）
dotnet build lhm-sidecar -c Release

# 单文件发布（推荐；产物体积约 30–40 MB）
dotnet publish lhm-sidecar -c Release -r win-x64 --self-contained true \
  -p:PublishSingleFile=true

# 如果目标机器上已经装了 .NET 8 运行时，可以省体积
dotnet publish lhm-sidecar -c Release -r win-x64 --self-contained false
```

把产物 `lhm-sidecar.exe` 放在 `limefan.exe` 旁边，或者用环境变量
`LIMEFAN_LHM_SIDECAR` 指定完整路径，然后：

```bash
limefan --spawn-sidecar hardware list
```

**需要管理员权限**：LHM 要加载底层驱动（WinRing0 已被 Defender 拉黑，新版走 PawnIO），
写风扇寄存器也需要提权。

## 线协议

与 `crates/limefan-ipc/src/protocol.rs` 逐字段对应。**任何改动都必须同步更新
`crates/limefan-ipc/tests/round_trip.rs`** —— 那份测试是这份契约的可执行版本。

* 帧：`u32` 小端长度 + UTF-8 JSON；单帧上限 8 MiB。
* 管道名：命名空间式（`limefan-lhm` → Windows 上就是 `\\.\pipe\limefan-lhm`）。
* 一次一条连接、一次一个请求/响应，不做多路复用。
* 不兼容改动必须把 `PROTOCOL_VERSION`（当前 `1`）+1；客户端在握手时校验。

### 请求

| op | 字段 | 说明 |
|---|---|---|
| `hello` | `protocol`、`client` | 握手；校验协议版本 |
| `list` | — | 枚举全部传感器（客户端缓存，不必每 tick 调用） |
| `snapshot` | — | 整机快照 |
| `set` | `id`、`percent`、`force` | 写占空比（`0..=100`） |
| `restore` | `id` | 交还固件缺省 |
| `report` | — | 诊断报告（`Computer.GetReport()`） |
| `shutdown` | — | 让 sidecar 退出 |

```json
{"op":"set","id":"/lpc/nct6687d/control/0","percent":55,"force":false}
```

### 响应

扁平结构（不是多态类型），这样 C# 侧只需要一个 DTO 类、不用写自定义 `JsonConverter`。

```json
{"ok":true,"protocol":1,"driver":"LibreHardwareMonitorLib 0.9.6 / .NET 8.0"}
{"ok":true,"sensors":[{"id":"/lpc/nct6687d/control/0","name":"CPU Fan","hardware":"Nuvoton NCT6687D","type":"Control","controllable":true}]}
{"ok":true,"temps":{"/amdcpu/0/temperature/0":45.5},"rpms":{"/lpc/nct6687d/fan/0":900},"duties":{"/lpc/nct6687d/control/0":55}}
{"ok":false,"error":"没有这个传感器：/nope","errorKind":"unknownSensor"}
```

### 必须满足的语义契约

这些是 Rust 侧（以及 `FakeSidecar`）依赖的行为，逐条有测试盯着：

| # | 契约 | 为什么 |
|---|---|---|
| 1 | `id` **原样**使用 LHM 的 `sensor.Identifier`，不做任何转换 | 它是配置文件的主键；任何基于 LHM 的后端都天然对得上，导入别的工具的配置也不用映射 |
| 2 | 读不到的值写 `null`，**不能写 `0`** | `0 °C` 是合法读数；曲线靠"`null` vs 有值"决定是否放弃控制权 |
| 3 | `set` 的 `force = true` 必须产生一次**真实**寄存器写 | 部分 Super I/O / EC 会忽略"与缓存相同"的写入；实现方式是先顶一个不同的值（`percent ± 1`）再写目标值 |
| 4 | `restore` 是 `Control.SetDefault()`，**不是**写 `0%` | 写 0% 是"停转"，交还控制权是"BIOS/显卡固件接管"，是两件事 |
| 5 | 写未知 id → `unknownSensor`；写只读传感器 → `unsupported`；`percent` 越界 → `invalidRequest` | 客户端按 `errorKind` 分类处理，不靠解析文案 |
| 6 | 退出时把全部控制权交还固件 | 否则风扇会锁死在我们最后写入的值上 |
| 7 | 同一个管道名只允许一个实例（命名互斥体） | 两个 sidecar 会抢着写同一批寄存器 |
| 8 | 协议版本不匹配时在 `hello` 阶段就报错，不要"尽力而为" | 版本错配下继续控制风扇比拒绝服务危险得多 |

### 与 Rust 侧的字段对应

| Rust（`limefan-ipc`） | C# | 备注 |
|---|---|---|
| `Request`（tagged enum） | `Request`（扁平 DTO） | Rust 用 `#[serde(tag = "op")]`，序列化结果与扁平 DTO 一致 |
| `Response` | `Response` | 字段名 camelCase |
| `ErrorKind` | `ErrorKinds` 常量 | 字符串必须字面一致 |
| `SensorDto` | `SensorDto` | |
| `SnapshotPayload` | `Response.Temps/Rpms/Duties` | 在 Rust 侧由 `Response::payload()` 组装 |

## 手动验证

```bash
# 终端 1
lhm-sidecar.exe --pipe limefan-lhm

# 终端 2
limefan --sidecar-pipe limefan-lhm hardware list
limefan --sidecar-pipe limefan-lhm hardware doctor      # 我的配置在这台机器上能用吗？
limefan --sidecar-pipe limefan-lhm hardware snapshot
limefan --sidecar-pipe limefan-lhm hardware set /lpc/nct6687d/control/0 60 --yes
```

没有 Windows 机器也能验证整套链路：用假的 sidecar（同样的协议，内存里的硬件模型）。

```bash
cargo run -p limefan-ipc --example fake-sidecar -- --pipe limefan-lhm
limefan --sidecar-pipe limefan-lhm hardware doctor
limefan sim --backend lhm --ticks 10          # 空跑，不写寄存器
```

## 参数

| 参数 | 默认 | 说明 |
|---|---|---|
| `--pipe NAME` | `limefan-lhm` | 管道名 |
| `--storage` | 关闭 | 同时枚举硬盘 SMART（慢，且部分平台会唤醒停转的盘） |
| `--help` | | 用法 |

CPU / GPU / 内存 / 主板 / 控制器默认全部开启；PSU 与电池默认关闭（很少用到，
而且会增加启动时间）。

## 已知限制

* 只枚举 `Temperature` / `Fan` / `Control` 三类传感器，其它类型（电压、功耗、
  时钟、负载…）会被 LHM 读到但不转发 —— 转发它们要改协议，而我们目前用不上。
* 没有做"传感器 id 变化"的自动重连通知：LHM 增删硬件后，下一次 `list`（客户端重连时）
  才会看到新清单。客户端通过 `take_inventory_change()` 感知这件事。
* Windows 命名管道的 `Read` 没有超时参数，所以如果客户端挂着不断开、也不发请求，
  sidecar 会一直阻塞在那条连接上。**这不是假设**：我们的客户端在调用超时之后重连时
  就会留下这样一条连接（它那边的读线程还阻塞在 read 上，句柄没关）。
  所以 sidecar **允许 4 个管道实例**、每条连接一个任务 —— 一条僵尸连接占住自己那一个，
  新连接照常建立。反过来说，如果只给 1 个实例，表现就是"客户端重启之后再也连不上"。
* 也正因为如此，sidecar **不会**去打断旧连接：`ReadFile` 在阻塞状态下没法从外部
  安全地取消（`CloseHandle` 与挂起的同步 I/O 是未定义行为）。多实例是这里唯一
  简单且正确的做法。
