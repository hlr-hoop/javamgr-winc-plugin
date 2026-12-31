//! MCP 调用审计：把每一次 `tools/call` 追加到 `<数据目录>/mcp-audit.jsonl`（JSON Lines，单行一条）。
//!
//! 记录字段：`ts`（Unix 毫秒）、`client`（`initialize` 上报的 clientInfo）、`tool`、`ok`、
//! `durationMs`、脱敏后的 `args`、失败时的 `error`。敏感参数（含 pass/secret/token 的键、
//! 代理地址里内嵌的密码）在落盘前替换为 `***`；超长字符串（大段 SQL / Lua 脚本）截断留头尾。
//! 文件超过 5 MiB 轮转为 `mcp-audit.1.jsonl`（只保留一份旧档）。

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

/// 单条记录里字符串参数的最大长度（超出留头尾）。
pub const ARG_TEXT_MAX: usize = 2000;
/// 轮转阈值。
pub const MAX_BYTES: u64 = 5 * 1024 * 1024;

/// 审计文件路径。
pub fn audit_path(base: &Path) -> PathBuf {
    base.join("mcp-audit.jsonl")
}

/// 记录一次工具调用。写失败只告警到 stderr，不影响工具本身的返回。
pub fn record(
    base: &Path,
    client: &str,
    tool: &str,
    args: &Value,
    outcome: &Result<Value, String>,
    duration_ms: u64,
) {
    let entry = json!({
        "ts": crate::bridge::now_ms(),
        "client": if client.is_empty() { "unknown" } else { client },
        "tool": tool,
        "ok": outcome.is_ok(),
        "durationMs": duration_ms,
        "args": redact_args(args),
        "error": outcome.as_ref().err().map(|err| truncate_text(err, ARG_TEXT_MAX)),
    });
    if let Err(err) = append_line(base, &entry) {
        eprintln!("javamgr: write mcp audit failed: {err}");
    }
}

fn append_line(base: &Path, entry: &Value) -> std::io::Result<()> {
    let path = audit_path(base);
    if let Ok(meta) = std::fs::metadata(&path)
        && meta.len() > MAX_BYTES
    {
        let rotated = base.join("mcp-audit.1.jsonl");
        let _ = std::fs::remove_file(&rotated);
        let _ = std::fs::rename(&path, &rotated);
    }
    let mut line = serde_json::to_string(entry).unwrap_or_else(|_| "{}".into());
    line.push('\n');
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    file.write_all(line.as_bytes())
}

/// 读取最近 `limit` 条记录（按时间升序返回；`tool` 给定时只保留该工具的记录）。
/// 逐行流式读取，内存只保留结果窗口。
pub fn read_recent(base: &Path, limit: usize, tool: Option<&str>) -> Vec<Value> {
    let path = audit_path(base);
    let Ok(file) = std::fs::File::open(&path) else {
        return Vec::new();
    };
    let mut window: VecDeque<Value> = VecDeque::new();
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let Some(tool) = tool
            && entry.get("tool").and_then(Value::as_str) != Some(tool)
        {
            continue;
        }
        window.push_back(entry);
        while window.len() > limit {
            window.pop_front();
        }
    }
    window.into_iter().collect()
}

/// 参数脱敏：敏感键替换为 `***`，代理地址里的内嵌密码打码，超长文本截断。
pub fn redact_args(args: &Value) -> Value {
    match args {
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, value) in map {
                let lower = key.to_lowercase();
                let sensitive =
                    lower.contains("pass") || lower.contains("secret") || lower.contains("token");
                if sensitive {
                    out.insert(key.clone(), json!("***"));
                } else if lower == "proxy" {
                    out.insert(key.clone(), json!(redact_proxy(value)));
                } else {
                    out.insert(key.clone(), redact_args(value));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(redact_args).collect()),
        Value::String(text) => json!(truncate_text(text, ARG_TEXT_MAX)),
        other => other.clone(),
    }
}

/// `[socks5|http]://user:pass@host:port` → `[socks5|http]://user:***@host:port`。
fn redact_proxy(value: &Value) -> Value {
    let Some(text) = value.as_str() else {
        return redact_args(value);
    };
    let (scheme, rest) = match text.split_once("://") {
        Some((scheme, rest)) => (format!("{scheme}://"), rest),
        None => (String::new(), text),
    };
    match rest.rsplit_once('@') {
        Some((auth, hostport)) => match auth.split_once(':') {
            Some((user, _)) => json!(format!("{scheme}{user}:***@{hostport}")),
            None => json!(format!("{scheme}{auth}@{hostport}")),
        },
        None => json!(truncate_text(text, ARG_TEXT_MAX)),
    }
}

/// 超长文本留头尾：`head…tail`。
fn truncate_text(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_owned();
    }
    let keep = max / 2;
    let head: String = text.chars().take(keep).collect();
    let tail: String = text.chars().skip(count - keep).collect();
    format!("{head}…[截断 {count} 字]…{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_base(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "javamgr-audit-{}-{}-{}",
            tag,
            std::process::id(),
            crate::bridge::next_seq()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn redacts_passwords_tokens_and_proxy_credentials() {
        let args = json!({
            "name": "prod",
            "password": "p@ss",
            "jumpPassword": "jump-secret",
            "apiToken": "t0k",
            "jvmArgs": "-Xmx512m",
            "proxy": "socks5://alice:hunter2@127.0.0.1:1080",
            "nested": { "secretKey": "abc", "port": 3306 }
        });
        let redacted = redact_args(&args);
        assert_eq!(redacted["password"], "***");
        assert_eq!(redacted["jumpPassword"], "***");
        assert_eq!(redacted["apiToken"], "***");
        assert_eq!(redacted["proxy"], "socks5://alice:***@127.0.0.1:1080");
        assert_eq!(redacted["jvmArgs"], "-Xmx512m");
        assert_eq!(redacted["nested"]["secretKey"], "***");
        assert_eq!(redacted["nested"]["port"], 3306);
    }

    #[test]
    fn appends_and_reads_back_filtered() {
        let base = temp_base("roundtrip");
        record(
            &base,
            "claude-code/2.1",
            "list_projects",
            &json!({}),
            &Ok(json!({})),
            3,
        );
        record(
            &base,
            "claude-code/2.1",
            "db_query",
            &json!({ "database": "prod", "sql": "SELECT 1", "password": "x" }),
            &Err("超时".into()),
            42,
        );
        let all = read_recent(&base, 10, None);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0]["tool"], "list_projects");
        assert_eq!(all[0]["ok"], true);
        assert_eq!(all[1]["ok"], false);
        assert_eq!(all[1]["error"], "超时");
        assert_eq!(all[1]["args"]["password"], "***");
        assert_eq!(all[1]["client"], "claude-code/2.1");

        let only = read_recent(&base, 10, Some("db_query"));
        assert_eq!(only.len(), 1);
        assert_eq!(only[0]["args"]["sql"], "SELECT 1");

        // limit 只保留最近 N 条。
        let last_one = read_recent(&base, 1, None);
        assert_eq!(last_one.len(), 1);
        assert_eq!(last_one[0]["tool"], "db_query");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn truncates_long_argument_text() {
        let long = "x".repeat(ARG_TEXT_MAX * 3);
        let redacted = redact_args(&json!({ "script": long }));
        let text = redacted["script"].as_str().unwrap();
        assert!(text.contains("截断"), "{text}");
        assert!(text.chars().count() < ARG_TEXT_MAX * 2);
    }
}
