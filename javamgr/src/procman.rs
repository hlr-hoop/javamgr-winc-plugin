//! Java 与 Maven 子进程的启动与终止：进程组、杀树、宽限与强杀时限。

use std::io;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// 启动后无输出的宽限期：期满即视为运行中（javamgr 同款语义）。
pub const STARTUP_GRACE: Duration = Duration::from_secs(5);

/// 发出 SIGTERM / taskkill 后等待退出的时长，超时强杀。
pub const KILL_TIMEOUT: Duration = Duration::from_secs(3);

/// 一个在跑的子进程（java 或 mvn）。
#[derive(Debug, Clone)]
pub struct RunningProc {
    /// 进程号。
    pub pid: u32,
    /// 进程组号（Unix 上 == pid；Windows 为 0）。
    pub pgid: i32,
    /// 启动时刻。
    pub started: Instant,
    /// 已到宽限期或已产出首行日志（首行即运行中）。
    pub confirmed: bool,
    /// 发出终止信号的时刻（终止中才有）。
    pub killed_at: Option<Instant>,
    /// 已强杀过（不再重复发信号）。
    pub force_killed: bool,
    /// 从运行记录接管的进程（先前会话启动，stdout 未接管，退出靠轮询发现）。
    pub adopted: bool,
}

impl RunningProc {
    /// 运行时长。
    pub fn uptime(&self) -> String {
        let secs = self.started.elapsed().as_secs();
        let (h, m, s) = (secs / 3600, (secs / 60) % 60, secs % 60);
        if h > 0 {
            format!("{h}h{m:02}m{s:02}s")
        } else if m > 0 {
            format!("{m}m{s:02}s")
        } else {
            format!("{s}s")
        }
    }

    /// 终止中超过 [`KILL_TIMEOUT`] 时为真，需要强杀。
    pub fn kill_expired(&self) -> bool {
        self.killed_at.is_some_and(|at| at.elapsed() >= KILL_TIMEOUT)
    }

    /// 宽限期已满且尚未确认运行。
    pub fn grace_expired(&self) -> bool {
        !self.confirmed && self.started.elapsed() >= STARTUP_GRACE
    }
}

/// 启动一个子进程的程序与参数描述。
pub struct LaunchSpec {
    /// 程序（绝对路径或 `PATH` 上的名字）。
    pub program: PathBuf,
    /// 参数。
    pub args: Vec<String>,
    /// 工作目录。
    pub cwd: PathBuf,
    /// 追加的环境变量。
    pub env: Vec<(String, String)>,
}

/// 启动后的产物：进程信息、两路输出和等待线程。
pub struct Spawned {
    /// 进程信息。
    pub proc: RunningProc,
    /// 标准输出。
    pub stdout: Box<dyn io::Read + Send>,
    /// 标准错误。
    pub stderr: Box<dyn io::Read + Send>,
    /// 等待线程：`join()` 返回退出码（异常退出为 `-1`）。
    pub waiter: std::thread::JoinHandle<i32>,
}

/// 启动子进程：独立进程组（Unix），标准输入忽略，标准输出/错误接管。
pub fn spawn(spec: &LaunchSpec) -> io::Result<Spawned> {
    let mut command = Command::new(&spec.program);
    command
        .args(&spec.args)
        .current_dir(&spec.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in &spec.env {
        command.env(key, value);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        // GUI 进程启动控制台程序（java / mvn）时不弹出黑框窗口。
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command.spawn()?;
    let pid = child.id();
    let stdout = child.stdout.take().expect("stdout piped");
    let stderr = child.stderr.take().expect("stderr piped");
    let waiter = std::thread::spawn(move || {
        child
            .wait()
            .ok()
            .and_then(|status| status.code())
            .unwrap_or(-1)
    });
    Ok(Spawned {
        proc: RunningProc {
            pid,
            pgid: if cfg!(unix) { pid as i32 } else { 0 },
            started: Instant::now(),
            confirmed: false,
            killed_at: None,
            force_killed: false,
            adopted: false,
        },
        stdout: Box::new(stdout),
        stderr: Box::new(stderr),
        waiter,
    })
}

/// 进程是否仍存活（只探测，不发终止信号）。Windows 走 `tasklist` 过滤，Unix 用信号 0 探测。
pub fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // SAFETY：kill(pid, 0) 仅做存在性/权限探测，不投递任何信号。
        let rc = unsafe { libc::kill(pid as i32, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(windows)]
    {
        let output = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        match output {
            Ok(out) => String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\"")),
            Err(_) => false,
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        false
    }
}

/// 终止单个进程（隧道等辅助进程的退出回收）。
pub fn kill_pid(pid: u32) {
    #[cfg(unix)]
    {
        // SAFETY：kill 只带进程号与信号，无指针参数。
        unsafe {
            libc::kill(pid as i32, libc::SIGTERM);
        }
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
    }
}

/// 温和终止整个进程树：Unix 向进程组发 SIGTERM；Windows 用 `taskkill /T /F`。
pub fn kill_tree(target: &RunningProc) {
    #[cfg(unix)]
    {
        // SAFETY：kill 只带进程组号与信号，无指针参数。
        unsafe {
            libc::kill(-target.pgid, libc::SIGTERM);
        }
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &target.pid.to_string(), "/T", "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = target;
    }
}

/// 强制终止：Unix 向进程组发 SIGKILL；Windows 上 `/F` 已是强杀，等同 [`kill_tree`]。
pub fn kill_force(target: &RunningProc) {
    #[cfg(unix)]
    {
        // SAFETY：kill 只带进程组号与信号，无指针参数。
        unsafe {
            libc::kill(-target.pgid, libc::SIGKILL);
        }
    }
    #[cfg(windows)]
    {
        kill_tree(target);
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = target;
    }
}

/// Windows 上隐藏 taskkill 的控制台窗口。
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 把空白分隔的参数行拆成参数列表（支持成对引号，引号内空白不拆分）。
pub fn split_args(line: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for c in line.chars() {
        match c {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        args.push(current);
    }
    args
}

/// 拼出 `java` 的完整参数：JVM 参数在最前，`-jar` 居中，程序参数在最后。
pub fn java_args(jvm_args: &str, jar: &str, program_args: &str) -> Vec<String> {
    let mut args = split_args(jvm_args);
    args.push("-jar".into());
    args.push(jar.to_owned());
    args.extend(split_args(program_args));
    args
}

/// 从启动参数解析配置端口（程序参数优先，其次 JVM 参数）。识别：
/// `-Dserver.port=8080` / `-Dport=8080` / `-Dserver.port:8080`，
/// `--server.port=8080` / `--server.port 8080` / `--port=8080` / `--port 8080`。
pub fn parse_port_args(jvm_args: &str, program_args: &str) -> Option<u16> {
    parse_port_tokens(&split_args(program_args))
        .or_else(|| parse_port_tokens(&split_args(jvm_args)))
}

fn parse_port_tokens(args: &[String]) -> Option<u16> {
    for (index, arg) in args.iter().enumerate() {
        let parsed = if let Some(rest) = arg.strip_prefix("-D") {
            rest.split_once('=')
                .or_else(|| rest.split_once(':'))
                .and_then(|(key, value)| {
                    is_port_key(key).then(|| value.trim().parse::<u16>().ok()).flatten()
                })
        } else if let Some(rest) = arg.strip_prefix("--") {
            if let Some((key, value)) = rest.split_once('=') {
                is_port_key(key).then(|| value.trim().parse::<u16>().ok()).flatten()
            } else if is_port_key(rest) {
                args.get(index + 1)
                    .and_then(|value| value.trim().parse::<u16>().ok())
            } else {
                None
            }
        } else {
            None
        };
        if let Some(port) = parsed.filter(|p| *p > 0) {
            return Some(port);
        }
    }
    None
}

/// 是否为端口配置键（`port`、`server.port`、`xxx.port`）。
fn is_port_key(key: &str) -> bool {
    let key = key.trim();
    key.eq_ignore_ascii_case("port") || key.to_ascii_lowercase().ends_with(".port")
}

/// 列出进程当前监听的 TCP 端口（macOS/Linux 用 `lsof`，Windows 用 `netstat`）。
/// 取不到时返回空列表。
pub fn listen_ports(pid: u32) -> Vec<u16> {
    let output = if cfg!(target_os = "windows") {
        // 不带 `-p TCP`：Java 可能绑定 IPv6（`[::]:8080`），linux/mac 的 lsof 两者都会列出。
        Command::new("netstat")
            .args(["-ano"])
            .stdin(Stdio::null())
            .output()
    } else {
        Command::new("lsof")
            .args([
                "-nP",
                "-iTCP",
                "-sTCP:LISTEN",
                "-a",
                "-p",
                &pid.to_string(),
                "-Fn",
            ])
            .stdin(Stdio::null())
            .output()
    };
    let Ok(out) = output else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut ports: Vec<u16> = Vec::new();
    if cfg!(target_os = "windows") {
        for line in text.lines() {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() < 5 || !line.contains("LISTENING") {
                continue;
            }
            if cols.last().and_then(|v| v.parse::<u32>().ok()) != Some(pid) {
                continue;
            }
            if let Some(port) = cols[1]
                .rsplit(':')
                .next()
                .and_then(|v| v.parse::<u16>().ok())
                && port > 0
                && !ports.contains(&port)
            {
                ports.push(port);
            }
        }
    } else {
        for line in text.lines() {
            let Some(name) = line.strip_prefix('n') else {
                continue;
            };
            if let Some(port) = name.rsplit(':').next().and_then(|v| v.parse::<u16>().ok())
                && port > 0
                && !ports.contains(&port)
            {
                ports.push(port);
            }
        }
    }
    ports.sort_unstable();
    ports
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 运行时长格式化：秒、分、小时。
    #[test]
    fn uptime_formats() {
        let base = |secs: u64| RunningProc {
            pid: 1,
            pgid: 1,
            started: Instant::now() - Duration::from_secs(secs),
            confirmed: true,
            killed_at: None,
            force_killed: false,
            adopted: false,
        };
        assert_eq!(base(5).uptime(), "5s");
        assert_eq!(base(200).uptime(), "3m20s");
        assert_eq!(base(7225).uptime(), "2h00m25s");
    }

    /// 宽限期与强杀时限判定。
    #[test]
    fn timers() {
        let fresh = RunningProc {
            pid: 1,
            pgid: 1,
            started: Instant::now(),
            confirmed: false,
            killed_at: None,
            force_killed: false,
            adopted: false,
        };
        assert!(!fresh.grace_expired());
        assert!(!fresh.kill_expired());
        let expired = RunningProc {
            pid: 1,
            pgid: 1,
            started: Instant::now() - STARTUP_GRACE,
            confirmed: false,
            killed_at: Some(Instant::now() - KILL_TIMEOUT),
            force_killed: false,
            adopted: false,
        };
        assert!(expired.grace_expired());
        assert!(expired.kill_expired());
    }

    /// 参数拆分：普通、引号内带空格、多余空白。
    #[test]
    fn splits_args() {
        assert_eq!(
            split_args("clean package -DskipTests"),
            vec!["clean", "package", "-DskipTests"]
        );
        assert_eq!(
            split_args("--name \"my app\" --port 8080"),
            vec!["--name", "my app", "--port", "8080"]
        );
        assert_eq!(split_args("   "), Vec::<String>::new());
        assert_eq!(split_args("one"), vec!["one"]);
    }

    /// java 参数拼装顺序：JVM 参数 → -jar → jar → 程序参数。
    #[test]
    fn orders_java_args() {
        let args = java_args(
            "-Xmx512m -Dserver.port=9090",
            "/srv/app/demo.jar",
            "--name \"my app\"",
        );
        assert_eq!(
            args,
            vec![
                "-Xmx512m",
                "-Dserver.port=9090",
                "-jar",
                "/srv/app/demo.jar",
                "--name",
                "my app"
            ]
        );
        // 空参数时不产生空项。
        assert_eq!(java_args("", "/a/b.jar", ""), vec!["-jar", "/a/b.jar"]);
    }

    /// 从 JVM 参数与程序参数解析端口：多种写法、程序参数优先、非法值忽略。
    #[test]
    fn parses_port_from_args() {
        assert_eq!(parse_port_args("-Dserver.port=9090", ""), Some(9090));
        assert_eq!(parse_port_args("-Dserver.port:9091", ""), Some(9091));
        assert_eq!(parse_port_args("-Dport=8100", ""), Some(8100));
        assert_eq!(parse_port_args("", "--server.port=8080"), Some(8080));
        assert_eq!(parse_port_args("", "--server.port 8081"), Some(8081));
        assert_eq!(parse_port_args("", "--port 8082"), Some(8082));
        assert_eq!(
            parse_port_args("-Dserver.port=9090", "--server.port=8080"),
            Some(8080)
        );
        assert_eq!(
            parse_port_args("", "--name myapp --management.port=7001"),
            Some(7001)
        );
        // 非端口键、端口 0/越界、缺值都不算。
        assert_eq!(parse_port_args("", "--export foo --port 0"), None);
        assert_eq!(parse_port_args("", "--port abc"), None);
        assert_eq!(parse_port_args("-Xmx512m", "--name app"), None);
        assert_eq!(parse_port_args("", "--port 70000"), None);
        // `--port` 后的下一个参数是另一个开关时不能被当作端口，后面的端口仍可识别。
        assert_eq!(
            parse_port_args("", "--port --verbose --server.port 8088"),
            Some(8088)
        );
    }

    /// 当前测试进程绑定一个端口后，`listen_ports` 能探测到它（没有 lsof 时跳过）。
    #[test]
    fn finds_listening_port_of_process() {
        let Ok(listener) = std::net::TcpListener::bind("127.0.0.1:0") else {
            return;
        };
        let port = listener.local_addr().expect("local addr").port();
        let ports = listen_ports(std::process::id());
        if ports.is_empty() {
            return; // 无 lsof / 无权限时无法验证
        }
        assert!(ports.contains(&port), "ports={ports:?} port={port}");
    }
}
