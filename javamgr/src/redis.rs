//! Redis 支持：手写 RESP2 客户端（零新依赖），复用 `db.rs` 的 SSH 隧道 / SOCKS5 / HTTP CONNECT 代理。
//!
//! 连接路径与 SQL 数据库完全一致：配置在 `databases.json`，`kind = "redis"`，`database` 字段
//! 填数字库号（缺省 0），`password` 走 AUTH（`user` 非空且不是 `default` 时用 ACL 的 AUTH user pass）。
//! 不启用 TLS（rediss:// 不支持），供内网 / 隧道场景使用。

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use serde_json::{Value, json};

use crate::db::Database;

/// RESP2 应答。
#[derive(Debug, Clone, PartialEq)]
pub enum Resp {
    Simple(String),
    Error(String),
    Int(i64),
    Bulk(Option<Vec<u8>>),
    Array(Option<Vec<Resp>>),
}

impl Resp {
    /// 转成 JSON：批量字符串按 UTF-8 宽松解码（非 UTF-8 用替换字符），`nil` 转 `null`。
    pub fn to_json(&self) -> Value {
        match self {
            Resp::Simple(text) => json!(text),
            Resp::Error(text) => json!({ "error": text }),
            Resp::Int(number) => json!(number),
            Resp::Bulk(Some(bytes)) => json!(String::from_utf8_lossy(bytes)),
            Resp::Bulk(None) | Resp::Array(None) => Value::Null,
            Resp::Array(Some(items)) => Value::Array(items.iter().map(Resp::to_json).collect()),
        }
    }

    /// 取批量字符串或简单字符串的文本。
    pub fn text(&self) -> Option<String> {
        match self {
            Resp::Simple(text) => Some(text.clone()),
            Resp::Bulk(Some(bytes)) => Some(String::from_utf8_lossy(bytes).into_owned()),
            _ => None,
        }
    }
}

/// 编码一条 RESP 命令：`*N\r\n$len\r\narg\r\n...`（二进制安全，按字节长度）。
pub fn encode_command(args: &[String]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(format!("*{}\r\n", args.len()).as_bytes());
    for arg in args {
        out.extend_from_slice(format!("${}\r\n", arg.len()).as_bytes());
        out.extend_from_slice(arg.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out
}

/// 读一条 RESP 应答（递归支持嵌套数组）。
pub fn read_reply(reader: &mut impl BufRead) -> Result<Resp, String> {
    let mut line = String::new();
    let read = reader
        .read_line(&mut line)
        .map_err(|err| format!("读取 Redis 响应失败：{err}"))?;
    if read == 0 {
        return Err("Redis 连接被对端关闭".into());
    }
    let line = line.trim_end_matches(['\r', '\n']);
    let mut chars = line.chars();
    let tag = chars.next().ok_or("Redis 返回空响应行")?;
    let rest = chars.as_str();
    match tag {
        '+' => Ok(Resp::Simple(rest.to_owned())),
        '-' => Ok(Resp::Error(rest.to_owned())),
        ':' => rest
            .parse::<i64>()
            .map(Resp::Int)
            .map_err(|_| format!("Redis 整数响应无法解析：{line}")),
        '$' => {
            let len: i64 = rest
                .parse()
                .map_err(|_| format!("Redis 批量字符串长度无法解析：{line}"))?;
            if len < 0 {
                return Ok(Resp::Bulk(None));
            }
            let mut buf = vec![0u8; len as usize + 2];
            reader
                .read_exact(&mut buf)
                .map_err(|err| format!("读取 Redis 批量字符串失败：{err}"))?;
            buf.truncate(len as usize);
            Ok(Resp::Bulk(Some(buf)))
        }
        '*' => {
            let len: i64 = rest
                .parse()
                .map_err(|_| format!("Redis 数组长度无法解析：{line}"))?;
            if len < 0 {
                return Ok(Resp::Array(None));
            }
            let mut items = Vec::with_capacity(len.min(4096) as usize);
            for _ in 0..len {
                items.push(read_reply(reader)?);
            }
            Ok(Resp::Array(Some(items)))
        }
        other => Err(format!("无法识别的 Redis 响应类型「{other}」（{line}）")),
    }
}

/// 一条 Redis 连接（已 AUTH / SELECT 完成）。
pub struct RespConn {
    reader: BufReader<TcpStream>,
}

impl RespConn {
    /// 连接并完成 AUTH / SELECT。
    pub fn open(db: &Database, host: &str, port: u16) -> Result<Self, String> {
        let addr = (host, port)
            .to_socket_addrs()
            .map_err(|err| format!("Redis 地址无法解析 {host}:{port}：{err}"))?
            .next()
            .ok_or_else(|| format!("Redis 地址无法解析：{host}:{port}"))?;
        let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(10))
            .map_err(|err| format!("无法连接 Redis {host}:{port}：{err}"))?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
        let mut conn = Self {
            reader: BufReader::new(stream),
        };
        if !db.password.is_empty() {
            let user = db.user.trim();
            let args = if user.is_empty() || user.eq_ignore_ascii_case("default") {
                vec!["AUTH".to_owned(), db.password.clone()]
            } else {
                vec!["AUTH".to_owned(), user.to_owned(), db.password.clone()]
            };
            let reply = conn.command(&args)?;
            if let Resp::Error(err) = reply {
                return Err(format!("Redis AUTH 失败：{err}"));
            }
        }
        if let Some(index) = db_index(db)? {
            let reply = conn.command(&["SELECT".to_owned(), index.to_string()])?;
            if let Resp::Error(err) = reply {
                return Err(format!("Redis SELECT {index} 失败：{err}"));
            }
        }
        Ok(conn)
    }

    /// 发一条命令并读应答。
    pub fn command(&mut self, args: &[String]) -> Result<Resp, String> {
        if args.is_empty() {
            return Err("Redis 命令为空".into());
        }
        let bytes = encode_command(args);
        let stream = self.reader.get_mut();
        stream
            .write_all(&bytes)
            .map_err(|err| format!("发送 Redis 命令失败：{err}"))?;
        let _ = stream.flush();
        read_reply(&mut self.reader)
    }
}

/// `database` 字段里的库号（空表示 0 不发送 SELECT）。
fn db_index(db: &Database) -> Result<Option<u32>, String> {
    let text = db.database.trim();
    if text.is_empty() {
        return Ok(None);
    }
    match text.parse::<u32>() {
        Ok(0) => Ok(None),
        Ok(index) => Ok(Some(index)),
        Err(_) => Err(format!(
            "Redis 配置的 database 字段应为数字库号（如 \"0\" / \"3\"），当前是「{text}」"
        )),
    }
}

/// 从 INFO 文本里取字段（`key:value` 行）。
pub fn info_field(info: &str, key: &str) -> Option<String> {
    info.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        (name.trim() == key).then(|| value.trim().to_owned())
    })
}

/// 经配置的路径（直连 / SSH 隧道 / 代理）执行一条 Redis 命令。
/// 返回（应答 JSON，新开的 SSH 隧道交给调用方登记复用）。
pub fn run_via(
    db: &Database,
    args: &[String],
    existing: Option<u16>,
) -> Result<(Value, Option<crate::db::TunnelHandle>), String> {
    let target = crate::db::open_target(db, existing)?;
    let mut conn = RespConn::open(db, &target.host, target.port)?;
    let reply = conn.command(args)?;
    if let Resp::Error(err) = &reply {
        return Err(format!("Redis 返回错误：{err}"));
    }
    let mut value = reply.to_json();
    if let Value::Object(map) = &mut value {
        map.insert("viaTunnel".into(), json!(target.route == "ssh"));
        map.insert("viaProxy".into(), json!(target.route == "proxy"));
    }
    Ok((value, target.tunnel))
}

/// `db_test` 用：PING + INFO server 取版本。
pub fn probe(db: &Database, host: &str, port: u16) -> Result<String, String> {
    let mut conn = RespConn::open(db, host, port)?;
    let pong = conn.command(&["PING".into()])?;
    if let Resp::Error(err) = &pong {
        return Err(format!("Redis PING 失败：{err}"));
    }
    let info = conn.command(&["INFO".to_owned(), "server".into()])?;
    let text = info.text().unwrap_or_default();
    let version = info_field(&text, "redis_version");
    Ok(match version {
        Some(version) => format!("Redis {version}（{host}:{port}）"),
        None => format!("Redis 连接成功（{host}:{port}）"),
    })
}

/// `db_version` 用：版本与运行概况。
pub fn version_info(db: &Database, host: &str, port: u16) -> Result<Value, String> {
    let mut conn = RespConn::open(db, host, port)?;
    let server = conn.command(&["INFO".to_owned(), "server".into()])?;
    let server_text = server.text().ok_or("Redis INFO server 返回格式异常")?;
    let replication = conn
        .command(&["INFO".to_owned(), "replication".into()])
        .ok();
    let keyspace = conn.command(&["INFO".to_owned(), "keyspace".into()]).ok();
    let db_size = conn
        .command(&["DBSIZE".into()])
        .ok()
        .and_then(|reply| match reply {
            Resp::Int(size) => Some(size),
            _ => None,
        });
    let mut info = json!({
        "engine": "redis",
        "version": info_field(&server_text, "redis_version"),
        "mode": info_field(&server_text, "redis_mode"),
        "os": info_field(&server_text, "os"),
        "archBits": info_field(&server_text, "arch_bits"),
        "tcpPort": info_field(&server_text, "tcp_port"),
        "uptimeSeconds": info_field(&server_text, "uptime_in_seconds").and_then(|v| v.parse::<u64>().ok()),
        "dbSize": db_size,
    });
    if let Some(text) = replication.and_then(|reply| reply.text()) {
        info["role"] = json!(info_field(&text, "role"));
        info["connectedSlaves"] = json!(info_field(&text, "connected_slaves"));
    }
    if let Some(text) = keyspace.and_then(|reply| reply.text()) {
        let keys: Vec<&str> = text
            .lines()
            .filter(|line| line.starts_with("db") && line.contains("keys="))
            .collect();
        info["keyspace"] = json!(keys);
    }
    Ok(info)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn encodes_commands_as_resp_arrays() {
        let encoded = encode_command(&["SET".into(), "greeting".into(), "你好".into()]);
        let mut expected = b"*3\r\n$3\r\nSET\r\n$8\r\ngreeting\r\n".to_vec();
        expected.extend_from_slice(b"$6\r\n");
        expected.extend_from_slice("你好".as_bytes());
        expected.extend_from_slice(b"\r\n");
        assert_eq!(encoded, expected);
    }

    #[test]
    fn reads_simple_error_int_bulk_nil_and_arrays() {
        let mut cursor = Cursor::new(
            b"+OK\r\n-ERR bad thing\r\n:42\r\n$5\r\nhello\r\n$-1\r\n*2\r\n$1\r\na\r\n:1\r\n"
                .to_vec(),
        );
        assert_eq!(read_reply(&mut cursor).unwrap(), Resp::Simple("OK".into()));
        assert_eq!(
            read_reply(&mut cursor).unwrap(),
            Resp::Error("ERR bad thing".into())
        );
        assert_eq!(read_reply(&mut cursor).unwrap(), Resp::Int(42));
        assert_eq!(
            read_reply(&mut cursor).unwrap(),
            Resp::Bulk(Some(b"hello".to_vec()))
        );
        assert_eq!(read_reply(&mut cursor).unwrap(), Resp::Bulk(None));
        assert_eq!(
            read_reply(&mut cursor).unwrap(),
            Resp::Array(Some(vec![Resp::Bulk(Some(b"a".to_vec())), Resp::Int(1)]))
        );
    }

    #[test]
    fn converts_replies_to_json() {
        let array = Resp::Array(Some(vec![
            Resp::Bulk(Some(b"key".to_vec())),
            Resp::Int(3),
            Resp::Array(None),
        ]));
        assert_eq!(array.to_json(), json!(["key", 3, null]));
        assert_eq!(Resp::Bulk(None).to_json(), Value::Null);
    }

    #[test]
    fn parses_info_fields() {
        let info =
            "# Server\r\nredis_version:7.2.4\r\nredis_mode:standalone\r\nos:Linux 6.1 x86_64\r\n";
        assert_eq!(info_field(info, "redis_version").as_deref(), Some("7.2.4"));
        assert_eq!(
            info_field(info, "redis_mode").as_deref(),
            Some("standalone")
        );
        assert_eq!(info_field(info, "missing"), None);
    }
}
