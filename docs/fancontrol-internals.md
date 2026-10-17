# FanControl (Rem0o) 内部实现剖析

> 调研对象：**Fan Control V283 / .NET 10**（`Rem0o/FanControl.Releases`，2026-10-11 发布）
> 调研方式：该项目**闭源**，但发布包里带有完整 IL。本文结论来自对官方公开的 `FanControl.zip`
> 用 `ilspycmd` 反编译得到的 C# 代码（见 `tools/decompile-fancontrol.sh` 可复现）。
> 所有类型名/方法名均为反编译产物，语义可信，命名可能与原始源码略有差异。

---

## 1. 一句话总结

FanControl 是一个 **1 Hz 的单线程状态机**：每 tick 先刷新传感器，再顺序求值「曲线 → 控制」，
把结果通过 `LibreHardwareMonitor` / `NvAPIWrapper` / `ADLXWrapper` 这三条后端链路直接写进
SuperIO / EC 寄存器或 GPU 驱动。它自己不拥有硬件，只是 **每秒重写一次 PWM 寄存器**。

README 自述：「Fan Control is primarily a UI layer on top of existing hardware libraries.」

---

## 2. 分层架构

```
┌───────────────────────────────────────────────────────────────┐
│ FanControl.exe (WPF + Autofac DI + MaterialDesign)            │
│  MainWindowViewModel / ControlViewModel / *FanCurveViewModel   │
│  AssistedSetup / FanCalibrationUtility / ControlUtilities      │
└───────────────┬───────────────────────────────────────────────┘
                │ 双向： ViewModel ⇄ Domain（事件 ConfigChanged / AvailableEntitiesChanged）
┌───────────────▼───────────────────────────────────────────────┐
│ FanControl.Library.dll  —— 纯领域层（无 UI 依赖）              │
│  ┌─────────────────────┐   ┌──────────────────────────────┐   │
│  │ FanControlEngine    │   │ FanCurveRepository (7 种曲线) │   │
│  │  (ApplicationClock  │──▶│  Linear/Graph/Trigger/Mix/   │   │
│  │   1 Hz 驱动)        │   │  Auto/Flat/Sync              │   │
│  │                     │   ├──────────────────────────────┤   │
│  │                     │──▶│ Control × N（输出级 DSP）     │   │
│  │                     │   ├──────────────────────────────┤   │
│  │                     │──▶│ CustomSensor（Mix/TimeAvg/   │   │
│  │                     │   │  File/Offset）               │   │
│  └─────────┬───────────┘   └──────────────────────────────┘   │
│            │ SerializeConfig() → userConfig.json (每 profile)  │
│  ┌─────────▼───────────┐                                       │
│  │ ComputerAccessLayer │  ← 采样层，同一 1 Hz 时钟              │
│  └─────────┬───────────┘                                       │
│   IBackendProvider: LHMBackendProvider / NVApiWrapper /       │
│                    ADLXWrapper / PluginBackendProvider        │
└───────────────┬───────────────────────────────────────────────┘
                │
   ┌────────────┴───────────────┬─────────────────────┐
   ▼                            ▼                     ▼
LibreHardwareMonitorLib   NvAPIWrapper         ADLXWrapper
  └ PawnIO (V238+，取代 WinRing0)   └ nvapi64.dll   └ ADLX
   → SuperIO / EC / MSR / SMBus
```

### 进程模型

* `FanControl.exe` —— UI + 控制环（主进程，需管理员）。
* `FanControl.Service.exe` —— 可选的服务模式（`Worker : BackgroundService`），
  同样跑 `ApplicationClock` + `FanControlEngine`，但**没有窗口**；通过 gRPC over Named Pipe
  (`FanControl.IPC` / `GrpcDotNetNamedPipes`) 暴露 `Takeover / Exit / LoadConfig / Refresh`。
  两者互斥：`GlobalMutexHandle` + `RequestTakeover`，同一时刻只有一个持有硬件。
  → 服务模式用于「无人登录也要控风扇」，UI 启动时向服务请求接管。
* 服务在 `OnPowerEvent(resume)` / `OnSessionChange(session switch|unlock)` 后
  延迟 5s / 10s 做整机传感器重建（`TryRefresh(6, 5s)`），因为休眠恢复后驱动常常失效。

---

## 3. 时钟与主循环

```csharp
// FanControl/FanControl/AppContainer.cs:32
ApplicationClock instance2 = new ApplicationClock(TimeSpan.FromSeconds(1.0));
```

**1 tick = 1 秒**，全局唯一。`ApplicationClock` 是 `System.Timers.Timer`，
`OnTimer` 里 `Monitor.TryEnter(_lock, _interval)` 防重入，然后**顺序**执行所有订阅者：

```csharp
// FanControl.Library/FanControl.Domain/ApplicationClock.cs
private void DoActions() { foreach (Action action in _actions) action(); }
```

有两个订阅者：

| 订阅者 | 注册位置 | 职责 |
|---|---|---|
| `ComputerAccessLayer.Update` | `Initialize()` 内 | 调用每个 backend provider 的 `Update()`（即采样） |
| `FanControlEngine.Update` | 构造函数 | 求值曲线 → 更新 Control → 更新自定义传感器 |

两者顺序由 DI 解析顺序决定（`MainWindowViewModel` 先被解析，因此 Engine 一般先注册）。
**结论：控制计算使用的温度可能是上一个 tick 的采样值，允许 1 tick 延迟。**
这种「读—算—写」分离、容忍 1 秒延迟，是这类软件的关键设计取舍（温度系统本身是慢系统）。

### FanControlEngine.Update

```csharp
private void Update()
{
    bool flag = false;
    try {
        flag = Monitor.TryEnter(_lock, 200);          // 200ms 抢锁超时，抢不到就跳过本 tick
        if (!flag) return;
        foreach (BaseFanCurve fanCurf in _fanCurves)  fanCurf.Update();   // 1. 曲线
        foreach (Control control in _controls)        control.Update();   // 2. 控制（写 PWM）
        foreach (BaseCustomSensor cs in _customSensors) cs.Update();      // 3. 自定义传感器
    } finally { if (flag) Monitor.Exit(_lock); }
}
```

注意第 3 步在 Control 之后 —— 自定义传感器（Mix/TimeAvg/Offset）的值对本 tick 的曲线是**滞后一拍的**。
文件 sensor / UI 编辑走 `_state.Hold()` 暂停时钟，保证配置切换原子。

### ComputerAccessLayer.Update

```csharp
foreach (IBackendProvider p in _backendProviders) {
    try { p.Update(); }
    catch { if (++_backendProviderUpdateFailCount[p.Name] >= 5) { remove & close; toast("xxx failed and was stopped"); } }
}
```

单个后端连续失败 5 次就被摘除，防止一个坏驱动拖死整个应用。LHM 的实际采样：

```csharp
// LHMBackendProvider.Update()
_visitor.VisitComputer(_computer);       // → hardware.Update() 递归所有 IHardware/SubHardware
```

---

## 4. 硬件访问层

### 4.1 驱动：WinRing0 → PawnIO

* V238 之前：`WinRing0.sys`（CVE-2020-14979，NULL DACL），被 Defender 标记
  `VulnerableDriver:WinNT/Winring0`。
* V238 起改用 **PawnIO**（namazso）：签名驱动，只接受**预编译并校验过的字节码模块**，
  supervisor 模式调用。`FanControl.Library.dll` 内嵌了 `PawnIO_setup.exe`，启动时检查/安装
  （`PawnIoHelper.IsSupported/IsInstalled/UpdateRequired`）。
* 客户端 API（`PawnIOLib.dll`）：`pawnio_open` / `pawnio_load(module)` / `pawnio_execute(ioctl, in_cells, out_cells)`。
  PawnIO 本体 GPL-2.0，但带 **IOCTL 接口例外**，所以闭源客户端合规。

### 4.2 后端裁剪技巧（LHMBackendProvider.Open）

FanControl 把 LHM 当一个「传感器源」而不是完整监控器，因此做了大量外科手术式裁剪：

| 操作 | 目的 |
|---|---|
| `_computer.Open()` 时按 `SerializableLibreHardwareMonitorSettings` 只开需要的组 |
| `DeactivateNvidiaML()` — 反射把 `NvidiaML.IsAvailable` 置 false | 避免和 NvAPIWrapper 抢 GPU |
| `RemoveNvidiaGroup()` / `RemoveAmdGroup()` — 反射改 `Computer._groups` | 排除会被自家 wrapper 接管的 GPU |
| `AmputateNvApi()` — 反射 `DeactivateSensor` 掉 13 类 NVIDIA 传感器 | 只留温度/风扇，去掉功耗、显存等 |
| `DeactivateTimeStampCounter()` | 关掉 CPU TSC 读取，降低开销 |
| `RemoveAsusEmbeddedEC()`（除非用户勾选 EmbeddedEC） | EC 访问慢且易冲突 |
| `sensor.ValuesTimeWindow = TimeSpan.Zero` | 关掉 LHM 内部历史缓冲，省内存 |
| `Mutexes.WaitIsaBus(1000)` + `ReleaseIsaBus()`（反射调用） | 与 HWiNFO 等共享 ISA 总线 |
| `SensorAdded/Removed` 事件 → `SensorChanged` → 关闭再重开整个后端 | 热插拔（外接 GPU）后重建传感器表 |

`GetReport()` 直接转发 `_computer.GetReport()`，即「关于」页里的硬件报告。

### 4.3 控制写路径（最关键的一环）

```csharp
// FanControl.Domain.BackendProviders.LHM.LHMControlSensor
public void Set(float val)
{
    if (!_wasSet) {
        // 首次写入时，如果硬件报告的当前值恰好等于目标值，先顶一个 ±1 的值，
        // 强制产生一次真实的寄存器写（否则芯片可能认为"没变化"而忽略）
        if ((int)_sensor.Value.GetValueOrDefault() == (int)val) ForceValueChange(val);
        _wasSet = true;
    }
    _sensor.Control.SetSoftware(val);      // LHM: ControlMode=Software + SoftwareValue=val
}

public void Reset()                      // 控制被关闭时
{
    IControl c = _sensor.Control;
    if (c != null && c.ControlMode == ControlMode.Software) ForceValueChange(c.SoftwareValue);
    _sensor.Control.SetDefault();          // LHM: SetControl(index, null) → 恢复 BIOS 缺省
}

private void ForceValueChange(float value)   // 顶一个不一样的值
    => _sensor.Control.SetSoftware(value >= 99f ? 98f : value + 1f);
```

NVIDIA 特例：

```csharp
// NvidiaLHMControlSensor
public override void Set(float val) {
    if (_zeroRPMOverride && val == 0f) {
        if (_sensor.Control.ControlMode != ControlMode.Default) Reset();  // 交还固件 → 触发 0 RPM
    } else base.Set(val);
}
```

`ZeroRPMOverride` 对应设置里的「0% hardware curve override」：
想停转就把控制权交还给 GPU 固件，而不是写 0%。

AMD 走 ADLX，逻辑更复杂（`ADLXControl`）：
0 → `SetZeroRPM(true)`；否则 `SetZeroRPM(false)`，然后用
`TargetFanSpeed.SetMinimumFanSpeed(rpm)` + `SetTargetFanSpeed(rpm)`
（先抬 minimum 再给 target，保证不会瞬间掉速），或者退回 `FanTuningStates`（整数百分比的旧接口）。
`Reset()` 调 `_manualFanTuning.Reset()` 让驱动恢复默认。注意：**任何风扇命令都会重置 Adrenalin 超频设置**。

### 4.4 读路径

* LHM 侧：`UpdateVisitor.VisitHardware` 递归 `hardware.Update()`；转速由各 chip 实现
  （如 `Nct677X.Update()` 读 `_fanRpmRegister` 两字节 / `1.35e6f/count`；`IT87XX` 读 `FAN_TACHO_REG` 再除分频）。
* 温度：`/amdcpu/0/temperature/2`、`/lpc/nct6687d/...`、`NVApiWrapper/0-GA104-A/sensor/0` 这类
  **字符串 Identifier** 是贯穿全应用的传感器主键（配置里存的就是它）。

---

## 5. 曲线模型

### 5.1 抽象

```csharp
abstract class BaseFanCurve {           // 持有 _command（上一个输出），有 _lock
    float? _command;
    public void Update() { lock (_lock) _command = UpdateCommand(_command); }
    protected abstract float? UpdateCommand(float? previousCommand);
}
```

`UpdateCommand` 返回 `null` 表示「本曲线不可用」→ 上级 Control 认为未激活 → 放弃控制。
这是**故障安全设计**：传感器掉线时曲线输出 null，而不是输出 0% 或 100%。

`CommandMode` = `Percent | RPM`，`IFanCurveConfig.CommandMode` 决定输出语义。
所有曲线共享 `ConfigChanged` 事件，支持 UI 热改。

### 5.2 七种曲线

| 类型 | 核心算法（`UpdateCommand`） |
|---|---|
| **Linear** | `slope = (maxSpeed-minSpeed)/(maxTemp-minTemp)`（配置时预计算）；`t<=minT → minSpeed`，`t>=maxT → maxSpeed`，否则线性 |
| **Graph** | 控制点按温度排序，线性插值；`t<=首点 → 首点Y`，`t>=末点 → 末点Y`（并置 `isOutsideLimits=true`） |
| **Trigger** | 双稳态：`t >= LoadTemp` 且上次在 Load 以下 → 返回 `LoadFanSpeed`；`t <= IdleTemp` 且上次在 Idle 以上 → 返回 `IdleFanSpeed`；否则保持。上下各一个 `ResponseTime` 计数器 |
| **Mix** | `Max/Min/Average/Sum/Subtract`；选 Max/Min 时还会记录 `Current`（哪个子曲线赢）用于 UI |
| **Auto** | 见下 |
| **Flat** | 常量 `Config.Percent` |
| **Sync** | 输出「另一个 Control 的当前值」或「其配对转速传感器的 RPM」，再套 offset；`Proportional` 时按百分比缩放：`v*(1+off/100)` 否则 `v+off` |

### 5.3 迟滞与响应时间（`Hysteresis` / `ResponseTime`）

```csharp
class ResponseTime {                 // 不是时间，是「tick 计数」
    public int Value { get; set; } = 1;
    public bool Trigger() { bool t = ++_count >= Value; if (_automaticReset && t) Reset(); return t; }
}
```

```csharp
class Hysteresis {
    ResponseTime _up, _down;              // 各自的 tick 阈值
    double _previousValue = f32::MIN;     // 「上一次被接受的温度」

    bool Trigger(float current, bool isOutsideLimits) {
        if (_previousValue == f32::MIN) { _previousValue = current; return true; }   // 首次总是过
        bool up = false, down = false;
        if (isOutsideLimits && _config.IgnoreHysteresisAtLimits) {  // 越过 min/max 边界时无视迟滞
            up = _up.Trigger(); down = _down.Trigger();
        }
        else if (current - _previousValue >= HysteresisValueUp)   { up   = _up.Trigger();   _down.Reset(); }
        else if (_previousValue - current >= HysteresisValueDown) { down = _down.Trigger(); _up.Reset();   }
        else { _up.Reset(); _down.Reset(); }                      // 在死区内：两个计数器都清零
        if (up || down) { _previousValue = current; return true; }
        return false;                                             // 返回 false ⇒ 上层沿用上次输出
    }
}
```

要点：
* **迟滞量是温度**（`HysteresisValueUp/Down`，默认 2.0 °C），**响应时间是 tick 数**（默认 1）。
* 上升和下降**完全独立**：`HysteresisValueUp` / `Down`、`ResponseTimeUp` / `Down`。
* 死区内 `Trigger()` 返回 false → `GraphFanCurve.UpdateCommand` 返回 `_previousCommand`，
  即**输出保持不动**（真正的零抖动）。
* `IgnoreHysteresisAtLimits`（默认 true）：温度冲出曲线头尾时立即响应，重新进入区间时才恢复迟滞。
* 旧配置 `OneWayHysteresis` 会被迁移成 `ResponseTimeUp=1, HysteresisValueUp=1`。

### 5.4 Auto 曲线（唯一的闭环控制）

```
状态：Idle / Load；两个滑动窗口线性回归趋势（短窗 = rt*3，长窗 = rt*5，容差 1 °C）
tolerance(1f) 与半窗相乘判断趋势：|slope * win/2| > 1  →  Up/Down；否则累加进 _creap，|creap|>1 才判定趋势

进入 Load 的判据：
   t >= 0.75 * (LoadTemp - Deadband - IdleTemp) + IdleTemp

在 Load 中：
   ShouldStepUp   : (trend==Up && t >= LoadTemp-Deadband) || t > LoadTemp
   ShouldStepDown : trend==Down || (t <= LoadTemp-Deadband && trend==Neutral)
   步进：向上 +Step，需要 _responseUpTime(rt ticks) 触发；
         向下 -Step/2，需要 _responseDownTime(2*rt ticks) 触发；   ← 降速更慢、步长减半
   限幅到 [MinFanSpeed, MaxFanSpeed]

退出 Load：长趋势为 Neutral/Down 且 2*rt ticks 触发

Idle 中：t <= IdleTemp → MinFanSpeed（并清迟滞）；
         否则按 Idle→Load 的线性插值，但受 Hysteresis(rt,rt) 门控
```

即 Rem0o 自己说的：「本质是个以 D 为主的 PID，只有两个状态，只在恒定负载场景好用」。
参数默认值（`SerializableAutoFanCurve`）：`Step=2`, `Deadband=3`, `ResponseTime=2`,
`MinFanSpeed=50`, `MaxFanSpeed=80`, `LoadTemperature=70`, `IdleTemperature=35`。

---

## 6. 控制输出级：`Control.Update()`（全文最需要抄的部分）

```csharp
public void Update()
{
    lock (_lock)
    {
        bool active = TryGetFanCurveCommand(out float command);   // 取曲线值
        if (active != _activated) { Reset(); _activated = active; }
        if (!_activated) return;                                  // 未激活 ⇒ 完全不碰硬件

        // ── 1) 外部篡改检测 ─────────────────────────────────────────────
        ExternalSourceOverride =
              _commandCheck.CommandStuck(_sensor, CurrentCommand, _config)     // 10 ticks
           || _calibrationCheck.RpmSensorHasDiscrepancy(_calibration, pairedSensor, _sensor); // 7 ticks

        if (_config.ForceApply && ExternalSourceOverride) {
            CurrentCommand = null;                    // 重置积分器
            if (_sensor.Value.HasValue) _sensor.Set(_sensor.Value.Value);   // 用当前读数"顶"一次
            else                        _sensor.Reset();
        }

        // ── 2) 目标值 = 曲线 + Offset，再夹到 [MinimumPercent, 100] ──────
        float target = (command + _config.SelectedOffset).Clamp(_config.MinimumPercent, 100f);

        // ── 3) 校准避让区（RPM avoid zones）────────────────────────────
        if (_calibration != null) {
            float before = target;
            target = _calibration.GetAvoidedCommand(target, CurrentCommand ?? NaN)
                                .Clamp(_config.MinimumPercent, 100f);
            InAvoidMode = Math.Abs(target - before) >= 1f;
        } else InAvoidMode = false;

        // ── 4) 首次运行：以上一次的硬件读数作为起点（避免从 0 猛冲）──────
        if (!CurrentCommand.HasValue) CurrentCommand = _sensor.Value ?? target;

        // ── 5) 步进限制 + 启停逻辑 ─────────────────────────────────────
        CurrentCommand = GetUpdatedCommand(target, CurrentCommand.Value);
        _sensor.Set(CurrentCommand.Value);            // 每个 tick 无条件重写
    }
}
```

### 6.1 取曲线值

```csharp
private bool TryGetFanCurveCommand(out float command)
{
    command = _config.ManualControlValue;
    if (!_config.Enable)              return false;      // 控制被关闭
    if (_config.ManualControl)        return true;       // 手动模式
    if (_currentfanCurve == null)     return false;
    float? c = _currentfanCurve.GetCommand();
    if (!c.HasValue)                  return false;      // 曲线不可用（传感器掉了）
    command = c.Value;
    if (_currentfanCurve.CommandMode == CommandMode.RPM) {
        if (_calibration == null)     return false;      // RPM 模式必须有校准表
        command = _calibration.GetCommand(command);      // RPM → %
    }
    return true;
}
```

### 6.2 步进 + 启停：`GetUpdatedCommand`

```csharp
private float GetUpdatedCommand(float target, float previous)
{
    // stopThreshold：注意 SelectedStart==0 时阈值恒为 0（即"停转"功能整体失效）
    int th = _config.SelectedStart != 0
        ? ((_config.SelectedStart > 0 && (_config.SelectedStop == 0 || _config.SelectedStop == _config.SelectedStart))
             ? _config.SelectedStart - 1
             : _config.SelectedStop)
        : 0;

    // ── Kickstart：需要越过阈值、且上一个值在阈值以下（或配对的转速传感器读到 0）
    if (th > 0 && target > th && (previous <= th
        || (_currentPairedFanSensor != null && _currentPairedFanSensor.Value == 0f)
        || (_currentPairedFanSensor == null && previous == _config.SelectedStart)))
    {
        if (!_selectedStartTimeout.Trigger())      // "ResponseTime{Value=6, automaticReset:false}"
            return _config.SelectedStart;          // 前 5 ticks：输出 Start%（起动脉冲）
        if (_currentPairedFanSensor != null && _currentPairedFanSensor.Value == 0f)
            return (previous + 3f).Clamp(0f, 100f);// 第 6 tick 起仍在 0 RPM：每 tick +3% 爬升
    } else {
        _selectedStartTimeout.Reset();
    }

    // ── 步进限幅
    float delta = (target - previous).Clamp(-_config.SelectedCommandStepDown, _config.SelectedCommandStepUp);
    float next  = (previous + delta).Clamp(0f, 100f);

    if (next <= th) return 0f;                     // 低于 Stop% ⇒ 硬归零
    return next;
}
```

**语义总结（这是 FanControl 最容易被误解的参数）**

| 参数 | 真实语义 |
|---|---|
| `StepUp%` / `StepDown%` | **每 tick** 允许的最大变化量（默认各 8.0），不是"总共" |
| `Start%` | **起动脉冲**：输出 Start% 持续 5 tick（`ResponseTime.Value=6`），然后回落到目标值；若配对转速仍为 0，则改为每 tick +3% 硬爬 |
| `Stop%` | 目标值低于它 → 直接写 0。UI 强制 `Start% >= Stop%`；**`Start% == 0` 时 Stop% 完全失效** |
| `Start% == Stop%` | 阈值退化为 `Start%-1`（即"到 Start% 就启动，掉下 Start% 就停"） |
| `Offset%` | 加在曲线输出上，**然后**才 clamp |
| `Minimum%` | 硬下限，手动模式下也生效（写在 clamp 之后，不再被 offset 抵消） |
| `ForceApply` | 检测到外部程序抢寄存器时，重写一次把控制权抢回来 |

### 6.3 外部篡改检测

```csharp
// CommandCheck（默认 10 ticks）
public bool CommandStuck(ISensorSource sensor, float? currentCommand, IControlConfig config) {
    if (!sensor.IsValid() || !currentCommand.HasValue) { _responseTime.Reset(); return false; }
    if (Math.Abs(sensor.Value.Value - currentCommand.Value) > 1f)     // 读数与指令差 >1%
        return config.ForceApply ? true : _responseTime.Trigger();
    _responseTime.Reset(); return false;
}

// CalibrationCheck（默认 7 ticks）：实测 RPM 与"按校准表反推的 RPM"偏差 > 25% 满量程
Math.Abs(rpm.Value - calibration.GetRPM(control.Value)) / calibration.GetRPM(100f) > 0.25f
```

`ExternalSourceOverride == true` 时 UI 上风扇卡片显示 `?` 并变灰 —— 这就是文档里那个
「Control is being overridden by something else」的提示。Rem0o 在 issue 里解释得很直白：
> 风扇速度就是一个内存地址。FanControl 每秒往里写一次，它不"拥有"这个地址，
> BIOS 或任何其他软件都可以同时写。要让 FanControl 生效，就不能有别人写。

### 6.4 生命周期

* 控制被关闭 / 应用退出 / 后端关闭 → `Reset()` → `IControl.SetDefault()`，
  **把控制权交还 BIOS/固件**（这是"关闭后风扇还能转"的原因）。
* 配置热改 → `UpdateConfig`，若从 Enable 变 Disable 会立即 `Update()` 收尾一次。

---

## 7. 校准（Calibration）与 RPM 模式

### 7.1 数据结构

```csharp
readonly struct CalibrationPoint { int Command; int Rpm; bool Avoid; }   // JSON: "30,900" 或 "30,900,true"
```

`Calibration` 从点集预计算四张 **O(1) 查表**（构造函数里一次性算好）：

| 表 | 索引 | 用途 |
|---|---|---|
| `_commandsInMultiplesOfResolutionRpm` | `rpm >> 5`（32 RPM 一格，四舍五入到 16） | RPM → % |
| `_commandToRpmReverseMap` | `%`（0..100 整数） | % → RPM |
| `_avoidedCommandMap` / `_ComingUp` / `_ComingDown` | `%` | 避让区修正后的 % |

也就是说 RPM 模式**没有 PID、没有闭环**，只是「把目标 RPM 查表换成 % 再走正常流程」。
Rem0o 原话：
> it's simply a calibration curve value being applied. There is no PID involved to live adjust and get
> the exact RPM. If your calibration is precise, it should give you ±50 rpm resolution for a 1500 rpm fan.
> ... finding the right % is simply a direct O(1) array access.

`Avoid` 标记的区域（风扇共振/异响转速带）在 `GetAvoidedCommand` 里被推到区间边界；
带 `previousCommand` 时按「来向」决定往哪边推（迟滞式避让，避免在两个边界间跳）。

### 7.2 自动校准算法（`FanCalibrationUtility`）

```csharp
const int   STABILIZE_COUNT = 3;      // 连续 3 次判定"稳定"
const float COMMAND_STEP   = 3f;      // 找启动点时每次 +3%
const float SAFE_OFFSET    = 6f;      // start/stop 都留 6% 余量
const int   TIMEOUT_MS = 20000; const int MAX_VALUE_TIMEOUT = 80000; const int FAN_START_TIMEOUT_MS = 4000;

// 1) 拉满 100%，等转速稳定（ValueStabilityUtility：LinearRegressionTrend(窗口6, 容差32) 判 Neutral + 连续3次）
//    取稳定窗口的最大值作为 maxRPM
// 2) 从 100% 每步 -10%（10→1→0）下调
//    每步等 ValueStabilityUtility(3, 6, 32f) 判定稳定，记录 (command, rpm)
//    只在 rpm 递减时记录；若 % 变了超过 2.5% 而 rpm 变化 < 2.5%，则复用上一 rpm（平台区）
// 3) 若降到 0 RPM，从当前值每步 +3% 找启动点，每次等 3 ticks / 最多 4s
//    stop = clamp(current + 6, 0, 100)；成功后 start = clamp(current + 6, 0, 100)
// 4) 结束把控制还原到 70%
```

`ValueStabilityUtility` 复用 `LinearRegressionTrend` 判断"斜率≈0 且连续 N 次"，
这就是 Rem0o 说的「对 RPM 做线性回归直到斜坡变平」。

---

## 8. 配置与持久化

* 每 profile 一个 JSON 文件，`ApplicationState` 用 Newtonsoft.Json，`TypeNameHandling.None`
  + 自定义 `InterfaceDeserializationMap`（自动兼容 `Serializable*Legacy` 类型）+ `G17DoubleConverter`/
  `G9FloatConverter`（往返精度）+ `InterfaceContractJsonConverter`（按接口反序列化）。
* `__VERSION__` 字段 + `_state.RegisterMigration(...)` 链（如 `SplitMain_256`、`NCT6687DR_Identifiers_250`、
  `MigrateCalibrationPointsAvoidFlag_267`、`AddExcludeUsbStorage_283`）。**升级兼容是与用户配置强耦合的长期成本。**
* 实际 schema（V164 用户贴出的真实配置）：

```jsonc
{
  "__VERSION__": "164",
  "Main": {
    "Controls": [{
      "Enable": true, "ForceApply": false,
      "Identifier": "/lpc/nct6687d/control/0",     // ← LHM 传感器 Identifier
      "ManualControl": false, "ManualControlValue": 50,
      "MatchingFanSensor": null,                    // 配对转速传感器
      "MinimumPercent": 0, "Name": "CPU Fan", "NickName": "CPU Fan",
      "SelectedCommandStepDown": 8.0, "SelectedCommandStepUp": 8.0,
      "SelectedOffset": 0, "SelectedStart": 0, "SelectedStop": 0,
      "SelectedFanCurve": {                         // 内联的曲线对象（同名即引用）
        "Name": "CPU",
        "MinimumTemperature": 20, "MaximumTemperature": 120,
        "Points": ["20,0", "80,100"],               // ← Graph 曲线控制点
        "SelectedHysteresis": 2.0, "SelectedResponseTime": 1,
        "OneWayHysteresis": false,
        "SelectedTempSource": { "Identifier": "/amdcpu/0/temperature/2", "Name": "Core (Tctl/Tdie)" }
      }
    }],
    "FanCurves": [ /* 独立曲线表；Mix 用 Name 引用 */ ],
    "CustomSensors": [],
    "TemperatureSensors": [],
    "FanSensors": []
  }
}
```

* 新版本把 `SelectedHysteresis/SelectedResponseTime` 拆成
  `HysteresisConfig{ HysteresisValueUp, HysteresisValueDown, ResponseTimeUp, ResponseTimeDown, IgnoreHysteresisAtLimits }`。
* 曲线/传感器用 **Name 互引用**（不是 ID），重命名会级联改引用（`ConfigChanged` 事件回写）。
* `ProcessMonitor`（WMI `__InstanceCreationEvent` / `__InstanceDeletionEvent`）监听进程启停，
  配合 shortcuts 实现「开游戏自动切 profile」。

---

## 9. 插件系统

`FanControl.Plugins.dll`（公开，`FanControl.zip` 内）：

```csharp
public interface IPlugin  { string Name { get; } void Initialize(); void Load(IPluginSensorsContainer c); void Close(); }
public interface IPlugin2 : IPlugin { void Update(); }                       // 单点批量更新
public interface IPlugin3 : IPlugin2 { event Action RefreshRequested; }      // 请求整机刷新
public interface IPluginSensor { string Id; string Name; float? Value; void Update(); }
public interface IPluginControlSensor : IPluginSensor { void Set(float v); void Reset(); }
public interface IPluginControlSensor2 : IPluginControlSensor { string PairedFanSensorId { get; } }
public interface IPluginSensorsContainer { List<IPluginControlSensor> ControlSensors; List<IPluginSensor> FanSensors; List<IPluginSensor> TempSensors; }
```

* 生命周期 `Initialize → Load → Close`，可重复调用且无副作用。
* dll 命名 `FanControl.[Name].dll`，放 `Plugins/`，反射发现；构造函数注入 `IPluginLogger` / `IPluginDialog` / `IPluginApplicationControl`。
* `Update()` 由主循环调用（**1 Hz**，文档明说）。
* 插件配置文件在 UI 里编辑，插件自己存（LHM 设置就是一个内建"插件"形态的 provider）。

---

## 10. 端口清单

查看 `tools/decompile-fancontrol.sh` 可复现整个分析。
`FanControl.Library.dll` 的类型清单就是最好的文档：

```
FanControl.Domain/            Control.cs  Calibration.cs  CommandCheck.cs  CalibrationCheck.cs
                              ComputerAccessLayer.cs  Sensor.cs  ProcessMonitor.cs  ApplicationClock.cs
FanControl.Domain.Engine/     FanControlEngine.cs  FanCurveRepository.cs  ControlRepository.cs  ConfigValidation.cs
FanControl.Domain.FanCurves/  BaseFanCurve / Linear / Graph / Trigger / Mix / Auto / Flat / Sync
FanControl.Domain.CustomSensors/ TimeAverageSensor  MixSensor  OffsetSensor  FileSensor
FanControl.Domain.Utilities/  Hysteresis.cs  ResponseTime.cs  LinearRegressionTrend.cs  Constants.cs
FanControl.Domain.BackendProviders.LHM/  LHMBackendProvider  LHMControlSensor  NvidiaLHMControlSensor  UpdateVisitor
FanControl.Serializable*/     全部配置 schema + Legacy 类型 + 迁移
```

关键常量：

```csharp
BYTE_PERCENT_ROUNDING_ERROR          = 0.3921569f   // 1/255
CONTROL_COMMAND_TO_SENSOR_VALUE_TOLERANCE = 1f      // 外部篡改判定阈值
CALIBRATION_CHECK_TOLERANCE          = 0.25f        // 校准偏差 25%
RESOLUTION_RPM                       = 32           // 校准表 RPM 分辨率
MAXIMUM_COMMAND_RPM                  = 10000
CommandCheck.ResponseTime            = 10 ticks
CalibrationCheck.ResponseTime        = 7 ticks
Control._selectedStartTimeout.Value  = 6 ticks
SerializableControlConfig stepUp/Down 默认 = 8.0f
SerializableHysteresisConfig 默认 = 2.0 °C / 1 tick / IgnoreHysteresisAtLimits = true
```
