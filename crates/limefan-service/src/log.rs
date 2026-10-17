// SPDX-License-Identifier: GPL-3.0-or-later
//! 滚动文件日志。
//!
//! 服务是**无窗口**进程：没有控制台可看，出问题的时候用户唯一的线索就是这个文件。
//! 所以它必须：有，且不会无限长大。
//!
//! * 按大小滚动：`limefan.log` → `limefan.1.log` → `limefan.2.log` …… 保留 N 份；
//! * 时间戳自己格式化（不引第三方日期库：这里只需要"人能看懂"，不需要时区数据库）。
//!
//! 刻意**不**用 `tracing` 的订阅器：日志量是"每秒最多几行"，自己写反而更短、
//! 更容易在测试里断言，也不会把日志宏撒得到处都是。

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// 日志级别。只用于显示，不做过滤（量太小，不值得做级别开关）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
    Error,
}

impl Level {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Info => "信息",
            Self::Warn => "警告",
            Self::Error => "错误",
        }
    }
}

/// 把 Unix 时间戳格式化成 `2025-01-31 12:34:56`（本地时区的事交给读者自己脑补）。
///
/// 用 Howard Hinnant 的 civil_from_days：从 1970-01-01 起的天数 → 年月日。
/// 全是整数运算，没有闰秒/时区这些需要数据库的东西。
#[must_use]
pub fn format_timestamp(time: SystemTime) -> String {
    let seconds = match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_secs() as i64,
        // 1970 之前（不会发生，但别 panic）
        Err(error) => -(error.duration().as_secs() as i64),
    };
    let days = seconds.div_euclid(86_400);
    let secs_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
}

/// 天数（1970-01-01 起）→ (年, 月, 日)。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    // 把纪元挪到 0000-03-01，这样闰日落在年末，闰年判断变成简单的取模。
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

/// 一个会自己滚动的日志文件。
#[derive(Debug)]
pub struct LogFile {
    path: PathBuf,
    file: File,
    written: u64,
    max_bytes: u64,
    keep: usize,
}

impl LogFile {
    /// 打开（追加）。`max_bytes` 是单份文件的上限，`keep` 是保留几份历史。
    pub fn open(path: impl AsRef<Path>, max_bytes: u64, keep: usize) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let written = file.metadata().map(|meta| meta.len()).unwrap_or(0);
        Ok(Self { path, file, written, max_bytes, keep: keep.max(1) })
    }

    /// 写一行。写入失败**不**返回错误：日志写不下去不该让服务崩掉，
    /// 但它会被忽略（调用方无法感知）—— 所以启动时的那次 `open` 才是要报错的。
    pub fn write(&mut self, level: Level, message: &str) {
        let line = format!("{} [{}] {message}\n", format_timestamp(SystemTime::now()), level.as_str());
        if self.written + line.len() as u64 > self.max_bytes {
            let _ = self.rotate();
        }
        if self.file.write_all(line.as_bytes()).is_ok() {
            self.written += line.len() as u64;
            let _ = self.file.flush();
        }
    }

    /// 滚动：`limefan.2.log` → `limefan.3.log` …… `limefan.log` → `limefan.1.log`。
    fn rotate(&mut self) -> io::Result<()> {
        // 从最老的一份开始挪，否则会互相覆盖。
        let oldest = self.numbered(self.keep);
        let _ = std::fs::remove_file(oldest);
        for index in (1..self.keep).rev() {
            let from = self.numbered(index);
            let to = self.numbered(index + 1);
            if from.exists() {
                let _ = std::fs::rename(&from, &to);
            }
        }
        // 关掉再改名（Windows 上打开着的文件不能改名）。
        let fresh = OpenOptions::new().create(true).append(true).open(&self.path)?;
        let previous = std::mem::replace(&mut self.file, fresh);
        drop(previous);
        let _ = std::fs::rename(&self.path, self.numbered(1));
        self.file = OpenOptions::new().create(true).append(true).open(&self.path)?;
        self.written = 0;
        Ok(())
    }

    fn numbered(&self, index: usize) -> PathBuf {
        let stem = self.path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let extension = self.path.extension().map(|s| s.to_string_lossy().to_string());
        let name = match extension {
            Some(extension) => format!("{stem}.{index}.{extension}"),
            None => format!("{stem}.{index}"),
        };
        self.path.with_file_name(name)
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// 日志的共享句柄。可以随便克隆，线程之间共享同一个文件。
/// 保留多少条"最近的警告/错误"给 `status` 显示。
pub const RECENT_CAPACITY: usize = 16;

#[derive(Debug, Clone)]
pub struct Logger {
    inner: Arc<Mutex<Option<LogFile>>>,
    /// 最近的警告/错误（最新在后）。
    ///
    /// 为什么要有它：服务是**无窗口**进程，用户唯一的入口是 `limefan status`。
    /// 日志文件在磁盘上、要手动去翻，而"最近出过什么问题"应当一眼看到。
    recent: Arc<Mutex<std::collections::VecDeque<String>>>,
    echo: bool,
}

impl Logger {
    /// 写文件；同时（可选）镜像到 stderr。
    ///
    /// 手动运行 `limefan-service --daemon` 时镜像很有用；计划任务启动时 stderr
    /// 没人看，但也无害（会被丢弃）。
    pub fn to_file(path: impl AsRef<Path>, max_bytes: u64, keep: usize, echo: bool) -> io::Result<Self> {
        let file = LogFile::open(path, max_bytes, keep)?;
        Ok(Self {
            inner: Arc::new(Mutex::new(Some(file))),
            recent: Arc::new(Mutex::new(std::collections::VecDeque::new())),
            echo,
        })
    }

    /// 只输出到 stderr（测试 / 前台调试）。
    #[must_use]
    pub fn to_stderr() -> Self {
        Self {
            inner: Arc::new(Mutex::new(None)),
            recent: Arc::new(Mutex::new(std::collections::VecDeque::new())),
            echo: true,
        }
    }

    /// 什么都不做（测试里想静音时用）。
    #[must_use]
    pub fn silent() -> Self {
        Self {
            inner: Arc::new(Mutex::new(None)),
            recent: Arc::new(Mutex::new(std::collections::VecDeque::new())),
            echo: false,
        }
    }

    /// 最近的警告/错误（最新在后）。
    #[must_use]
    pub fn recent(&self) -> Vec<String> {
        self.recent.lock().map(|recent| recent.iter().cloned().collect()).unwrap_or_default()
    }

    pub fn log(&self, level: Level, message: impl AsRef<str>) {
        let message = message.as_ref();
        if self.echo {
            eprintln!("[{level:?}] {message}");
        }
        // 只有警告/错误进"最近"缓冲：信息级的是常规流水，不该挤掉真正要看的东西。
        if matches!(level, Level::Warn | Level::Error)
            && let Ok(mut recent) = self.recent.lock()
        {
            recent.push_back(message.to_string());
            while recent.len() > RECENT_CAPACITY {
                recent.pop_front();
            }
        }
        if let Ok(mut guard) = self.inner.lock()
            && let Some(file) = guard.as_mut()
        {
            file.write(level, message);
        }
    }

    pub fn info(&self, message: impl AsRef<str>) {
        self.log(Level::Info, message);
    }

    pub fn warn(&self, message: impl AsRef<str>) {
        self.log(Level::Warn, message);
    }

    pub fn error(&self, message: impl AsRef<str>) {
        self.log(Level::Error, message);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn timestamps_match_known_dates() {
        // 1970-01-01 00:00:00 UTC
        assert_eq!(format_timestamp(UNIX_EPOCH), "1970-01-01 00:00:00");
        // 2000-03-01（闰年之后）
        assert_eq!(format_timestamp(UNIX_EPOCH + Duration::from_secs(951_868_800)), "2000-03-01 00:00:00");
        // 2024-02-29 12:00:00（闰日）
        assert_eq!(format_timestamp(UNIX_EPOCH + Duration::from_secs(1_709_208_000)), "2024-02-29 12:00:00");
        // 2025-01-31 23:59:59
        assert_eq!(format_timestamp(UNIX_EPOCH + Duration::from_secs(1_738_367_999)), "2025-01-31 23:59:59");
    }

    #[test]
    fn lines_are_appended_with_level_and_timestamp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logs").join("limefan.log");
        let logger = Logger::to_file(&path, 1_000_000, 3, false).unwrap();
        logger.info("开始了");
        logger.warn("有点问题");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("[信息] 开始了"), "{text}");
        assert!(text.contains("[警告] 有点问题"), "{text}");
        assert_eq!(text.lines().count(), 2);
    }

    #[test]
    fn the_file_rotates_and_history_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("limefan.log");
        // 上限设小一点，写几十行就会滚动几次
        let mut file = LogFile::open(&path, 200, 2).unwrap();
        for index in 0..60 {
            file.write(Level::Info, &format!("第 {index} 行，稍微写长一点好触发滚动"));
        }
        assert!(path.exists(), "主文件应当存在");
        assert!(dir.path().join("limefan.1.log").exists(), "应当有第一份历史");
        // keep = 2，所以只有 .1 和 .2
        assert!(dir.path().join("limefan.2.log").exists(), "应当有第二份历史");
        assert!(!dir.path().join("limefan.3.log").exists(), "keep=2 不该有第三份");
        // 最新的一行一定在主文件里
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("第 59 行"), "{text}");
    }

    #[test]
    fn only_warnings_and_errors_are_kept_as_recent() {
        let logger = Logger::silent();
        logger.info("常规流水");
        logger.warn("第一条警告");
        logger.error("第一条错误");
        let recent = logger.recent();
        assert_eq!(recent, vec!["第一条警告".to_string(), "第一条错误".to_string()]);
        // 环形：超出容量时丢最旧的
        for index in 0..RECENT_CAPACITY + 5 {
            logger.warn(format!("警告 {index}"));
        }
        let recent = logger.recent();
        assert_eq!(recent.len(), RECENT_CAPACITY);
        assert!(recent.last().unwrap().contains("警告 20"), "{recent:?}");
        assert!(!recent.iter().any(|line| line.contains("第一条警告")), "最旧的应当被挤掉");
    }

    #[test]
    fn appending_to_an_existing_file_keeps_history() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("limefan.log");
        {
            let logger = Logger::to_file(&path, 1_000_000, 3, false).unwrap();
            logger.info("第一次运行");
        }
        {
            let logger = Logger::to_file(&path, 1_000_000, 3, false).unwrap();
            logger.info("第二次运行");
        }
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("第一次运行") && text.contains("第二次运行"), "{text}");
    }
}
