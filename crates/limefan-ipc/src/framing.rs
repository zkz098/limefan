// SPDX-License-Identifier: GPL-3.0-or-later
//! 帧编解码与管道名。
//!
//! 帧格式是「4 字节小端长度 + 载荷」。选这个而不是行分隔（NDJSON），是因为
//! JSON 载荷里可以出现换行（`System.Text.Json` 在 `WriteIndented=false` 下不会加，
//! 但我们不想依赖对面的格式化偏好），长度前缀让两边都不需要做转义或扫描。

use std::io::{self, Read, Write};

/// 单帧上限。防止对面（或一个坏掉的 sidecar）报一个巨大的长度把内存吃光。
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// 写入一帧。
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
