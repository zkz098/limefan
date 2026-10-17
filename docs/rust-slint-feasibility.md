# 基于 Rust + Slint 实现 FanControl 类软件的可行性报告

| 项目 | 内容 |
|---|---|
| 目标 | 复刻/超越 [Fan Control (Rem0o)](https://getfancontrol.com/) 的 Windows 风扇控制软件，技术栈 **Rust + Slint** |
| 对标基线 | Fan Control V283 (.NET 10)，实现细节见 [`fancontrol-internals.md`](./fancontrol-internals.md) |
| 评估日期 | 2026-10 |
| 结论 | **可行**。UI 层风险低；**硬件访问层是唯一真正的主风险**，且有已落地的可行路径。推荐"双轨"策略：先用 .NET sidecar 快速交付可用产品，再逐步替换为纯 Rust PawnIO 实现 |

---

## 0. 结论速览（TL;DR）

1. **可行性：高。** 硬件层、控制层、UI 层在 Rust 生态里都有对应方案，且已有先例项目
   （`Leyukaka/fancontrol-rs`，Apache-2.0，2026-07 起，已用 PawnIO + LpcIO 打通 NCT668x 的 PWM 读写）。
2. **最大的风险不是 Rust，而是驱动与芯片覆盖率。**
   WinRing0 已被 Defender 拉黑，只能用 **PawnIO**（签名驱动、字节码模块、GPL-2.0 + IOCTL 例外，
   客户端可闭源）。PawnIO 提供 `LpcIO` / `LpcACPIEC` / `IsaBridgeEC` / `Smbus*` 模块，
   通道没问题；**缺的是各 SuperIO 芯片的寄存器知识**（LibreHardwareMonitor 有 ~20 个芯片实现，
   累积了十年；Rust 侧目前只有 NCT668x）。
3. **Slint 完全够用，但有一个明确的坑**：Slint 的 `Path` 元素**不支持 `for`-`in` 展开**
   （[slint#754](https://github.com/slint-ui/slint/issues/754)，2021-12 提出，至今 open）。
   曲线编辑器和实时温度折线图需要走
   (a) 把 SVG path 字符串从 Rust 计算后绑定到 `commands`，或
   (b) 用 `SharedPixelBuffer` 渲染成 `slint::Image`（官方 `examples/plotter` 就是这么做的）。
   两者都要先用 1~2 天做 spike 验证。**(a) 若可用则体验最好。**
4. **Slint 许可对"闭源桌面软件"免费**：Royalty-free 许可覆盖 desktop/mobile/web，
   唯一义务是在"关于"对话框放 `AboutSlint` 组件，或在下载页放 Slint 徽章。
   仅 Embedded 场景需要商业许可或 GPLv3。
5. **架构上有一个比 FanControl 更好的机会**：FanControl 的 UI 进程本身就是管理员权限；
   我们应该把**特权硬件层做成 Windows 服务，UI 进程非提权**，用带 ACL 的命名管道通信。
   这同时解决了安全、单实例、无人登录也要控风扇三个问题。
6. **工作量（1 名熟悉 Rust + Win32 的工程师，Windows only，MVP）**
   * 路线 B（.NET sidecar 复用 LHM）：**约 8~12 人周**可出可用 beta。
   * 路线 A（纯 Rust 自研硬件层，NCT67xx + IT87xx + 校准）：**约 18~26 人周**。
   * 本文推荐 **C = 先 B 后 A**，用 B 抢时间、把 A 当成持续演进的投资。

---

## 1. 功能对标：需要实现什么

从 FanControl 反编译结果提炼出的**必须能力**（详见 [`fancontrol-internals.md`](./fancontrol-internals.md)）：

| # | 能力 | 难度（Rust） | 备注 |
|---|---|---|---|
| 1 | SuperIO/EC 寄存器读写（PWM 写、tacho 读） | ★★★★★ | 主风险，见 §2.1 |
| 2 | 温度源聚合（CPU/GPU/主板/硬盘/内存） | ★★★☆☆ | CPU 与主板是核心 |
| 3 | 1 Hz 控制环（曲线 → 控制 → 写 PWM） | ★★☆☆☆ | 逻辑简单，语义细节多 |
| 4 | 7 种曲线 + 混合（Max/Min/Avg/Sum/Sub） | ★★☆☆☆ | 纯函数 |
| 5 | 迟滞 / 响应时间 / 步进 / Start% / Stop% / Offset / Minimum% | ★★☆☆☆ | 语义必须逐字对齐，见 §2.3 |
| 6 | 自定义传感器（Mix / TimeAverage / Offset / File） | ★☆☆☆☆ | |
| 7 | 风扇校准（自动扫描 RPM↔% 曲线 + 避让区） | ★★★★☆ | 自动校准是持久战 |
| 8 | RPM 模式曲线（查表，非闭环） | ★★☆☆☆ | 依赖 7 |
| 9 | 外部篡改检测 + ForceApply + `?` 指示 | ★★☆☆☆ | 生态兼容性关键 |
| 10 | 配置/Profile/迁移 | ★★☆☆☆ | 长期成本在 legacy 迁移 |
| 11 | 引导式初始设置（自动配对 + 校准） | ★★★☆☆ | 决定新用户留存 |
| 12 | 插件系统 | ★★★☆☆ | Rust ABI 需要设计，见 §4.5 |
| 13 | 托盘 / 开机自启 / 单实例 / 提权 / 自动更新 | ★★☆☆☆ | 都是"有 crate"的活 |
| 14 | 服务模式（无人登录也能控） | ★★★☆☆ | 也能变成我们的优势 |
| 15 | 曲线编辑器 / 实时温度图 / 卡片拖拽 | ★★★☆☆ | Slint 的坑集中在这里 |

**不需要**的（FanControl 有但我们可放弃或延后）：主题色自定义、Emoji 图标、
多 profile 快捷键、GPU 超频联动、Storage SMART 细节、i18n 全覆盖。

---

## 2. Rust 侧可行性（硬件 + 控制）

### 2.1 内核态硬件访问 —— 唯一的主风险，但已解题

#### 现状与约束

| 事项 | 结论 |
|---|---|
| WinRing0 | **不可用**。CVE-2020-14979（NULL DACL），2025 起 Defender 标记为 `VulnerableDriver:WinNT/Winring0`。FanControl V238 起已弃用 |
| 自研内核驱动 | **不建议**。需要 EV 签名 + Microsoft attestation，个人/小团队成本极高 |
| **PawnIO** | **唯一现实选择**。签名驱动 + 校验过的字节码模块 + `pawnio_execute(ioctl, in, out)` 接口 |
| PawnIO 许可 | 本体 GPL-2.0，但带 **IOCTL 接口例外（interface exception）**，闭源客户端合法 |
| PawnIO 模块 | `LpcIO`（端口 I/O + Super I/O 配置空间）、`LpcACPIEC`（ACPI EC）、`IsaBridgeEC`、`IntelMSR`、`AMD*`、`RyzenSMU`、`SmbusI801`、`SmbusNCT6793`、`IntelPCHThermal` 等 |
| 并发约定 | 必须抢 `Global\Access_ISABUS.HTP.Method` 互斥体（与 HWiNFO/LHM 共存），FanControl 也是反射调 `Mutexes.WaitIsaBus` |

#### Rust 客户端已验证可行

* `PawnIOLib.dll` 只有 6 个导出函数，用 `libloading` 动态加载即可（无需链接期依赖、无需 bindgen）：
  `pawnio_version / pawnio_open / pawnio_load / pawnio_execute / pawnio_close`。
* 已有三个独立的 Rust 先例：
  * `Leyukaka/fancontrol-rs` → `crates/fancontrol-pawnio/src/ffi.rs`（完整 FFI + `LpcIo` + `nct668.rs`），
    已经能读温度、写 PWM，并封装了 `setup_nuvoton_hwm_bars`、`ioctl_select_slot`、`find_bars` 等易错点。
  * `msr-driver-rs`（crates.io）→ PawnIO/WinRing0 双后端 + `install()/uninstall()` 服务部署。
  * `cpu-temp`（crates.io）→ `PawnIo::load_module(IntelMSR.bin)` + `execute("ioctl_read_msr", ...)`。
* **结论：FFI 与驱动交互本身约 1~2 人周，不是风险。**

#### 真正的风险：芯片寄存器表（SuperIO 家族）

风扇控制需要每个芯片的：进入/退出配置模式键序列、LDN、HWM base、PWM 输出寄存器、
PWM 模式寄存器（手动/自动位）、tacho 寄存器与分频、bank 切换方式。

| 芯片家族 | 主板占比 | Rust 现状 | 工作量估算 |
|---|---|---|---|
| Nuvoton NCT6775/6776/6779/6791/6798/6687D | 主流（华硕/微星/华擎/技嘉部分） | fancontrol-rs 已做 NCT668x | 4~6 人周做出稳定版；再 2 人周扩展到 677x/679x |
| ITE IT8620/IT8688/IT8689/IT8792 | 技嘉、部分华硕 | 无 | 3~5 人周 + 需要真机 |
| Winbond W83627/NCT5104 等老芯片 | 老平台 | 无 | 低优先级 |
| ASUS Embedded Controller（EC）路径 | 部分华硕（EC 而非 SuperIO 暴露 PWM） | 无 | 4~6 人周，且必须真机调试 |

**缓解方案（关键决策）：**

> **路线 B：.NET sidecar** —— 把 `LibreHardwareMonitorLib.dll` 用 .NET AOT 编译成一个
> 小 exe（或 `lhm-sys` 风格的 native 库），Rust 进程通过命名管道拿「传感器快照 + 下发 PWM」。
> 已有成熟开源实现可直接借用这个模式：
> * `jacobtread/lhm-service`（`lhm-sys` / `lhm-server` / `lhm-client`，named pipe + MsgPack，
>   服务化后 UI 无需提权）
> * `zhao-wuyan/xhMonitor`（`lhm-bridge` = .NET 8 + LHM，Rust service 消费）
> * `LibreHardwareMonitor` 官方无 C API，但 .NET AOT + `[UnmanagedCallersOnly]` 做 native 导出是标准做法。
>
> **代价**：产物体积 +~10 MB（AOT，无运行时依赖，用户无需装 .NET）；一次跨语言调用开销
> （但 1 Hz 频率下完全无感）；**芯片覆盖率立刻等于 LHM**。
> **收益**：把 §2.1 的 ★★★★★ 风险直接降到 ★☆☆☆☆。
>
> 许可提示：LibreHardwareMonitor 是 **MPL-2.0**，动态链接/独立进程调用无传染性问题；
> 若修改其源码需要把修改的部分开源。

**推荐执行方式（路线 C）：** 首发用 B 抢时间；同时按"覆盖率从高到低"逐个芯片把 A 做出来，
每完成一个芯片就切一路流量（backend provider 抽象，运行时可选）。最终 A 覆盖主流主板，
B 作为兜底（同时还能白拿 LHM 的硬盘 SMART / 内存 SPD 等).

### 2.2 GPU 风扇控制

| 厂商 | Rust 方案 | 成熟度 | 备注 |
|---|---|---|---|
| NVIDIA | `nvapi-hi` / `nvapi-sys`（NVAPI FFI）、`nvml-wrapper`（NVML） | 中 | NVAPI 是 FanControl 用的路子；NVML 在消费卡上写风扇常被拒 |
| NVIDIA（退化） | 子进程调 `nvidia-smi`（只读温度） | 高 | 仅作温度来源兜底 |
| AMD | `adlx` crate（`0.0.0-alpha.1`） | **低** | 需要自己包一层；ADLX 会把 Adrenalin 超频重置，必须每次下发后提示用户 |
| Intel iGPU/dGPU | 基本无 | 很低 | 先不做 |

**结论**：GPU 控制放到 Phase 3，先只做"GPU 温度作为曲线输入"（这是用户最需要的一半）。
GPU 0-RPM 逻辑务必照抄 FanControl 的 `NvidiaLHMControlSensor`：**想停转就交还控制权（`SetDefault`），
而不是写 0%**。

### 2.3 控制环：把语义逐字对齐

FanControl 的控制语义有几个反直觉点，必须原样实现，否则用户迁移过来会觉得"不对劲"：

1. `ResponseTime` 是 **tick 计数器**，不是秒。整个应用 1 Hz，所以 `ResponseTime=5` 就是 5 秒。
   → 我们也要固定 1 Hz 做曲线/控制求值（这几乎是"行业约定"）。
2. `Hysteresis` 内部是「上一次被接受的温度」，死区内返回 false，**输出原地保持**。
3. `Start%` 是**起动脉冲**（前 5 tick 输出 Start%，之后回落；若配对转速仍为 0 则每 tick +3% 硬爬）。
4. `Stop%` 只在 `Start% != 0` 时生效；`Start% == Stop%` 时阈值退化为 `Start%-1`。
5. 曲线返回 `None`（传感器掉线）时，控制**不激活**，把控制权交还 BIOS —— 这是故障安全设计。
6. GPU 的 0% 要 `SetDefault()` 而不是 `Set(0)`。

> **一个需要拍板的分歧点**：`fancontrol-rs` 选择了另一条故障安全策略 —— 曲线拿不到温度时
> 保持上次占空比，连续 3 次失败后才强制 `100%`（`FAILSAFE_DUTY = 100`）。
> FanControl 则是「不激活 → 交还 BIOS」。前者更保守（一定不会过热），后者更尊重硬件缺省行为
> （不会突然拉满噪音）。建议**做成配置项**，默认沿用 FanControl 语义（便于配置迁移），
> 并把「100% 兜底」作为可选的安全模式。

Rust 侧建议的骨架（与 FanControl 一一对应）：

```rust
// limefan-core/src/tick.rs
/// FanControl 语义：Value 是"需要连续触发多少次"，不是时间。
pub struct Ticker { value: u32, count: u32, auto_reset: bool }
impl Ticker {
    pub fn tick(&mut self) -> bool {
        self.count += 1;
        let fired = self.count >= self.value;
        if fired && self.auto_reset { self.count = 0; }
        fired
    }
    pub fn reset(&mut self) { self.count = 0; }
}

// limefan-core/src/hysteresis.rs
pub struct Hysteresis {
    up: Ticker, down: Ticker,
    prev: Option<f32>,
    up_c: f32, down_c: f32, ignore_at_limits: bool,
}
impl Hysteresis {
    /// false = 允许更新输出；true = 保持上一次输出，UI 不抖动
    pub fn allow(&mut self, cur: f32, outside_limits: bool) -> bool {
        let Some(prev) = self.prev else { self.prev = Some(cur); return true };
        let (mut u, mut d) = (false, false);
        if outside_limits && self.ignore_at_limits {
            u = self.up.tick(); d = self.down.tick();
        } else if cur - prev >= self.up_c {
            u = self.up.tick();   self.down.reset();
        } else if prev - cur >= self.down_c {
            d = self.down.tick(); self.up.reset();
        } else {
            self.up.reset(); self.down.reset();
        }
        if u || d { self.prev = Some(cur); true } else { false }
    }
}
```

```rust
// limefan-core/src/control.rs —— 输出级（FanControl `Control.Update()` 的 Rust 版）
pub fn step(&mut self, curve_out: Option<f32>, hw_reported: Option<f32>, paired_rpm: Option<f32>) {
    // 0) 未激活 ⇒ 完全不碰硬件（曲线 None / Enable=false / RPM 模式无校准）
    let Some(raw) = curve_out else { if self.activated { self.reset(); } return };
    if !self.activated { self.activated = true; }

    // 1) 外部篡改检测
    self.external_override =
        self.cmd_check.stuck(hw_reported, self.prev)          // 阈值 1%，10 ticks
        || self.cal_check.discrepant(self.calibration, paired_rpm, hw_reported); // 25% FS，7 ticks
    if self.cfg.force_apply && self.external_override {
        self.prev = None;                                     // 重置积分器
        if let Some(v) = hw_reported { self.hw.set(v); } else { self.hw.restore_default(); }
    }

    // 2) 曲线 + Offset，再夹到 [minimum, 100]
    let mut target = (raw + self.cfg.offset).clamp(self.cfg.minimum_percent, 100.0);

    // 3) 校准避让区（RPM 模式下的共振带）
    if let Some(cal) = &self.calibration {
        let before = target;
        target = cal.avoided_command(target, self.prev).clamp(self.cfg.minimum_percent, 100.0);
        self.in_avoid = (target - before).abs() >= 1.0;
    }

    // 4) 首次以上一次硬件读数为起点，避免从 0 猛冲
    let prev = self.prev.unwrap_or_else(|| hw_reported.unwrap_or(target));

    // 5) 步进限幅 + 启停逻辑
    let next = self.get_updated_command(target, prev, paired_rpm);
    self.prev = Some(next);
    self.hw.set(next);                                        // 每 tick 无条件重写
}
```

其余（7 种曲线、4 种自定义传感器、校准查表、配置迁移）都是**纯逻辑 + 单元测试**，
没有技术不确定性；FanControl 的默认值直接作为我们的兼容默认值即可。

**可以做得比 FanControl 更好的两点：**

* **写入看门狗**：FanControl 每秒只写一次，中间任何程序都可能接管（这正是 `?` 的成因）。
  我们可以在 1 Hz 求值之外，加一个 250 ms 的"仅重写上次值"的轻量看门狗
  （需注意：某些 EC/Nuvoton 芯片对高频 PWM 写敏感，须做成可开关并实测）。
* **提权隔离**：见 §0.5 / §4.1。

### 2.4 传感器来源

| 来源 | 方案 | 成熟度 |
|---|---|---|
| CPU 温度（Intel DTS / AMD Tctl） | PawnIO `IntelMSR` / `RyzenSMU`（`cpu-temp` 已有参考）或 ACPI thermal zone | 中 |
| 主板温度/风扇转速 | PawnIO `LpcIO` + SuperIO 寄存器表（路线 A）/ LHM（路线 B） | 取决于 §2.1 |
| 硬盘温度 | Windows Storage API（`IOCTL_STORAGE_QUERY_PROPERTY` + `SMART_RCV_DRIVE_DATA`）或 `smartctl` 子进程 | 中 |
| 内存 SPD 温度 | PawnIO `SmbusI801` / `SmbusNCT6793`（复杂，可延后） | 低 |
| GPU 温度 | §2.2 | 中 |
| 第三方/自定义 | 插件（§4.5）、`FileSensor`（读文件里的摄氏温度） | 高 |

### 2.5 Rust 生态成熟度小结

| 需求 | crate | 成熟度 | 风险 |
|---|---|---|---|
| PawnIO 客户端 | `libloading` 自行封装（~200 行） | 高 | 低 |
| 提权启动 | `windows` crate（`ShellExecuteW` w/ `runas`）或计划任务 | 高 | 低 |
| Windows 服务 | `windows-service` (0.8) | 高 | 低 |
| 命名管道 IPC | `interprocess` (2.4) | 高 | 低 |
| 进程监听（切 profile） | `wmi` (0.18) | 中 | 低 |
| 单实例 | `windows` crate 命名互斥体 | 高 | 低 |
| 配置 | `serde` + `serde_json` / `toml` | 高 | 低 |
| 自动更新 | `self_update` 或自研 | 中 | 低 |
| NVAPI | `nvapi-hi` / `nvapi-sys` | 中 | 中 |
| ADLX | `adlx` (alpha) | **低** | 中高 |
| 日志 | `tracing` + `tracing-appender`（滚动文件） | 高 | 低 |

---

## 3. Slint 侧可行性

### 3.1 版本与桌面能力现状

* 当前 **Slint 1.18.1**（2026-09-21），MSRV ~1.92，更新节奏稳定（约每 2 个月一个 minor）。
* **1.17（2026-06）是桌面元年**：新增 **系统托盘 `SystemTrayIcon`**、**工具提示**、
  单窗口拖放、菜单栏/上下文菜单（1.10 起）、模型行双向绑定、内阴影/阴影扩展。
  `system-tray` 现在已是 `slint` crate 的**默认 feature**。
* 渲染后端：`femtovg`（OpenGL，默认）/ `skia`（Direct3D/Vulkan，体积大）/ `software`。
  Windows 桌面用默认 femtovg 即可。
* 许可：GPLv3 / Royalty-free（闭源桌面免费，需展示 `AboutSlint` 或徽章）/ 商业（Embedded）。

### 3.2 逐项 UI 能力评估

| UI 需求 | Slint 方案 | 结论 |
|---|---|---|
| 风扇卡片列表（名称/曲线/转速/温度/滑块） | `ListView` + `for`-`in` + `ModelRc<VecModel<T>>` | ✅ 低风险 |
| 数值输入 / 滑块 / 下拉 / 开关 / 折叠面板 | `std-widgets`（`SpinBox`/`Slider`/`ComboBox`/`Switch`/`Expander`…） | ✅ 低风险 |
| 卡片拖拽排序 | 1.17 的 DnD 是**跨元素数据拖放**，列表内部重排仍需自研（`TouchArea` + `moved` + `y` 动画）或先用「上移/下移按钮」 | ⚠️ 中风险，有低成本替代 |
| **曲线编辑器**（拖点、加点、删点、网格、坐标轴） | **无内建图表控件**；`Path` **不支持 `for`-in**（#754 open） | ⚠️ **最高风险**，见 §3.3 |
| 实时温度折线图（滚动窗口） | 同 §3.3 | ⚠️ 中风险 |
| 托盘图标 + 右键菜单 | `SystemTrayIcon` + `Menu`/`MenuItem`（1.17+） | ✅ 低风险 |
| 工具提示 | 内建 `Tooltip`（1.17+） | ✅ 低风险 |
| 深/浅色 & 主题色 | 内建 `Palette`；Slint 仓库内有 Material 风格组件库 `ui-libraries/material` 可参考/复用 | ✅ 低风险 |
| 多语言 | `gettext` feature 或「Rust 侧填一个 `Strings` global」 | ✅ 低风险 |
| 减少动效 / 动画 | 内建 `animate` / `states` | ✅ 低风险 |
| 高 DPI / 多显示器 | winit 后端 | ✅ 低风险 |
| 无障碍 | 1.10 起持续改进（`AccessibleRole`、ListView/TabWidget 改进） | ✅ 可接受 |
| 1 Hz 刷新性能 | 控件数量在百级，1 Hz 更新 | ✅ 无压力（内存 ~60–100 MB，exe ~10–20 MB） |

### 3.3 关键风险：自定义图表（曲线编辑器 + 实时图）

Slint 的 `Path` 元素**不能用 `for` 循环生成 `LineTo`**，这是 2021 年就提的
[issue #754](https://github.com/slint-ui/slint/issues/754)，至今 open（2026-01 仍有更新）。
三条可行路线，**必须先做 spike 验证 (a)**：

**(a) SVG path 字符串 + 属性绑定（首选，矢量、清晰、便宜）**

```slint
// ui/curve-editor.slint
export component CurveEditor inherits Rectangle {
    in property <string> curve-path;      // ← 由 Rust 计算
    in property <string> grid-path;
    in property <[Point]> handles;        // ← for-in 在普通元素列表里是可用的

    Path { commands: grid-path;  stroke: #80808040; stroke-width: 1px; }
    Path { commands: curve-path; stroke: var(--accent); stroke-width: 2px; }

    for p[i] in handles : Rectangle {     // 控制点手柄：普通元素，for-in 合法
        width: 10px; height: 10px; border-radius: 5px;
        x: p.x - 5px; y: p.y - 5px;
        background: touch.has-hover ? white : var(--accent);
        touch := TouchArea {
            moved => { root.point-moved(i, self.mouse-x, self.mouse-y); }
        }
    }
}
```

Rust 侧每帧（用户拖动时 ~60 Hz，实时图 1 Hz）生成 `"M x0 y0 L x1 y1 L x2 y2 ..."`。
一条 60 点的折线就是 ~700 字节的字符串；性能毫无问题。
**注意**：Slint 里 `commands` 只能作为「绑定」使用，不能命令式赋值，
所以必须像上面那样绑定到一个 `in property <string>`，再由 Rust 设值 —— 这一点必须在 spike 中确认。

**(b) Rust 渲染成 `slint::Image`（100% 确定可行）**
官方 `examples/plotter` 的做法：`SharedPixelBuffer` + `plotters`/`tiny-skia` 画好，
`slint::Image::from_rgb8(buf)` 交给 UI。缺点：位图、高 DPI 下需要按 `scale_factor` 重绘、
拖拽时的重绘开销比 (a) 大。**保底方案。**

**(c) 用 `Rectangle`/`Line` 拼**
`for`-in 生成几百个 1px `Rectangle` 当折线段。可行但丑且不可平滑缩放。**仅作 demo 兜底。**

**建议**：曲线编辑器用 (a)，实时温度图也用 (a)（滚动窗口 60~120 点）；
若 (a) 的 spike 失败则全部退到 (b)。工作量：曲线编辑器 **5~8 人日**，实时图 **2~3 人日**。

### 3.4 与其它 Rust UI 方案的对比（为什么选 Slint）

| 方案 | 优势 | 劣势 | 结论 |
|---|---|---|---|
| **Slint** | 声明式、Rust 一等公民、`.slint` 热预览 + LSP、体积小、托盘/菜单/工具提示/拖放齐备、桌面闭源免费 | 图表要自研；生态比 Qt/Electron 小；`Path` 迭代受限 | ✅ **选它** |
| `egui` | 上手最快、绘图自由（`Shape::line`）、已有先例（fancontrol-rs） | 立即模式、视觉粗糙、无原生托盘/菜单、要求重建"看起来像 Windows 应用"的观感困难 | 备选 |
| Tauri（Rust + WebView） | UI 自由度高（ECharts/Chart.js 现成） | 需 WebView2 运行时、内存 150 MB+、IPC 序列化开销、Rust↔JS 双栈维护 | 不推荐 |
| Qt (C++/Rust binding) | 图表/QtCharts 现成、成熟 | 许可（LGPL/商业）、部署复杂、Rust 绑定维护一般 | 不推荐 |
| WinUI/WPF (C#) | 原生观感最好 | 那就不是 Rust 项目了 | — |

### 3.5 Slint 许可结论

**选 Royalty-free License**（`LicenseRef-Slint-Royalty-free-2.0`）：

* 适用：desktop/mobile/web，闭源可，无营收/人数上限。
* 义务：二选一 —— ①在"关于"对话框放 `AboutSlint` 组件；②在下载页放 Slint 徽章。
* 限制：不得单独分发 Slint；不得用于 Embedded；不得移除许可声明。
* 若本项目走 GPLv3 开源，则直接用 GPLv3 分支即可。

---

## 4. 推荐架构

### 4.1 进程 / 线程模型

```
┌─ limefan-service.exe（Windows 服务，SYSTEM/LocalSystem，开机自启）──────────┐
│  hardware thread ── 1 Hz 采样 + 曲线求值 + 写 PWM                          │
│  （无 UI 依赖，无 Slint，可在无人登录的会话 0 运行）                        │
│  IPC server: \\.\pipe\limefan-ctl   (ACL: Interactive Users 可读写)        │
└──────────────────────────────┬─────────────────────────────────────────────┘
                               │ protobuf / bincode 帧：Snapshot{temps,rpms,duties}
                               │                          + Command{set_curve, set_manual, ...}
┌──────────────────────────────▼─────────────────────────────────────────────┐
│ limefan-ui.exe（Slint，**非提权**，可普通用户运行）                          │
│  Slint event loop (主线程)  ←→  后台线程：IPC client + 1 Hz UI 数据刷新       │
│  托盘常驻；窗口隐藏时 UI 进程可退出，服务继续工作                            │
└────────────────────────────────────────────────────────────────────────────┘
```

**为什么比 FanControl 更好：**
FanControl 的主 UI **必须**以管理员运行（它直接开 PawnIO），这既是安全隐患也是差体验
（UAC 每次弹窗、拖放/输入法在提权窗口下受限、Explorer 拖拽进提权窗口会失败）。
拆成「特权服务 + 非提权 UI」后：安装时一次 UAC 即可；UI 可以随便重启；
服务在锁屏/无人登录时照常控风扇；配置改动通过 IPC 下发。

**实现要点**
* 安装期：`install` 子命令注册服务（`windows-service` crate）+ 建计划任务/服务；
* 服务端与 UI 之间用 `Global\LimeFan.Engine` 命名互斥体保证"同一时刻只有一个引擎在写硬件"；
* 服务端持有 PawnIO 会话；ISA 总线互斥体（`Global\Access_ISABUS.HTP.Method`）在服务内串行化；
* UI 与服务版本不一致时走协议版本协商（和 FanControl 的 `Takeover` 一样）。

### 4.2 Cargo workspace 划分

```
limefan/
├─ crates/
│  ├─ limefan-core/        # 领域层：曲线、控制、校准、配置、单位；no_std-ish，可单测
│  │                       #   curve.rs control.rs calibration.rs tick.rs hysteresis.rs config.rs
│  ├─ limefan-hw/          # trait 定义（Backend, TempSource, FanControl, RpmSensor）
│  ├─ limefan-hw-pawnio/   # 路线 A：PawnIO FFI + LpcIO/EC + 各芯片驱动
│  ├─ limefan-hw-lhm/      # 路线 B：.NET sidecar 客户端（命名管道 + MsgPack/bincode）
│  ├─ limefan-hw-nvapi/    # NVIDIA（nvapi-hi）
│  ├─ limefan-hw-adlx/     # AMD（adlx）
│  ├─ limefan-sensors/     # 硬盘 SMART、WMI/ACPI、FileSensor
│  ├─ limefan-plugin-api/  # 插件 trait（稳定 ABI）
│  ├─ limefan-engine/      # 引擎：1 Hz 时钟、repositories、状态机、IPC server 侧逻辑
│  ├─ limefan-service/     # windows-service 宿主
│  ├─ limefan-ui/          # Slint UI（.slint + view-models）
│  └─ limefan-cli/         # sample / watch / test-duty / list-sensors（调试 & 脚本化，先做这个！）
└─ ui/                     # .slint 文件
```

> **强烈建议先写 `limefan-cli`**：`list-sensors` / `list-controls` / `read-temp` /
> `set-duty 60`。它是硬件层唯一的调试入口，也是 CI 里可以跑的东西（用 mock backend）。
> fancontrol-rs 就是这么做的，极大降低硬件调试成本。

### 4.3 控制环（1 Hz）

```
tick N:
  1. backend.refresh()            // 读温度/RPM（可选：分频，硬盘 60s、主板 1s）
  2. for curve in curves { curve.update() }        // 纯函数 + 迟滞状态
  3. for control in controls { control.step() }    // 见 §2.3，写 PWM
  4. for cs in custom_sensors { cs.update() }      // 注意：滞后一拍（与 FanControl 一致）
  5. publish snapshot → IPC / UI
```

* 抢锁超时 200 ms；抢不到本 tick 跳过（与 FanControl 一致，避免卡死）。
* 后端连续失败 5 次 → 摘除该后端 + UI 提示（与 FanControl 一致）。
* 休眠恢复 / 会话切换后延迟 5~10 s 重建传感器（与 FanControl 一致）。
* 所有"刷新/重建"操作要暂停时钟（`Clock::hold()`），避免写到一半的脏状态。

### 4.4 配置：直接兼容 FanControl 的 JSON

这是个**产品级差异点**：实现同一份 schema，就能让 FanControl 用户**一键导入**现有配置
（曲线、参数、配对关系）。

* 结构见 [`fancontrol-internals.md` §8](./fancontrol-internals.md#8-配置与持久化)。
* 用 `serde` + `#[serde(rename_all = "PascalCase")]` + 自定义 `Deserialize` 处理
  `Points: ["20,0","80,100"]` 这种字符串元组、以及 `InterfaceDeserializationMap` 式的
  legacy 多态（用 `#[serde(untagged)]` 或自定义 visitor）。
* 迁移：`__VERSION__` → 写好 10 个左右的 `migrate_xxx` 函数（FanControl 的这些迁移
  `SplitMain_256`、`MigrateCalibrationPointsAvoidFlag_267` 已经告诉我们哪些字段被改过）。
* 同时提供我们自己的 `limefan.toml`（人可读）作为主格式，FanControl JSON 作为导入/导出格式。

### 4.5 插件系统

Rust 没有稳定 ABI，三条路：

| 方案 | 优点 | 缺点 | 建议 |
|---|---|---|---|
| `libloading` + `#[repr(C)]` vtable + 版本号 | 简单、快 | ABI 脆弱，插件必须与主机同 rustc 版本编译；**unsafe 边界** | 用作**内置**扩展点 |
| cdylib + 稳定 C ABI（手写） | 稳定 | 手写 FFI 样板多 | 可用于第三方 |
| **WASI/WASM 沙箱**（`wasmtime`）+ JSON/WIT 接口 | 跨语言、崩溃隔离、无 ABI 问题、可签名 | 沙箱无法直接访问硬件（对"自定义传感器/算法插件"够用） | ✅ **推荐做主插件系统** |

**折中方案（推荐）**：
* 内置扩展点（Backend / Sensor / Curve / Transform）用 Rust trait + 静态注册，编译进主程序；
* 第三方插件用 WASM：`fn update() -> Vec<SensorSample>`、`transform(input) -> output`，
  通过 `wasmtime` 跑在独立线程，超时/panic 不影响主进程。
* 这比 FanControl 的"拖 dll 进 Plugins 目录"更安全，也是可以宣传的卖点。

### 4.6 安全 / 用户体验 / 分发

| 事项 | 做法 |
|---|---|
| 提权 | 安装时一次 UAC。**绝不**让 UI 常驻提权 |
| AV 误报 | Rust 未签名 exe + 驱动 IOCTL 极易被启发式标记。**预算 EV 代码签名证书**（FanControl 为此反复申诉） |
| PawnIO 部署 | 检测 `HKLM\SOFTWARE\PawnIO` / 服务是否存在；不存在则引导用户安装（可内嵌官方 `PawnIO_setup.exe`，注意其自身许可） |
| 卸载/退出 | 必须 `SetDefault()` 把控制权交还 BIOS（FanControl 的 `Reset()`），并停服务 |
| 日志 | `tracing` 滚动文件 + "关于"页一键打开日志目录（用户求助成本最低的投入） |
| 硬件报告 | 抄 LHM 的 `GetReport()` 思路：导出完整芯片/传感器清单，便于收集兼容性反馈 |
| 崩溃 | `panic = "abort"` 只用于 UI；服务侧捕获 panic 并恢复默认控制权，避免风扇锁死在某个转速 |

---

## 5. 路线图与工作量估算

假设：1 名熟悉 Rust + Windows 系统编程的工程师；Windows x64 only；MVP = 主板风扇 + CPU/GPU 温度 + 7 种曲线 + 校准 + 托盘 + 服务化。

### 路线 B（.NET sidecar，推荐首发）—— 约 8~12 人周

| 阶段 | 内容 | 人周 |
|---|---|---|
| P0 | Spike：PawnIO 兜底验证 + Slint `Path` 图表验证 + LHM sidecar PoC | 1.5 |
| P1 | `limefan-core`（曲线/控制/迟滞/校准/rpm 查表/配置）+ 单测 + `limefan-cli`（mock backend） | 3 |
| P2 | `limefan-hw-lhm`（.NET AOT sidecar + 命名管道）+ `limefan-hw-nvapi`（温度） | 1.5 |
| P3 | `limefan-engine` + `limefan-service` + 单实例/接管 + 引导式设置（配对 + 自动校准） | 2 |
| P4 | `limefan-ui`：卡片、曲线编辑器、实时图、设置页、托盘、i18n | 3 |
| P5 | 打包（Inno/WiX）、签名、自动更新、FanControl 配置导入、文档 | 1.5 |

### 路线 A（纯 Rust 自研硬件层）—— 在 B 的基础上追加约 10~14 人周

| 内容 | 人周 |
|---|---|
| PawnIO FFI + `LpcIO`/`LpcACPIEC` + ISA 互斥 + 芯片探测框架 | 2 |
| Nuvoton NCT668x / NCT677x / NCT679x 温度+转速+PWM | 5 |
| ITE IT86xx/IT87xx | 4 |
| 华硕 EC 路径（可选） | 4+ |
| 内存 SPD / SMBus 温度（可选） | 2 |

### 里程碑

* **M1（P0 结束）**：能写死一个 PWM 值并读到转速 → **可行性 gate**。
* **M2（P2 结束）**：CLI 可用一条线性曲线控一个机箱风扇。可发内部 alpha。
* **M3（P3 结束）**：服务化 + 导入 FanControl 配置 + 自动校准 → 可发公开 beta。
* **M4（P4 结束）**：Slint UI 完整 → 1.0。

---

## 6. 必须做的 Spike 清单（拼可行性 gate）

| # | Spike | 验收标准 | 预算 |
|---|---|---|---|
| S1 | Slint 曲线编辑器：`Path.commands` 绑定到 `in property <string>`，由 Rust 生成 SVG path | 60 点折线随拖动实时重绘，≥50 FPS，无闪烁 | 1 天 |
| S2 | Slint 实时图：1 Hz 更新 + 60 点滚动窗 | 无内存增长，无重绘抖动；高 DPI 下清晰 | 0.5 天 |
| S3 | Slint `SystemTrayIcon` + 菜单 + 窗口隐藏/恢复 | Windows 11 托盘正常，右键菜单可用 | 0.5 天 |
| S4 | PawnIO：加载 `LpcIO` 模块，进 SuperIO 配置模式读到 chip ID（只读） | 在一台 Nuvoton 主板上打印出正确的 chip id + HWM base | 2 天 |
| S5 | PawnIO：写一次 PWM，用转速验证生效，然后 `SetDefault` 还原 | 三种状态（手动值 / 还原 / 归零）均可复现 | 2 天 |
| S6 | 与 HWiNFO 共存：抢 `Access_ISABUS.HTP.Method` | 两边同时运行 10 分钟，读数不跳变 | 1 天 |
| S7 | LHM sidecar：.NET AOT 单体导出 + 命名管道往返延迟 | 单次往返 < 5 ms，exe < 15 MB，无 .NET 运行时依赖 | 2 天 |
| S8 | 服务化：`windows-service` + 会话 0 里跑控制环 + 非提权 UI 通过管道读数据 | 锁屏/无人登录时 PWM 仍在被写 | 2 天 |
| S9 | panic 恢复：控制循环 panic 后 3 秒内把控制权交还 BIOS | 人为 panic 注入，风扇不停转 | 0.5 天 |

**S1 与 S4 是两个真正的 gate。** 通过则项目成立。

---

## 7. 风险矩阵

| 风险 | 概率 | 影响 | 缓解 |
|---|---|---|---|
| 芯片覆盖不足，用户主板不支持 | **高** | **高** | 路线 B 兜底；README 明列支持列表；提供"硬件报告"一键反馈 |
| Slint `Path` 方案不可用 | 中 | 中 | 退回 `slint::Image` + `SharedPixelBuffer`（官方 plotter 做法，确定可行） |
| 驱动/AV 误报导致用户无法安装 | **高** | 中 | EV 签名；复用已签名的 PawnIO 而不是自带驱动；开放源码提高信任度 |
| 提权架构比 FanControl 复杂，延迟增加 | 中 | 低 | IPC 只传快照 + 指令，1 Hz 下延迟可忽略 |
| AMD GPU 控制（`adlx` alpha）不可用 | 中 | 中 | 先只做 AMD 温度输入；GPU 控制标为实验性 |
| 自动校准在部分风扇/主板上不收敛 | 中 | 中 | 提供手动校准 UI（FanControl 也有）；校准失败时不阻断使用 |
| FanControl 配置 schema 迁移工作量被低估 | 中 | 低 | 只支持 V200+ 的 schema；旧版本提示用户先在 FanControl 里升级保存一次 |
| 1 Hz 之外的高频写入打乱某些 EC | 低 | 中 | 看门狗写入做成可开关 + 实测 |

---

## 8. 结论与建议

### 可行

* **UI 层（Slint）**：可行，风险集中在"没有内建图表"，有 3 条明确出路，其中 2 条已经过官方示例验证。
* **控制层（Rust）**：可行且**比 C# 更适合**——纯计算、可无 UI 单测、可 `no_std` 复用、
  崩溃不会影响 UI、容易做 WASM 插件沙箱。
* **硬件层**：可行。PawnIO 是唯一正解，Rust 客户端已被 3 个独立项目验证；
  真正的成本是各 SuperIO 芯片的寄存器表，而这一点可以先用 .NET sidecar 绕过。

### 建议的执行策略

1. **立刻做 S1、S4 两个 spike**（共 3 天）。S1 决定 UI 技术路线，S4 决定整个项目的成立与否。
2. **首发走路线 B**：`limefan-cli` → `limefan-core` → LHM sidecar → Slint UI。
   目标 **3 个月内出可用 beta**，此时硬件覆盖率等于 LibreHardwareMonitor。
3. **同时启动路线 A 的第一颗芯片（NCT668x/NCT677x）**，用 `Backend` trait 做运行时切换。
   不追求覆盖率，追求"证明纯 Rust 路径可行"，也顺便拿到"无 .NET 依赖"的发布物。
4. **三个可宣传的差异化点**：
   * 非提权 UI + 特权服务（更安全、更符合 Windows 习惯）；
   * 一键导入 FanControl 配置（迁移零成本）；
   * WASM 沙箱插件（比 dll 插件安全）。
5. **不要做的事**：自研内核驱动、追求一次性覆盖全部 SuperIO 芯片、为 GPU 控制（尤其 AMD）
   在首发版本投入过多、以及无签名发布。

### 一句话

> Rust + Slint 做 FanControl 类软件**技术可行、风险可控**。
> 唯一需要认真对待的是 **SuperIO 芯片覆盖**，而它已经有"用 LibreHardwareMonitor sidecar 先顶上"
> 这条成熟、可验证的退路。Slint 的短板（图表）是有界且已知的工程问题，不是架构问题。

---

## 附录 A：参考资料与证据

| 主题 | 来源 |
|---|---|
| FanControl 内部实现（本文基线） | 本文档同目录 [`fancontrol-internals.md`](./fancontrol-internals.md)，来自官方 `FanControl.zip` 的 IL 反编译（V283） |
| FanControl 官方文档（曲线/参数语义） | https://getfancontrol.com/docs/ |
| PawnIO 驱动 | https://github.com/namazso/PawnIO |
| PawnIO 模块（`LpcIO.p`、`LpcACPIEC.p`、`IntelMSR.p`、`RyzenSMU.p`、`Smbus*.p`） | https://github.com/namazso/PawnIO.Modules |
| LibreHardwareMonitor 迁移到 PawnIO | https://github.com/LibreHardwareMonitor/LibreHardwareMonitor/pull/1857 |
| WinRing0 被拉黑 + 生态迁移 PawnIO 的时间线 | https://poorlydocumented.com/2025/09/replacing-winring0-in-fan-control-with-pawnio/ |
| Rust + PawnIO 参考实现（NCT668x、LpcIO、控制环、校准） | https://github.com/Leyukaka/fancontrol-rs |
| Rust 的 PawnIO MSR 封装 + 驱动安装 | crates.io `msr-driver-rs` |
| Rust 的 PawnIO IntelMSR 封装 | crates.io `cpu-temp` |
| .NET AOT + LibreHardwareMonitor 服务化（供 Rust 消费） | https://github.com/jacobtread/lhm-service（`lhm-sys`/`lhm-server`/`lhm-client`）；https://github.com/zhao-wuyan/xhMonitor |
| Slint 1.17 桌面能力（托盘/工具提示/拖放/菜单） | https://slint.dev/blog/slint-1.17-released ；https://slint.dev/blog/making-slint-desktop-ready |
| Slint `Path` 不支持 `for`-in | https://github.com/slint-ui/slint/issues/754 |
| Slint 渲染成 Image（图表保底方案） | `slint-ui/slint` `examples/plotter` |
| Slint 许可与义务 | https://slint.dev/pricing ；Slint 仓库 `FAQ.md#licensing` |

## 附录 B：FanControl 参数 → limefan 参数对照（兼容默认值）

| FanControl | limefan | 默认 | 说明 |
|---|---|---|---|
| `SelectedCommandStepUp` | `step_up_pct` | 8.0 | 每 tick 最大升幅 |
| `SelectedCommandStepDown` | `step_down_pct` | 8.0 | 每 tick 最大降幅 |
| `SelectedStart` | `start_pct` | 0 | 起动脉冲值；为 0 时禁用 stop 逻辑 |
| `SelectedStop` | `stop_pct` | 0 | 低于此值直接写 0；UI 需强制 `start >= stop` |
| `SelectedOffset` | `offset_pct` | 0 | 加在曲线输出上，之后才 clamp |
| `MinimumPercent` | `minimum_pct` | 0 | 硬下限 |
| `HysteresisValueUp/Down` | `hysteresis_up/down_c` | 2.0 °C | |
| `ResponseTimeUp/Down` | `response_up/down_ticks` | 1 | **单位是 tick（1 s）** |
| `IgnoreHysteresisAtLimits` | `ignore_hysteresis_at_limits` | true | |
| `ForceApply` | `force_apply` | false | 检测到外部篡改时抢回控制权 |
| `AutoFanCurve.Step / Deadband / ResponseTime` | 同名 | 2 / 3 °C / 2 | |
| `AutoFanCurve.Min/MaxFanSpeed` | 同名 | 50 / 80 | |
| `AutoFanCurve.Idle/LoadTemperature` | 同名 | 35 / 70 °C | |
| `CalibrationPoint{Command,Rpm,Avoid}` | 同名 | — | 分辨率 32 RPM，`Avoid` 为共振避让带 |
| 内部：`CommandCheck` | `override_stuck_ticks` | 10 | 读数与指令差 >1% 连续 10 tick |
| 内部：`CalibrationCheck` | `cal_discrepancy_ticks` | 7 | RPM 偏差 >25% 满量程连续 7 tick |
| 内部：`_selectedStartTimeout` | `kickstart_ticks` | 6 | 前 5 tick 输出 Start% |
