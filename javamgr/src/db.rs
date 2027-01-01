//! 数据库连接配置与查询：全局库列表（`databases.json`）、可选 SSH 隧道（`ssh -L`）
//! 或普通代理（SOCKS5 / HTTP CONNECT 本地转发）、连接测试与 MySQL/PostgreSQL 查询。
//! 密码明文存本机数据目录（与 javamgr 同级别的本地单用户工具）。

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// 一个数据库连接配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Database {
    /// 配置标识。
    pub id: String,
    /// 显示名称。
    pub name: String,
    /// 数据库引擎：`mysql`（缺省）/ `postgres` / `doris` / `redis` / `es`
    /// （PostgreSQL 接受 pg / pgsql 别名，ES 接受 elasticsearch 别名）。
    #[serde(default)]
    pub kind: String,
    /// 数据库主机（隧道时为「跳板机视角」的目标主机）。
    pub host: String,
    /// 端口，缺省 3306。
    #[serde(default = "default_port")]
    pub port: u16,
    /// 用户名。
    pub user: String,
    /// 密码（明文本机存储）。
    #[serde(default)]
    pub password: String,
    /// 库名。
    #[serde(default)]
    pub database: String,
    /// SSH 隧道（可选；与普通代理二选一）。
    #[serde(default)]
    pub tunnel: Option<Tunnel>,
    /// 普通代理（SOCKS5 / HTTP CONNECT，可选；与 SSH 隧道二选一）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<Proxy>,
}

fn default_port() -> u16 {
    3306
}

/// 各引擎的缺省端口（用户未显式给端口时由 `db_add` 写入配置）。
/// MySQL 3306 / PostgreSQL 5432 / Doris 9030（FE MySQL 协议端口）/ Redis 6379 / Elasticsearch 9200。
pub fn default_port_for(kind: &str) -> u16 {
    if is_postgres_kind(kind) {
        5432
    } else if is_doris_kind(kind) {
        9030
    } else if is_redis_kind(kind) {
        6379
    } else if is_es_kind(kind) {
        9200
    } else {
        3306
    }
}

/// 引擎名是否为 PostgreSQL（接受 postgres / pgsql / pg 别名）。
pub fn is_postgres_kind(kind: &str) -> bool {
    matches!(
        kind.trim().to_lowercase().as_str(),
        "postgres" | "pgsql" | "pg"
    )
}

/// 引擎名是否为 Apache Doris（走 MySQL 协议，FE 缺省 9030）。
pub fn is_doris_kind(kind: &str) -> bool {
    matches!(kind.trim().to_lowercase().as_str(), "doris" | "apache-doris" | "dorisdb")
}

/// 引擎名是否为 Redis（接受 redis）。
pub fn is_redis_kind(kind: &str) -> bool {
    kind.trim().eq_ignore_ascii_case("redis")
}

/// 引擎名是否为 Elasticsearch（接受 es / elasticsearch / elastic）。
pub fn is_es_kind(kind: &str) -> bool {
    matches!(
        kind.trim().to_lowercase().as_str(),
        "es" | "elasticsearch" | "elastic"
    )
}

/// 规范化引擎名：`mysql` / `postgres` / `doris` / `redis` / `es`；未知返回 `None`。
pub fn normalize_kind(kind: &str) -> Option<&'static str> {
    let trimmed = kind.trim();
    if trimmed.is_empty() {
        return Some("mysql");
    }
    if is_postgres_kind(trimmed) {
        Some("postgres")
    } else if is_doris_kind(trimmed) {
        Some("doris")
    } else if is_redis_kind(trimmed) {
        Some("redis")
    } else if is_es_kind(trimmed) {
        Some("es")
    } else if trimmed.eq_ignore_ascii_case("mysql") {
        Some("mysql")
    } else {
        None
    }
}

/// 引擎展示名。
pub fn kind_label(kind: &str) -> &'static str {
    match normalize_kind(kind) {
        Some("postgres") => "PostgreSQL",
        Some("doris") => "Doris",
        Some("redis") => "Redis",
        Some("es") => "Elasticsearch",
        _ => "MySQL",
    }
}

impl Database {
    /// 本配置是否为 PostgreSQL。
    pub fn is_postgres(&self) -> bool {
        Self::kind_is_postgres(&self.kind)
    }

    /// 见 [`is_postgres_kind`]。
    pub fn kind_is_postgres(kind: &str) -> bool {
        is_postgres_kind(kind)
    }

    /// 是否为 Doris。
    pub fn is_doris(&self) -> bool {
        is_doris_kind(&self.kind)
    }

    /// 是否为 Redis。
    pub fn is_redis(&self) -> bool {
        is_redis_kind(&self.kind)
    }

    /// 是否为 Elasticsearch。
    pub fn is_es(&self) -> bool {
        is_es_kind(&self.kind)
    }

    /// 展示用引擎名（MySQL / PostgreSQL / Doris / Redis / Elasticsearch）。
    pub fn kind_label(&self) -> &'static str {
        kind_label(&self.kind)
    }
}

/// SSH 隧道：经跳板机把本地端口转发到 `to_host:to_port`。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tunnel {
    /// 跳板机 `user@host`。
    pub jump: String,
    /// 跳板机 SSH 端口，缺省 22。
    #[serde(default = "default_ssh_port")]
    pub port: u16,
    /// 私钥路径（缺省走 ssh-agent / 默认密钥）。
    #[serde(default)]
    pub key: String,
    /// 跳板机密码（可选；明文存本机）。非空且未提供可用密钥时，经临时
    /// `SSH_ASKPASS` 脚本交给 ssh 做密码认证（不依赖 sshpass）。
    #[serde(default)]
    pub password: String,
    /// 跳板机视角的数据库目标主机（缺省同 `Database::host`）。
    #[serde(default)]
    pub to_host: String,
    /// 跳板机视角的数据库目标端口（缺省同 `Database::port`）。
    #[serde(default)]
    pub to_port: u16,
}

fn default_ssh_port() -> u16 {
    22
}

/// 普通代理配置：SOCKS5 或 HTTP CONNECT 代理（用于经代理访问数据库）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Proxy {
    /// 代理类型：`socks5`（缺省）或 `http`（HTTP CONNECT）。
    #[serde(default)]
    pub kind: String,
    /// 代理主机。
    pub host: String,
    /// 代理端口，缺省 1080（HTTP 代理缺省 8080 由表单/解析填写）。
    #[serde(default = "default_proxy_port")]
    pub port: u16,
    /// 代理认证用户名（可选）。
    #[serde(default)]
    pub user: String,
    /// 代理认证密码（可选）。
    #[serde(default)]
    pub password: String,
}

fn default_proxy_port() -> u16 {
    1080
}

/// 各代理类型的缺省端口。
pub fn default_proxy_port_for(kind: &str) -> u16 {
    if Proxy::kind_is_http(kind) { 8080 } else { 1080 }
}

impl Proxy {
    /// 类型名是否为 HTTP CONNECT 代理（http / https / connect）。
    pub fn kind_is_http(kind: &str) -> bool {
        matches!(
            kind.trim().to_lowercase().as_str(),
            "http" | "https" | "http_connect" | "connect"
        )
    }

    /// 是否为 HTTP CONNECT 代理。
    pub fn is_http(&self) -> bool {
        Self::kind_is_http(&self.kind)
    }

    /// 规范化的代理类型名：`socks5` 或 `http`。
    pub fn kind_name(&self) -> &'static str {
        if self.is_http() { "http" } else { "socks5" }
    }

    /// 展示用标签，如 `socks5://user@host:1080`（不含密码）。
    pub fn label(&self) -> String {
        let auth = if self.user.is_empty() {
            String::new()
        } else {
            format!("{}@", self.user)
        };
        format!("{}://{}{}:{}", self.kind_name(), auth, self.host, self.port)
    }
}

/// 解析代理描述串：`[socks5|http]://[user[:pass]@]host[:port]`（无 scheme 按 socks5，缺省端口按类型取）。
pub fn parse_proxy(spec: &str) -> Result<Proxy, String> {
    let text = spec.trim();
    if text.is_empty() {
        return Err("代理描述为空".into());
    }
    let (kind, rest) = match text.split_once("://") {
        Some((scheme, rest)) => (scheme.trim().to_lowercase(), rest.trim()),
        None => ("socks5".to_owned(), text),
    };
    if !matches!(kind.as_str(), "socks5" | "socks5h" | "socks" | "http" | "https" | "connect") {
        return Err(format!(
            "不支持的代理类型「{kind}」（可选 socks5 / http）"
        ));
    }
    let (auth, hostport) = match rest.rsplit_once('@') {
        Some((auth, hostport)) => (Some(auth), hostport),
        None => (None, rest),
    };
    let (user, password) = match auth {
        Some(auth) => match auth.split_once(':') {
            Some((user, password)) => (user.to_owned(), password.to_owned()),
            None => (auth.to_owned(), String::new()),
        },
        None => (String::new(), String::new()),
    };
    let (host, port) = if hostport.is_empty() {
        return Err("代理地址缺少主机（格式：[socks5|http]://[user[:pass]@]host[:port]）".into());
    } else if let Some(stripped) = hostport.strip_prefix('[') {
        // IPv6 字面量：[addr]:port
        let (host, rest) = stripped
            .split_once(']')
            .ok_or_else(|| "代理地址的 IPv6 字面量缺少右括号".to_owned())?;
        let port = match rest.strip_prefix(':') {
            Some(text) if !text.is_empty() => text
                .parse::<u16>()
                .ok()
                .filter(|p| *p > 0)
                .ok_or_else(|| format!("代理端口「{text}」无效"))?,
            _ => default_proxy_port_for(&kind),
        };
        (host.to_owned(), port)
    } else {
        match hostport.rsplit_once(':') {
            Some((host, port_text)) if !port_text.is_empty() => {
                let port = port_text
                    .parse::<u16>()
                    .ok()
                    .filter(|p| *p > 0)
                    .ok_or_else(|| format!("代理端口「{port_text}」无效"))?;
                (host.to_owned(), port)
            }
            // 无端口（或冒号结尾）：用该类型缺省端口。
            Some((host, _)) => (host.to_owned(), default_proxy_port_for(&kind)),
            None => (hostport.to_owned(), default_proxy_port_for(&kind)),
        }
    };
    if host.trim().is_empty() {
        return Err("代理地址缺少主机".into());
    }
    Ok(Proxy {
        kind: if Proxy::kind_is_http(&kind) { "http" } else { "socks5" }.into(),
        host: host.trim().to_owned(),
        port,
        user,
        password,
    })
}

/// 本地转发句柄：`Drop` 时让后台 accept 线程退出。
pub struct ProxyForward {
    /// 本机监听的转发端口。
    pub local_port: u16,
    stop: Arc<AtomicBool>,
}

impl Drop for ProxyForward {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // 唤醒阻塞/等待中的 accept 循环（非阻塞下只需等一个轮询周期）。
        let _ = TcpStream::connect(("127.0.0.1", self.local_port));
    }
}

/// 通过代理建立到本机的转发端口：每个本机连接会经代理连到 `target_host:target_port`。
pub fn open_proxy_forward(
    proxy: &Proxy,
    target_host: &str,
    target_port: u16,
) -> io::Result<ProxyForward> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let local_port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();
    let proxy = proxy.clone();
    let target = (target_host.trim().to_owned(), target_port);
    std::thread::spawn(move || {
        while !stop_thread.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((client, _)) => {
                    let proxy = proxy.clone();
                    let target = target.clone();
                    std::thread::spawn(move || {
                        let _ = relay(client, &proxy, &target.0, target.1);
                    });
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    Ok(ProxyForward { local_port, stop })
}

/// 单条本机连接：经代理连上目标，然后双向转发。
fn relay(client: TcpStream, proxy: &Proxy, host: &str, port: u16) -> io::Result<()> {
    let upstream = connect_via_proxy(proxy, host, port)?;
    let _ = client.set_nodelay(true);
    let mut client_read = client.try_clone()?;
    let mut client_write = client;
    let mut upstream_read = upstream.try_clone()?;
    let mut upstream_write = upstream;
    let up = std::thread::spawn(move || {
        let _ = io::copy(&mut client_read, &mut upstream_write);
        let _ = upstream_write.shutdown(Shutdown::Write);
    });
    let _ = io::copy(&mut upstream_read, &mut client_write);
    let _ = client_write.shutdown(Shutdown::Both);
    let _ = up.join();
    Ok(())
}

/// 连上代理并按类型完成握手，返回连到目标的隧道流。错误信息带「代理」前缀便于展示。
fn connect_via_proxy(proxy: &Proxy, host: &str, port: u16) -> io::Result<TcpStream> {
    let host_trim = proxy.host.trim();
    let addr = (host_trim, proxy.port)
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("代理地址无法解析：{host_trim}:{}", proxy.port),
            )
        })?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(10)).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("无法连接代理 {host_trim}:{}：{e}", proxy.port),
        )
    })?;
    let _ = stream.set_nodelay(true);
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let result = if proxy.is_http() {
        http_connect(&mut stream, proxy, host, port)
    } else {
        socks5_connect(&mut stream, proxy, host, port)
    };
    result?;
    // 握手完成，后续交给数据库驱动的读写（不设超时）。
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(None)?;
    Ok(stream)
}

fn io_err(kind: io::ErrorKind, message: impl Into<String>) -> io::Error {
    io::Error::new(kind, message.into())
}

/// SOCKS5 握手 + CONNECT 命令。
fn socks5_connect(stream: &mut TcpStream, proxy: &Proxy, host: &str, port: u16) -> io::Result<()> {
    let with_auth = !proxy.user.is_empty() || !proxy.password.is_empty();
    let hello: &[u8] = if with_auth {
        &[0x05, 0x02, 0x00, 0x02]
    } else {
        &[0x05, 0x01, 0x00]
    };
    stream
        .write_all(hello)
        .map_err(|e| io_err(e.kind(), format!("SOCKS5 握手发送失败：{e}")))?;
    let mut reply = [0u8; 2];
    stream
        .read_exact(&mut reply)
        .map_err(|e| io_err(e.kind(), format!("SOCKS5 握手读取失败：{e}")))?;
    if reply[0] != 0x05 {
        return Err(io_err(
            io::ErrorKind::InvalidData,
            format!("SOCKS5 代理响应版本异常（0x{:02x}）", reply[0]),
        ));
    }
    match reply[1] {
        0x00 => {}
        0x02 => {
            let user = proxy.user.as_bytes();
            let pass = proxy.password.as_bytes();
            if user.len() > 255 || pass.len() > 255 {
                return Err(io_err(io::ErrorKind::InvalidInput, "SOCKS5 用户名或密码过长"));
            }
            let mut buf = vec![0x01, user.len() as u8];
            buf.extend_from_slice(user);
            buf.push(pass.len() as u8);
            buf.extend_from_slice(pass);
            stream
                .write_all(&buf)
                .map_err(|e| io_err(e.kind(), format!("SOCKS5 认证发送失败：{e}")))?;
            let mut r = [0u8; 2];
            stream
                .read_exact(&mut r)
                .map_err(|e| io_err(e.kind(), format!("SOCKS5 认证读取失败：{e}")))?;
            if r[1] != 0x00 {
                return Err(io_err(
                    io::ErrorKind::PermissionDenied,
                    "SOCKS5 认证失败（用户名或密码错误）",
                ));
            }
        }
        0xff => {
            return Err(io_err(
                io::ErrorKind::PermissionDenied,
                "SOCKS5 代理不接受所选认证方式",
            ));
        }
        other => {
            return Err(io_err(
                io::ErrorKind::InvalidData,
                format!("SOCKS5 代理要求不支持的认证方式（0x{other:02x}）"),
            ));
        }
    }
    // CONNECT host:port
    let mut req = vec![0x05, 0x01, 0x00];
    if let Ok(ip) = host.parse::<std::net::Ipv4Addr>() {
        req.push(0x01);
        req.extend_from_slice(&ip.octets());
    } else if let Ok(ip) = host.parse::<std::net::Ipv6Addr>() {
        req.push(0x04);
        req.extend_from_slice(&ip.octets());
    } else {
        let host_bytes = host.as_bytes();
        if host_bytes.len() > 255 {
            return Err(io_err(io::ErrorKind::InvalidInput, "SOCKS5 目标主机名过长"));
        }
        req.push(0x03);
        req.push(host_bytes.len() as u8);
        req.extend_from_slice(host_bytes);
    }
    req.extend_from_slice(&port.to_be_bytes());
    stream
        .write_all(&req)
        .map_err(|e| io_err(e.kind(), format!("SOCKS5 CONNECT 发送失败：{e}")))?;
    let mut head = [0u8; 4];
    stream
        .read_exact(&mut head)
        .map_err(|e| io_err(e.kind(), format!("SOCKS5 CONNECT 读取失败：{e}")))?;
    if head[0] != 0x05 {
        return Err(io_err(io::ErrorKind::InvalidData, "SOCKS5 CONNECT 响应版本异常"));
    }
    if head[1] != 0x00 {
        let reason = match head[1] {
            0x01 => "代理服务器内部错误",
            0x02 => "代理规则不允许连接",
            0x03 => "网络不可达",
            0x04 => "主机不可达",
            0x05 => "连接被拒绝",
            0x06 => "TTL 过期",
            0x07 => "不支持的命令",
            0x08 => "不支持的地址类型",
            _ => "未知错误",
        };
        return Err(io_err(
            io::ErrorKind::ConnectionRefused,
            format!(
                "SOCKS5 连接目标 {host}:{port} 失败：{reason}（0x{:02x}）",
                head[1]
            ),
        ));
    }
    // 跳过 BND.ADDR + BND.PORT。
    match head[3] {
        0x01 => {
            let mut skip = [0u8; 6];
            stream.read_exact(&mut skip)?;
        }
        0x03 => {
            let mut len = [0u8; 1];
            stream.read_exact(&mut len)?;
            let mut skip = vec![0u8; len[0] as usize + 2];
            stream.read_exact(&mut skip)?;
        }
        0x04 => {
            let mut skip = [0u8; 18];
            stream.read_exact(&mut skip)?;
        }
        other => {
            return Err(io_err(
                io::ErrorKind::InvalidData,
                format!("SOCKS5 响应地址类型异常（0x{other:02x}）"),
            ));
        }
    }
    Ok(())
}

/// HTTP CONNECT 代理握手（支持 Basic 代理认证）。
fn http_connect(
    stream: &mut TcpStream,
    proxy: &Proxy,
    host: &str,
    port: u16,
) -> io::Result<()> {
    let target = format!("{host}:{port}");
    let mut req = format!(
        "CONNECT {target} HTTP/1.1\r\nHost: {target}\r\nProxy-Connection: keep-alive\r\n"
    );
    if !proxy.user.is_empty() || !proxy.password.is_empty() {
        let token = base64_encode(format!("{}:{}", proxy.user, proxy.password).as_bytes());
        req.push_str(&format!("Proxy-Authorization: Basic {token}\r\n"));
    }
    req.push_str("\r\n");
    stream
        .write_all(req.as_bytes())
        .map_err(|e| io_err(e.kind(), format!("HTTP 代理请求发送失败：{e}")))?;
    let mut buf: Vec<u8> = Vec::new();
    let mut byte = [0u8; 1];
    while buf.len() < 16 * 1024 {
        let n = stream
            .read(&mut byte)
            .map_err(|e| io_err(e.kind(), format!("HTTP 代理响应读取失败：{e}")))?;
        if n == 0 {
            return Err(io_err(
                io::ErrorKind::UnexpectedEof,
                "HTTP 代理响应未完成即断开连接",
            ));
        }
        buf.push(byte[0]);
        if buf.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    if !buf.ends_with(b"\r\n\r\n") {
        return Err(io_err(
            io::ErrorKind::InvalidData,
            "HTTP 代理响应头过长或格式异常",
        ));
    }
    let text = String::from_utf8_lossy(&buf);
    let status_line = text.lines().next().unwrap_or("").trim().to_owned();
    let code = status_line.split_whitespace().nth(1).unwrap_or("");
    if code != "200" {
        return Err(io_err(
            io::ErrorKind::ConnectionRefused,
            format!("HTTP 代理 CONNECT 失败：{status_line}"),
        ));
    }
    Ok(())
}

/// 标准 Base64 编码（HTTP Basic 代理认证用）。
pub(crate) fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[((b0 & 0x03) << 4 | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((b1 & 0x0f) << 2 | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// 连接测试中的单个步骤结果。
#[derive(Debug, Clone, Serialize)]
pub struct TestStep {
    /// 步骤名（如「建立 SSH 隧道」「连接代理」「连接数据库」）。
    pub name: String,
    /// 是否成功。
    pub ok: bool,
    /// 说明（成功给地址/版本，失败给错误原因）。
    pub detail: String,
}

/// 数据库连接（含代理/隧道）测试报告。
#[derive(Debug, Clone, Serialize)]
pub struct TestReport {
    /// 全部步骤是否成功。
    pub ok: bool,
    /// 连接路径：`direct` / `proxy` / `ssh`。
    pub route: String,
    /// 连接路径描述（如「SSH 隧道 ops@1.2.3.4:22」「SOCKS5 代理 127.0.0.1:1080」「直连」）。
    pub route_label: String,
    /// 各步骤结果（按执行顺序）。
    pub steps: Vec<TestStep>,
    /// 总耗时（毫秒）。
    pub elapsed_ms: u64,
}

/// 测试数据库连接：按配置的路径（SSH 隧道 / 普通代理 / 直连）逐段探测并给出报告。
/// 成功建立的 SSH 隧道通过第二个返回值交给调用方登记复用（失败或未建立为 `None`）。
/// 普通代理的本地转发是临时的，测试结束即关闭。
pub fn test_via(db: &Database, existing: Option<u16>) -> (TestReport, Option<TunnelHandle>) {
    let started = Instant::now();
    let mut steps: Vec<TestStep> = Vec::new();
    let mut tunnel_handle: Option<TunnelHandle> = None;
    let mut forward: Option<ProxyForward> = None;
    let route: &'static str;
    let route_label: String;
    let host: String;
    let port: u16;

    if let Some(tunnel) = &db.tunnel {
        route = "ssh";
        let to_host = if tunnel.to_host.trim().is_empty() {
            db.host.as_str()
        } else {
            tunnel.to_host.as_str()
        };
        let to_port = if tunnel.to_port == 0 { db.port } else { tunnel.to_port };
        route_label = format!("SSH 隧道 {}:{} → {to_host}:{to_port}", tunnel.jump, tunnel.port);
        let existing_ok = existing
            .map(|p| TcpStream::connect_timeout(&([127, 0, 0, 1], p).into(), Duration::from_millis(300)).is_ok())
            .unwrap_or(false);
        if existing_ok {
            let local = existing.unwrap_or_default();
            steps.push(TestStep {
                name: "建立 SSH 隧道".into(),
                ok: true,
                detail: format!("复用已连接隧道，本地端口 {local}"),
            });
            host = "127.0.0.1".into();
            port = local;
        } else {
            match open_tunnel(db) {
                Ok(handle) => {
                    steps.push(TestStep {
                        name: "建立 SSH 隧道".into(),
                        ok: true,
                        detail: format!(
                            "{}:{} → {to_host}:{to_port}，本地端口 {}",
                            tunnel.jump, tunnel.port, handle.local_port
                        ),
                    });
                    host = "127.0.0.1".into();
                    port = handle.local_port;
                    tunnel_handle = Some(handle);
                }
                Err(err) => {
                    steps.push(TestStep {
                        name: "建立 SSH 隧道".into(),
                        ok: false,
                        detail: err.to_string(),
                    });
                    return (
                        finish_report(route, route_label, steps, started),
                        None,
                    );
                }
            }
        }
    } else if let Some(proxy) = &db.proxy {
        route = "proxy";
        route_label = format!("{} 代理 {}:{}", proxy.kind_name().to_uppercase(), proxy.host, proxy.port);
        let step_name = if proxy.is_http() {
            "连接 HTTP 代理并 CONNECT 目标"
        } else {
            "连接 SOCKS5 代理并握手"
        };
        // 本地转发端口建立后，立刻做一次代理握手探测（不依赖数据库驱动，能定位代理层问题）。
        match open_proxy_forward(proxy, &db.host, db.port) {
            Ok(fwd) => {
                match probe_proxy_handshake(proxy, &db.host, db.port) {
                    Ok(detail) => {
                        steps.push(TestStep {
                            name: step_name.into(),
                            ok: true,
                            detail,
                        });
                        host = "127.0.0.1".into();
                        port = fwd.local_port;
                        forward = Some(fwd);
                    }
                    Err(err) => {
                        steps.push(TestStep {
                            name: step_name.into(),
                            ok: false,
                            detail: err.to_string(),
                        });
                        drop(fwd);
                        return (
                            finish_report(route, route_label, steps, started),
                            None,
                        );
                    }
                }
            }
            Err(err) => {
                steps.push(TestStep {
                    name: step_name.into(),
                    ok: false,
                    detail: format!("本地转发端口创建失败：{err}"),
                });
                return (
                    finish_report(route, route_label, steps, started),
                    None,
                );
            }
        }
    } else {
        route = "direct";
        route_label = "直连（不使用代理/隧道）".into();
        host = db.host.clone();
        port = db.port;
    }

    let engine = db.kind_label();
    match probe_database(db, &host, port) {
        Ok(detail) => steps.push(TestStep {
            name: format!("连接数据库 {engine}"),
            ok: true,
            detail,
        }),
        Err(err) => {
            // 经普通代理时，数据库连接失败可能是代理 CONNECT 目标失败（驱动只报 IO 错误），
            // 这里再做一次代理握手把真实原因找出来，避免把代理问题误报成数据库问题。
            let detail = if route == "proxy"
                && let Some(proxy) = &db.proxy
            {
                match connect_via_proxy(proxy, &db.host, db.port) {
                    Ok(_) => err,
                    Err(proxy_err) => format!("代理层失败：{proxy_err}（数据库驱动原始错误：{err}）"),
                }
            } else {
                err
            };
            steps.push(TestStep {
                name: format!("连接数据库 {engine}"),
                ok: false,
                detail,
            });
        }
    }
    drop(forward);
    let report = finish_report(route, route_label, steps, started);
    if !report.ok {
        // 失败时不留 ssh 进程（TunnelHandle 无 Drop，需显式回收）。
        if let Some(h) = tunnel_handle {
            kill_tunnel_pid(h.pid);
        }
        return (report, None);
    }
    (report, tunnel_handle)
}

fn finish_report(
    route: &str,
    route_label: String,
    steps: Vec<TestStep>,
    started: Instant,
) -> TestReport {
    TestReport {
        ok: !steps.is_empty() && steps.iter().all(|s| s.ok),
        route: route.to_owned(),
        route_label,
        steps,
        elapsed_ms: started.elapsed().as_millis() as u64,
    }
}

/// 终止一条 ssh 隧道进程（测试失败/未保存配置时不保留进程）。
fn kill_tunnel_pid(pid: u32) {
    crate::procman::kill_pid(pid);
}

/// 仅探测代理是否可用：TCP 可达；SOCKS5 额外做握手/认证协商（不发起 CONNECT），
/// HTTP 代理只验证 TCP 可达（CONNECT 目标在数据库连接步骤里验证）。
fn probe_proxy_handshake(proxy: &Proxy, target_host: &str, target_port: u16) -> io::Result<String> {
    let addr = (proxy.host.trim(), proxy.port)
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io_err(io::ErrorKind::NotFound, "代理地址无法解析"))?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).map_err(|e| {
        io_err(
            e.kind(),
            format!("无法连接代理 {}:{}：{e}", proxy.host, proxy.port),
        )
    })?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    if proxy.is_http() {
        return Ok(format!(
            "HTTP 代理 {}:{} 可达（CONNECT 目标在数据库步骤验证）",
            proxy.host, proxy.port
        ));
    }
    // SOCKS5：发握手问候，确认代理应答版本与认证方式。
    let with_auth = !proxy.user.is_empty() || !proxy.password.is_empty();
    let hello: &[u8] = if with_auth {
        &[0x05, 0x02, 0x00, 0x02]
    } else {
        &[0x05, 0x01, 0x00]
    };
    stream
        .write_all(hello)
        .map_err(|e| io_err(e.kind(), format!("SOCKS5 握手发送失败：{e}")))?;
    let mut reply = [0u8; 2];
    stream
        .read_exact(&mut reply)
        .map_err(|e| io_err(e.kind(), format!("SOCKS5 握手读取失败：{e}")))?;
    if reply[0] != 0x05 {
        return Err(io_err(
            io::ErrorKind::InvalidData,
            "SOCKS5 代理响应版本异常（可能不是 SOCKS5 代理）",
        ));
    }
    if reply[1] == 0xff {
        return Err(io_err(
            io::ErrorKind::PermissionDenied,
            "SOCKS5 代理不接受所选认证方式（可能需要用户名密码）",
        ));
    }
    if reply[1] == 0x02 {
        let user = proxy.user.as_bytes();
        let pass = proxy.password.as_bytes();
        if user.len() > 255 || pass.len() > 255 {
            return Err(io_err(io::ErrorKind::InvalidInput, "SOCKS5 用户名或密码过长"));
        }
        let mut buf = vec![0x01, user.len() as u8];
        buf.extend_from_slice(user);
        buf.push(pass.len() as u8);
        buf.extend_from_slice(pass);
        stream
            .write_all(&buf)
            .map_err(|e| io_err(e.kind(), format!("SOCKS5 认证发送失败：{e}")))?;
        let mut r = [0u8; 2];
        stream
            .read_exact(&mut r)
            .map_err(|e| io_err(e.kind(), format!("SOCKS5 认证读取失败：{e}")))?;
        if r[1] != 0x00 {
            return Err(io_err(
                io::ErrorKind::PermissionDenied,
                "SOCKS5 认证失败（用户名或密码错误）",
            ));
        }
    }
    Ok(format!(
        "SOCKS5 代理 {}:{} 握手成功，经代理访问目标 {target_host}:{target_port}",
        proxy.host, proxy.port
    ))
}

/// 实际连接数据库并执行一次探测查询，返回版本等说明。
/// Doris 走 MySQL 协议（`probe_mysql`）；Redis / ES 各自走专用探测。
pub fn probe_database(db: &Database, host: &str, port: u16) -> Result<String, String> {
    if db.is_postgres() {
        probe_pg(db, host, port)
    } else if db.is_redis() {
        crate::redis::probe(db, host, port)
    } else if db.is_es() {
        crate::es::probe(db, host, port)
    } else {
        probe_mysql(db, host, port)
    }
}

fn probe_mysql(db: &Database, host: &str, port: u16) -> Result<String, String> {
    use mysql::prelude::Queryable;
    let opts = mysql::OptsBuilder::new()
        .ip_or_hostname(Some(host))
        .tcp_port(port)
        .user(Some(db.user.clone()))
        .pass(Some(db.password.clone()))
        .db_name(if db.database.is_empty() {
            None
        } else {
            Some(db.database.clone())
        });
    let mut conn = mysql::Conn::new(opts).map_err(|e| format!("连接失败：{e}"))?;
    let version: Option<String> = conn.query_first("SELECT VERSION()").ok().flatten();
    let label = db.kind_label();
    Ok(match version {
        Some(version) => format!("{label} {version}（{host}:{port}）"),
        None => format!("{label} 连接成功（{host}:{port}）"),
    })
}

fn probe_pg(db: &Database, host: &str, port: u16) -> Result<String, String> {
    let mut config = postgres::Config::new();
    config.host(host).port(port).user(&db.user);
    if !db.password.is_empty() {
        config.password(&db.password);
    }
    if !db.database.is_empty() {
        config.dbname(&db.database);
    }
    let mut client = config
        .connect(postgres::NoTls)
        .map_err(|e| format!("连接失败：{e}"))?;
    let version = client
        .simple_query("SELECT version()")
        .ok()
        .and_then(|messages| {
            messages.into_iter().find_map(|m| match m {
                postgres::SimpleQueryMessage::Row(row) => {
                    row.get(0).map(|v| v.chars().take(60).collect::<String>())
                }
                _ => None,
            })
        });
    Ok(match version {
        Some(version) => format!("{version}（{host}:{port}）"),
        None => format!("连接成功（{host}:{port}）"),
    })
}

/// 读配置列表；文件缺失时为空；损坏时备份原文件为 `databases.json.corrupt` 并返回错误。
pub fn load_checked(path: &Path) -> Result<Vec<Database>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(format!("读取 {} 失败：{err}", path.display())),
    };
    serde_json::from_str(&text).map_err(|err| {
        match crate::store::backup_corrupt(path) {
            Some(backup) => format!(
                "databases.json 数据损坏：{err}（原文件已备份为 {}；修复或恢复后再操作）",
                backup.display()
            ),
            None => format!(
                "databases.json 数据损坏：{err}（备份原文件失败，请手动检查 {}）",
                path.display()
            ),
        }
    })
}

/// 读配置列表；兼容旧调用：文件缺失或损坏时为空（内部告警到 stderr）。
pub fn load(path: &Path) -> Vec<Database> {
    match load_checked(path) {
        Ok(dbs) => dbs,
        Err(err) => {
            eprintln!("javamgr: {err}");
            Vec::new()
        }
    }
}

/// 原子保存配置列表。
pub fn save(path: &Path, databases: &[Database]) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(databases).expect("databases serialize"))?;
    std::fs::rename(&tmp, path)
}

/// 一条已建立的隧道：进程号与本地端口。
pub struct TunnelHandle {
    /// `ssh` 进程号（退出时回收）。
    pub pid: u32,
    /// 本地监听端口。
    pub local_port: u16,
}

/// 返回隧道参数：本地端口与 `ssh` 命令行参数。
pub fn tunnel_args(db: &Database, local_port: u16) -> Vec<String> {
    let tunnel = db.tunnel.as_ref().expect("tunnel");
    let to_host = if tunnel.to_host.trim().is_empty() {
        db.host.clone()
    } else {
        tunnel.to_host.clone()
    };
    let to_port = if tunnel.to_port == 0 {
        db.port
    } else {
        tunnel.to_port
    };
    let mut args = vec![
        "-N".into(),
        "-T".into(),
        "-o".into(),
        "ExitOnForwardFailure=yes".into(),
        "-o".into(),
        "StrictHostKeyChecking=accept-new".into(),
        "-o".into(),
        "ServerAliveInterval=30".into(),
        "-L".into(),
        format!("127.0.0.1:{local_port}:{to_host}:{to_port}"),
    ];
    if !tunnel.key.trim().is_empty() {
        args.push("-i".into());
        args.push(tunnel.key.trim().to_owned());
    }
    if !tunnel.password.trim().is_empty() {
        // 密码只尝试一次，避免认证失败时长时间挂起。
        args.push("-o".into());
        args.push("NumberOfPasswordPrompts=1".into());
    }
    // 端口用 `-p` 传递：OpenSSH 不认 `user@host:port` 写法，会把 `:port` 当成主机名一部分。
    args.push("-p".into());
    args.push(tunnel.port.to_string());
    args.push(tunnel.jump.clone());
    args
}

/// 把跳板机密码写成临时 `SSH_ASKPASS` 脚本，返回脚本路径；调用方在隧道建立后删除。
/// 密码通过环境变量传递，不写进脚本内容本身。
fn write_askpass_script() -> io::Result<std::path::PathBuf> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir();
    #[cfg(windows)]
    {
        let path = dir.join(format!(
            "javamgr-askpass-{}-{nanos}.cmd",
            std::process::id()
        ));
        std::fs::write(&path, "@echo off\r\necho %JAVAMGR_SSH_PASSWORD%\r\n")?;
        Ok(path)
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(format!(
            "javamgr-askpass-{}-{nanos}.sh",
            std::process::id()
        ));
        std::fs::write(&path, "#!/bin/sh\nprintf '%s\\n' \"$JAVAMGR_SSH_PASSWORD\"\n")?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        Ok(path)
    }
}

/// 建立隧道：挑一个空闲本地端口并启动 `ssh`，等本地端口可连（最多 4 秒）。
/// 配置了跳板机密码时通过 `SSH_ASKPASS`（`SSH_ASKPASS_REQUIRE=force` + 禁 stdin）
/// 非交互地完成密码认证，隧道建立或失败后立即删除临时脚本。
pub fn open_tunnel(db: &Database) -> io::Result<TunnelHandle> {
    let local_port = free_port()?;
    let mut command = Command::new("ssh");
    command
        .args(tunnel_args(db, local_port))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let askpass = match db.tunnel.as_ref().map(|t| t.password.trim()) {
        Some(password) if !password.is_empty() => {
            let script = write_askpass_script()?;
            command
                .env("SSH_ASKPASS", &script)
                .env("SSH_ASKPASS_REQUIRE", "force")
                .env("JAVAMGR_SSH_PASSWORD", password);
            if std::env::var_os("DISPLAY").is_none() {
                command.env("DISPLAY", ":0");
            }
            Some(script)
        }
        _ => None,
    };
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let spawn_result = command.spawn();
    let mut child = match spawn_result {
        Ok(child) => child,
        Err(err) => {
            if let Some(script) = askpass {
                let _ = std::fs::remove_file(script);
            }
            return Err(err);
        }
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(4);
    while std::time::Instant::now() < deadline {
        if TcpStream::connect(("127.0.0.1", local_port)).is_ok() {
            // 认证已完成，清理临时脚本；ssh 进程本身继续运行。
            if let Some(script) = askpass {
                let _ = std::fs::remove_file(script);
            }
            return Ok(TunnelHandle {
                pid: child.id(),
                local_port,
            });
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    if let Some(script) = askpass {
        let _ = std::fs::remove_file(script);
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "隧道本地端口 4 秒内未就绪（检查 ssh 密钥 / 跳板机密码 / 跳板机可达性）",
    ))
}

/// 挑一个空闲的本地端口。
fn free_port() -> io::Result<u16> {
    TcpListener::bind(("127.0.0.1", 0))?
        .local_addr()
        .map(|a| a.port())
}

/// 查询结果：列名、行（字符串化）、影响行数与截断说明。
/// 多语句脚本执行时，`results` 按顺序给出每一条语句/结果集的结果，顶层
/// `columns/rows` 取最后一个查询型结果集，顶层 `affected` 为各写语句影响行数之和。
#[derive(Debug, Clone, serde::Serialize)]
pub struct QueryOutcome {
    /// 结果列名（查询型结果）。
    pub columns: Vec<String>,
    /// 各行（已字符串化）。
    pub rows: Vec<Vec<String>>,
    /// 非查询语句的影响行数。
    pub affected: u64,
    /// 实际命中的总行数（截断前的估算，未知为 `None`）。
    pub total: Option<u64>,
    /// 是否因上限截断。
    pub truncated: bool,
    /// 经 SSH 隧道连接时为 `true`。
    pub via_tunnel: bool,
    /// 经普通代理（SOCKS5 / HTTP）连接时为 `true`。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub via_proxy: bool,
    /// 各语句/结果集的执行结果（脚本含多条语句时按序排列）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub results: Vec<ScriptResult>,
}

/// 脚本中单条语句（或单个结果集）的执行结果。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ScriptResult {
    /// 序号（从 1 起）。
    pub index: usize,
    /// 结果列名；写语句/DDL 为空。
    pub columns: Vec<String>,
    /// 各行（已字符串化，单条语句最多 `MAX_ROWS` 行）。
    pub rows: Vec<Vec<String>>,
    /// 非查询语句影响行数。
    pub affected: u64,
    /// 行数是否达到上限被截断。
    pub truncated: bool,
}

/// 查询单行上限。
pub const MAX_ROWS: usize = 100;

/// 执行一条 SQL：有 SSH 隧道先复用（`existing` 为已知的本地端口）或新建；有普通代理则
/// 起临时本地转发；都没有则直连。返回结果与新开的隧道（调用方负责登记与回收）。
/// 服务器上的库与 schema 清单（查询区「刷新」按钮实时拉取）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Catalog {
    pub databases: Vec<String>,
    pub schemas: Vec<String>,
}

/// MySQL / Doris 中不作为业务库列出的系统库。
const MYSQL_SYSTEM_DBS: &[&str] = &["information_schema", "mysql", "performance_schema", "sys"];

/// PostgreSQL 标识符双引号包裹（内嵌双引号翻倍）。
fn pg_quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// 从服务器实时拉取库 / schema 清单，供面板选择执行目标。
/// - MySQL/Doris 的库名清单与默认库无关，配置默认库已删除时仍能刷出新库。
/// - PostgreSQL 的 schema 属于具体数据库：`use_db` 指定从哪个库里读 schema（None/空用
///   配置默认库；面板切换数据库下拉时会重新拉取）。
pub fn load_catalog(
    db: &Database,
    existing: Option<u16>,
    use_db: Option<&str>,
) -> Result<(Catalog, Option<TunnelHandle>), String> {
    if db.is_redis() || db.is_es() {
        return Err(format!("{} 配置不支持查询库 / schema 列表", db.kind_label()));
    }
    if db.is_postgres() {
        let script = "SELECT datname FROM pg_database WHERE datallowconn AND NOT datistemplate ORDER BY 1; \
                      SELECT schema_name FROM information_schema.schemata WHERE schema_name NOT LIKE 'pg\\_%' ORDER BY 1";
        let mut cfg = db.clone();
        if let Some(target) = use_db.map(str::trim).filter(|s| !s.is_empty()) {
            cfg.database = target.to_owned();
        }
        let (outcome, tunnel) = query_via(&cfg, script, existing)?;
        Ok((parse_catalog(true, outcome), tunnel))
    } else {
        let mut cfg = db.clone();
        cfg.database = String::new();
        let (outcome, tunnel) = query_via(&cfg, "SHOW DATABASES", existing)?;
        Ok((parse_catalog(false, outcome), tunnel))
    }
}

/// 把多语句查询结果整理为 `Catalog`：第一个结果集取库名，PostgreSQL 第二个结果集取 schema。
fn parse_catalog(is_postgres: bool, outcome: QueryOutcome) -> Catalog {
    let first_col = |set: &ScriptResult| -> Vec<String> {
        let mut out = Vec::new();
        for row in &set.rows {
            if let Some(cell) = row.first() {
                let name = cell.trim();
                if !name.is_empty() && !out.iter().any(|existing| existing == name) {
                    out.push(name.to_owned());
                }
            }
        }
        out
    };
    let sets: Vec<ScriptResult> = if outcome.results.is_empty() {
        vec![ScriptResult {
            index: 1,
            columns: outcome.columns,
            rows: outcome.rows,
            affected: outcome.affected,
            truncated: outcome.truncated,
        }]
    } else {
        outcome.results
    };
    let mut databases = sets.first().map(first_col).unwrap_or_default();
    if !is_postgres {
        databases.retain(|name| !MYSQL_SYSTEM_DBS.contains(&name.as_str()));
    }
    let schemas = if is_postgres {
        sets.get(1).map(first_col).unwrap_or_default()
    } else {
        Vec::new()
    };
    Catalog { databases, schemas }
}

/// PostgreSQL 错误详情：驱动的 Display 常只有「db error」，需展开服务器返回的具体消息与 SQLSTATE。
fn pg_err_detail(err: &postgres::Error) -> String {
    if let Some(db_err) = err.as_db_error() {
        format!("{}（SQLSTATE {}）", db_err.message(), db_err.code().code())
    } else {
        format!("{err}")
    }
}

fn pg_error_text(err: postgres::Error) -> String {
    format!("执行失败：{}", pg_err_detail(&err))
}

pub fn query_via(
    db: &Database,
    sql: &str,
    existing: Option<u16>,
) -> Result<(QueryOutcome, Option<TunnelHandle>), String> {
    query_via_with(db, sql, existing, None, None)
}

/// `query_via` 带本次执行的库 / schema 覆盖（不改动已保存的配置）：
/// - `use_db`：临时连接的库名（MySQL/Doris 的库、PostgreSQL 的 dbname），留空用配置默认。
/// - `use_schema`：仅 PostgreSQL 有效，连接后先执行 `SET search_path`；其他引擎忽略。
pub fn query_via_with(
    db: &Database,
    sql: &str,
    existing: Option<u16>,
    use_db: Option<&str>,
    use_schema: Option<&str>,
) -> Result<(QueryOutcome, Option<TunnelHandle>), String> {
    let mut cfg = db.clone();
    if let Some(name) = use_db.map(str::trim).filter(|name| !name.is_empty()) {
        cfg.database = name.to_owned();
    }
    query_via_inner(&cfg, sql, existing, use_schema)
}

fn query_via_inner(
    db: &Database,
    sql: &str,
    existing: Option<u16>,
    use_schema: Option<&str>,
) -> Result<(QueryOutcome, Option<TunnelHandle>), String> {
    if let Some(_tunnel) = &db.tunnel {
        let (host, port, handle): (String, u16, Option<TunnelHandle>) = match existing {
            Some(port) if TcpStream::connect(("127.0.0.1", port)).is_ok() => {
                ("127.0.0.1".to_owned(), port, None)
            }
            _ => {
                let h = open_tunnel(db).map_err(|e| format!("隧道建立失败：{e}"))?;
                ("127.0.0.1".to_owned(), h.local_port, Some(h))
            }
        };
        let mut outcome = run_query(db, &host, port, sql, use_schema)?;
        outcome.via_tunnel = true;
        return Ok((outcome, handle));
    }
    if let Some(proxy) = &db.proxy {
        let forward = open_proxy_forward(proxy, &db.host, db.port)
            .map_err(|e| format!("代理本地转发失败：{e}"))?;
        let mut outcome = run_query(db, "127.0.0.1", forward.local_port, sql, use_schema).map_err(|err| {
            // 驱动只给 IO 错误时补一次代理握手探测，定位是代理问题还是数据库问题。
            match connect_via_proxy(proxy, &db.host, db.port) {
                Ok(_) => format!("{err}（代理 {}:{} 与目标已连通）", proxy.host, proxy.port),
                Err(proxy_err) => format!("代理层失败：{proxy_err}（原始错误：{err}）"),
            }
        })?;
        outcome.via_proxy = true;
        return Ok((outcome, None));
    }
    let outcome = run_query(db, &db.host, db.port, sql, use_schema)?;
    Ok((outcome, None))
}

/// 按配置的引擎执行 SQL（MySQL / PostgreSQL；Doris 走 MySQL 协议）。
/// Redis / ES 不走 SQL 通道，误用 `db_query` 时给出明确指引。
fn run_query(
    db: &Database,
    host: &str,
    port: u16,
    sql: &str,
    use_schema: Option<&str>,
) -> Result<QueryOutcome, String> {
    if db.is_redis() {
        return Err("Redis 配置不支持 SQL：请用 redis_command / redis_eval 工具".into());
    }
    if db.is_es() {
        return Err("Elasticsearch 配置不支持 SQL：请用 es_search / es_request 工具".into());
    }
    if db.is_postgres() {
        query_pg(db, host, port, sql, use_schema)
    } else {
        query_mysql(db, host, port, sql)
    }
}

/// 解析后的连接目标：直连 / SSH 隧道（复用或新开）/ 普通代理本地转发。
/// 临时转发句柄与隧道句柄都挂在结构体上，离开作用域即回收转发（隧道句柄由调用方登记复用）。
pub struct Target {
    /// 实际连接的主机（隧道/代理时为 `127.0.0.1`）。
    pub host: String,
    /// 实际连接的端口（隧道/代理时为本地端口）。
    pub port: u16,
    /// 新开的 SSH 隧道（复用已有隧道时为 `None`）。
    pub tunnel: Option<TunnelHandle>,
    /// 临时代理本地转发（代理路径才有）。
    pub forward: Option<ProxyForward>,
    /// 连接路径：`direct` / `proxy` / `ssh`。
    pub route: &'static str,
}

/// 把配置解析成可连的（host, port），并顺带建好隧道 / 代理转发。规则与 [`query_via`] 一致：
/// 有 SSH 隧道先复用 `existing`（可连时），否则新开；有普通代理起临时本地转发；否则直连。
pub fn open_target(db: &Database, existing: Option<u16>) -> Result<Target, String> {
    if db.tunnel.is_some() {
        if let Some(port) = existing
            && TcpStream::connect(("127.0.0.1", port)).is_ok()
        {
            return Ok(Target {
                host: "127.0.0.1".into(),
                port,
                tunnel: None,
                forward: None,
                route: "ssh",
            });
        }
        let handle = open_tunnel(db).map_err(|e| format!("隧道建立失败：{e}"))?;
        return Ok(Target {
            host: "127.0.0.1".into(),
            port: handle.local_port,
            tunnel: Some(handle),
            forward: None,
            route: "ssh",
        });
    }
    if let Some(proxy) = &db.proxy {
        let forward = open_proxy_forward(proxy, &db.host, db.port)
            .map_err(|e| format!("代理本地转发失败：{e}"))?;
        return Ok(Target {
            host: "127.0.0.1".into(),
            port: forward.local_port,
            tunnel: None,
            forward: Some(forward),
            route: "proxy",
        });
    }
    Ok(Target {
        host: db.host.clone(),
        port: db.port,
        tunnel: None,
        forward: None,
        route: "direct",
    })
}

/// PostgreSQL 执行：走简单查询协议（simple query），由服务端按完整脚本语法解析，
/// 支持任意 SQL/DDL/DCL、`CALL` 以及分号分隔的多语句脚本（含 dollar-quoted 函数体）。
fn query_pg(
    db: &Database,
    host: &str,
    port: u16,
    sql: &str,
    use_schema: Option<&str>,
) -> Result<QueryOutcome, String> {
    use postgres::SimpleQueryMessage;

    let mut config = postgres::Config::new();
    config.host(host).port(port).user(&db.user);
    if !db.password.is_empty() {
        config.password(&db.password);
    }
    if !db.database.is_empty() {
        config.dbname(&db.database);
    }
    let mut client = config
        .connect(postgres::NoTls)
        .map_err(|e| format!("连接失败：{e}"))?;
    if let Some(schema) = use_schema.map(str::trim).filter(|s| !s.is_empty()) {
        client
            .simple_query(&format!("SET search_path TO {}", pg_quote_ident(schema)))
            .map_err(|e| format!("切换 schema（search_path）失败：{}", pg_err_detail(&e)))?;
    }
    let messages = client.simple_query(sql).map_err(pg_error_text)?;

    let mut sets: Vec<ScriptResult> = Vec::new();
    let mut columns: Vec<String> = Vec::new();
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut truncated = false;
    for message in messages {
        match message {
            SimpleQueryMessage::RowDescription(cols) => {
                columns = cols.iter().map(|c| c.name().to_owned()).collect();
            }
            SimpleQueryMessage::Row(row) => {
                if rows.len() < MAX_ROWS {
                    let values: Vec<String> = (0..row.len())
                        .map(|i| row.get(i).unwrap_or("NULL").to_owned())
                        .collect();
                    rows.push(values);
                } else {
                    truncated = true;
                }
            }
            SimpleQueryMessage::CommandComplete(count) => {
                let affected = if columns.is_empty() { count } else { 0 };
                sets.push(ScriptResult {
                    index: sets.len() + 1,
                    columns: std::mem::take(&mut columns),
                    rows: std::mem::take(&mut rows),
                    affected,
                    truncated,
                });
                truncated = false;
            }
            _ => {}
        }
    }
    if !columns.is_empty() || !rows.is_empty() {
        sets.push(ScriptResult {
            index: sets.len() + 1,
            columns: std::mem::take(&mut columns),
            rows: std::mem::take(&mut rows),
            affected: 0,
            truncated,
        });
    }
    Ok(summarize_sets(sets, false))
}

/// 把多条语句/结果集的结果汇总为兼容单查询结构的 `QueryOutcome`：
/// 顶层 `columns/rows` 取最后一个查询型结果集，`affected` 汇总写语句影响行数。
fn summarize_sets(sets: Vec<ScriptResult>, via_tunnel: bool) -> QueryOutcome {
    let (columns, rows) = sets
        .iter()
        .rev()
        .find(|s| !s.columns.is_empty())
        .map(|s| (s.columns.clone(), s.rows.clone()))
        .unwrap_or_else(|| (Vec::new(), Vec::new()));
    let affected: u64 = sets
        .iter()
        .filter(|s| s.columns.is_empty())
        .map(|s| s.affected)
        .sum();
    let truncated = sets.iter().any(|s| s.truncated);
    let multi = sets.len() > 1;
    QueryOutcome {
        columns,
        rows,
        affected,
        total: None,
        truncated,
        via_tunnel,
        via_proxy: false,
        results: if multi { sets } else { Vec::new() },
    }
}

/// MySQL 执行（供隧道建立后的复用）。
fn query_mysql(db: &Database, host: &str, port: u16, sql: &str) -> Result<QueryOutcome, String> {
    use mysql::prelude::Queryable;
    let opts = mysql::OptsBuilder::new()
        .ip_or_hostname(Some(host))
        .tcp_port(port)
        .user(Some(db.user.clone()))
        .pass(Some(db.password.clone()))
        .db_name(Some(db.database.clone()));
    let mut conn = mysql::Conn::new(opts).map_err(|e| format!("连接失败：{e}"))?;
    // mysql 驱动默认带 CLIENT_MULTI_STATEMENTS：query_iter 支持分号分隔的多语句脚本与存储过程调用。
    let mut query = conn.query_iter(sql).map_err(|e| format!("执行失败：{e}"))?;
    let mut sets: Vec<ScriptResult> = Vec::new();
    while let Some(mut set) = query.iter() {
        let columns: Vec<String> = set
            .columns()
            .as_ref()
            .iter()
            .map(|c| c.name_str().to_string())
            .collect();
        let mut rows = Vec::new();
        let mut truncated = false;
        if !columns.is_empty() {
            let column_count = columns.len().max(1);
            for row in &mut set {
                let row = row.map_err(|e| format!("读取结果失败：{e}"))?;
                if rows.len() >= MAX_ROWS {
                    truncated = true;
                    break;
                }
                let values: Vec<String> = row
                    .unwrap()
                    .into_iter()
                    .take(column_count)
                    .map(value_to_string)
                    .collect();
                rows.push(values);
            }
        }
        let affected = if columns.is_empty() {
            set.affected_rows()
        } else {
            0
        };
        sets.push(ScriptResult {
            index: sets.len() + 1,
            columns,
            rows,
            affected,
            truncated,
        });
        drop(set); // ResultSet::drop 消费完本结果集剩余行并推进到下一结果集。
    }
    let via_tunnel = false; // query_via 在隧道路径上统一改写该字段
    Ok(summarize_sets(sets, via_tunnel))
}

/// 把 MySQL 值字符串化：NULL 显示为 `NULL`，其余按类型转文字（截断超长文本）。
pub fn value_to_string(value: mysql::Value) -> String {
    const MAX_CELL: usize = 500;
    let mut text = match value {
        mysql::Value::NULL => "NULL".into(),
        mysql::Value::Bytes(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        mysql::Value::Int(n) => n.to_string(),
        mysql::Value::UInt(n) => n.to_string(),
        mysql::Value::Float(n) => n.to_string(),
        mysql::Value::Double(n) => n.to_string(),
        other => format!("{other:?}"),
    };
    if text.chars().count() > MAX_CELL {
        text = format!("{}…", text.chars().take(MAX_CELL).collect::<String>());
    }
    text
}

/// 面板「手动配置数据库」表单状态：字符串字段由 `winc/input` 实时维护。
#[derive(Debug, Clone)]
pub struct DbForm {
    /// 正在编辑的配置 id；`None` 表示新增。
    pub editing_id: Option<String>,
    pub name: String,
    pub kind: String,
    pub host: String,
    pub port: String,
    pub user: String,
    pub password: String,
    pub database: String,
    pub ssh_enabled: bool,
    pub jump: String,
    pub jump_port: String,
    pub key: String,
    /// 跳板机密码（可选；非空时经 `SSH_ASKPASS` 做密码认证）。
    pub tunnel_password: String,
    pub to_host: String,
    pub to_port: String,
    /// 使用普通代理（SOCKS5 / HTTP CONNECT）。
    pub proxy_enabled: bool,
    /// 代理类型：`socks5` 或 `http`。
    pub proxy_kind: String,
    pub proxy_host: String,
    pub proxy_port: String,
    pub proxy_user: String,
    pub proxy_password: String,
    /// 仅界面状态：数据库密码是否明文显示（「显示」/「隐藏」按钮）。
    pub password_visible: bool,
    /// 仅界面状态：代理密码是否明文显示。
    pub proxy_password_visible: bool,
    /// 仅界面状态：跳板机密码是否明文显示。
    pub tunnel_password_visible: bool,
}

impl Default for DbForm {
    fn default() -> Self {
        Self {
            editing_id: None,
            name: String::new(),
            kind: "mysql".into(),
            host: "127.0.0.1".into(),
            port: "3306".into(),
            user: String::new(),
            password: String::new(),
            database: String::new(),
            ssh_enabled: false,
            jump: String::new(),
            jump_port: "22".into(),
            key: String::new(),
            tunnel_password: String::new(),
            to_host: String::new(),
            to_port: String::new(),
            proxy_enabled: false,
            proxy_kind: "socks5".into(),
            proxy_host: String::new(),
            proxy_port: "1080".into(),
            proxy_user: String::new(),
            proxy_password: String::new(),
            password_visible: false,
            proxy_password_visible: false,
            tunnel_password_visible: false,
        }
    }
}

impl DbForm {
    /// 从已有配置构造编辑表单（保留 redis / doris / es 等引擎类型，不被截成 mysql）。
    pub fn from_db(db: &Database) -> Self {
        let kind = normalize_kind(&db.kind).unwrap_or("mysql").to_owned();
        let (ssh_enabled, jump, jump_port, key, tunnel_password, to_host, to_port) =
            match &db.tunnel {
                Some(t) => (
                    true,
                    t.jump.clone(),
                    t.port.to_string(),
                    t.key.clone(),
                    t.password.clone(),
                    t.to_host.clone(),
                    if t.to_port == 0 { String::new() } else { t.to_port.to_string() },
                ),
                None => (
                    false,
                    String::new(),
                    "22".into(),
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                ),
            };
        let (proxy_enabled, proxy_kind, proxy_host, proxy_port, proxy_user, proxy_password) =
            match &db.proxy {
                Some(p) => (
                    true,
                    p.kind_name().to_owned(),
                    p.host.clone(),
                    p.port.to_string(),
                    p.user.clone(),
                    p.password.clone(),
                ),
                None => (
                    false,
                    "socks5".into(),
                    String::new(),
                    "1080".into(),
                    String::new(),
                    String::new(),
                ),
            };
        Self {
            editing_id: Some(db.id.clone()),
            name: db.name.clone(),
            kind,
            host: db.host.clone(),
            port: db.port.to_string(),
            user: db.user.clone(),
            password: db.password.clone(),
            database: db.database.clone(),
            ssh_enabled,
            jump,
            jump_port,
            key,
            tunnel_password,
            to_host,
            to_port,
            proxy_enabled,
            proxy_kind,
            proxy_host,
            proxy_port,
            proxy_user,
            proxy_password,
            password_visible: false,
            proxy_password_visible: false,
            tunnel_password_visible: false,
        }
    }

    /// 切换代理类型（socks5 / http）：端口为空或仍是旧类型默认端口时联动改为新默认端口。
    pub fn set_proxy_kind(&mut self, kind: &str) {
        let normalized = if Proxy::kind_is_http(kind) { "http" } else { "socks5" };
        if normalized == self.proxy_kind {
            return;
        }
        let old_default = default_proxy_port_for(&self.proxy_kind).to_string();
        if self.proxy_port.trim().is_empty() || self.proxy_port.trim() == old_default {
            self.proxy_port = default_proxy_port_for(normalized).to_string();
        }
        self.proxy_kind = normalized.to_owned();
    }

    /// 切换引擎：端口为空或仍是旧引擎默认端口时联动改为新引擎默认端口。
    pub fn set_kind(&mut self, kind: &str) {
        let normalized = normalize_kind(kind).unwrap_or("mysql");
        if normalized == self.kind {
            return;
        }
        let old_default = default_port_for(&self.kind).to_string();
        if self.port.trim().is_empty() || self.port.trim() == old_default {
            self.port = default_port_for(normalized).to_string();
        }
        self.kind = normalized.to_owned();
    }

    /// 校验并转换为数据库配置（`id` 新增时由调用方填入）。
    pub fn build(&self, id: String) -> Result<Database, String> {
        if self.name.trim().is_empty() {
            return Err("请填写数据库配置名称".into());
        }
        if self.host.trim().is_empty() {
            return Err("请填写数据库主机地址".into());
        }
        if self.user.trim().is_empty() && !is_redis_kind(&self.kind) && !is_es_kind(&self.kind) {
            return Err("请填写数据库用户名".into());
        }
        let port: u16 = if self.port.trim().is_empty() {
            default_port_for(&self.kind)
        } else {
            self.port
                .trim()
                .parse::<u16>()
                .ok()
                .filter(|p| *p > 0)
                .ok_or_else(|| format!("端口「{}」无效（应为 1-65535）", self.port))?
        };
        let kind = normalize_kind(&self.kind).unwrap_or("mysql");
        if self.ssh_enabled && self.proxy_enabled {
            return Err("SSH 隧道与普通代理只能启用一种，请取消其中一个".into());
        }
        let tunnel = if self.ssh_enabled {
            if self.jump.trim().is_empty() {
                return Err("启用 SSH 隧道时请填写跳板机（格式 user@host）".into());
            }
            let jump_port: u16 = if self.jump_port.trim().is_empty() {
                22
            } else {
                self.jump_port
                    .trim()
                    .parse::<u16>()
                    .ok()
                    .filter(|p| *p > 0)
                    .ok_or_else(|| format!("SSH 端口「{}」无效", self.jump_port))?
            };
            let to_port: u16 = if self.to_port.trim().is_empty() {
                0
            } else {
                self.to_port
                    .trim()
                    .parse::<u16>()
                    .ok()
                    .filter(|p| *p > 0)
                    .ok_or_else(|| format!("隧道目标端口「{}」无效", self.to_port))?
            };
            Some(Tunnel {
                jump: self.jump.trim().to_owned(),
                port: jump_port,
                key: self.key.trim().to_owned(),
                password: self.tunnel_password.clone(),
                to_host: self.to_host.trim().to_owned(),
                to_port,
            })
        } else {
            None
        };
        let proxy = if self.proxy_enabled {
            let host = self.proxy_host.trim();
            if host.is_empty() {
                return Err("启用普通代理时请填写代理主机".into());
            }
            let kind = if Proxy::kind_is_http(&self.proxy_kind) { "http" } else { "socks5" };
            let port: u16 = if self.proxy_port.trim().is_empty() {
                default_proxy_port_for(kind)
            } else {
                self.proxy_port
                    .trim()
                    .parse::<u16>()
                    .ok()
                    .filter(|p| *p > 0)
                    .ok_or_else(|| format!("代理端口「{}」无效（应为 1-65535）", self.proxy_port))?
            };
            Some(Proxy {
                kind: kind.to_owned(),
                host: host.to_owned(),
                port,
                user: self.proxy_user.trim().to_owned(),
                password: self.proxy_password.clone(),
            })
        } else {
            None
        };
        Ok(Database {
            id,
            name: self.name.trim().to_owned(),
            kind: kind.to_owned(),
            host: self.host.trim().to_owned(),
            port,
            user: self.user.trim().to_owned(),
            password: self.password.clone(),
            database: self.database.trim().to_owned(),
            tunnel,
            proxy,
        })
    }

    fn kind_is_pg(&self) -> bool {
        is_postgres_kind(&self.kind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_catalog_filters_system_dbs_and_reads_pg_schemas() {
        let make_set = |index, cols: &str, rows: &[&[&str]]| ScriptResult {
            index,
            columns: cols.split(',').map(str::to_owned).collect(),
            rows: rows.iter().map(|r| r.iter().map(|s| s.to_string()).collect()).collect(),
            affected: 0,
            truncated: false,
        };
        let out = QueryOutcome {
            columns: vec!["Database".into()],
            rows: vec![vec!["app".into()], vec!["mysql".into()], vec!["monitor".into()], vec!["app".into()]],
            affected: 0,
            total: None,
            truncated: false,
            via_tunnel: false,
            via_proxy: false,
            results: Vec::new(),
        };
        let cat = parse_catalog(false, out);
        assert_eq!(cat.databases, vec!["app".to_owned(), "monitor".to_owned()]);
        assert!(cat.schemas.is_empty());

        let out = QueryOutcome {
            columns: Vec::new(),
            rows: Vec::new(),
            affected: 0,
            total: None,
            truncated: false,
            via_tunnel: false,
            via_proxy: false,
            results: vec![
                make_set(1, "datname", &[&["postgres"], &["appdb"]]),
                make_set(2, "schema_name", &[&["public"], &["biz"]]),
            ],
        };
        let cat = parse_catalog(true, out);
        assert_eq!(cat.databases, vec!["postgres".to_owned(), "appdb".to_owned()]);
        assert_eq!(cat.schemas, vec!["public".to_owned(), "biz".to_owned()]);
        assert_eq!(pg_quote_ident("my\"schema"), "\"my\"\"schema\"");
    }

    /// 真实服务端验证（默认跳过，需本机 127.0.0.1 有 MySQL/MariaDB 与 PostgreSQL 测试账号）：
    /// 通过环境变量 `JAVAMGR_TEST_MYSQL_PW` / `JAVAMGR_TEST_PG_PW` 提供密码后执行
    /// `cargo test real_catalog -- --ignored`。
    #[test]
    #[ignore]
    fn real_catalog_loads_mysql_dbs_and_pg_schemas() {
        let my_pw = std::env::var("JAVAMGR_TEST_MYSQL_PW").unwrap_or_default();
        let pg_pw = std::env::var("JAVAMGR_TEST_PG_PW").unwrap_or_default();
        let mysql = Database {
            id: "t-my".into(),
            name: "t-my".into(),
            kind: "mysql".into(),
            host: "127.0.0.1".into(),
            port: 3306,
            user: "agent".into(),
            password: my_pw,
            // 故意填服务器上不存在的默认库，验证降级为不带默认库连接仍能刷新。
            database: "ghost_missing".into(),
            tunnel: None,
            proxy: None,
        };
        let (cat, _tunnel) = load_catalog(&mysql, None, None).expect("mysql load_catalog");
        assert!(cat.databases.contains(&"appdb".to_owned()), "{:?}", cat.databases);
        assert!(!cat.databases.contains(&"mysql".to_owned()), "{:?}", cat.databases);

        let pg = Database {
            id: "t-pg".into(),
            name: "t-pg".into(),
            kind: "postgres".into(),
            host: "127.0.0.1".into(),
            port: 5432,
            user: "agent".into(),
            password: pg_pw,
            database: "postgres".into(),
            tunnel: None,
            proxy: None,
        };
        let (cat, _tunnel) = load_catalog(&pg, None, Some("appdb")).expect("pg load_catalog");
        assert!(cat.databases.contains(&"appdb".to_owned()), "{:?}", cat.databases);
        assert!(!cat.databases.iter().any(|d| d.starts_with("template")), "{:?}", cat.databases);
        assert!(cat.schemas.contains(&"biz".to_owned()) && cat.schemas.contains(&"public".to_owned()), "{:?}", cat.schemas);
        assert!(!cat.schemas.iter().any(|s| s.starts_with("pg_")), "{:?}", cat.schemas);
    }

    fn db(tunnel: Option<Tunnel>) -> Database {
        Database {
            id: "db01".into(),
            name: "生产库".into(),
            kind: "mysql".into(),
            host: "10.0.0.5".into(),
            port: 3307,
            user: "app".into(),
            password: "secret".into(),
            database: "monitor".into(),
            tunnel,
            proxy: None,
        }
    }

    /// kind 判定：postgres / pgsql / pg 别名都算 PG，其余（含空）为 MySQL。
    #[test]
    fn kind_detection() {
        assert!(Database::kind_is_postgres("postgres"));
        assert!(Database::kind_is_postgres("pgsql"));
        assert!(Database::kind_is_postgres("PG"));
        assert!(!Database::kind_is_postgres("mysql"));
        assert!(!Database::kind_is_postgres(""));
        assert_eq!(default_port_for("postgres"), 5432);
        assert_eq!(default_port_for("mysql"), 3306);
    }

    /// 含 kind 的配置往返。
    #[test]
    fn kind_roundtrip() {
        let dir = std::env::temp_dir().join(format!("winc-db-kind-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("databases.json");
        let mut pg = db(None);
        pg.kind = "postgres".into();
        pg.port = 5432;
        save(&path, &[pg]).unwrap();
        let loaded = load(&path);
        assert!(loaded[0].is_postgres(), "kind=postgres 落盘后仍是 PG");
        assert_eq!(loaded[0].port, 5432);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 解析冒烟用的 JSON（含 tunnel: null）。
    #[test]
    fn parses_smoke_json() {
        let text = r#"["id":"x"]"#;
        let _ = text;
        let value: Result<Vec<Database>, _> = serde_json::from_str(
            r#"[{"id":"dbtest01","name":"本地测试库","host":"127.0.0.1","port":33999,"user":"smoke","password":"","database":"smoke","tunnel":null}]"#,
        );
        assert!(value.is_ok(), "解析失败: {:?}", value.err());
        assert_eq!(value.unwrap()[0].name, "本地测试库");
    }

    /// 配置往返：含隧道与不含隧道都能原样存取。
    #[test]
    fn roundtrip() {
        let dir = std::env::temp_dir().join(format!("winc-db-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("databases.json");
        let list = vec![
            db(None),
            db(Some(Tunnel {
                jump: "ops@1.2.3.4".into(),
                port: 2222,
                key: "~/.ssh/id_rsa".into(),
                password: String::new(),
                to_host: String::new(),
                to_port: 0,
            })),
        ];
        save(&path, &list).unwrap();
        let loaded = load(&path);
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[1].tunnel.as_ref().unwrap().port, 2222);
        assert!(loaded[0].tunnel.is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 隧道参数：目标缺省沿用库配置，密钥可选，跳板端口拼接。
    #[test]
    fn tunnel_args_builder() {
        let mut plain = db(Some(Tunnel {
            jump: "ops@1.2.3.4".into(),
            port: 22,
            key: String::new(),
            password: String::new(),
            to_host: String::new(),
            to_port: 0,
        }));
        plain.port = 3307;
        let args = tunnel_args(&plain, 23456);
        assert!(args.contains(&"127.0.0.1:23456:10.0.0.5:3307".to_owned()));
        assert!(args.contains(&"-p".to_owned()) && args.contains(&"22".to_owned()));
        assert!(args.contains(&"ops@1.2.3.4".to_owned()));
        assert!(!args.iter().any(|a| a.contains("ops@1.2.3.4:")), "不能用 host:port 写法");
        assert!(!args.contains(&"-i".to_owned()), "无密钥时不带 -i");

        let mut tunneled = db(Some(Tunnel {
            jump: "ops@1.2.3.4".into(),
            port: 2222,
            key: "/keys/id_ed25519".into(),
            password: String::new(),
            to_host: "db-internal".into(),
            to_port: 3306,
        }));
        tunneled.port = 3307;
        let args = tunnel_args(&tunneled, 30000);
        assert!(args.contains(&"127.0.0.1:30000:db-internal:3306".to_owned()));
        assert!(args.contains(&"-i".to_owned()));
        assert!(args.contains(&"/keys/id_ed25519".to_owned()));
        assert!(args.contains(&"-p".to_owned()) && args.contains(&"2222".to_owned()));
        assert!(args.contains(&"ops@1.2.3.4".to_owned()));

        // 配置跳板机密码时限制只尝试一次密码；askpass 脚本可创建、可执行且不包含明文密码。
        let mut with_password = db(Some(Tunnel {
            jump: "EDY@172.168.10.75".into(),
            port: 22,
            key: String::new(),
            password: "jump-secret".into(),
            to_host: String::new(),
            to_port: 0,
        }));
        with_password.port = 3306;
        let args = tunnel_args(&with_password, 23457);
        assert!(args.contains(&"NumberOfPasswordPrompts=1".to_owned()));
        assert!(!args.iter().any(|a| a.contains("jump-secret")), "密码不出现在命令行");
        let script = write_askpass_script().unwrap();
        let content = std::fs::read_to_string(&script).unwrap();
        assert!(!content.contains("jump-secret"), "密码不写进脚本内容");
        assert!(content.contains("JAVAMGR_SSH_PASSWORD"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&script).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "askpass 脚本仅当前用户可读写执行");
        }
        let _ = std::fs::remove_file(&script);
    }

    /// 值字符串化：NULL 与超长文本截断。
    #[test]
    fn value_strings() {
        assert_eq!(value_to_string(mysql::Value::NULL), "NULL");
        assert_eq!(value_to_string(mysql::Value::Bytes(b"hi".to_vec())), "hi");
        let long = "x".repeat(600);
        let text = value_to_string(mysql::Value::Bytes(long.into_bytes()));
        assert!(text.chars().count() <= 501);
        assert!(text.ends_with('…'));
    }

    /// 代理描述串解析：scheme、认证、端口缺省按类型取。
    #[test]
    fn proxy_spec_parsing() {
        let p = parse_proxy("socks5://127.0.0.1:1080").unwrap();
        assert_eq!(p.kind, "socks5");
        assert_eq!((p.host.as_str(), p.port), ("127.0.0.1", 1080));
        assert!(p.user.is_empty() && p.password.is_empty());

        let p = parse_proxy("user:pass@proxy.local:1081").unwrap();
        assert_eq!(p.kind, "socks5", "无 scheme 默认 socks5");
        assert_eq!((p.host.as_str(), p.port), ("proxy.local", 1081));
        assert_eq!((p.user.as_str(), p.password.as_str()), ("user", "pass"));

        let p = parse_proxy("http://u:p@10.0.0.2").unwrap();
        assert_eq!(p.kind, "http");
        assert_eq!(p.port, 8080, "HTTP 代理缺省端口 8080");
        assert!(p.is_http());

        let p = parse_proxy("socks5://[::1]:1080").unwrap();
        assert_eq!(p.host, "::1");
        assert_eq!(p.port, 1080);

        assert!(parse_proxy("").is_err());
        assert!(parse_proxy("ftp://1.2.3.4:21").is_err());
        assert!(parse_proxy("http://1.2.3.4:notaport").is_err());
        assert_eq!(p.label().as_str(), "socks5://::1:1080");
    }

    /// 表单：普通代理校验、SSH 与代理互斥、代理配置往返。
    #[test]
    fn form_proxy_build_and_kind() {
        let mut form = DbForm::default();
        assert_eq!(form.proxy_kind, "socks5");
        assert_eq!(form.proxy_port, "1080");
        form.set_proxy_kind("http");
        assert_eq!(form.proxy_port, "8080", "切到 HTTP 代理联动默认端口");
        form.name = "代理库".into();
        form.user = "root".into();
        form.proxy_enabled = true;
        assert!(form.build("d1".into()).is_err(), "代理主机为空时报错");
        form.proxy_host = "127.0.0.1".into();
        let dbc = form.build("d1".into()).unwrap();
        let proxy = dbc.proxy.as_ref().unwrap();
        assert_eq!(proxy.kind, "http");
        assert_eq!(proxy.port, 8080);
        assert!(dbc.tunnel.is_none());

        form.ssh_enabled = true;
        form.jump = "ops@1.2.3.4".into();
        assert!(
            form.build("d1".into()).is_err(),
            "SSH 隧道与普通代理互斥"
        );
        form.ssh_enabled = false;
        let round = DbForm::from_db(&dbc);
        assert!(round.proxy_enabled);
        assert_eq!(round.proxy_kind, "http");
        assert_eq!(round.proxy_host, "127.0.0.1");
        assert_eq!(round.proxy_port, "8080");

        // 序列化只写非空 proxy；旧数据（无 proxy 字段）能正常解析。
        let text = serde_json::to_string(&dbc).unwrap();
        assert!(text.contains("\"proxy\""));
        let plain = db(None);
        let text = serde_json::to_string(&plain).unwrap();
        assert!(!text.contains("\"proxy\""));
        let parsed: Database = serde_json::from_str(&text).unwrap();
        assert!(parsed.proxy.is_none());
    }

    #[test]
    fn base64_encoding() {
        assert_eq!(base64_encode(b"user:pass"), "dXNlcjpwYXNz");
        assert_eq!(base64_encode(b"u:p"), "dTpw");
        assert_eq!(base64_encode(b"ab"), "YWI=");
        assert_eq!(base64_encode(b"a"), "YQ==");
    }

    /// 本地置一个 SOCKS5 代理桩，验证经代理本地转发的完整握手与双向数据通路。
    #[test]
    fn socks5_forward_roundtrip() {
        // 目标回声服务：收到 4 字节后原样返回。
        let echo = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let echo_port = echo.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut conn, _)) = echo.accept() {
                let mut buf = [0u8; 4];
                if conn.read_exact(&mut buf).is_ok() {
                    let _ = conn.write_all(&buf);
                }
            }
        });

        // 极简 SOCKS5 服务端（无认证）：只接受 CONNECT，并把数据转发到回声服务。
        let proxy_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let proxy_port = proxy_listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut client, _) = proxy_listener.accept().unwrap();
            let mut greet = [0u8; 3];
            client.read_exact(&mut greet).unwrap();
            assert_eq!(greet, [0x05, 0x01, 0x00], "无认证问候");
            client.write_all(&[0x05, 0x00]).unwrap();
            let mut head = [0u8; 4];
            client.read_exact(&mut head).unwrap();
            assert_eq!(head, [0x05, 0x01, 0x00, 0x01], "CONNECT + IPv4 目标");
            let mut rest = [0u8; 6];
            client.read_exact(&mut rest).unwrap();
            let port = u16::from_be_bytes([rest[4], rest[5]]);
            assert_eq!(port, echo_port, "转发目标应为配置的数据库 host:port");
            let mut upstream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            client.write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0]).unwrap();
            let mut c2 = client.try_clone().unwrap();
            let mut u2 = upstream.try_clone().unwrap();
            let t = std::thread::spawn(move || {
                let _ = io::copy(&mut c2, &mut upstream);
                let _ = upstream.shutdown(Shutdown::Write);
            });
            let _ = io::copy(&mut u2, &mut client);
            let _ = t.join();
        });

        let proxy = Proxy {
            kind: "socks5".into(),
            host: "127.0.0.1".into(),
            port: proxy_port,
            user: String::new(),
            password: String::new(),
        };
        let fwd = open_proxy_forward(&proxy, "127.0.0.1", echo_port).unwrap();
        let mut conn = TcpStream::connect(("127.0.0.1", fwd.local_port)).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        conn.write_all(b"ping").unwrap();
        let mut buf = [0u8; 4];
        conn.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ping", "经 SOCKS5 代理转发后数据原样往返");
        drop(conn);
        drop(fwd);
    }

    /// HTTP CONNECT 代理握手：200 成功、非 200 报错并带状态行，Basic 认证头正确。
    #[test]
    fn http_connect_handshake() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut byte = [0u8; 1];
            while !buf.ends_with(b"\r\n\r\n") {
                conn.read_exact(&mut byte).unwrap();
                buf.push(byte[0]);
            }
            let req = String::from_utf8_lossy(&buf).into_owned();
            assert!(req.starts_with("CONNECT db.internal:5432 HTTP/1.1"), "CONNECT 目标正确: {req}");
            assert!(
                req.contains("Proxy-Authorization: Basic dXNlcjpwYXNz"),
                "Basic 代理认证头正确: {req}"
            );
            conn.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n")
                .unwrap();
        });
        let proxy = Proxy {
            kind: "http".into(),
            host: "127.0.0.1".into(),
            port,
            user: "user".into(),
            password: "pass".into(),
        };
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        // 连接被服务端读走，再用另一个连接验证失败路径：
        let err = http_connect(&mut stream, &proxy, "db.internal", 5432).unwrap_err();
        let text = err.to_string();
        assert!(text.contains("407"), "错误信息含代理状态码: {text}");
        server.join().unwrap();
    }

    /// 测试报告结构：直连不可达时报告失败且步骤完整。
    #[test]
    fn test_report_direct_unreachable() {
        let mut dead = db(None);
        dead.kind = "mysql".into();
        dead.host = "127.0.0.1".into();
        dead.port = 1; // 必然拒绝
        let (report, handle) = test_via(&dead, None);
        assert!(!report.ok);
        assert!(handle.is_none());
        assert_eq!(report.route, "direct");
        assert_eq!(report.steps.len(), 1, "直连只测数据库一步");
        assert!(!report.steps[0].ok);
        // 序列化给 MCP/界面用。
        let json = serde_json::to_value(&report).unwrap();
        assert!(json["steps"][0]["detail"].is_string());
    }

    /// 代理不可达时：代理步骤失败，不再尝试数据库连接。
    #[test]
    fn test_report_proxy_unreachable() {
        let mut dead = db(None);
        dead.host = "127.0.0.1".into();
        dead.port = 1;
        dead.proxy = Some(Proxy {
            kind: "socks5".into(),
            host: "127.0.0.1".into(),
            port: 1, // 必然拒绝
            user: String::new(),
            password: String::new(),
        });
        let (report, handle) = test_via(&dead, None);
        assert!(!report.ok);
        assert!(handle.is_none());
        assert_eq!(report.route, "proxy");
        assert_eq!(report.steps.len(), 1, "代理失败后短路");
        assert!(!report.steps[0].ok);
        assert!(report.steps[0].detail.contains("代理"), "失败说明指明代理: {}", report.steps[0].detail);
    }
}
