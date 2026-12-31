//! 每个项目的日志缓冲：内存环形缓冲 + 落盘文件（大小轮转）+ 级别解析与过滤。

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// 日志级别，从行内容猜测。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// 一般信息。
    Info,
    /// 警告。
    Warn,
    /// 错误。
    Error,
}

impl Level {
    /// 界面上显示的名称。
    pub fn name(self) -> &'static str {
        match self {
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }

    /// 从名称解析级别。
    pub fn parse(text: &str) -> Option<Level> {
        match text {
            "INFO" => Some(Self::Info),
            "WARN" => Some(Self::Warn),
            "ERROR" => Some(Self::Error),
            _ => None,
        }
    }
}

/// 一行日志。
#[derive(Debug, Clone)]
pub struct LogLine {
    /// 收到的时刻（Unix 毫秒）。
    pub at: u64,
    /// 猜测的级别。
    pub level: Level,
    /// 行文本（不含换行，已按 UTF-8 / GBK 解码）。
    pub text: String,
}

/// 每个项目的日志缓冲与落盘文件。
pub struct LogBuffer {
    lines: VecDeque<LogLine>,
    capacity: usize,
    file: Option<(PathBuf, u64)>,
    /// 单个日志文件的大小上限（10 MiB）。
    rotate_size: u64,
    /// 轮转后保留的旧文件数。
    keep_rotated: usize,
}

/// 从原始字节解码一行：合法 UTF-8 直接用，否则按 GBK 解码（Windows 常见）。
pub fn decode_line(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => {
            let (decoded, _, _) = encoding_rs::GBK.decode(bytes);
            decoded.into_owned()
        }
    }
}

/// 猜测一行日志的级别：命中 ERROR/异常词为错误，WARN 为警告，其余信息。
pub fn guess_level(text: &str) -> Level {
    let upper = text.to_ascii_uppercase();
    if upper.contains("[ERROR]")
        || upper.contains("ERROR:")
        || upper.contains("\"ERROR\"")
        || upper.contains("EXCEPTION")
        || upper.contains("SEVERE")
        || upper.contains("FATAL")
    {
        return Level::Error;
    }
    if upper.contains("[WARN")
        || upper.contains("WARNING")
        || upper.contains("WARN:")
        || upper.contains("\"WARN\"")
    {
        return Level::Warn;
    }
    Level::Info
}

/// 当前 Unix 毫秒。
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

/// 行文本展示时刻 HH:MM:SS（UTC）。
pub fn line_time(at: u64) -> String {
    let secs = at / 1000;
    let (h, m, s) = ((secs / 3600) % 24, (secs / 60) % 60, secs % 60);
    format!("{h:02}:{m:02}:{s:02}")
}

/// 续行前缀 `  ↩ ` 占用的显示列数。
pub const FOLD_CONT_PREFIX: &str = "  ↩ ";
pub const FOLD_CONT_COLS: usize = 4;

/// 单个字符占用的显示列数：ASCII 1 列、制表符 4 列、其它（中文/全角等）按 2 列。
fn fold_char_cols(ch: char) -> usize {
    if ch.is_ascii() {
        if ch == '\t' { 4 } else { 1 }
    } else if ch == '\u{21A9}' {
        // 「↩」按等宽 1 列计，使续行前缀「  ↩ 」正好 4 列（与 FOLD_CONT_COLS 一致）。
        1
    } else {
        2
    }
}

/// 字符串的显示列数（供测试与其他宽度估算复用）。
pub fn display_cols(text: &str) -> usize {
    text.chars().map(fold_char_cols).sum()
}

/// 长行折行：按显示列数折行，每行总宽度不超过 `width` 列（首行可用满 `width`，
/// 续行以「  ↩ 」开头、占 4 列，正文最多 `width - 4` 列），节点协议无横向滚动条。
/// 中文/全角字符按 2 列计，保证自动折行与等宽日志的实际渲染宽度一致。
pub fn fold_line(text: &str, width: usize) -> String {
    if width == 0 || display_cols(text) <= width {
        return text.to_owned();
    }
    let mut out = String::new();
    let mut rest = text;
    let mut first = true;
    while !rest.is_empty() {
        let cap = if first {
            width
        } else {
            width.saturating_sub(FOLD_CONT_COLS).max(1)
        };
        let mut used = 0usize;
        let mut end = rest.len();
        for (index, ch) in rest.char_indices() {
            let w = fold_char_cols(ch);
            if used + w > cap && index > 0 {
                end = index;
                break;
            }
            used += w;
        }
        if !first {
            out.push('\n');
            out.push_str(FOLD_CONT_PREFIX);
        }
        out.push_str(&rest[..end]);
        rest = &rest[end..];
        first = false;
    }
    out
}

/// 解析落盘行的级别前缀（`HH:MM:SS LEVEL …`）。
pub fn parse_stamped_level(line: &str) -> Option<Level> {
    let mut parts = line.splitn(3, ' ');
    let _time = parts.next()?;
    Level::parse(parts.next()?)
}

impl LogBuffer {
    /// 新建：内存上限 `capacity` 行，日志落到 `dir/<name>.log`（可选）。
    pub fn new(capacity: usize, file: Option<PathBuf>) -> Self {
        let file = file.map(|path| {
            let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            (path, size)
        });
        Self {
            lines: VecDeque::with_capacity(capacity.min(1024)),
            capacity,
            file,
            rotate_size: 10 << 20,
            keep_rotated: 2,
        }
    }

    /// 更换落盘文件：已有内容不迁移，切换后新日志追加写入新文件；`None` 关闭落盘。
    pub fn set_file(&mut self, file: Option<PathBuf>) {
        self.file = file.map(|path| {
            let size = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
            (path, size)
        });
    }

    /// 追加一行。
    pub fn push(&mut self, line: String) {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            return;
        }
        let level = guess_level(trimmed);
        self.lines.push_back(LogLine {
            at: now_ms(),
            level,
            text: trimmed.to_owned(),
        });
        while self.lines.len() > self.capacity {
            self.lines.pop_front();
        }
        self.write_file(trimmed, level);
    }

    /// 落盘一行，超 10 MiB 时轮转（`<name>.log` → `<name>.1.log`…）。
    fn write_file(&mut self, text: &str, level: Level) {
        let Some(path) = self.file.as_ref().map(|(path, _)| path.clone()) else {
            return;
        };
        if self
            .file
            .as_ref()
            .is_some_and(|(_, size)| *size > self.rotate_size)
        {
            self.rotate(&path);
            if let Some((_, size)) = self.file.as_mut() {
                *size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            }
        }
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
            let stamped = format!("{} {} {}\n", line_time(now_ms()), level.name(), text);
            if file.write_all(stamped.as_bytes()).is_ok()
                && let Some((_, size)) = self.file.as_mut()
            {
                *size += stamped.len() as u64;
            }
        }
    }

    /// 轮转：`.k.log` → `.k+1.log`，最旧的丢弃。
    fn rotate(&self, path: &Path) {
        for k in (1..self.keep_rotated).rev() {
            let from = rotated_path(path, k);
            if from.exists() {
                let _ = fs::rename(&from, rotated_path(path, k + 1));
            }
        }
        if path.exists() {
            let _ = fs::rename(path, rotated_path(path, 1));
        }
    }
    /// 按最小级别与关键字取尾部日志，拼成不超过 `max_chars` 的文本（供页面节点显示）。
    pub fn view(&self, min_level: Option<Level>, keyword: &str, max_chars: usize) -> String {
        let needle = keyword.to_lowercase();
        let mut kept: Vec<&LogLine> = self
            .lines
            .iter()
            .filter(|line| min_level.is_none_or(|min| line.level >= min))
            .filter(|line| {
                needle.is_empty() || line.text.to_lowercase().contains(&needle)
            })
            .collect();
        kept.reverse();
        let mut out = String::new();
        for line in kept {
            let piece = format!("{} {} {}", line_time(line.at), line.level.name(), line.text);
            if out.chars().count() + piece.chars().count() > max_chars {
                break;
            }
            if !out.is_empty() {
                out.insert(0, '\n');
            }
            out.insert_str(0, &piece);
        }
        out
    }

    /// 按最小级别与关键字取尾部若干行（供 MCP 的 read_logs 返回行列表）。
    pub fn view_lines(&self, min_level: Option<Level>, keyword: &str, max_lines: usize) -> Vec<String> {
        let needle = keyword.to_lowercase();
        let kept: Vec<String> = self
            .lines
            .iter()
            .filter(|line| min_level.is_none_or(|min| line.level >= min))
            .filter(|line| needle.is_empty() || line.text.to_lowercase().contains(&needle))
            .rev()
            .take(max_lines)
            .map(|line| format!("{} {} {}", line_time(line.at), line.level.name(), line.text))
            .collect();
        let mut lines = kept;
        lines.reverse();
        lines
    }

    /// 取过滤后的全部行（供匹配导航），每行带时间与级别前缀。
    pub fn lines_vec(&self, min_level: Option<Level>, keyword: &str) -> Vec<String> {
        let needle = keyword.to_lowercase();
        self.lines
            .iter()
            .filter(|line| min_level.is_none_or(|min| line.level >= min))
            .filter(|line| needle.is_empty() || line.text.to_lowercase().contains(&needle))
            .map(|line| format!("{} {} {}", line_time(line.at), line.level.name(), line.text))
            .collect()
    }

    /// 缓冲中的总行数。
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.lines.len()
    }

    /// 清空内存缓冲。
    pub fn clear(&mut self) {
        self.lines.clear();
    }

    /// 清空内存缓冲并截断落盘文件（保留文件本身，不删除），用于启动/重启前重新记录日志。
    pub fn reset(&mut self) {
        self.lines.clear();
        if let Some((path, size)) = &mut self.file {
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::write(&*path, b"");
            *size = 0;
        }
    }
}

/// 第 `k` 份轮转文件的路径。
fn rotated_path(path: &Path, k: usize) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stem = name.strip_suffix(".log").unwrap_or(&name);
    path.with_file_name(format!("{stem}.{k}.log"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buffer() -> LogBuffer {
        LogBuffer::new(1000, None)
    }

    /// 级别猜测：错误词、警告词与普通行。
    #[test]
    fn level_guessing() {
        assert_eq!(guess_level("x [ERROR] boom"), Level::Error);
        assert_eq!(guess_level("java.lang.Exception: boom"), Level::Error);
        assert_eq!(guess_level("[WARN] slow"), Level::Warn);
        assert_eq!(guess_level("SLF4J: warning about X"), Level::Warn);
        assert_eq!(guess_level("started on port 8080"), Level::Info);
    }

    /// 解码：UTF-8 原样，非法字节按 GBK。
    #[test]
    fn decoding() {
        assert_eq!(decode_line("你好".as_bytes()), "你好");
        // GBK 的「你好」是 0xC4 0xE3 0xBA 0xC3，不是合法 UTF-8。
        let gbk = [0xC4u8, 0xE3, 0xBA, 0xC3];
        assert_eq!(decode_line(&gbk), "你好");
    }

    /// 环形缓冲按容量截断。
    #[test]
    fn capacity_trims() {
        let mut log = LogBuffer::new(3, None);
        for i in 0..5 {
            log.push(format!("line {i}"));
        }
        assert_eq!(log.len(), 3);
        assert!(log.view(None, "", 5000).contains("line 4"));
        assert!(!log.view(None, "", 5000).contains("line 0"));
    }

    /// 视图按级别与关键字过滤。
    #[test]
    fn view_filters() {
        let mut log = buffer();
        log.push("service started".into());
        log.push("[WARN] slow disk".into());
        log.push("[ERROR] boom".into());
        let all = log.view(None, "", 5000);
        assert!(all.contains("boom"));
        let only_errors = log.view(Some(Level::Error), "", 5000);
        assert!(only_errors.contains("boom"));
        assert!(!only_errors.contains("slow disk"));
        let keyword = log.view(None, "disk", 5000);
        assert!(keyword.contains("slow disk"));
        assert!(!keyword.contains("boom"));
    }

    /// 视图截断到字符上限，且保住最新的行。
    #[test]
    fn view_caps_chars() {
        let mut log = buffer();
        for i in 0..50 {
            log.push(format!("line-{i:03} {}", "x".repeat(100)));
        }
        let text = log.view(None, "", 400);
        assert!(text.chars().count() <= 400 + "line-049 ".len() + 100);
        assert!(text.contains("line-049"), "最新的行必须保留");
    }

    /// 落盘并轮转。
    #[test]
    fn writes_and_rotates() {
        let dir = std::env::temp_dir().join(format!("winc-log-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("p1.log");
        let mut log = LogBuffer::new(100, Some(path.clone()));
        log.rotate_size = 0; // 每行都触发轮转检查
        for i in 0..4 {
            log.push(format!("entry {i}"));
        }
        assert!(path.exists(), "当前文件应存在");
        assert!(rotated_path(&path, 1).exists(), "轮转文件应存在");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 空行不入缓冲。
    #[test]
    fn skips_blank_lines() {
        let mut log = buffer();
        log.push("\r\n".into());
        assert_eq!(log.len(), 0);
    }

    /// 启动/重启前重置：保留文件本身，内容截断为空；内存缓冲清空；新日志重新从头写入。
    #[test]
    fn reset_truncates_file_and_clears_memory() {
        let dir = std::env::temp_dir().join(format!("winc-log-reset-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("p1.log");
        let mut log = LogBuffer::new(100, Some(path.clone()));
        log.push("old line".into());
        assert!(fs::read_to_string(&path).unwrap().contains("old line"));
        log.reset();
        assert_eq!(log.len(), 0, "内存缓冲清空");
        assert!(path.exists(), "文件必须保留，不删除");
        assert!(fs::read_to_string(&path).unwrap().is_empty(), "文件内容截断为空");
        log.push("fresh line".into());
        let content = fs::read_to_string(&path).unwrap();
        assert!(
            content.contains("fresh line") && !content.contains("old line"),
            "新日志从头写入：{content}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
