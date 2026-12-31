//! MCP 与面板之间的跨进程桥接：UI 切换信号、单元测试运行记录与测试日志文件。
//!
//! 面板（Winc 插件进程）与 MCP 进程（`--mcp`）各自独立运行、共享同一数据目录：
//! - `mcp-signal.json`：MCP 成功触发启动 / 构建 / 单元测试后写入，面板轮询到后自动切换视图。
//! - `tests/<项目 id>.json`：最近一次单元测试运行记录（参数、来源、状态、退出码）。
//! - 日志目录下的 `<项目 id>.test.log`：单元测试专用日志（每次测试开始时清空重写）。

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::logbuf;

/// 面板需要切换的视图动作（由 MCP 进程写入，面板进程消费）。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UiSignal {
    /// 单调序号（纳秒时间戳），面板据此去重。
    pub seq: u64,
    /// `start`（启动进程）、`build`（构建）或 `test`（单元测试）。
    pub kind: String,
    /// 目标项目 id。
    pub project: String,
    /// 关联的测试运行 id（`test` 时有值）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
}

/// 单元测试运行记录。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct TestRecord {
    /// 运行 id（每次测试唯一）。
    pub run_id: String,
    /// 项目 id。
    pub project: String,
    /// 实际传入的 mvn 参数（如 `test -Dtest=FooTest`）。
    pub args: String,
    /// 触发来源：`mcp` 或 `panel`。
    pub source: String,
    /// 开始时刻（Unix 毫秒）。
    pub started_at: u64,
    /// 结束时刻（Unix 毫秒）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<u64>,
    /// 退出码。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// `running` / `passed` / `failed`。
    pub status: String,
}

/// 当前 Unix 毫秒。
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

/// 生成信号序号（纳秒时间戳，单调递增）。
pub fn next_seq() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or_default()
}

fn signal_path(base: &Path) -> PathBuf {
    base.join("mcp-signal.json")
}

/// 原子写入一条 UI 信号（临时文件 + 重命名）。
pub fn save_signal(base: &Path, signal: &UiSignal) -> io::Result<()> {
    fs::create_dir_all(base)?;
    let path = signal_path(base);
    let tmp = base.join("mcp-signal.json.tmp");
    fs::write(&tmp, serde_json::to_vec(signal).expect("signal serialize"))?;
    fs::rename(&tmp, &path)
}

/// 读取最近一条 UI 信号。
pub fn load_signal(base: &Path) -> Option<UiSignal> {
    let text = fs::read_to_string(signal_path(base)).ok()?;
    serde_json::from_str(&text).ok()
}

/// 测试记录目录。
fn tests_dir(base: &Path) -> PathBuf {
    base.join("tests")
}

/// 单个项目的测试记录路径。
pub fn test_record_path(base: &Path, project: &str) -> PathBuf {
    tests_dir(base).join(format!("{project}.json"))
}

/// 原子保存一条测试记录。
pub fn save_test_record(base: &Path, record: &TestRecord) -> io::Result<()> {
    let dir = tests_dir(base);
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{}.json", record.project));
    let tmp = dir.join(format!("{}.json.tmp", record.project));
    fs::write(&tmp, serde_json::to_vec_pretty(record).expect("test record serialize"))?;
    fs::rename(&tmp, &path)
}

/// 读取全部测试记录（损坏的文件跳过）。
pub fn load_test_records(base: &Path) -> Vec<TestRecord> {
    let Ok(entries) = fs::read_dir(tests_dir(base)) else {
        return Vec::new();
    };
    let mut records = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        if let Ok(record) = serde_json::from_str::<TestRecord>(&text) {
            records.push(record);
        }
    }
    records
}

/// 删除项目的测试记录。
pub fn clear_test_record(base: &Path, project: &str) {
    let _ = fs::remove_file(test_record_path(base, project));
}

/// 单元测试日志文件路径（日志目录下 `<项目 id>.test.log`）。
pub fn test_log_file(logs_dir: &Path, project: &str) -> PathBuf {
    logs_dir.join(format!("{project}.test.log"))
}

/// 开始一次新测试：清空该项目的测试日志文件。
pub fn reset_test_log(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, b"")
}

/// 向测试日志追加一行（带 `HH:MM:SS LEVEL` 前缀，格式与项目日志一致）。
pub fn append_test_log(path: &Path, text: &str) -> io::Result<()> {
    let trimmed = text.trim_end_matches(['\r', '\n']);
    if trimmed.trim().is_empty() {
        return Ok(());
    }
    let level = logbuf::guess_level(trimmed);
    let stamped = format!(
        "{} {} {}\n",
        logbuf::line_time(now_ms()),
        level.name(),
        trimmed
    );
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(stamped.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "winc-bridge-{tag}-{}-{}",
            std::process::id(),
            next_seq()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 信号保存后可按序号读回，覆盖写入取最新一条。
    #[test]
    fn signal_roundtrip() {
        let dir = temp_dir("sig");
        let first = UiSignal {
            seq: 10,
            kind: "start".into(),
            project: "p1".into(),
            run_id: None,
        };
        save_signal(&dir, &first).unwrap();
        let loaded = load_signal(&dir).unwrap();
        assert_eq!(loaded.seq, 10);
        assert_eq!(loaded.kind, "start");
        assert_eq!(loaded.project, "p1");
        let second = UiSignal {
            seq: 11,
            kind: "test".into(),
            project: "p1".into(),
            run_id: Some("run1".into()),
        };
        save_signal(&dir, &second).unwrap();
        let loaded = load_signal(&dir).unwrap();
        assert_eq!(loaded.seq, 11);
        assert_eq!(loaded.run_id.as_deref(), Some("run1"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// 测试记录按项目保存、读取与删除；损坏文件被忽略。
    #[test]
    fn test_records_roundtrip() {
        let dir = temp_dir("rec");
        let record = TestRecord {
            run_id: "run-1".into(),
            project: "p1".into(),
            args: "test -Dtest=FooTest".into(),
            source: "mcp".into(),
            started_at: 100,
            finished_at: Some(200),
            exit_code: Some(0),
            status: "passed".into(),
        };
        save_test_record(&dir, &record).unwrap();
        let loaded = load_test_records(&dir);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].args, "test -Dtest=FooTest");
        assert_eq!(loaded[0].status, "passed");
        fs::write(tests_dir(&dir).join("broken.json"), b"{not json").unwrap();
        assert_eq!(load_test_records(&dir).len(), 1);
        clear_test_record(&dir, "p1");
        assert!(load_test_records(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    /// 测试日志清空后追加的行带级别前缀，可被 `parse_stamped_level` 解析。
    #[test]
    fn test_log_append_and_reset() {
        let dir = temp_dir("log");
        let path = test_log_file(&dir, "p1");
        reset_test_log(&path).unwrap();
        append_test_log(&path, "Tests run: 2, Failures: 0").unwrap();
        append_test_log(&path, "[ERROR] boom").unwrap();
        append_test_log(&path, "   ").unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(logbuf::parse_stamped_level(lines[0]), Some(logbuf::Level::Info));
        assert_eq!(logbuf::parse_stamped_level(lines[1]), Some(logbuf::Level::Error));
        reset_test_log(&path).unwrap();
        assert!(fs::read_to_string(&path).unwrap().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
