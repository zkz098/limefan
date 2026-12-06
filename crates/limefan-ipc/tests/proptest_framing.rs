// SPDX-License-Identifier: GPL-3.0-or-later
//! 属性测试（proptest）：验证 `FrameWriter` / `FrameReader` 在任意分片、
//! `WouldBlock`、`Interrupted` 以及畸形输入下的状态机一致性。

use std::io::{self, Read, Write};

use limefan_ipc::framing::{FrameReader, FrameStatus, FrameWriter, MAX_FRAME_BYTES};
use proptest::prelude::*;

#[derive(Debug, Clone)]
enum IoStep {
    Bytes(usize),
    WouldBlock,
    Interrupted,
}

fn arb_io_steps() -> impl Strategy<Value = Vec<IoStep>> {
    (
        1usize..=16,
        prop::collection::vec(
            prop_oneof![
                5 => (1usize..=16).prop_map(IoStep::Bytes),
                2 => Just(IoStep::WouldBlock),
                1 => Just(IoStep::Interrupted),
            ],
            0..200,
        ),
    )
        .prop_map(|(guaranteed, mut rest)| {
            rest.push(IoStep::Bytes(guaranteed));
            rest
        })
}

struct ScriptedWriter {
    out: Vec<u8>,
    steps: Vec<IoStep>,
    cursor: usize,
}

impl ScriptedWriter {
    fn new(steps: Vec<IoStep>) -> Self {
        Self { out: Vec::new(), steps, cursor: 0 }
    }

    fn next_step(&mut self) -> IoStep {
        if self.steps.is_empty() {
            return IoStep::Bytes(usize::MAX);
        }
        let step = self.steps[self.cursor % self.steps.len()].clone();
        self.cursor += 1;
        step
    }
}

impl Write for ScriptedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.next_step() {
            IoStep::Bytes(limit) => {
                let n = buf.len().min(limit);
                self.out.extend_from_slice(&buf[..n]);
                Ok(n)
            }
            IoStep::WouldBlock => Err(io::Error::new(io::ErrorKind::WouldBlock, "would block")),
            IoStep::Interrupted => Err(io::Error::new(io::ErrorKind::Interrupted, "interrupted")),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct ScriptedReader<'a> {
    data: &'a [u8],
    pos: usize,
    steps: Vec<IoStep>,
    cursor: usize,
}

impl<'a> ScriptedReader<'a> {
    fn new(data: &'a [u8], steps: Vec<IoStep>) -> Self {
        Self { data, pos: 0, steps, cursor: 0 }
    }

    fn next_step(&mut self) -> IoStep {
        if self.steps.is_empty() {
            return IoStep::Bytes(usize::MAX);
        }
        let step = self.steps[self.cursor % self.steps.len()].clone();
        self.cursor += 1;
        step
    }
}

impl Read for ScriptedReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.data.len() {
            return Ok(0);
        }
        match self.next_step() {
            IoStep::Bytes(limit) => {
                let n = (self.data.len() - self.pos).min(buf.len()).min(limit);
                buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                self.pos += n;
                Ok(n)
            }
            IoStep::WouldBlock => Err(io::Error::new(io::ErrorKind::WouldBlock, "would block")),
            IoStep::Interrupted => Err(io::Error::new(io::ErrorKind::Interrupted, "interrupted")),
        }
    }
}

proptest! {
    #[test]
    fn frame_writer_and_reader_roundtrip_across_arbitrary_fragmentation(
        payloads in prop::collection::vec(prop::collection::vec(any::<u8>(), 0..512), 0..16),
        write_steps in arb_io_steps(),
        read_steps in arb_io_steps(),
    ) {
        let mut sink = ScriptedWriter::new(write_steps);
        let mut writer = FrameWriter::new();

        for payload in &payloads {
            writer.queue(payload).expect("queue payload");
            for _ in 0..10_000 {
                if writer.flush(&mut sink).expect("flush should not fail") {
                    break;
                }
            }
            prop_assert!(!writer.is_pending(), "writer failed to drain within budget");
        }

        let mut source = ScriptedReader::new(&sink.out, read_steps);
        let mut reader = FrameReader::new();
        let mut decoded = Vec::new();

        for _ in 0..50_000 {
            match reader.poll(&mut source).expect("poll valid stream should not error") {
                FrameStatus::Complete(frame) => decoded.push(frame),
                FrameStatus::Incomplete => {}
                FrameStatus::Closed => break,
            }
        }

        prop_assert_eq!(decoded, payloads);
    }

    #[test]
    fn frame_reader_never_panics_on_arbitrary_bytes(
        bytes in prop::collection::vec(any::<u8>(), 0..1024),
        read_steps in arb_io_steps(),
    ) {
        let mut source = ScriptedReader::new(&bytes, read_steps);
        let mut reader = FrameReader::new();
        for _ in 0..10_000 {
            match reader.poll(&mut source) {
                Ok(FrameStatus::Complete(frame)) => {
                    prop_assert!(frame.len() <= MAX_FRAME_BYTES);
                }
                Ok(FrameStatus::Incomplete) => {}
                Ok(FrameStatus::Closed) | Err(_) => break,
            }
        }
    }
}
