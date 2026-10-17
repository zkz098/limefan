// SPDX-License-Identifier: GPL-3.0-or-later
//! 帧编解码与管道名。
//!
//! 帧格式是「4 字节小端长度 + 载荷」。选这个而不是行分隔（NDJSON），是因为
//! JSON 载荷里可以出现换行（`System.Text.Json` 在 `WriteIndented=false` 下不会加，
//! 但我们不想依赖对面的格式化偏好），长度前缀让两边都不需要做转义或扫描。
//!
//! # 为什么需要一个可续读的 [`FrameReader`]
//!
//! **Windows 命名管道不支持读超时。** `interprocess` 在命名管道上把
//! `set_recv_timeout` 直接实现成 `Unsupported` —— 这不是它的缺陷，而是 Windows 的
//! 现实：`PIPE_NOWAIT` 是唯一可移植的做法，而它是非阻塞而非"超时"。
//!
//! 所以超时必须由我们自己实现：把流设成非阻塞，用一个可以跨调用保留状态的读帧器
//! 轮询，或者在独立线程里做阻塞读。两种做法都要求"读到一半的帧"能被保留下来，
//! 于是就有了 [`FrameReader`]。

use std::io::{self, Read, Write};

/// 单帧上限。防止对面（或一个坏掉的 sidecar）报一个巨大的长度把内存吃光。
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// 一次轮询的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameStatus {
    /// 读到了一整帧。
    Complete(Vec<u8>),
    /// 还没读完。非阻塞流上会返回它；调用方稍后再轮询，状态会保留。
    Incomplete,
    /// 对面干净地关掉了连接。
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadState {
    Header,
    Payload,
}

/// 可续读的帧读取器。
///
/// 与直接 `read_exact` 的区别：**它能在读到一半时返回**，下次调用接着读。
/// 这是非阻塞流上唯一正确的做法 —— 读到一半就丢掉的话，剩下半个帧会永远
/// 堵在管道里，之后每一帧都会错位。
#[derive(Debug, Clone)]
pub struct FrameReader {
    state: ReadState,
    header: [u8; 4],
    header_read: usize,
    payload: Vec<u8>,
    payload_read: usize,
}

impl Default for FrameReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameReader {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: ReadState::Header,
            header: [0; 4],
            header_read: 0,
            payload: Vec::new(),
            payload_read: 0,
        }
    }

    /// 丢弃半读的帧，回到"等新帧头"的状态。
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// 轮询一帧。
    pub fn poll<R: Read + ?Sized>(&mut self, reader: &mut R) -> io::Result<FrameStatus> {
        loop {
            match self.state {
                ReadState::Header => {
                    while self.header_read < self.header.len() {
                        match reader.read(&mut self.header[self.header_read..]) {
                            Ok(0) if self.header_read == 0 => return Ok(FrameStatus::Closed),
                            Ok(0) => {
                                return Err(io::Error::new(
                                    io::ErrorKind::UnexpectedEof,
                                    "truncated frame header",
                                ));
                            }
                            Ok(n) => self.header_read += n,
                            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                                return Ok(FrameStatus::Incomplete);
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    let length = u32::from_le_bytes(self.header) as usize;
                    if length > MAX_FRAME_BYTES {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("frame of {length} bytes exceeds the {MAX_FRAME_BYTES} byte limit"),
                        ));
                    }
                    self.payload = vec![0u8; length];
                    self.payload_read = 0;
                    self.state = ReadState::Payload;
                }
                ReadState::Payload => {
                    while self.payload_read < self.payload.len() {
                        match reader.read(&mut self.payload[self.payload_read..]) {
                            Ok(0) => {
                                return Err(io::Error::new(
                                    io::ErrorKind::UnexpectedEof,
                                    "truncated frame payload",
                                ));
                            }
                            Ok(n) => self.payload_read += n,
                            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                                return Ok(FrameStatus::Incomplete);
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    let payload = std::mem::take(&mut self.payload);
                    self.reset();
                    return Ok(FrameStatus::Complete(payload));
                }
            }
        }
    }
}

/// 可续写的帧写入器。
///
/// 与 [`FrameReader`] 对称：Windows 命名管道的 `PIPE_NOWAIT` 同时影响读和写，
/// 写一半就返回 `WouldBlock` 时**不能重试整帧** —— 那会把帧头重发一遍、
/// 让对面从这一帧开始永远错位。所以写入也要能"记住写到哪了"。
#[derive(Debug, Clone, Default)]
pub struct FrameWriter {
    buffer: Vec<u8>,
    written: usize,
}

impl FrameWriter {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 是否还有没写完的字节。
    #[must_use]
    pub fn is_pending(&self) -> bool {
        self.written < self.buffer.len()
    }

    /// 排入一帧。上一帧还没写完时返回错误（调用方必须先把上一帧发完）。
    pub fn queue(&mut self, payload: &[u8]) -> io::Result<()> {
        if self.is_pending() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "previous frame has not been fully written yet",
            ));
        }
        let length = u32::try_from(payload.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame too large"))?;
        self.buffer.clear();
        self.buffer.extend_from_slice(&length.to_le_bytes());
        self.buffer.extend_from_slice(payload);
        self.written = 0;
        Ok(())
    }

    /// 尽量把缓冲区写出去。返回是否已写完；`WouldBlock` 时返回 `Ok(false)`，
    /// 调用方稍后再来（进度会保留）。
    pub fn flush<W: Write + ?Sized>(&mut self, writer: &mut W) -> io::Result<bool> {
        while self.written < self.buffer.len() {
            match writer.write(&self.buffer[self.written..]) {
                Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, "writer accepted 0 bytes")),
                Ok(n) => self.written += n,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(error) => return Err(error),
            }
        }
        self.buffer.clear();
        self.written = 0;
        Ok(true)
    }
}

/// 写入一帧（阻塞流的便利版本；非阻塞流请用 [`FrameWriter`]）。
pub fn write_frame<W: Write + ?Sized>(writer: &mut W, payload: &[u8]) -> io::Result<()> {
    let length = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame too large"))?;
    writer.write_all(&length.to_le_bytes())?;
    writer.write_all(payload)?;
    writer.flush()
}

/// 读取一帧。
///
/// 返回 `Ok(None)` 表示"对面干净地关闭了连接"（长度前缀一个字节都没读到），
/// 这是正常情况，不是错误。读到一半就断掉则返回 `UnexpectedEof`。
pub fn read_frame<R: Read + ?Sized>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut header = [0u8; 4];
    let mut read = 0;
    while read < header.len() {
        match reader.read(&mut header[read..]) {
            Ok(0) if read == 0 => return Ok(None),
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated frame header")),
            Ok(n) => read += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    let length = u32::from_le_bytes(header) as usize;
    if length > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame of {length} bytes exceeds the {MAX_FRAME_BYTES} byte limit"),
        ));
    }
    let mut payload = vec![0u8; length];
    reader.read_exact(&mut payload)?;
    Ok(Some(payload))
}

/// 管道名。
///
/// 校验很严格，理由和 profile 名一样：这个名字会参与路径/命名空间拼接，
/// 而且它必须能被 C# 侧 `NamedPipeServerStream` 原样接受。
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PipeName(String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PipeNameError {
    #[error("管道名不能为空")]
    Empty,
    #[error("管道名不能超过 100 个字符")]
    TooLong,
    #[error("管道名不能包含 `{0}`")]
    BadCharacter(char),
}

impl PipeName {
    pub fn new(name: impl Into<String>) -> Result<Self, PipeNameError> {
        let name = name.into();
        if name.trim().is_empty() {
            return Err(PipeNameError::Empty);
        }
        // Linux 抽象命名空间 socket 的上限是 107 字节（含前导 NUL），留出余量。
        if name.chars().count() > 100 {
            return Err(PipeNameError::TooLong);
        }
        if let Some(bad) = name.chars().find(|c| {
            c.is_control()
                || c.is_whitespace()
                || matches!(c, '/' | '\\' | ':' | '"' | '<' | '>' | '|' | '*' | '?')
        }) {
            return Err(PipeNameError::BadCharacter(bad));
        }
        Ok(Self(name))
    }

    /// LHM sidecar 的默认管道。
    #[must_use]
    pub fn lhm() -> Self {
        Self(crate::protocol::DEFAULT_LHM_PIPE.to_string())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for PipeName {
    fn default() -> Self {
        Self::lhm()
    }
}

impl std::fmt::Display for PipeName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::str::FromStr for PipeName {
    type Err = PipeNameError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_round_trip() {
        let mut buffer = Vec::new();
        write_frame(&mut buffer, b"hello").unwrap();
        write_frame(&mut buffer, b"").unwrap();
        write_frame(&mut buffer, &[0xff; 300]).unwrap();

        let mut cursor = std::io::Cursor::new(buffer);
        assert_eq!(read_frame(&mut cursor).unwrap().unwrap(), b"hello");
        assert_eq!(read_frame(&mut cursor).unwrap().unwrap(), b"");
        assert_eq!(read_frame(&mut cursor).unwrap().unwrap(), vec![0xff; 300]);
        assert_eq!(read_frame(&mut cursor).unwrap(), None, "干净 EOF 应当是 Ok(None)");
    }

    #[test]
    fn truncated_header_is_an_error() {
        let mut cursor = std::io::Cursor::new(vec![1u8, 2]);
        assert_eq!(read_frame(&mut cursor).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn truncated_payload_is_an_error() {
        let mut bytes = 100u32.to_le_bytes().to_vec();
        bytes.extend_from_slice(&[0u8; 10]);
        let mut cursor = std::io::Cursor::new(bytes);
        assert_eq!(read_frame(&mut cursor).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn absurd_length_is_rejected_before_allocating() {
        let bytes = (u32::MAX).to_le_bytes().to_vec();
        let mut cursor = std::io::Cursor::new(bytes);
        let error = read_frame(&mut cursor).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("exceeds"));
    }

    #[test]
    fn empty_stream_is_clean_eof() {
        let mut cursor = std::io::Cursor::new(Vec::new());
        assert_eq!(read_frame(&mut cursor).unwrap(), None);
    }

    #[test]
    fn frame_reader_resumes_across_would_block() {
        // 一个"每次只给一个字节，中间夹 WouldBlock"的流
        struct Trickle {
            data: Vec<u8>,
            position: usize,
            block_next: bool,
        }
        impl Read for Trickle {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.position >= self.data.len() {
                    return Ok(0);
                }
                if self.block_next {
                    self.block_next = false;
                    return Err(io::Error::new(io::ErrorKind::WouldBlock, "not yet"));
                }
                self.block_next = true;
                let byte = self.data[self.position];
                self.position += 1;
                buf[0] = byte;
                Ok(1)
            }
        }

        let mut encoded = Vec::new();
        write_frame(&mut encoded, b"hello world").unwrap();
        let mut trickle = Trickle { data: encoded, position: 0, block_next: false };
        let mut reader = FrameReader::new();

        let mut incomplete = 0;
        let payload = loop {
            match reader.poll(&mut trickle).unwrap() {
                FrameStatus::Complete(payload) => break payload,
                FrameStatus::Incomplete => incomplete += 1,
                FrameStatus::Closed => panic!("不该关闭"),
            }
        };
        assert_eq!(payload, b"hello world");
        assert!(incomplete > 0, "应当经过多次 Incomplete 才凑齐一帧");
    }

    #[test]
    fn frame_reader_reports_closed_and_truncated() {
        let mut reader = FrameReader::new();
        let mut empty = std::io::Cursor::new(Vec::new());
        assert_eq!(reader.poll(&mut empty).unwrap(), FrameStatus::Closed);

        // 头只写了一半就断
        let mut reader = FrameReader::new();
        let mut half = std::io::Cursor::new(vec![1u8, 0]);
        assert_eq!(reader.poll(&mut half).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);

        // 头完整但载荷不全
        let mut reader = FrameReader::new();
        let mut short = std::io::Cursor::new(100u32.to_le_bytes().to_vec());
        assert_eq!(reader.poll(&mut short).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn frame_reader_handles_empty_frames_and_sequences() {
        let mut encoded = Vec::new();
        write_frame(&mut encoded, b"").unwrap();
        write_frame(&mut encoded, b"a").unwrap();
        write_frame(&mut encoded, b"").unwrap();
        let mut cursor = std::io::Cursor::new(encoded);
        let mut reader = FrameReader::new();
        for expected in [&b""[..], b"a", b""] {
            assert_eq!(reader.poll(&mut cursor).unwrap(), FrameStatus::Complete(expected.to_vec()));
        }
    }

    #[test]
    fn frame_writer_resumes_across_would_block_without_duplicating() {
        /// 每次只收一个字节，并且隔次返回 WouldBlock。
        struct Trickle {
            data: Vec<u8>,
            block_next: bool,
        }
        impl Write for Trickle {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if self.block_next {
                    self.block_next = false;
                    return Err(io::Error::new(io::ErrorKind::WouldBlock, "not yet"));
                }
                self.block_next = true;
                self.data.push(buf[0]);
                Ok(1)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut sink = Trickle { data: Vec::new(), block_next: false };
        let mut writer = FrameWriter::new();
        writer.queue(b"hello world").unwrap();
        let mut blocked = 0;
        loop {
            if writer.flush(&mut sink).unwrap() {
                break;
            }
            blocked += 1;
        }
        assert!(blocked > 0, "应当经过多次 WouldBlock");
        assert!(!writer.is_pending());

        // 字节必须与阻塞版完全一致（没有重发帧头）
        let mut expected = Vec::new();
        write_frame(&mut expected, b"hello world").unwrap();
        assert_eq!(sink.data, expected);
    }

    #[test]
    fn frame_writer_refuses_to_queue_over_a_pending_frame() {
        let mut writer = FrameWriter::new();
        writer.queue(b"first").unwrap();
        assert!(writer.is_pending());
        assert!(writer.queue(b"second").is_err());
    }

    #[test]
    fn pipe_names_are_validated() {
        assert_eq!(PipeName::new("limefan-lhm").unwrap().as_str(), "limefan-lhm");
        assert_eq!(PipeName::new("limefan-ctl.2").unwrap().as_str(), "limefan-ctl.2");
        assert_eq!(PipeName::lhm().as_str(), "limefan-lhm");
        for bad in ["", "   ", "a/b", "a\\b", "a:b", "a b", "a\nb"] {
            assert!(PipeName::new(bad).is_err(), "应当拒绝 `{bad}`");
        }
        assert!(PipeName::new("x".repeat(101)).is_err());
    }
}
