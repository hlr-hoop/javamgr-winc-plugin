//! 运行记录（`runs/<项目id>.json`）：跨进程 / 跨会话的进程接管依据。
//!
//! 插件主进程与 MCP 模式都把启动的 java 进程号写进记录；任一侧重启后按记录重识别：
//! 进程仍活着就接管显示与停止（stdout 管道无法重挂，日志接管不了——javamgr 同款限制）。

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// 一条运行记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    /// java 进程号。
    pub pid: u32,
    /// 进程组号（== pid，进程组启动）。
    pub pgid: i32,
    /// 启动时刻（Unix 毫秒），用于显示运行时长。
    pub started_at: u64,
}

/// 记录目录：数据目录下的 `runs`。
fn dir(base: &Path) -> PathBuf {
    base.join("runs")
}

/// 单个项目的记录路径。
fn path_for(base: &Path, project: &str) -> PathBuf {
    dir(base).join(format!("{project}.json"))
}

/// 写入（原子替换），目录不存在时创建。
pub fn save(base: &Path, project: &str, record: &RunRecord) -> std::io::Result<()> {
    let dir = dir(base);
    fs::create_dir_all(&dir)?;
    let path = path_for(base, project);
    let tmp = dir.join(format!("{project}.json.tmp"));
    fs::write(&tmp, serde_json::to_vec(record).expect("record serialize"))?;
    fs::rename(&tmp, &path)
}

/// 删除记录。
pub fn clear(base: &Path, project: &str) {
    let _ = fs::remove_file(path_for(base, project));
}

/// 读取记录（不判活）。
pub fn load(base: &Path, project: &str) -> Option<RunRecord> {
    let text = fs::read_to_string(path_for(base, project)).ok()?;
    serde_json::from_str(&text).ok()
}

/// 读取仍存活（或无法判定时保守视为存活）的记录；进程已死时顺带删除文件并返回 `None`。
pub fn load_alive(base: &Path, project: &str) -> Option<RunRecord> {
    let record = load(base, project)?;
    if process_alive(record.pid) {
        Some(record)
    } else {
        clear(base, project);
        None
    }
}

/// 进程是否存活。Unix 用 `kill(pid, 0)`（EPERM 也算活着）；Windows 上保守视为
/// 存活（不误删记录、不重复启动），由用户在面板里显式停止。
pub fn process_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // SAFETY：kill 只带进程号与空信号。
        let result = unsafe { libc::kill(pid as i32, 0) };
        result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(windows)]
    {
        let _ = pid;
        true
    }
}

/// 当前 Unix 毫秒。
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 保存后按活进程读回；死进程（负 pid 之外的判定在本平台不可伪造时跳过）。
    #[test]
    fn roundtrip() {
        let base = std::env::temp_dir().join(format!("winc-runs-test-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let record = RunRecord {
            pid: std::process::id(), // 自己必然活着
            pgid: 1,
            started_at: 1234,
        };
        save(&base, "p1", &record).unwrap();
        let loaded = load_alive(&base, "p1").unwrap();
        assert_eq!(loaded.pid, record.pid);
        assert_eq!(loaded.started_at, 1234);
        clear(&base, "p1");
        assert!(load_alive(&base, "p1").is_none());
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// 死进程的记录被读取时清掉。pid 1 在 macOS/Linux 上是 launchd/init，kill(1,0) 可行但
    /// 有些容器环境不允许；改用一个大概率不存在的巨大 pid。
    #[test]
    fn dead_process_cleared() {
        let base = std::env::temp_dir().join(format!("winc-runs-dead-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let record = RunRecord {
            pid: u32::MAX - 7, // 几乎必然不存在
            pgid: 1,
            started_at: 0,
        };
        save(&base, "p2", &record).unwrap();
        if !process_alive(record.pid) {
            assert!(load_alive(&base, "p2").is_none());
            assert!(!path_for(&base, "p2").exists(), "死记录应被清理");
        }
        std::fs::remove_dir_all(&base).unwrap();
    }
}
