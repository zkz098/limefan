# 硬件支持矩阵

> 这一页记录**实际验证过**的硬件。没有真机验证过的条目不要写进来。
>
> 目标平台：Windows 10 1809+ / 11，x64。驱动：**PawnIO**（不提供 WinRing0 回退）。

## 图例

| 标记 | 含义 |
|---|---|
| ✅ | 在真机上验证通过 |
| ⚠️ | 能工作，但有已知限制（见备注） |
| ❌ | 验证失败 |
| — | 尚未验证 |

---

## 主板（Super I/O）

| 主板 | 芯片 | 温度 | 转速 | PWM 控制 | 自动校准 | 验证者 / 日期 |
|---|---|---|---|---|---|---|
| ASUS ROG STRIX B850-G GAMING WIFI S | Nuvoton **NCT6701D** | ✅ 6 个 | ✅ 7 个 | ✅ 7 个 | ✅ | 2026-10，AM5 / Ryzen 7 9700X |

### 这台机器上的具体情况

```
主板        ASUS ROG STRIX B850-G GAMING WIFI S（AM5，BIOS 1681）
Super I/O   Nuvoton NCT6701D
控制点      /lpc/nct6701d/0/control/0..6   ← 7 个，全部可写
转速        /lpc/nct6701d/0/fan/0..6       ← 7 个
温度        /lpc/nct6701d/0/temperature/1..6
CPU 温度    /amdcpu/0/temperature/2  Core (Tctl/Tdie)
            /amdcpu/0/temperature/3  CCD1 (Tdie)
内存温度    /memory/dimm/{1,3}/temperature/0
GPU         /gpu-nvidia/0/{control/1,fan/1,temperature/0,3}
            /gpu-amd/0/temperature/4
```

### 实测读数（2026-10，空闲状态）

```
温度  /amdcpu/0/temperature/2   58.0 °C     CPU Tctl/Tdie
      /amdcpu/0/temperature/3   54.6 °C     CCD1
      /lpc/nct6701d/0/temperature/1   40.5 °C   ← adopt 挑中的"主板"
      /lpc/nct6701d/0/temperature/2   38.0 °C
      /lpc/nct6701d/0/temperature/3    3.0 °C   ← 没接的传感器
      /lpc/nct6701d/0/temperature/4    6.0 °C   ← 没接的传感器
      /lpc/nct6701d/0/temperature/5   18.0 °C
      /lpc/nct6701d/0/temperature/6   26.0 °C
      /memory/dimm/{1,3}/temperature/0  40.8 / 39.5 °C   ← 真实的内存温度
      /memory/dimm/{1,3}/temperature/{1..5}  0.2 / 0.0 / 55.0 / 0.0 / 85.0
                                              ← 上限/分辨率寄存器，**不是温度**
转速  /lpc/nct6701d/0/fan/0..3   1013 / 1032 / 593 / 782 rpm
      /lpc/nct6701d/0/fan/4,5     0 rpm（没接）
      /lpc/nct6701d/0/fan/6       2807 rpm（水冷泵或 CPU 风扇）
占空比（BIOS Q-Fan 当时的设置）
      control/0..3 = 30%，control/4,5 = 60%，control/6 = 96%
```

**实测控制效果**（`sim --backend lhm --apply --ticks 10`）：

```
tick  曲线输入   曲线                    Fan #1        Fan #2        ...   Fan #7
   1  85.0    Board=37 CPU=28 Case=37  37%→33%/1069  36%→28%/602  ...  85%→93%/2744
   4  85.0    ...                     37%→36%/1069  37%→36%/602  ...  61%→69%/2744
  10  85.0    ...                     37%→36%/1106  37%→36%/602  ...  37%→36%/2668
```

* 目标值一步到位（首次以硬件读数为起点），步进限幅生效（BIOS 原本 96% → 每 tick -8%）；
* 转速跟着占空比变化，`Fan #7` 从 2744 降到 2668 rpm；
* 退出时控制权交还固件（占空比读回"读不到"）。

### 实测自动校准（`calibrate /lpc/nct6701d/0/control/0 --yes --fast --interval-ms 400`）

62 秒跑完，结果：

```
   1% →      0 rpm      启动点 13%     停止点 7%
  10% →    510 rpm      转速范围 0 – 2090 rpm
  20% →    769 rpm
  30% →   1015 rpm      台阶顺序：100 → 90 → … → 10 → 1（停转）
  40% →   1232 rpm                    → 4 → 7（找到启动点）→ 收尾 70%
  50% →   1396 rpm
  60% →   1583 rpm
  70% →   1718 rpm
  80% →   1856 rpm
  90% →   1948 rpm
 100% →   2090 rpm
```

观察到的行为与规格一致：

* **稳定性判定**：100% 时 `1076 → 1209 → 1209 → 1772 → 2052 → 2080 → 2080`，
  靠窗口内回归斜率在 2080 附近判定稳定（而不是"相邻两点差很小"——那会被
  这一串 1076/1772 的跳变骗过去）；
* **台阶内部转速在降**（90% 那一级 2090 → 1948），记录的是稳定窗口的**均值**
  （1948）而不是瞬态值；
* **停转被正确识别**：1% 时先读到 499、下一 tick 读到 0 → 记录 `1% → 0 rpm`；
* **启动点 = 7 + 6 = 13%**，**停止点 = 1 + 6 = 7%**，`start > stop` 成立；
* 表单调递增，`% → RPM` 在低占空比段非常陡（1%→10% 涨 510 rpm），
  高段很平（90%→100% 只涨 142 rpm）—— 这正是需要校准而不是假设线性的原因。

**已知限制**

* **温度传感器只有通用名字**（`Temperature #1`…`#6`）。LHM 的主板表里没有这块板子，
  于是走了通用 Nuvoton 布局。哪一个是主板温度、哪一个是 VRM，需要对着数值自己判断
  （`limefan hardware snapshot`），然后可以用 `[[sensor_overrides]]` 改名。
* **温度索引 0 没有出现**（LHM 通用布局里的 `CPU Core`）。NCT6701D 上那一路没有
  被激活，不影响使用 —— CPU 温度走 AMD SMU 那条路。
* 显卡风扇控制点**默认不由 `hardware adopt` 启用**：显卡通路（NVAPI/ADLX）与主板
  完全不同，有各自的最小占空比与 0-RPM 交还逻辑，还没在真机上验证。
* `adopt` 会把**全部**主板风扇绑到同一条曲线。这台机器上 `fan/6` 是 2807 rpm
  （水冷泵或 CPU 风扇），被拉到 37% 可能不合适 —— 生成配置后要按实际接线改。
* `fan/4`、`fan/5` 没接风扇（0 rpm）。`adopt` 仍然会给它们建控制点，
  写进去也无害（芯片上那些通道本来就是空的）。
* **`fan/6` 是水泵**（2807 rpm）。`adopt` 把它和机箱风扇一起绑到 `Case` 曲线，
  于是泵被拉到 37% —— 这是不对的。水泵通常应当定速或跟随 CPU 温度。
  计划中的改进：校准之后能自动识别"像泵"的通道（`% → RPM` 曲线很平、
  满速转速高），并在 `adopt`/UI 里给出提示。

### 排查过的两个坑（都记在 `docs/implementation-plan.md` §9.5）

1. **主板传感器整组消失**，重启后恢复。LHM 的 SuperIO 检测被
   `Mutexes.WaitIsaBus(100)` 包着，拿不到 ISA 总线互斥体就整段跳过 Detect，
   **完全静默**。所以「有别的监控软件在跑」会让主板传感器凭空消失。
   为此 sidecar 现在会在握手时把这种情况翻译成一句可操作的提示。
2. **枚举传感器前必须先 `Update()`**。LHM 的 `IHardware.Sensors` 只返回**已激活**的
   传感器，而 SuperIO 的温度/风扇是在 `Update()` 里才被激活的（构造函数只激活 Control）。
   不先更新一次，第一次枚举会漏掉全部主板温度和转速 —— 症状是「主板只有控制点、
   配对转速全空」。这个 bug 模拟后端永远测不出来。

---

## CPU

| 平台 | 温度 | 验证 |
|---|---|---|
| AMD Zen 5（Ryzen 7 9700X，AM5） | ✅ Tctl/Tdie + CCD1 | 2026-10 |
| AMD Zen 2/3/4 | — | 与 Zen 5 同一条 SMN 通路，预期可用 |
| Intel | — | 走 MSR（`IntelMSR` 模块），未验证 |

---

## 显卡

| 厂商 | 温度 | 转速 | 风扇控制 |
|---|---|---|---|
| NVIDIA RTX 50 系 | ✅ GPU Core / Memory Junction | ✅ | — 通路已识别，未验证 |
| AMD Radeon（核显 / 独显） | ✅ VR SoC | — | — |

---

## 内存温度（SPD）

| 内存 | 温度 | 备注 |
|---|---|---|
| Kingbank DDR5 | ✅ `temperature/0` | 同一根条子还会报出若干"上限/分辨率"传感器（`Thermal Sensor Low Limit` 等），**不是真实温度**，选温度源时不要选它们 |

---

## 已知的环境约束

| 约束 | 说明 |
|---|---|
| 必须管理员运行 | PawnIO 的设备需要提权。sidecar 会在握手时自报「已提权 / 未提权」 |
| 需要 PawnIO | 注册表里有 PawnIO 不等于设备能打开。sidecar 会直接开一次设备并自报「设备可用 / 不可用」+ Win32 错误码 |
| 与其它监控软件共存 | 它们可能占着 `Global\Access_ISABUS.HTP.Method`，导致主板传感器消失。sidecar 会提示；关掉它们再试 |
| 不提供 WinRing0 | 已被 Defender 拉黑（`VulnerableDriver:WinNT/Winring0`），`deny.toml` 里永久禁用 |

## 怎么贡献一台机器

1. `limefan --spawn-sidecar hardware report > report.txt`
2. `limefan --spawn-sidecar hardware list`
3. `limefan --spawn-sidecar hardware doctor`
4. 把这三份输出附在 issue 里，并说明主板型号、Super I/O 芯片、验证到了哪一步

---

## 3. NCT6701D 的寄存器事实（b3/b4 的依据）

这些是**硬件事实**（哪个寄存器是芯片 ID、基址放在哪），来源：

* PawnIO `LpcIO` 模块源码（LGPL-2.1）—— 端口 I/O 原语与 BAR 发现规则；
* LibreHardwareMonitor 的芯片识别表（MPL-2.0）—— **只当规格参考读，不复制代码**；
* 公开数据手册。

| 项 | 值 |
|---|---|
| 芯片 ID（reg `0x20`） | `0xD8` |
| 版本（reg `0x21`） | `0x06`（本机 BIOS 1681） |
| 配置端口对 | slot 0 = `0x2E/0x2F`，slot 1 = `0x4E/0x4F` |
| 硬件监控 LDN | `0x0B` |
| 逻辑设备激活寄存器 | `0x30`（`0x01` = 启用） |
| 运行时基址 | `0x60/0x61`（word，大端） |
| **备用运行时基址** | `0x64/0x65`（word） |
| 厂商标识 | `0x23/0x24`（Fintek 是 `0x1934`） |

**初始化顺序不能改**（`find_bars` 会把 LDN 留在 0xFE 上，之后必须重新选 LDN）：

```text
find_bars()            遍历 LDN 0..0xFE 找基址 → LDN 留在 0xFE
select_ldn(0x0B)       必须重新选回硬件监控逻辑设备
inb(0x30)              为 0 就写 0x01（NCT6701D 的固件可能把它关着）
inw(0x60) ×2           中间要等 1 ms，否则两次读到的是同一个残值
inw(0x64) ×2           D8 家族可能只从备用地址对暴露基址
inw(0x23)              厂商标识（Fintek 是 0x1934）
关 I/O 空间锁
```

三条容易踩的：

1. **运行时基址可能只在 `0x64/0x65` 里。** D8 家族（含 NCT6701D）的固件会把
   `0x60` 读成 `0x0000`；此时必须回退到备用地址对。判据是
   `address == verify && (address < 0x100 || (address & 0xF007) != 0)`。
   只读 `0x60` 就放弃 = 在这台机器上直接失败。
2. **硬件监控逻辑设备可能被固件关着。** 选完 LDN 之后要检查 `0x30`，
   为 0 就写 `0x01`。
3. **基址要读两次。** 第一次可能是残值，两次相同才认为稳定。

`find_bars` 之后才允许访问扩展寄存器，而且**只有已发现的那几个 8 字节对齐范围**；
`LpcIO` 的 `is_port_allowed` 还会拒绝 PCI 配置端口 `0x0CF8..=0x0CFF`，并额外放行
`0x25C/0x25D`（ASUS EC，但那个端口被官方驱动用内核互斥体占着，别去碰）。

### 3.1 NCT6701D 的寄存器表（已实现）

`crates/limefan-backend-pawnio/src/superio/nct67xx.rs` 里的表，全部有测试：

| 用途 | 寄存器 |
|---|---|
| 风扇转速计数（7 路，13 位） | `0x4B0, 0x4B2, 0x4B4, 0x4B6, 0x4B8, 0x4BA, 0x4CC` |
| PWM 控制模式（写 0 = 手动） | `0x102, 0x202, 0x302, 0x802, 0x902, 0xA02, 0xB02` |
| PWM 命令（写入占空比） | `0x109, 0x209, 0x309, 0x809, 0x909, 0xA09, 0xB09` |
| PWM 输出（读回占空比） | `0x001, 0x003, 0x011, 0x013, 0x015, 0x017, 0x029` |
| 温度（28 路表，见源码） | `0x073, 0x490..0x495, 0x027, 0x672..0x67A, 0x405..0x408, 0x150, 0x670, 0x419, 0x41A, 0x4F4, 0x4F5, 0x07B, 0x409, 0x4A2` |

三条解码规则（错了就会得到"能跑但读数全错"的后端）：

* **转速是 13 位**：`(high << 5) | (low & 0x1F)`；`>= 0x1FFF` 表示"没转"（合法的 0），
  `< 0x15` 表示"读不到"；`rpm = 1.35e6 / count`。
* **温度**：单字节有符号，`0x00 / 0xA0 / 0x7E..=0x80` 是无效值（分别对应"没接"、
  "传感器故障"、保留值），其余按有符号字节。**NCT6701D 没有半度位。**
* **占空比**：`raw * 100 / 255`；写入时**截断**而不是四舍五入（与真机驱动一致，
  否则 70% 会差 1 个 LSB）。

温度表的"源"机制（最容易看漏的一条）：某些通道由固件决定接的是什么，
要读一个"源寄存器"才知道；而且值来自**触发读取的那个表项的寄存器**，
记在**声明了该源的表项**上。所以当 index 0 的源寄存器说"这一路是 CPUTIN"时，
`0x073` 会成为 index 1 的读数来源，而 index 0 自己是空的。

### 3.2 怎么连上驱动（不需要 DLL）

`PawnIOLib.dll` 只是一个薄包装：它自己也打开同一个设备对象、发同样的 IOCTL。
走 DLL 会引入"安装程序没把它加进 PATH"这类纯粹的麻烦（本机就是这样，
`LoadLibraryExW` 直接失败，而驱动装得好好的）。

所以默认直接对设备对象说话：

| 项 | 值 |
|---|---|
| 设备对象 | `\\?\GLOBALROOT\Device\PawnIO`（读写打开，需要管理员） |
| 加载模块 | IOCTL `0xA1B22084`，输入 = 模块 blob |
| 执行函数 | IOCTL `0xA1B22104`，输入 = 32 字节函数名 + `u64` 小端参数 |
| 输出 | `DeviceIoControl` 写回的字节数 ÷ 8 = 写进了几个 `u64` |

`PawnIOLib.dll` 仍然作为后备（搜索顺序：环境变量 → 程序同目录 →
`%ProgramFiles%\PawnIO\` → 按名字走 PATH），出错时会把**试过的每个位置**列出来。

### 3.3 真机 fixture

`crates/limefan-backend-pawnio/tests/fixtures/nct6701d-real.jsonl` 是**真机录制**
（ASUS ROG STRIX B850-G + NCT6701D，BIOS 1681）：241 条寄存器访问，覆盖
探测 → 初始化 → 温度通道发现 → 一次采样。CI 里回放它不需要那块主板、
也不需要 PawnIO。

录制方式：

```powershell
.\limefan.exe hardware probe --record nct6701d-real.jsonl
```

回放断言在 `tests/fixture_replay.rs`，包含真机上的这些行为：

| 现象 | 说明 |
|---|---|
| 运行时基址 `0x0290` | 来自配置空间 `0x60`（不是 `0x64` 备用对） |
| `fan/4`、`fan/5` 读 0 | 没接风扇 —— 0 是**合法读数**，不是"读不到" |
| `fan/6` = 2738 rpm | 水泵（转速高、曲线平，`looks_like_pump` 的样本） |
| `#7` 读 `0x678` | 固件把这一路说成 AUXTIN4，值就落到声明 AUXTIN4 的表项上 |
| `#21` 读 `0x073` | 同上：固件说 `0x073` 是 PECI_0_CAL |
| `#26`/`#27` 有值 | 没有"源寄存器"的固定通道（44 °C / 12 °C，后者是浮空输入） |
| `findBars` 之后重新选 LDN | fixture 里能看到 `superioOutb(0x07, 0x0B)` 排在 `findBars` 之后 |

**与 LHM 0.9.6 的寄存器表不同**（真机实测确认）：LHM **0.9.6** 把 NCT6701D 归到
6793D/6795D 那一支（GROUP A），温度主寄存器是 `0x075/0x077/0x079/0x07B/0x07D/0x4A0`
（半度位在 `0x076/0x078/0x07A/...`），`0x491/0x490/0x492/...` 只是**第二遍的备用寄存器**；
LHM **master** 后来给 NCT6701D 加了专用表，直接读 `0x491/0x490/0x492/0x493/0x494/0x495`。
**我们用的是 master 的表**，理由是实测数据：

```
0x075 CPUTIN 主  = 60      0x491 CPUTIN   = 36
0x077 SYSTIN 主  = 60      0x490 SYSTIN   = 34
0x079 AUXTIN0 主 = 60      0x492 AUXTIN0  = 26
0x4A0 AUXTIN3 主 = 60      0x495 AUXTIN3  = 26
0x073 PECI_0     = 60      0x493 AUXTIN1  =  6
                           0x494 AUXTIN2  = 18
```

五个独立传感器读出**一模一样**的 60.0 °C 不是真实主板的行为；而 master 那组是六个
互不相同、且合理的值（`0x409` 还会随 CPU 负载从 44 跳到 72）。
另外 0.9.6 那支的注释自己写着 *Defaulting to this group if map is less feature-rich* ——
它从没为这颗芯片验证过。

复现方式：`limefan hardware probe --dump-temps`（把两套候选寄存器都读出来）。
`limefan hardware compare` 会把这几路标成「LHM 版本差异」，**不计入容差**。

**与 LHM 的传感器集合也不同**：LHM 的传感器清单来自 `SuperIOHardware` 里按芯片写的
静态表（NCT6701D 只列 6 路，就是下标 1..6），而我们是按固件实际报告的有效通道来列
（10 路）。**下标 1..6 两边完全对应**（同一批寄存器、同一套 id），所以
`hardware compare` 能逐条配对；多出来的那几路 LHM 不暴露。

### 3.4 支持哪些芯片

| 家族 | 芯片 | 访问方式 | 控制点 | 可信度 |
|---|---|---|---|---|
| Nuvoton NCT67xx | **NCT6701D** | banked | 7 | ✅ **真机验证过** |
| Nuvoton NCT67xx | NCT6779D | banked | 6 | 表来自上游，未验证 |
| Nuvoton NCT67xx | NCT6791D / 6792D / 6792DA / 6793D / 6795D | banked | 6 | 表来自上游，未验证 |
| Nuvoton NCT67xx | NCT6796D / 6796DR / 6797D / 6798D / 6799D | banked | 7 | 表来自上游，未验证 |
| Nuvoton NCT67xx | NCT6796DS / NCT5585D | banked | 7 | 表来自上游，未验证 |
| Nuvoton NCT668x | NCT6683D / 6686D / 6687D / 6687DR | EC 空间 | **只读** | PWM 写入语义未确认 |
| — | NCT6771F / 6776F / 610XD / IT87xx / Fintek | — | — | **只识别，不支持** |

`limefan hardware backend` 会打印 `--backend auto` 的选择与理由；
`limefan hardware probe --dump-temps` 用来核对表（这是发现 NCT6701D 表版本差异的工具）。

**为什么 NCT668x 只读**：它的 PWM 写入要走一套"fan configuration phase"握手
（`FAN_PWM_REQUEST_REG` + 每路的模式位映射），而上游自己都写着
"Not sure of next 8, MSI won't provide info"。**读错的代价是数值不对，
写错的代价是转错风扇** —— 两者不对等，所以在真机上确认之前不写。

### 3.5 ISA 总线互斥体

`LpcIO` 的每个 ioctl 文档都写着：调用前应当持有
`\BaseNamedObjects\Access_ISABUS.HTP.Method`。这是 Super I/O 配置寄存器访问的
**进程间**互斥体，HWiNFO / AIDA64 等也用它。不遵守的后果是两个程序同时改配置寄存器、
读到对方的中间状态 —— 表现是读数乱跳，甚至写错寄存器。

b3 要把它接上：抢不到就**不做任何写操作**（读也最好等一等）。
