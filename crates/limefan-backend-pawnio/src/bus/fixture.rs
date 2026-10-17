// SPDX-License-Identifier: GPL-3.0-or-later
//! 录制 / 回放：把真机上的寄存器对话变成可回归的资产。
//!
//! # 为什么这是"核心资产"
//!
//! 芯片驱动的正确性只能靠"与真机一致"来定义。而我们手上永远只有**一台**主板、
//! 一个固件版本。用户报"我这块 B650 读不到温度"时，我们需要的是**他机器上的那次
//! 对话**，而不是一句描述。
//!
//! 于是：
//!
//! * [`Recorder`] 包住任意总线，把每一次访问（含读到的值）录成 [`BusOp`]；
//! * [`Fixture`] 是这份录音 + 元信息（后端、驱动版本、芯片、谁录的），
//!   序列化成 **JSONL**（一行一条，便于 diff 与人工查看）；
//! * [`ReplayBus`] 按录音逐条应答：驱动问的每一条都必须在录音里**按顺序**出现，
//!   读到值也必须一致。对不上就报 [`BusError::Replay`]，并指出第几条 ——
//!   这正是"驱动逻辑被改坏了"与"fixture 过时了"的分界线。
//!
//! # 一条 fixture 的用途
//!
//! ```text
//! 真机：  Recorder<PawnIoBus> → fixture.jsonl
//! CI：    ReplayBus::from_jsonl(fixture) → 芯片驱动 → 断言型号/温度/转速
//! ```
//!
//! 新增一块芯片支持时，第一件事就是在真机上录一份 fixture；它同时是
//! "我们真的测过这块芯片"的证据。

use std::io::{BufRead, BufReader, Write};
use std::path::Path;

use super::{BusError, BusOp, RegisterBus};

/// 录制/回放文件的元信息。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FixtureHeader {
    /// fixture 名字（一般用芯片 + 主板型号）。
    pub name: String,
    /// 用哪个后端录的（`pawnio` / `lhm`）。
    pub backend: String,
    /// 驱动版本（例如 PawnIO 的 `2.2.0`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,
    /// 识别出的芯片（例如 `NCT6701D`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chip: Option<String>,
    /// 录制的机器（型号字符串，人工填写）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    /// 录制时间（Unix 秒）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_at: Option<u64>,
    /// 自由文本备注（"只有 slot 0 有芯片"之类）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

impl FixtureHeader {
    #[must_use]
    pub fn new(name: impl Into<String>, backend: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            backend: backend.into(),
            driver: None,
            chip: None,
            machine: None,
            recorded_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|d| d.as_secs()),
            notes: None,
        }
    }
}

/// 一份录音。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fixture {
    pub header: FixtureHeader,
    pub ops: Vec<BusOp>,
}

impl Fixture {
    #[must_use]
    pub fn new(header: FixtureHeader, ops: Vec<BusOp>) -> Self {
        Self { header, ops }
    }

    /// 写成 JSONL：第一行是元信息，之后一行一条访问。
    pub fn write_jsonl(&self, path: impl AsRef<Path>) -> std::io::Result<()> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = std::fs::File::create(path)?;
        writeln!(file, "{}", serde_json::to_string(&self.header)?)?;
        for op in &self.ops {
            writeln!(file, "{}", serde_json::to_string(op)?)?;
        }
        Ok(())
    }

    /// 读一份 JSONL。
    pub fn read_jsonl(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let file = std::fs::File::open(path.as_ref())?;
        Self::from_reader(BufReader::new(file))
    }

    /// 从任意 reader 读（测试里常用内存字符串）。
    pub fn from_reader(reader: impl BufRead) -> std::io::Result<Self> {
        let mut lines = reader.lines();
        let Some(header) = lines.next() else {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "fixture 是空的"));
        };
        let header: FixtureHeader = serde_json::from_str(&header?)?;
        let mut ops = Vec::new();
        for line in lines {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            ops.push(serde_json::from_str(&line)?);
        }
        Ok(Self { header, ops })
    }

    /// 只保留读操作（用来做"读数一致性"断言）。
    #[must_use]
    pub fn reads(&self) -> Vec<&BusOp> {
        self.ops.iter().filter(|op| op.is_read()).collect()
    }

    /// 找到第一处与 `actual` 不一致的地方。
    ///
    /// 返回 `None` 表示完全一致（包括长度）。这是回放断言的核心：
    /// 差异定位到**第几条**，而不是一句"对不上"。
    #[must_use]
    pub fn first_divergence(&self, actual: &[BusOp]) -> Option<String> {
        for (index, expected) in self.ops.iter().enumerate() {
            match actual.get(index) {
                Some(seen) if seen == expected => {}
                Some(seen) => {
                    return Some(format!(
                        "第 {} 条：期望 {}，实际 {}",
                        index + 1,
                        expected.describe(),
                        seen.describe()
                    ));
                }
                None => {
                    return Some(format!(
                        "第 {} 条：期望 {}，但驱动没有再访问总线",
                        index + 1,
                        expected.describe()
                    ));
                }
            }
        }
        if actual.len() > self.ops.len() {
            return Some(format!(
                "第 {} 条：驱动多访问了 {} 次（录音里没有）",
                self.ops.len() + 1,
                actual.len() - self.ops.len()
            ));
        }
        None
    }
}

/// 包住任意总线，把对话录下来。
///
/// 真机上用法：`Recorder::new(PawnIoBus::open(...))`，跑一遍探测，
/// 然后 `into_fixture(header)` 写文件。
pub struct Recorder<B: RegisterBus> {
    inner: B,
    ops: Vec<BusOp>,
    /// 同时把每一条操作写进这里。
    ///
    /// 存在的理由：探测时**驱动会拿走总线的所有权**，之后我们就再也拿不回
    /// `Recorder` 了。想让宿主还能拿到 fixture，就得有一个共享的出口。
    sink: Option<std::sync::Arc<std::sync::Mutex<Vec<BusOp>>>>,
}

impl<B: RegisterBus> std::fmt::Debug for Recorder<B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recorder").field("inner", &self.inner).field("recorded", &self.ops.len()).finish()
    }
}

impl<B: RegisterBus> Recorder<B> {
    #[must_use]
    pub fn new(inner: B) -> Self {
        Self { inner, ops: Vec::new(), sink: None }
    }

    /// 同时把操作写进一个共享缓冲。宿主保留这个缓冲就能在交出总线之后
    /// 依然拿到完整的录音。
    #[must_use]
    pub fn with_sink(inner: B, sink: std::sync::Arc<std::sync::Mutex<Vec<BusOp>>>) -> Self {
        Self { inner, ops: Vec::new(), sink: Some(sink) }
    }

    /// 记一条操作（内部用）。
    fn push(&mut self, op: BusOp) {
        if let Some(sink) = &self.sink
            && let Ok(mut sink) = sink.lock()
        {
            sink.push(op.clone());
        }
        self.ops.push(op);
    }

    /// 已经录了多少条。
    #[must_use]
    pub fn len(&self) -> usize {
        self.ops.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    /// 已录下的操作。
    #[must_use]
    pub fn ops(&self) -> &[BusOp] {
        &self.ops
    }

    /// 清空录音（探测完之后接着录"读数"那一段）。
    pub fn clear(&mut self) {
        self.ops.clear();
        if let Some(sink) = &self.sink
            && let Ok(mut sink) = sink.lock()
        {
            sink.clear();
        }
    }

    /// 取回内层总线。
    pub fn into_inner(self) -> B {
        self.inner
    }

    /// 打包成 fixture。
    #[must_use]
    pub fn into_fixture(self, header: FixtureHeader) -> Fixture {
        Fixture::new(header, self.ops)
    }

    /// 不消费地打包一份（还想继续录时用）。
    #[must_use]
    pub fn fixture(&self, header: FixtureHeader) -> Fixture {
        Fixture::new(header, self.ops.clone())
    }
}

impl<B: RegisterBus> RegisterBus for Recorder<B> {
    fn select_slot(&mut self, slot: u8) -> Result<(), BusError> {
        self.inner.select_slot(slot)?;
        self.push(BusOp::SelectSlot { slot });
        Ok(())
    }

    fn find_bars(&mut self) -> Result<(), BusError> {
        self.inner.find_bars()?;
        self.push(BusOp::FindBars);
        Ok(())
    }

    fn superio_inb(&mut self, reg: u8) -> Result<u8, BusError> {
        let value = self.inner.superio_inb(reg)?;
        self.push(BusOp::SuperioInb { reg, value });
        Ok(value)
    }

    fn superio_inw(&mut self, reg: u8) -> Result<u16, BusError> {
        let value = self.inner.superio_inw(reg)?;
        self.push(BusOp::SuperioInw { reg, value });
        Ok(value)
    }

    fn superio_outb(&mut self, reg: u8, value: u8) -> Result<(), BusError> {
        self.inner.superio_outb(reg, value)?;
        self.push(BusOp::SuperioOutb { reg, value });
        Ok(())
    }

    fn pio_inb(&mut self, port: u16) -> Result<u8, BusError> {
        let value = self.inner.pio_inb(port)?;
        self.push(BusOp::PioInb { port, value });
        Ok(value)
    }

    fn pio_outb(&mut self, port: u16, value: u8) -> Result<(), BusError> {
        self.inner.pio_outb(port, value)?;
        self.push(BusOp::PioOutb { port, value });
        Ok(())
    }

    fn access_log(&self) -> Option<&[BusOp]> {
        Some(&self.ops)
    }
}

/// 按录音逐条应答的总线。
///
/// 它**不**模拟芯片，只模拟"真机在那一刻说了什么"。所以它既是最严格的回归测试
/// （驱动问的顺序、参数、读到的值全都要对上），也最诚实地反映"我们录到过什么"。
pub struct ReplayBus {
    header: FixtureHeader,
    ops: Vec<BusOp>,
    /// 下一条要应答的操作在 `ops` 里的下标。
    cursor: usize,
    /// 驱动实际做了什么（诊断用）。
    seen: Vec<BusOp>,
}

impl std::fmt::Debug for ReplayBus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReplayBus")
            .field("fixture", &self.header.name)
            .field("cursor", &self.cursor)
            .field("total", &self.ops.len())
            .finish()
    }
}

impl ReplayBus {
    #[must_use]
    pub fn new(fixture: Fixture) -> Self {
        Self { header: fixture.header, ops: fixture.ops, cursor: 0, seen: Vec::new() }
    }

    pub fn from_jsonl(path: impl AsRef<Path>) -> std::io::Result<Self> {
        Ok(Self::new(Fixture::read_jsonl(path)?))
    }

    #[must_use]
    pub fn header(&self) -> &FixtureHeader {
        &self.header
    }

    /// 驱动实际做了什么。
    #[must_use]
    pub fn seen(&self) -> &[BusOp] {
        &self.seen
    }

    /// 全部录音都放完了吗？
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.cursor >= self.ops.len()
    }

    /// 回放完了但还有没被用到的录音 —— 说明驱动**少做**了事（通常是被改坏了）。
    #[must_use]
    pub fn unconsumed(&self) -> &[BusOp] {
        &self.ops[self.cursor.min(self.ops.len())..]
    }

    /// 取出下一条录音并比对。
    fn next(&mut self, expected_shape: BusOp) -> Result<BusOp, BusError> {
        let Some(recorded) = self.ops.get(self.cursor).cloned() else {
            return Err(BusError::Replay {
                expected: format!("录音结束（共 {} 条）", self.ops.len()),
                actual: expected_shape.describe(),
            });
        };
        // 只比"形状"（哪个操作、哪些参数），读到的值由录音决定。
        if !same_request(&recorded, &expected_shape) {
            return Err(BusError::Replay {
                expected: format!("第 {} 条 {}", self.cursor + 1, recorded.describe()),
                actual: format!("第 {} 条 {}", self.cursor + 1, expected_shape.describe()),
            });
        }
        self.cursor += 1;
        self.seen.push(recorded.clone());
        Ok(recorded)
    }
}

/// 两条操作是不是"同一个请求"（读的值不算）。
fn same_request(recorded: &BusOp, requested: &BusOp) -> bool {
    match (recorded, requested) {
        (BusOp::SelectSlot { slot: a }, BusOp::SelectSlot { slot: b }) => a == b,
        (BusOp::FindBars, BusOp::FindBars) => true,
        (BusOp::SuperioInb { reg: a, .. }, BusOp::SuperioInb { reg: b, .. }) => a == b,
        (BusOp::SuperioInw { reg: a, .. }, BusOp::SuperioInw { reg: b, .. }) => a == b,
        (BusOp::SuperioOutb { reg: a, value: av }, BusOp::SuperioOutb { reg: b, value: bv }) => {
            a == b && av == bv
        }
        (BusOp::PioInb { port: a, .. }, BusOp::PioInb { port: b, .. }) => a == b,
        (BusOp::PioOutb { port: a, value: av }, BusOp::PioOutb { port: b, value: bv }) => a == b && av == bv,
        _ => false,
    }
}

impl RegisterBus for ReplayBus {
    fn select_slot(&mut self, slot: u8) -> Result<(), BusError> {
        self.next(BusOp::SelectSlot { slot })?;
        Ok(())
    }

    fn find_bars(&mut self) -> Result<(), BusError> {
        self.next(BusOp::FindBars)?;
        Ok(())
    }

    fn superio_inb(&mut self, reg: u8) -> Result<u8, BusError> {
        let recorded = self.next(BusOp::SuperioInb { reg, value: 0 })?;
        match recorded {
            BusOp::SuperioInb { value, .. } => Ok(value),
            other => Err(unreachable(&other)),
        }
    }

    fn superio_inw(&mut self, reg: u8) -> Result<u16, BusError> {
        let recorded = self.next(BusOp::SuperioInw { reg, value: 0 })?;
        match recorded {
            BusOp::SuperioInw { value, .. } => Ok(value),
            other => Err(unreachable(&other)),
        }
    }

    fn superio_outb(&mut self, reg: u8, value: u8) -> Result<(), BusError> {
        self.next(BusOp::SuperioOutb { reg, value })?;
        Ok(())
    }

    fn pio_inb(&mut self, port: u16) -> Result<u8, BusError> {
        let recorded = self.next(BusOp::PioInb { port, value: 0 })?;
        match recorded {
            BusOp::PioInb { value, .. } => Ok(value),
            other => Err(unreachable(&other)),
        }
    }

    fn pio_outb(&mut self, port: u16, value: u8) -> Result<(), BusError> {
        self.next(BusOp::PioOutb { port, value })?;
        Ok(())
    }
}

fn unreachable(op: &BusOp) -> BusError {
    BusError::Replay { expected: "读操作".into(), actual: op.describe() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::mock::MockBus;

    /// 录一段真机风格的对话。
    fn record() -> Fixture {
        let mut bus = MockBus::new();
        bus.add_chip(0, 0xD4, 0x51);
        bus.add_bar(0, 0x0B, 0x0A00);
        // BAR 里是个"分 bank 的索引/数据窗口"：bank 0、寄存器 0 放 0x42
        bus.set_banked(0x0A00, 0x0000, 0x42);

        let mut recorder = Recorder::new(bus);
        recorder.select_slot(0).unwrap();
        assert_eq!(recorder.superio_inb(0x20).unwrap(), 0xD4);
        recorder.find_bars().unwrap();
        recorder.superio_outb(0x07, 0x0B).unwrap();
        // 读数据口（索引口此时是 0 → bank 0 的寄存器 0）
        assert_eq!(recorder.pio_inb(0x0A06).unwrap(), 0x42);
        let header = FixtureHeader {
            machine: Some("测试主板".into()),
            ..FixtureHeader::new("nct6701d-probe", "pawnio")
        };
        recorder.into_fixture(header)
    }

    #[test]
    fn a_recording_captures_the_whole_conversation() {
        let fixture = record();
        assert_eq!(fixture.ops.len(), 5);
        assert_eq!(fixture.header.name, "nct6701d-probe");
        assert_eq!(fixture.header.backend, "pawnio");
        assert_eq!(fixture.header.machine.as_deref(), Some("测试主板"));
        assert!(fixture.header.recorded_at.is_some(), "应当记下录制时间");
        assert_eq!(fixture.reads().len(), 2, "两次读：芯片 ID 与端口");
    }

    #[test]
    fn a_fixture_round_trips_through_jsonl() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("fixture.jsonl");
        let fixture = record();
        fixture.write_jsonl(&path).unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 6, "一行元信息 + 5 条访问");
        assert!(text.lines().next().unwrap().contains("\"name\":\"nct6701d-probe\""));

        let back = Fixture::read_jsonl(&path).unwrap();
        assert_eq!(back, fixture);
    }

    #[test]
    fn replaying_the_same_conversation_succeeds() {
        let fixture = record();
        let mut bus = ReplayBus::new(fixture.clone());
        bus.select_slot(0).unwrap();
        assert_eq!(bus.superio_inb(0x20).unwrap(), 0xD4);
        bus.find_bars().unwrap();
        bus.superio_outb(0x07, 0x0B).unwrap();
        assert_eq!(bus.pio_inb(0x0A06).unwrap(), 0x42);
        assert!(bus.is_finished());
        assert!(bus.unconsumed().is_empty());
        assert_eq!(bus.header().name, "nct6701d-probe");
    }

    /// 驱动改了顺序 → 必须报错，而且要说清是第几条。
    #[test]
    fn replaying_a_different_order_is_an_error() {
        let mut bus = ReplayBus::new(record());
        bus.select_slot(0).unwrap();
        let error = bus.pio_inb(0x0A06).unwrap_err();
        let text = error.to_string();
        assert!(text.contains("第 2 条"), "{text}");
        assert!(text.contains("superio_inb"), "要说清期望什么：{text}");
    }

    #[test]
    fn replaying_a_different_value_is_an_error() {
        let mut bus = ReplayBus::new(record());
        bus.select_slot(0).unwrap();
        bus.superio_inb(0x20).unwrap();
        bus.find_bars().unwrap();
        let error = bus.superio_outb(0x07, 0x09).unwrap_err();
        assert!(error.to_string().contains("第 4 条"), "{error}");
    }

    #[test]
    fn running_off_the_end_of_a_recording_is_an_error() {
        let mut bus = ReplayBus::new(record());
        bus.select_slot(0).unwrap();
        bus.superio_inb(0x20).unwrap();
        bus.find_bars().unwrap();
        bus.superio_outb(0x07, 0x0B).unwrap();
        bus.pio_inb(0x0A06).unwrap();
        let error = bus.superio_inb(0x21).unwrap_err();
        assert!(error.to_string().contains("录音结束"), "{error}");
    }

    /// 驱动**少做**了事也要能被发现 —— 否则"删掉一段探测逻辑"会悄悄通过。
    #[test]
    fn a_driver_that_stops_early_is_detected() {
        let fixture = record();
        let mut bus = ReplayBus::new(fixture.clone());
        bus.select_slot(0).unwrap();
        assert!(!bus.is_finished());
        assert_eq!(bus.unconsumed().len(), 4, "还剩 4 条没被用到");

        // 只跑前两条，然后和录音比对
        let mut partial = ReplayBus::new(fixture.clone());
        partial.select_slot(0).unwrap();
        partial.superio_inb(0x20).unwrap();
        let divergence = fixture.first_divergence(partial.seen());
        assert!(divergence.is_some(), "少做了事必须能被 first_divergence 发现");
        assert!(divergence.unwrap().contains("但驱动没有再访问总线"));
    }

    #[test]
    fn first_divergence_reports_none_when_identical() {
        let fixture = record();
        let mut bus = ReplayBus::new(fixture.clone());
        bus.select_slot(0).unwrap();
        bus.superio_inb(0x20).unwrap();
        bus.find_bars().unwrap();
        bus.superio_outb(0x07, 0x0B).unwrap();
        bus.pio_inb(0x0A06).unwrap();
        assert_eq!(fixture.first_divergence(bus.seen()), None);
    }

    /// 共享出口：交出总线之后宿主仍然能拿到完整录音。
    #[test]
    fn a_sink_keeps_recording_after_the_bus_is_handed_over() {
        let sink = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut bus = MockBus::new();
        bus.add_chip(0, 0xD4, 0x51);
        bus.add_bar(0, 0x0B, 0x0A00);
        let mut recorder = Recorder::with_sink(bus, std::sync::Arc::clone(&sink));
        recorder.select_slot(0).unwrap();
        recorder.find_bars().unwrap();
        // 模拟"总线被交出去"：只保留 sink
        drop(recorder);
        let ops = sink.lock().unwrap().clone();
        assert_eq!(ops.len(), 2);
        assert_eq!(ops[0].describe(), "select_slot(0)");
        assert_eq!(ops[1].describe(), "find_bars()");
    }

    #[test]
    fn a_recorder_can_keep_recording_after_snapshotting() {
        let mut recorder = Recorder::new(MockBus::new());
        recorder.select_slot(0).unwrap();
        let first = recorder.fixture(FixtureHeader::new("部分", "pawnio"));
        assert_eq!(first.ops.len(), 1);
        assert_eq!(recorder.len(), 1, "打包快照不该消费录音");
        recorder.select_slot(1).unwrap();
        assert_eq!(recorder.len(), 2);
        recorder.clear();
        assert!(recorder.is_empty());
    }

    #[test]
    fn operations_describe_themselves_for_failure_messages() {
        assert_eq!(BusOp::FindBars.describe(), "find_bars()");
        assert_eq!(BusOp::SuperioInb { reg: 0x20, value: 0xD4 }.describe(), "superio_inb(0x20) -> 0xD4");
    }
}
