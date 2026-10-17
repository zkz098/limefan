import re, pathlib

SRC = pathlib.Path("/tmp/Nct677X.cs").read_text().splitlines()

SOURCES = {
    "SYSTIN": "Systin", "CPUTIN": "Cputin",
    "AUXTIN": "Auxtin(0)",
    "AUXTIN0": "Auxtin(0)", "AUXTIN1": "Auxtin(1)", "AUXTIN2": "Auxtin(2)",
    "AUXTIN3": "Auxtin(3)", "AUXTIN4": "Auxtin(4)", "AUXTIN5": "Auxtin(5)",
    "TSENSOR": "Tsensor",
    "SMBUSMASTER0": "SmbusMaster(0)", "SMBUSMASTER1": "SmbusMaster(1)",
    "PECI_0": "Pecu(0)", "PECI_1": "Pecu(1)",
    "PCH_CHIP_CPU_MAX_TEMP": "PchChipCpuMax", "PCH_CHIP_TEMP": "PchChip",
    "PCH_CPU_TEMP": "PchCpu", "PCH_MCH_TEMP": "PchMch",
    "AGENT0_DIMM0": "AgentDimm(0)", "AGENT0_DIMM1": "AgentDimm(1)",
    "AGENT1_DIMM0": "AgentDimm(2)", "AGENT1_DIMM1": "AgentDimm(3)",
    "BYTE_TEMP0": "ByteTemp(0)", "BYTE_TEMP1": "ByteTemp(1)",
    "PECI_0_CAL": "PecuCal(0)", "PECI_1_CAL": "PecuCal(1)",
    "VIRTUAL_TEMP": "None", "SPARE_TEMP": "SpareTemp(0)", "SPARE_TEMP2": "SpareTemp(1)",
}

def split_args(text):
    parts, depth, cur = [], 0, ""
    for ch in text:
        if ch == '(':
            depth += 1
        if ch == ')':
            depth -= 1
        if ch == ',' and depth == 0:
            parts.append(cur.strip()); cur = ""
        else:
            cur += ch
    if cur.strip():
        parts.append(cur.strip())
    return parts

def rows_from(start):
    rows, i = [], start
    while i < len(SRC):
        line = SRC[i].strip()
        if line.startswith("});") or line.startswith("];"):
            break
        m = re.match(r'new\s*\(?TemperatureSourceData\)?\s*\((.*?)\)\s*,?\s*(?://.*)?$', line)
        if not m:
            m = re.match(r'new\s*\((.*?)\)\s*,?\s*(?://.*)?$', line)
        if m:
            parts = split_args(m.group(1))
            # 归一化 named 参数
            positional, named = [], {}
            for p in parts:
                if ":" in p and not p.startswith("Source") and not p.startswith("null"):
                    k, v = p.split(":", 1)
                    named[k.strip()] = v.strip()
                else:
                    positional.append(p)
            src = positional[0] if positional else "null"
            reg = positional[1] if len(positional) > 1 else named.get("register", "0")
            half_reg = positional[2] if len(positional) > 2 else named.get("halfRegister", "0")
            half_bit = positional[3] if len(positional) > 3 else named.get("halfBit", "-1")
            src_reg = positional[4] if len(positional) > 4 else named.get("sourceRegister", "0")
            alt = positional[5] if len(positional) > 5 else named.get("alternateRegister", "0")
            rows.append((src, reg, half_reg, half_bit, src_reg, alt))
        i += 1
    return rows

def find_table(anchor_case):
    """找到 `case Chip.<anchor_case>:` 之后的第一个 AddRange。"""
    for i, line in enumerate(SRC):
        if re.match(r'\s*case Chip\.%s:\s*$' % anchor_case, line):
            j = i + 1
            while j < len(SRC) and j < i + 12:
                if "AddRange" in SRC[j]:
                    return rows_from(j + 1)
                j += 1
    raise SystemExit(f"找不到 {anchor_case}")

def find_default_table():
    """上游的 default 表：紧跟 NCT5585D 那一块之后的 default。"""
    for i, line in enumerate(SRC):
        if line.strip() == "default:" and i > 440:
            j = i + 1
            while j < len(SRC) and "AddRange" not in SRC[j]:
                j += 1
            rows = rows_from(j + 1)
            if rows:
                return rows
    raise SystemExit("找不到 default")

def find_668x_table(anchor):
    """668x 用的是 `_temperaturesSource = [ new TemperatureSourceData(null, 0x100), ... ]`"""
    for i, line in enumerate(SRC):
        if re.match(r'\s*case Chip\.%s:\s*$' % anchor, line):
            j = i + 1
            while j < len(SRC) and "_temperaturesSource" not in SRC[j]:
                j += 1
            rows, k = [], j
            while k < len(SRC):
                m = re.match(r'new TemperatureSourceData\((.*?)\),?\s*(?://.*)?$', SRC[k].strip())
                if m:
                    parts = split_args(m.group(1))
                    reg = int(parts[1], 16)
                    # 668x 的半度位在**下一个寄存器**的 bit 7（上游：`(ReadByte(reg+1) >> 7) & 1`）
                    rows.append((parts[0], parts[1], hex(reg + 1), "7", "0", "0"))
                if SRC[k].strip().startswith("];"):
                    break
                k += 1
            return rows
    raise SystemExit(f"找不到 {anchor}")

def emit(name, doc, rows):
    out = [f"/// {doc}", f"pub static {name}: &[TemperatureSpec] = &["]
    for src, reg, half_reg, half_bit, src_reg, alt in rows:
        source = "TempSource::None" if src == "null" else "TempSource::" + SOURCES[src.split(".")[-1]]
        r = int(reg, 16)
        sr = int(src_reg, 16)
        a = int(alt, 16)
        hb = int(half_bit)
        hr = int(half_reg, 16)
        if hb >= 0:
            out.append(f"    TemperatureSpec::half({r:#06x}, {source}, {hr:#06x}, {hb}, {sr:#06x}, {a:#06x}),")
        else:
            out.append(f"    TemperatureSpec::byte({r:#06x}, {source}, {sr:#06x}, {a:#06x}),")
    out.append("];")
    return "\n".join(out)

tables = [
    ("NCT6701D_TEMPERATURES", "NCT6701D：专用表（`0x491/0x490/0x492..`，单字节有符号）。**已在真机上验证。**", find_table("NCT6701D")),
    ("GROUP_A_TEMPERATURES", "GROUP A：NCT6791D / 6792D / 6792DA / 6793D / 6795D。半度位在 +1 的 bit 7。", find_table("NCT6793D")),
    ("GROUP_B_TEMPERATURES", "GROUP B：NCT6796D / 6796DR / 6797D。", find_table("NCT6796D")),
    ("GROUP_B2_TEMPERATURES", "GROUP B'：NCT6798D / 6799D（比 GROUP B 多一路 TSENSOR）。", find_table("NCT6798D")),
    ("NCT6796DS_TEMPERATURES", "NCT6796DS：表很短，上游只列了 11 路。", find_table("NCT6796DS")),
    ("NCT5585D_TEMPERATURES", "NCT5585D：表更短（4 路）。", find_table("NCT5585D")),
    ("DEFAULT_TEMPERATURES", "上游的 default 表：NCT6779D 用它（7 路）。", find_default_table()),
    ("NCT668X_TEMPERATURES", "NCT6683D / 6686D / 6687D：11 路，寄存器步长 2，没有源寄存器。", find_668x_table("NCT6683D")),
    ("NCT6687DR_TEMPERATURES", "NCT6687DR：7 路。", find_668x_table("NCT6687DR")),
]

out = ['''// SPDX-License-Identifier: GPL-3.0-or-later
//! Nuvoton 各芯片的温度表。
//!
//! **本文件由脚本生成**（见 `tools/gen-nuvoton-tables.py`），不要手改 ——
//! 手抄寄存器地址是这一层最容易犯的错，而错了会得到"能跑但读数全错"的后端。
//!
//! 出处：LibreHardwareMonitor master 的 `Nct677X.cs`（MPL-2.0）。
//! 按 `docs/m2-plan.md` §2.4 的约定，上游实现**只当规格参考读**，不复制代码；
//! 这里抄的是"哪个寄存器是哪个传感器"这类硬件事实。
//!
//! 重新生成：
//!
//! ```bash
//! curl -sL -o /tmp/Nct677X.cs \\
//!   https://raw.githubusercontent.com/LibreHardwareMonitor/LibreHardwareMonitor/master/\\
//! LibreHardwareMonitorLib/Hardware/Motherboard/Lpc/Nct677X.cs
//! python3 tools/gen-nuvoton-tables.py > crates/limefan-backend-pawnio/src/superio/tables.rs
//! ```
//!
//! 生成之后**必须**用真机核对（`limefan hardware probe --dump-temps`）：
//! 表来自上游不等于表对这颗芯片是对的 —— NCT6701D 就是活例子
//! （0.9.6 把它归到别的组，五路读出一模一样的 60 °C）。

use super::nct67xx::{TempSource, TemperatureSpec};
''']
for name, doc, rows in tables:
    out.append(emit(name, doc, rows))
    out.append("")
pathlib.Path("crates/limefan-backend-pawnio/src/superio/tables.rs").write_text("\n".join(out) + "\n")
print("生成完成")
for name, doc, rows in tables:
    print(f"  {name}: {len(rows)} 行")
