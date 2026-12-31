//! Elasticsearch 支持：极简 HTTP/1.1 客户端（明文 `http://`，Basic 认证），
//! 复用 `db.rs` 的 SSH 隧道 / SOCKS5 / HTTP CONNECT 代理；零新依赖。
//!
//! 只支持 http（不启用 TLS），内网 / 隧道场景足够；`https` 需求在 `db.rs` 校验阶段直接拒绝。

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::db::Database;

/// 读响应体的上限（超出截断并标注）。
pub const BODY_MAX: usize = 8 * 1024 * 1024;

/// 一次 HTTP 请求的应答。
#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub body: String,
    pub truncated: bool,
}

/// 连到目标并发送一个请求，返回解析后的应答。
pub fn http_request(
    host: &str,
    port: u16,
    user: &str,
    password: &str,
    method: &str,
    path: &str,
    body: Option<&str>,
    timeout: Duration,
) -> Result<HttpResponse, String> {
    let addr = (host, port)
        .to_socket_addrs()
        .map_err(|err| format!("ES 地址无法解析 {host}:{port}：{err}"))?
        .next()
        .ok_or_else(|| format!("ES 地址无法解析：{host}:{port}"))?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(10))
        .map_err(|err| format!("无法连接 ES {host}:{port}：{err}"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let _ = stream.set_nodelay(true);

    let mut request = String::new();
    request.push_str(&format!("{method} {path} HTTP/1.1\r\n"));
    request.push_str(&format!("Host: {host}:{port}\r\n"));
    request.push_str("Connection: close\r\n");
    request.push_str("Accept: application/json\r\n");
    request.push_str("User-Agent: javamgr-es/0.3\r\n");
    if !user.is_empty() || !password.is_empty() {
        let token = crate::db::base64_encode(format!("{user}:{password}").as_bytes());
        request.push_str(&format!("Authorization: Basic {token}\r\n"));
    }
    if let Some(body) = body {
        request.push_str("Content-Type: application/json\r\n");
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    request.push_str("\r\n");
    if let Some(body) = body {
        request.push_str(body);
    }
    stream
        .write_all(request.as_bytes())
        .map_err(|err| format!("发送 ES 请求失败：{err}"))?;
    let _ = stream.flush();

    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    let mut truncated = false;
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if raw.len() + n > BODY_MAX + 256 * 1024 {
                    // 头 + 体上限：再读就丢弃，但把已读部分留作解析。
                    truncated = true;
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::TimedOut =>
            {
                return Err(format!("读取 ES 响应超时（{}s）", timeout.as_secs()));
            }
            Err(err) => return Err(format!("读取 ES 响应失败：{err}")),
        }
    }
    let mut response = parse_response(&raw)?;
    if truncated {
        response.truncated = true;
    }
    Ok(response)
}

/// 解析 HTTP/1.x 应答（头 + 可能为 chunked 的体）。
pub fn parse_response(raw: &[u8]) -> Result<HttpResponse, String> {
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or("ES 响应格式异常：缺少头部结束符")?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let body_bytes = &raw[split + 4..];
    let mut lines = head.lines();
    let status_line = lines.next().unwrap_or_default();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| format!("ES 响应状态行无法解析：{status_line}"))?;
    let chunked = lines.any(|line| {
        let lower = line.to_lowercase();
        lower.starts_with("transfer-encoding:") && lower.contains("chunked")
    });
    let body = if chunked {
        decode_chunked(body_bytes)?
    } else {
        body_bytes.to_vec()
    };
    Ok(HttpResponse {
        status,
        body: String::from_utf8_lossy(&body).into_owned(),
        truncated: false,
    })
}

/// 解码 `Transfer-Encoding: chunked` 的体。
pub fn decode_chunked(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let Some(rel) = data[pos..].windows(2).position(|window| window == b"\r\n") else {
            return Err("chunked 响应缺少块长度行".into());
        };
        let line = String::from_utf8_lossy(&data[pos..pos + rel]);
        let size_text = line.split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| format!("chunked 块长度非法：{size_text}"))?;
        pos += rel + 2;
        if size == 0 {
            break;
        }
        if pos + size > data.len() {
            return Err("chunked 响应体不完整".into());
        }
        out.extend_from_slice(&data[pos..pos + size]);
        pos += size;
        if data[pos..].starts_with(b"\r\n") {
            pos += 2;
        }
    }
    Ok(out)
}

/// 校验索引表达式：`logs-*`、`a,b`、`_all`、空串（全部）都允许；出现 `/ ? # 空白` 拒绝。
pub fn validate_index(index: &str) -> Result<String, String> {
    let text = index.trim();
    if text.is_empty() {
        return Ok(String::new());
    }
    let ok = text
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '*' | ','));
    if !ok {
        return Err(format!(
            "索引名非法：「{text}」（仅允许字母数字与 _ - . * ,）"
        ));
    }
    Ok(text.to_owned())
}

/// 校验 `es_request` 的路径与方法。
pub fn validate_request(method: &str, path: &str) -> Result<(String, String), String> {
    let method = method.trim().to_uppercase();
    if !matches!(
        method.as_str(),
        "GET" | "POST" | "PUT" | "DELETE" | "HEAD" | "PATCH"
    ) {
        return Err(format!(
            "方法不支持：「{method}」（GET/POST/PUT/DELETE/HEAD/PATCH）"
        ));
    }
    let path = path.trim();
    if !path.starts_with('/') || path.len() < 1 {
        return Err("path 必须以 / 开头（如 /_cat/indices?format=json）".into());
    }
    if path
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '#' | '\r' | '\n'))
    {
        return Err("path 不能包含空白或 #".into());
    }
    Ok((method, path.to_owned()))
}

/// 按配置的路径（直连 / SSH 隧道 / 代理）发一次 ES 请求。返回（应答，新开的隧道）。
pub fn request_via(
    db: &Database,
    method: &str,
    path: &str,
    body: Option<&str>,
    existing: Option<u16>,
) -> Result<(HttpResponse, Option<crate::db::TunnelHandle>), String> {
    let target = crate::db::open_target(db, existing)?;
    let response = http_request(
        &target.host,
        target.port,
        &db.user,
        &db.password,
        method,
        path,
        body,
        Duration::from_secs(30),
    )?;
    Ok((response, target.tunnel))
}

fn status_hint(status: u16) -> String {
    match status {
        401 | 403 => "（认证失败：检查 user / password，或该账号权限不足）".into(),
        404 => "（索引或路径不存在）".into(),
        _ => String::new(),
    }
}

/// `db_test` 用：GET / 取版本。
pub fn probe(db: &Database, host: &str, port: u16) -> Result<String, String> {
    let response = http_request(
        host,
        port,
        &db.user,
        &db.password,
        "GET",
        "/",
        None,
        Duration::from_secs(10),
    )?;
    if response.status != 200 {
        let snippet: String = response.body.chars().take(200).collect();
        return Err(format!(
            "ES 返回 HTTP {}{}：{snippet}",
            response.status,
            status_hint(response.status)
        ));
    }
    let value: Value = serde_json::from_str(&response.body).unwrap_or(Value::Null);
    let version = value["version"]["number"].as_str().unwrap_or("未知版本");
    Ok(format!("Elasticsearch {version}（{host}:{port}）"))
}

/// `db_version` 用：集群与版本信息。
pub fn version_info(db: &Database, host: &str, port: u16) -> Result<Value, String> {
    let response = http_request(
        host,
        port,
        &db.user,
        &db.password,
        "GET",
        "/",
        None,
        Duration::from_secs(10),
    )?;
    if response.status != 200 {
        let snippet: String = response.body.chars().take(300).collect();
        return Err(format!(
            "ES 返回 HTTP {}{}：{snippet}",
            response.status,
            status_hint(response.status)
        ));
    }
    let value: Value = serde_json::from_str(&response.body)
        .map_err(|err| format!("ES 根路径响应不是合法 JSON：{err}"))?;
    Ok(json!({
        "engine": "es",
        "version": value["version"]["number"],
        "luceneVersion": value["version"]["lucene_version"],
        "buildFlavor": value["version"]["build_flavor"],
        "clusterName": value["cluster_name"],
        "clusterUuid": value["cluster_uuid"],
        "nodeName": value["name"],
        "tagline": value["tagline"],
    }))
}

/// `es_search` 的请求体：`body` 优先；否则 `query`（JSON 的 query 对象）或 `queryString`（全字段检索）。
pub fn build_search_body(
    body: Option<&str>,
    query: Option<&str>,
    query_string: Option<&str>,
    size: usize,
    from: usize,
) -> Result<String, String> {
    if let Some(body) = body {
        serde_json::from_str::<Value>(body).map_err(|err| format!("body 不是合法 JSON：{err}"))?;
        return Ok(body.to_owned());
    }
    let query_part = if let Some(query) = query {
        let parsed: Value =
            serde_json::from_str(query).map_err(|err| format!("query 不是合法 JSON：{err}"))?;
        parsed
    } else if let Some(text) = query_string {
        json!({ "query_string": { "query": text } })
    } else {
        json!({ "match_all": {} })
    };
    Ok(json!({
        "size": size,
        "from": from,
        "query": query_part
    })
    .to_string())
}

/// `health_check` 用：对任意 http 服务发一次 GET，返回状态码与耗时（不抛 HTTP 错误）。
pub fn http_probe(port: u16, path: &str, timeout: Duration) -> Result<(u16, u64), String> {
    let started = Instant::now();
    let response = http_request("127.0.0.1", port, "", "", "GET", path, None, timeout)?;
    Ok((response.status, started.elapsed().as_millis() as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_response() {
        let raw =
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}";
        let resp = parse_response(raw).unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, "{}");
        let err = parse_response(b"no header").unwrap_err();
        assert!(err.contains("缺少头部结束符"));
    }

    #[test]
    fn decodes_chunked_body() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6;ext=1\r\n world\r\n0\r\n\r\n";
        let resp = parse_response(raw).unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, "hello world");
        assert!(decode_chunked(b"zz\r\n").is_err());
    }

    #[test]
    fn validates_index_and_request() {
        assert_eq!(validate_index("logs-*").unwrap(), "logs-*");
        assert_eq!(validate_index("").unwrap(), "");
        assert!(validate_index("a/b").is_err());
        assert_eq!(
            validate_request("get", "/_cat/indices?format=json").unwrap(),
            ("GET".to_owned(), "/_cat/indices?format=json".to_owned())
        );
        assert!(validate_request("TRACE", "/").is_err());
        assert!(validate_request("GET", "no-slash").is_err());
        assert!(validate_request("GET", "/a b").is_err());
    }

    #[test]
    fn builds_search_body_variants() {
        let body = build_search_body(None, None, Some("level:ERROR"), 5, 10).unwrap();
        let value: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["size"], 5);
        assert_eq!(value["from"], 10);
        assert_eq!(value["query"]["query_string"]["query"], "level:ERROR");

        let with_query =
            build_search_body(None, Some(r#"{"term":{"status":500}}"#), None, 10, 0).unwrap();
        let value: Value = serde_json::from_str(&with_query).unwrap();
        assert_eq!(value["query"]["term"]["status"], 500);

        let raw =
            build_search_body(Some(r#"{"query":{"match_all":{}}}"#), None, None, 10, 0).unwrap();
        assert_eq!(raw, r#"{"query":{"match_all":{}}}"#);
        assert!(build_search_body(Some("not json"), None, None, 10, 0).is_err());
        assert!(build_search_body(None, Some("{bad"), None, 10, 0).is_err());
    }
}
