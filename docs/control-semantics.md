# 控制语义规格

> 这是 limefan 的**功能规格**，`crates/limefan-core/tests/semantics.rs` 是它的可执行版本。
> 编号 `C-xx` 在两边一一对应；改变行为必须同时改这里和测试。
>
> 规格由公开文档描述的用户预期、以及"从别的风扇控制软件迁移过来的用户会得到什么结果"推导而来，
> 是**我们自己的表述**。项目内的实现不包含任何来自第三方闭源二进制的代码或注释
> （详见 `NOTICE` 的 clean-room 声明）。

---

## 1. 时钟

| 项 | 值 | 说明 |
|---|---|---|
| 控制环周期 | **1 秒** | 见 `limefan_engine::TICK` |
| `*_ticks` 参数单位 | tick（≈ 秒） | 所有"响应时间""连续 N 次"都是 tick 计数，不是墙钟时间 |

**为什么不更快：** 温度是被动散热系统的状态量，变化尺度在秒级；1 Hz 足够跟上，
而且让"响应时间"的参数含义与用户在其他工具里建立的心智模型一致。
需要更快重新写入寄存器时，用独立的看门狗线程（M2），而不是提高控制环频率。

---

## 2. 传感器

* `Option<f32>` 贯穿全链路：`None` 表示**本 tick 读不到**，`0.0` 是合法读数。
* 温度读数 `<= -999.0` 或非有限值一律视为"缺失"（`limefan_core::INVALID_TEMP`）。
* 占空比读数必须落在 `0.0..=100.0`，否则视为"缺失"。
* 转速读数允许 `0`（风扇停转是正常状态）。

---

## 3. 曲线

所有曲线返回 `Option<f32>`；`None` 表示"本 tick 无输出"，会传播到控制层。

| 类型 | 输出语义 |
|---|---|
| `Linear` | 温度 ≤ `minTemp` → `minSpeed`；≥ `maxTemp` → `maxSpeed`；区间内线性插值。`maxTemp == minTemp` 时退化为 `minSpeed` |
| `Graph` | 控制点按温度升序、同温度去重（保留第一个）；≤ 首点温度 → 首点值；≥ 末点温度 → 末点值；区间内线性插值 |
| `Trigger` | 双稳态。首次求值按当前温度落位。此后：`t ≥ loadTemp` 且上次基准在 load 之下 → 等 `responseUpTicks` 后输出 `loadSpeed`；`t ≤ idleTemp` 且上次基准在 idle 之上 → 等 `responseDownTicks` 后输出 `idleSpeed`；其它情况保持上一次输出 |
| `Mix` | `Max`/`Min` 忽略缺失项（全缺失才返回 `None`）；`Sum`/`Average`/`Subtract` 只要有一项缺失就返回 `None`。`Sum`/`Average` 夹到 `[0, mode 上限]`；`Subtract` 是"第一条减其余各条"，**不夹** |
| `Auto` | 见 §5 |
| `Flat` | 常量（非有限值归 0，并夹到 mode 上限） |
| `Sync` | 跟随目标控制点：`Percent` 模式取它硬件报告的百分比；`Rpm` 模式取它配对转速传感器的读数。再套 offset（`proportional` 时按 `v*(1+offset/100)`） |

`mode` 为 `Rpm` 时输出上限是 10000，`Percent` 时是 100。

**`Linear` / `Graph` 的迟滞**：见 §4。

**局部求值顺序**：曲线按依赖关系拓扑排序求值（`Mix` 引用的曲线先算），
成环时环上的曲线不参与求值（视作无输出）并在配置校验里报错。

---

## 4. 迟滞（防抖）

每个曲线实例持有独立的迟滞门。`allow(current, outsideLimits)` 返回 `true` 表示"允许更新输出"：

```
若从未接受过温度 → 记录并返回 true
若 outsideLimits 且 ignoreAtLimits:
    up = upTicker.tick(); down = downTicker.tick()
否则若 current - previous >= hysteresisUp:
    up = upTicker.tick(); downTicker.reset()
否则若 previous - current >= hysteresisDown:
    down = downTicker.tick(); upTicker.reset()
否则:
    upTicker.reset(); downTicker.reset()
若 up 或 down → previous = current，返回 true
否则 → 返回 false（调用方保持上一次输出）
```

* `hysteresisUp` / `hysteresisDown` 单位是 **°C**，默认各 `2.0`。
* `responseUpTicks` / `responseDownTicks` 默认各 `1`（即立刻）。
* `ignoreAtLimits` 默认 `true`：温度越出曲线定义域时跳过迟滞立即响应。
* **`allow` 必须每个 tick 都被调用**，否则"上一次被接受的温度"会与真实输出脱节，
  重新激活时会误判成首次调用而放行一次抖动（这是实现里踩过的坑，有回归测试）。

---

## 5. Auto 曲线（唯一的闭环控制）

```
短趋势窗口 = responseTicks * 3，长趋势窗口 = responseTicks * 5，容差 1.0 °C
负载区下界 = 0.75 * (loadTemp - deadband - idleTemp) + idleTemp
搜索目标初值 = 0.75 * (maxSpeed - minSpeed) + minSpeed

首次求值（无历史）：
    记录搜索目标初值
    返回 (t > loadTemp) ? maxSpeed : minSpeed

每次求值：
    更新短/长趋势
    若 t >= 负载区下界:
        升速条件 = (t > loadTemp) 或 (短趋势向上 且 t >= loadTemp - deadband)
        降速条件 = 长趋势向下 或 (t <= loadTemp - deadband 且 长趋势中性)
        若升速: 复位降速计数; 升速计数到点 → 目标 = clamp(上次输出 + step)
        否则若降速: 复位升速计数; 降速计数到点 → 目标 = clamp(上次输出 - step/2)
        否则: 两个计数都复位
        输出目标（否则保持上一次记录的搜索目标）
    若正在搜索且 长趋势中性或向下 且 降速计数到点 → 退出搜索态
    若不在搜索态:
        t <= idleTemp → 输出 minSpeed
        否则按 idle→load 线性插值，受迟滞(rt, rt) 门控
```

要点：

* **升速比降速更敏感**：升速只要 `rt` 个 tick 且步长是 `step`；降速要 `2*rt` 个 tick 且步长是 `step/2`。
* 搜索目标是独立于"实际输出"的变量，这样控制层的步进限幅不会干扰曲线自身的搜索。
* 首次求值会直接给出搜索目标初值（示例配置下是 75% 区间中点），
  所以刚进入负载区时风扇会有一个"跳到中点再搜索"的动作——这是有意的快速响应。
* 参数默认值：`step=2`、`deadband=3`、`responseTicks=2`、`minSpeed=50`、`maxSpeed=80`、
  `loadTemp=70`、`idleTemp=35`。

---

## 6. 控制输出链

每个 tick、每个控制点，顺序**不可变**：

```
0. 解析曲线输出
     未启用 / 未绑定曲线且非手动 → 未激活
     手动模式 → 目标 = manualPercent
     RPM 模式 → 必须有效校准表，目标 = calibration.percentForRpm(value)
     不可用（曲线返回 None 且无兜底）→ 交还固件并结束本 tick
     （配置了 failsafePercent 时：缺失 < failsafeAfterTicks 个 tick 期间保持上一次输出；
       达到阈值后改用 failsafePercent 继续走下面的流程，即仍受步进限幅约束）

1. 外部篡改检测
     stuck   = |硬件报告% - 上次指令%| > 1.0 连续 10 tick
     discrep = |实测RPM - 校准表反推RPM| / 满量程RPM > 0.25 连续 7 tick
     externalOverride = stuck 或 discrep
     若 forceApply 且 externalOverride → 清空上次指令，并置 force 标志
       （force 表示"必须产生一次真实寄存器写"，见 §7）

2. target = clamp(曲线值 + offset, minimumPercent, 100)

3. 若有校准表：
     target = clamp(calibration.avoidedPercent(target, 上次指令), minimumPercent, 100)
     inAvoid = |修正前后之差| >= 1.0

4. 若上次指令为空 → 上次指令 = 硬件报告的当前% ?? target
      （首次运行以硬件现状为起点，避免从 0 猛冲）

5. threshold =
     startPercent == 0                        → 0
     stopPercent == 0 或 stopPercent == start → startPercent - 1
     否则                                      → stopPercent

   若 threshold > 0 且 target > threshold
      且 (上次指令 <= threshold 或 配对转速 == 0 或 (无配对转速 且 上次指令 == startPercent)):
         若起动脉冲计数（6 tick，不自动复位）未触发 → 输出 startPercent
         否则若配对转速 == 0 → 输出 clamp(上次指令 + 3, 0, 100)
   否则 → 复位起动脉冲计数

6. delta = clamp(target - 上次指令, -stepDownPercent, +stepUpPercent)
   next  = clamp(上次指令 + delta, 0, 100)
   若 next <= threshold → next = 0

7. 记录 next 并写入硬件（每个 tick 无条件重写）
```

默认值：`stepUp = stepDown = 8.0`、`offset = minimumPercent = startPercent = stopPercent = 0`、
`forceApply = false`、`failsafePercent = None`、`failsafeAfterTicks = 3`。
内部常量：起动脉冲 6 tick、起动脉冲失效后每 tick 爬升 3%、篡改判定 10 tick、
校准偏差判定 7 tick、偏差容差 25% 满量程、占空比容差 1%。

### 6.1 需要特别注意的语义

* **`startPercent = 0` 时 `stopPercent` 不生效。** 这是有意保留的行为（stop 是启停逻辑的一部分，
  没有启动就没有停止）。UI 层应当禁止"只设 stop 不设 start"，配置校验也会提示。
* **`startPercent == stopPercent`** 时阈值退化为 `startPercent - 1`，即
  "到 start% 启动、掉下 start% 就停"。
* **`offset` 在 `minimumPercent` 之前施加**，所以 minimum 是真正的硬下限；
  手动模式下 minimum 同样生效。
* **`Stop%` 只归零、不"锁零"**：一旦目标重新高于阈值，就会重新走启动脉冲。

---

## 7. 写寄存器

每个 tick 都会调用一次写入（即使数值没变）。这样做有三个原因：

1. 部分 Super I/O / EC 会忽略"与缓存值相同"的写入，导致我们以为写了其实没写；
2. BIOS 或其它软件可能在我们两次写入之间接管，重写能抢回来；
3. 无状态、无需跟踪"是否需要写"，实现更简单、更容易验证。

`force = true` 时，后端**必须**保证产生一次真实写入。典型实现：
先写 `percent ± 1`，再写目标值；或者清掉自己的"上次写值"缓存。

`restoreDefault` 用于把控制权交还固件（BIOS 曲线 / GPU 的 zero-RPM 自动模式），
**不是**写入 0%。

---

## 8. 故障安全

| 情况 | 行为 |
|---|---|
| 曲线无输入（传感器掉线） | 不激活 → 交还固件（BIOS 缺省曲线一定安全） |
| 控制被禁用 / 应用退出 / 引擎 Drop | 对所有控制点 `restoreDefault` |
| 后端连续 5 次 `refresh` 失败 | 摘除该后端、交还全部控制权、UI 提示 |
| 控制线程 panic | panic hook 里交还全部控制权后退出 |
| 配置了 `failsafePercent` | 丢失输入 `failsafeAfterTicks` 个 tick 后改用该百分比（默认关闭） |

---

## 9. 校准表

* 点：`(percent, rpm, avoid)`，按 `percent` 升序；同百分比保留**最后一次**测量。
* 预计算三张表（构造时一次算好，运行期 O(1) 数组访问）：
  * `RPM → %`：分辨率 32 RPM，正负 16 RPM 内四舍五入；
  * `% → RPM`：1% 一格（索引 0..=100）；
  * 避让修正表三张：无来向 / 从下往上 / 从上往下。
* 避让区：连续的 `avoid = true` 点构成区间 `[lower, upper]`。
  目标落在区间内时推到边界；有来向时按"从哪边来"选边界
  （从下往上来 → 推到 `lower`；从上往下走 → 推到 `upper`；无来向 → 推到更近的一侧）。
* 有效性：至少 2 个点、`percent ∈ 0..=100`、`maxRpm > minRpm`。无效即视为"未校准"，
  RPM 模式据此拒绝激活。
* **RPM 模式没有闭环。** 目标转速只查表换算成百分比，不会有 PID 去追准确转速。
  校准足够精确时 1500 RPM 的风扇分辨率约 ±50 RPM，对风扇控制完全够用，
  而且省掉了每秒一次的搜索开销。

### 9.1 自动校准（`CalibrationScanner`）

纯状态机，1 tick = 1 秒。参数默认值与对标实现一致，这样一个用户从别的工具迁移过来时
扫出来的表是可预期的：稳定性 `3` 次 / 窗口 `6` tick / 容差 `32 RPM`、满速阶段最多 `80` tick、
每个台阶最多 `20` tick、找启动点每级 `3` tick、粗步进 `10%`、快速步进 `3%`、
安全余量 `6%`、收尾停在 `70%`。

```
阶段 1  拉满 100%，等稳定 → maxRpm；超时则用最后一次读数并记一条警告
阶段 2  每步 -10%（10 → 1 → 0），每步等稳定后记录 (%, rpm)
阶段 3  到 0% 且风扇停转 → 每步 +3% 找启动点；start = 启动值 + 6%，stop = 停转值 + 6%
阶段 4  停在 70%，返回结果
```

**记录规则**（`% → RPM` 表必须单调）：

| 情况 | 处理 |
|---|---|
| 转速 ≤ 上一点 | 记录 |
| 比上一点高出 < 2.5% | 当作"高原"，沿用上一点的转速 |
| 比上一点高出 ≥ 2.5% | **跳过**并记警告 —— 降了占空比转速反而涨，几乎一定是坏读数 |

**中止原因**（必须区分，因为用户要做的事不同）：

| 原因 | 含义 | 用户该做什么 |
|---|---|---|
| `SensorNeverReacted` | 一路读不到转速 | 检查配对转速传感器是否选对、风扇是否插在测速口上 |
| `FanNeverSpun` | 读得到，但（满速或加到接近满速）就是不转 | 检查风扇接线、供电、风扇本身 |
| `Cancelled` | 用户取消 | — |

**没有停转时** `start`/`stop` 都留 `0`（并给一条警告）：不观察到停转就不该凭空造一个停止阈值。

---

## 10. 金标准用例索引

| 编号 | 场景 | 测试 |
|---|---|---|
| C-01 | 曲线无输入 → 交还固件，之后保持 Idle | `c01_missing_curve_restores_default` |
| C-02 | 首次以硬件读数为起点 + 步进 | `c02_first_command_starts_from_hardware_reading` |
| C-03/04 | 每 tick 变化量受 stepUp/stepDown 限制 | `c03_c04_stepping_is_rate_limited` |
| C-05 | start% 起动脉冲 5 tick，第 6 tick 回到步进 | `c05_kickstart_pulse` |
| C-06 | 目标低于 stop% → 归零 | `c06_below_stop_snaps_to_zero` |
| C-07 | start% = 0 时 stop% 不生效 | `c07_stop_without_start_is_inert` |
| C-08 | start% == stop% → 阈值 = start% - 1 | `c08_equal_start_and_stop` |
| C-09/10 | offset 先于 clamp；minimum 是硬下限 | `c09_c10_offset_then_clamp` |
| C-11/12 | 迟滞死区内输出不动 | `c11_c12_hysteresis_holds_output_inside_deadband` |
| C-13 | 越界时跳过迟滞 | `c13_limits_bypass_hysteresis` |
| C-14 | 连续 10 tick 不符 → 判定被外部覆盖 | `c14_external_override_detected` |
| C-15 | forceApply 要求真实写入 | `c15_force_apply_requests_real_write` |
| C-16 | RPM 模式无校准 → 不激活 | `c16_rpm_mode_without_calibration_is_inactive` |
| C-17 | RPM 模式走校准表 | `c17_rpm_mode_uses_calibration_table` |
| C-18/19 | 避让区按来向推到边界 | `c18_c19_avoid_region_is_directional` |
| C-20 | 高于负载温度 → 保持最大 | `c20_auto_stays_at_max_above_load_temp` |
| C-21 | 死区温度 → 围绕中点搜索目标 | `c21_auto_searches_around_midrange_target` |
| C-22 | Trigger 双稳态 | `c22_trigger_is_bistable` |
| C-23 | Mix(Max) 跟随最热 | `c23_mix_max_follows_hottest` |
| C-24 | Mix(Subtract) 首项减其余 | `c24_mix_subtract` |
| C-25 | Graph 插值与饱和 | `c25_graph_interpolation_and_saturation` |
| INV-1 | 输出恒在 0..=100 且有限 | `invariant_output_always_in_range` |
