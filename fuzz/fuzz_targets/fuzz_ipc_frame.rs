#![no_main]

use std::io::{self, Cursor, Read};

use libfuzzer_sys::fuzz_target;
use limefan_ipc::framing::{FrameReader, FrameStatus, MAX_FRAME_BYTES, read_frame};
use limefan_ipc::protocol::{Request, Response};

/// 按首个字节决定每次读取的块大小，模拟非阻塞/分片到达的流。
struct ChunkedReader<'a> {
    inner: &'a [u8],
    pos: usize,
    chunk: usize,
}

impl Read for ChunkedReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.inner.len() {
            return Ok(0);
        }
        let n = (self.inner.len() - self.pos).min(buf.len()).min(self.chunk);
        buf[..n].copy_from_slice(&self.inner[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

fuzz_target!(|data: &[u8]| {
    // 1. 直接阻塞读取
    let mut cursor = Cursor::new(data);
    while let Ok(Some(frame)) = read_frame(&mut cursor) {
        assert!(frame.len() <= MAX_FRAME_BYTES);
        let _ = serde_json::from_slice::<Request>(&frame);
        let _ = serde_json::from_slice::<Response>(&frame);
    }

    // 2. 分片状态机轮询
    if let Some((&first, rest)) = data.split_first() {
        let chunk = (usize::from(first) % 32) + 1;
        let mut reader = ChunkedReader { inner: rest, pos: 0, chunk };
        let mut fr = FrameReader::new();
        for _ in 0..4096 {
            match fr.poll(&mut reader) {
                Ok(FrameStatus::Complete(frame)) => {
                    assert!(frame.len() <= MAX_FRAME_BYTES);
                    let _ = serde_json::from_slice::<Request>(&frame);
                    let _ = serde_json::from_slice::<Response>(&frame);
                }
                Ok(FrameStatus::Incomplete) => {}
                Ok(FrameStatus::Closed) | Err(_) => break,
            }
        }
    }
});
