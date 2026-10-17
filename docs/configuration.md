# 配置格式

limefan 的配置是 **TOML**。选它的理由很实际：这个文件是给**人**看的——用户会想加一行注释
解释"为什么这里设成 70 度"，会在论坛里贴出配置片段，会用 git 版本化自己的配置。
JSON 做不到这些，TOML 是为此而生的。

## 位置

```
%APPDATA%\limefan\                （Windows）
~/.config/limefan/                （Linux，或 $XDG_CONFIG_HOME/limefan）
~/Library/Application Support/limefan/   （macOS）
  profiles/
    default.toml                  # 一个文件 = 一套配置
    渲染.toml
  state.toml                      # 记住当前用的是哪一套
```

具体路径用 `limefan profile path` 查；`--config-dir DIR` 可以覆盖（便携版把配置放在程序旁边）。

为什么 `current_profile` 不写在 profile 里：那是**应用状态**而不是**配置**。
把 `profiles/` 目录拷到另一台机器上时，不应该连带"上次用的是哪个"一起带过去。

## 完整示例

```toml
format_version = 1

# ── 曲线 ─────────────────────────────────────────────────────────────
[[curves]]
name = "CPU"
mode = "percent"                  # percent | rpm
type = "graph"                    # linear | graph | trigger | mix | auto | flat | sync
temperature_source = "/amdcpu/0/temperature/0"
points = [{ temp = 40.0, speed = 20.0 }, { temp = 60.0, speed = 45.0 }, { temp = 85.0, speed = 100.0 }]
hysteresis = { up_c = 2.0, down_c = 2.0, response_up_ticks = 1, response_down_ticks = 1, ignore_at_limits = true }

[[curves]]
name = "System"
mode = "percent"
type = "linear"
temperature_source = "/lpc/nct6687d/temperature/0"
min_temp = 35.0
max_temp = 60.0
min_speed = 30.0
max_speed = 80.0
hysteresis = { up_c = 2.0, down_c = 2.0 }

[[curves]]
name = "Case"
mode = "percent"
type = "mix"
function = "max"                  # max | min | average | sum | subtract
curves = ["CPU", "System"]

# ── 自定义传感器 ──────────────────────────────────────────────────────
[[custom_sensors]]
name = "CPU 平滑"
kind = "time_average"             # mix | time_average | offset | file
sensor = "/amdcpu/0/temperature/0"
window = 5

# ── 控制点 ───────────────────────────────────────────────────────────
[[controls]]
id = "/lpc/nct6687d/control/0"    # 硬件标识，见 `limefan list-sensors`
name = "CPU Fan"
enabled = true
curve = "CPU"
paired_rpm = "/lpc/nct6687d/fan/0"
offset = 0.0
minimum_percent = 0.0
start_percent = 30.0
stop_percent = 20.0
step_up = 8.0
step_down = 8.0
force_apply = false
failsafe_after_ticks = 3
# failsafe_percent = 80.0         # 可省略；省略 = 输入丢失时交还固件
# calibration = [                 # 可省略；有校准才能用 rpm 模式
#   { percent = 20, rpm = 400 },
#   { percent = 40, rpm = 800, avoid = true },
#   { percent = 100, rpm = 2000 },
# ]

# ── 传感器改名 / 隐藏 ─────────────────────────────────────────────────
[[sensor_overrides]]
id = "/amdcpu/0/temperature/0"
name = "处理器"
hidden = false
```

## 字段速查

### 曲线通用

| 字段 | 类型 | 说明 |
|---|---|---|
| `name` | string | 曲线名，也是 `mix` 引用它的键；必须唯一 |
| `mode` | `percent` \| `rpm` | 输出单位。`rpm` 需要该控制点有校准表 |
| `type` | 见下 | 曲线类型 |
| `temperature_source` | string | 温度源 id，可以是硬件传感器或自定义传感器的名字 |

| `type` | 专有字段 |
|---|---|
| `linear` | `min_temp`, `max_temp`, `min_speed`, `max_speed`, `hysteresis` |
| `graph` | `points`（`{temp, speed}` 数组，按温度排序）, `hysteresis` |
| `trigger` | `idle_temp`, `load_temp`, `idle_speed`, `load_speed`, `response_up_ticks`, `response_down_ticks` |
| `mix` | `function`, `curves`（曲线名数组） |
| `auto` | `idle_temp`, `load_temp`, `min_speed`, `max_speed`, `step`, `deadband`, `response_ticks` |
| `flat` | `percent` |
| `sync` | `control`（控制点 id）, `offset`, `proportional` |

`hysteresis` 内联表：`up_c` / `down_c`（°C）、`response_up_ticks` / `response_down_ticks`
（控制周期数）、`ignore_at_limits`（越界时跳过迟滞）。

### 控制点

| 字段 | 默认 | 说明 |
|---|---|---|
| `id` | 必填 | 硬件标识，**不要手写**，从 `limefan list-sensors` 复制 |
| `name` | 空 | 显示名 |
| `enabled` | `false` | 关闭时立即把控制权交还固件 |
| `curve` | 无 | 绑定的曲线名；省略且非手动 → 该控制点不生效 |
| `manual` / `manual_percent` | `false` / `50.0` | 手动模式，忽略曲线 |
| `offset` | `0.0` | 加在曲线输出上，**在** clamp 之前 |
| `minimum_percent` | `0.0` | 硬下限，手动模式同样生效 |
| `start_percent` | `0.0` | 起动脉冲值；**为 0 时 `stop_percent` 不生效** |
| `stop_percent` | `0.0` | 目标低于它直接写 0；必须 ≤ `start_percent` |
| `step_up` / `step_down` | `8.0` | 每个控制周期允许的最大变化量 |
| `force_apply` | `false` | 检测到别的程序抢写时主动抢回控制权 |
| `paired_rpm` | 无 | 配对的转速传感器 |
| `calibration` | 空 | `{percent, rpm, avoid}` 数组，按 percent 升序 |
| `failsafe_percent` | 无 | 省略 = 输入丢失时交还固件（更安全） |
| `failsafe_after_ticks` | `3` | 兜底生效前允许连续丢失几个周期 |

## 能省就省

所有字段都有默认值，写配置时只写你要改的——**唯一的例外是 `type = "graph"` 的 `points`**：
省略它等于让软件用一条你没写过的曲线去控风扇，所以这里宁可报
`missing field points` 也不静默替换。

```toml
[[controls]]
id = "/lpc/nct6687d/control/0"
enabled = true
curve = "CPU"
```

这是完全合法的。`limefan profile show` 会把"补全默认值之后"的完整形式打印出来，
想看清楚某个字段当前是什么值就用它。

## 校验

`limefan validate` 会逐条列出问题，**不会**因为有问题就拒绝启动。分级：

| 级别 | 例子 | 后果 |
|---|---|---|
| error | 绑定了不存在的曲线、`stop_percent > start_percent`、曲线成环、`graph` 只有一个点 | 该条目不生效 |
| warning | 温度源在当前硬件上不存在、控制点不在硬件上、没绑定曲线却启用了 | 该条目不生效，其余照常 |

程序永远会启动，风扇永远有曲线可用——最坏的情况是某个控制点不激活，
那时控制权交还固件（BIOS 缺省曲线），不会有"没人管风扇"的状态。

## 版本迁移

文件里的 `format_version` 决定要走哪条迁移链。迁移函数作用在**原始 TOML 表**上，
所以可以改名、拆字段、补默认值，不受内部结构变化影响。

* 文件缺 `format_version`：按**当前版本**处理。我们自己写出的文件永远带版本号，
  缺版本号的只可能是手写片段，把它当成古代格式拒绝加载对用户毫无帮助。
* 版本**高于**本程序支持：报错并提示升级（不尝试猜测）。
* 版本低于本程序支持的最低版本：报错并提示重新生成。

迁移失败时会明确指出"从版本 N 升级到 N+1 失败"以及具体原因，
不会抛一个无从下手的解析错误。

## 多配置档

```bash
limefan profile init --name 静音      # 从示例配置创建
limefan profile list                  # 看全部（含曲线/控制点数量，读不动的会标出来）
limefan profile use 渲染              # 切换当前配置档
limefan profile show 渲染             # 打印规范化后的完整 TOML
limefan profile rename 渲染 视频导出
limefan profile delete 静音 --yes
```

也可以在命令行里临时指定，不改变"当前"：

```bash
limefan validate --profile 渲染
limefan sim --profile 渲染 --ticks 20
limefan sim --path /tmp/试验.toml
```

**profile 名的校验很严**（拒绝路径分隔符、控制字符、Windows 保留名、首尾点号）。
名字会参与路径拼接，放松校验等于开了一个目录穿越的口子；而我们也不做
"过滤掉坏字符"这种看起来友好的处理——静默改名字会让用户困惑。
