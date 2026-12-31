//! JVM 诊断：调用目标 JVM 自己那个 JDK 里的 `jcmd` / `jstat`（外部短命进程，带超时与输出上限），
//! 不注入 javaagent、不改动启动参数、不依赖 JNI/JMX。
//!
//! 输出一律流式读取到有界缓冲（默认 2 MiB），子进程超时由 `procman::kill_pid` 终止；
//! 各解析器为纯函数，测试用真实 `jcmd` 输出片段做 fixture，不依赖本机装有 JDK。

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;

/// 一次外部工具调用的结果。
#[derive(Debug, Clone)]
pub struct ToolOut {
    /// 标准输出（已按 UTF-8 / GBK 解码）。
    pub stdout: String,
    /// 标准错误。
    pub stderr: String,
    /// 退出码；被信号杀死时为 `None`。
    pub code: Option<i32>,
    /// 是否超时被强杀。
    pub timed_out: bool,
    /// 输出是否超过上限被截断。
    pub truncated: bool,
}

/// 带超时与输出上限执行一个外部命令（stdin 关闭，Windows 隐藏控制台窗口）。
pub fn run_tool(
    program: &Path,
    args: &[&str],
    timeout: Duration,
    max_bytes: usize,
) -> Result<ToolOut, String> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = command
        .spawn()
        .map_err(|err| format!("无法启动 {}：{err}", program.display()))?;
    let pid = child.id();
    let out = Arc::new(Mutex::new(Bounded::new(max_bytes)));
    let err = Arc::new(Mutex::new(Bounded::new(max_bytes)));
    let out_reader = child.stdout.take().map(|s| capture(s, out.clone()));
    let err_reader = child.stderr.take().map(|s| capture(s, err.clone()));

    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let mut code = None;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                code = status.code();
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    crate::procman::kill_pid(pid);
                    // 给被杀进程最多 1 秒退出，避免极端情况下卡死事件循环。
                    let grace = Instant::now() + Duration::from_secs(1);
                    while Instant::now() < grace {
                        if let Ok(Some(_)) = child.try_wait() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                let _ = child.kill();
                break;
            }
        }
    }
    if let Some(handle) = out_reader {
        let _ = handle.join();
    }
    if let Some(handle) = err_reader {
        let _ = handle.join();
    }
    let stdout = out.lock().map(|guard| guard.text()).unwrap_or_default();
    let stderr = err.lock().map(|guard| guard.text()).unwrap_or_default();
    let truncated = out.lock().map(|guard| guard.truncated).unwrap_or(false)
        || err.lock().map(|guard| guard.truncated).unwrap_or(false);
    Ok(ToolOut {
        stdout,
        stderr,
        code,
        timed_out,
        truncated,
    })
}

/// 有界字节缓冲：超过上限后不再追加，只置截断标记。
struct Bounded {
    data: Vec<u8>,
    cap: usize,
    truncated: bool,
}

impl Bounded {
    fn new(cap: usize) -> Self {
        Self {
            data: Vec::new(),
            cap,
            truncated: false,
        }
    }

    fn extend(&mut self, chunk: &[u8]) {
        let room = self.cap.saturating_sub(self.data.len());
        if chunk.len() > room {
            self.data.extend_from_slice(&chunk[..room]);
            self.truncated = true;
        } else {
            self.data.extend_from_slice(chunk);
        }
    }

    fn text(&self) -> String {
        decode_bytes(&self.data)
    }
}

fn capture(
    mut pipe: impl Read + Send + 'static,
    buf: Arc<Mutex<Bounded>>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if let Ok(mut guard) = buf.lock() {
                        guard.extend(&chunk[..n]);
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    })
}

/// 字节串解码：合法 UTF-8 直接用，否则按 GBK（Windows 上工具输出偶有本地编码）。
fn decode_bytes(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => {
            let (text, _, _) = encoding_rs::GBK.decode(bytes);
            text.into_owned()
        }
    }
}

/// 解析某个 JDK 工具的可执行路径：项目绑定 JDK → `JAVA_HOME` → `PATH`。
pub fn jdk_tool(
    app: &crate::App,
    project: &crate::store::Project,
    tool: &str,
) -> Result<PathBuf, String> {
    let exe = if cfg!(windows) {
        format!("{tool}.exe")
    } else {
        tool.to_owned()
    };
    let mut bound_missing: Option<PathBuf> = None;
    if let Some(home) = app.jdk_home_for(project)
        && !home.as_os_str().is_empty()
    {
        let candidate = home.join("bin").join(&exe);
        if candidate.is_file() {
            return Ok(candidate);
        }
        bound_missing = Some(home);
    }
    if let Some(path) = crate::jvmdiag::env_tool(&exe) {
        return Ok(path);
    }
    match bound_missing {
        Some(home) => Err(format!(
            "绑定的 JDK（{}）缺少 {tool}（可能是 JRE 或精简版 JDK）：请为项目绑定完整 JDK，或把 {tool} 加入 PATH",
            home.display()
        )),
        None => Err(format!(
            "找不到 {tool}：请为项目绑定 JDK（jdk 字段）或在 MCP 进程的 JAVA_HOME / PATH 中提供完整 JDK"
        )),
    }
}

/// 在 `JAVA_HOME/bin` 与 `PATH` 里找工具（不依赖具体项目）。
fn env_tool(exe: &str) -> Option<PathBuf> {
    if let Ok(java_home) = std::env::var("JAVA_HOME")
        && !java_home.trim().is_empty()
    {
        let candidate = Path::new(java_home.trim()).join("bin").join(exe);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Ok(path) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(exe);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// 任意可用 JDK 的某个工具（用于 `jcmd -l` 这类不需要项目绑定的场景）。
pub fn any_jdk_tool(tool: &str) -> Result<PathBuf, String> {
    let exe = if cfg!(windows) {
        format!("{tool}.exe")
    } else {
        tool.to_owned()
    };
    env_tool(&exe).ok_or_else(|| {
        format!("找不到 {tool}：请在 MCP 进程的 JAVA_HOME / PATH 中提供完整 JDK 的 bin 目录")
    })
}

fn tool_text(out: &ToolOut) -> String {
    if out.stdout.trim().is_empty() {
        out.stderr.trim().to_owned()
    } else {
        out.stdout.trim().to_owned()
    }
}

/// 取运行中项目的 pid；未运行给出明确错误。
pub fn running_pid(app: &crate::App, id: &str) -> Result<u32, String> {
    let pid = app
        .slots
        .get(id)
        .and_then(|slot| slot.java.as_ref())
        .map(|java| java.pid)
        .ok_or_else(|| "项目未运行：先 start_project 再诊断".to_owned())?;
    if !crate::procman::pid_alive(pid) {
        return Err(format!(
            "进程已退出（PID {pid}）：重新 start_project 后再诊断"
        ));
    }
    Ok(pid)
}

// ---------------------------------------------------------------------------
// jvm_info
// ---------------------------------------------------------------------------

/// `jstat -gcutil` 的一行数据（按表头取列，缺失列为 `None`）。
#[derive(Debug, Clone, Serialize, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GcUtil {
    pub survivor0: Option<f64>,
    pub survivor1: Option<f64>,
    pub eden: Option<f64>,
    pub old: Option<f64>,
    pub meta: Option<f64>,
    pub perm: Option<f64>,
    pub ygc: Option<f64>,
    pub ygct: Option<f64>,
    pub fgc: Option<f64>,
    pub fgct: Option<f64>,
    pub cgc: Option<f64>,
    pub cgct: Option<f64>,
    pub gct: Option<f64>,
}

/// 解析 `jstat -gcutil <pid>` 输出（表头 + 一行数据），列名按表头对齐（JDK 8 有 `P` 无 `CGC`）。
pub fn parse_gcutil(text: &str) -> Option<GcUtil> {
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let header_line = lines.find(|line| line.split_whitespace().any(|token| token == "YGC"))?;
    let headers: Vec<&str> = header_line.split_whitespace().collect();
    let data_line = lines.find(|line| !line.starts_with('-'))?;
    let values: Vec<&str> = data_line.split_whitespace().collect();
    let mut gc = GcUtil::default();
    for (name, value) in headers.iter().zip(values.iter()) {
        let parsed = if *value == "-" {
            None
        } else {
            value.parse::<f64>().ok()
        };
        match *name {
            "S0" => gc.survivor0 = parsed,
            "S1" => gc.survivor1 = parsed,
            "E" => gc.eden = parsed,
            "O" => gc.old = parsed,
            "M" => gc.meta = parsed,
            "P" => gc.perm = parsed,
            "YGC" => gc.ygc = parsed,
            "YGCT" => gc.ygct = parsed,
            "FGC" => gc.fgc = parsed,
            "FGCT" => gc.fgct = parsed,
            "CGC" => gc.cgc = parsed,
            "CGCT" => gc.cgct = parsed,
            "GCT" => gc.gct = parsed,
            _ => {}
        }
    }
    Some(gc)
}

/// 从 `jcmd <pid> VM.flags` 里取 `MaxHeapSize`（字节）。
pub fn parse_max_heap(flags: &str) -> Option<u64> {
    for token in flags.split_whitespace() {
        for key in ["-XX:MaxHeapSize=", "-XX:MaxHeapSize:"] {
            if let Some(rest) = token.strip_prefix(key)
                && let Ok(bytes) = rest.trim_matches('"').parse::<u64>()
            {
                return Some(bytes);
            }
        }
    }
    None
}

/// `jcmd <pid> VM.version` 里取版本描述行。
pub fn parse_vm_version(text: &str) -> Option<String> {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.ends_with(':'))
        .collect();
    let vm_line = lines.iter().find(|line| line.contains("VM version"));
    let jdk_line = lines.iter().find(|line| line.starts_with("JDK "));
    match (vm_line, jdk_line) {
        (Some(vm), Some(jdk)) => Some(format!("{vm}（{jdk}）")),
        (Some(vm), None) => Some((*vm).to_owned()),
        (None, Some(jdk)) => Some((*jdk).to_owned()),
        (None, None) => lines.first().map(|line| (*line).to_owned()),
    }
}

// ---------------------------------------------------------------------------
// thread_dump
// ---------------------------------------------------------------------------

/// 一个线程的快照。
#[derive(Debug, Clone, Serialize, Default, PartialEq)]
pub struct ThreadInfo {
    pub name: String,
    pub daemon: bool,
    pub state: Option<String>,
    pub stack: Vec<String>,
}

/// 一次线程转储的解析结果。
#[derive(Debug, Clone, Serialize, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ThreadDump {
    pub total: usize,
    pub by_state: BTreeMap<String, usize>,
    pub deadlocked: bool,
    pub deadlock_text: Option<String>,
    pub threads: Vec<ThreadInfo>,
}

/// 解析 `jcmd <pid> Thread.print -l` / `jstack` 输出。
pub fn parse_thread_dump(text: &str) -> ThreadDump {
    let mut dump = ThreadDump::default();
    let lines: Vec<&str> = text.lines().collect();
    // 死锁段落单独截出来，主线程列表解析到它之前为止（避免栈信息被重复计数）。
    let deadlock_at = lines.iter().position(|line| {
        line.starts_with("Found one Java-level deadlock")
            || (line.starts_with("Found ") && line.contains("Java-level deadlock"))
    });
    let main_end = deadlock_at.unwrap_or(lines.len());
    if let Some(start) = deadlock_at {
        dump.deadlocked = true;
        let end = lines[start..]
            .iter()
            .position(|line| line.starts_with("Java stack information"))
            .map(|rel| start + rel)
            .unwrap_or(lines.len());
        let section: Vec<&str> = lines[start..end]
            .iter()
            .map(|line| line.trim_end())
            .collect();
        let text = section.join("\n").trim().to_owned();
        let text: String = text.chars().take(4000).collect();
        dump.deadlock_text = Some(text);
    }

    let mut current: Option<ThreadInfo> = None;
    let mut in_locks = false;
    for raw in &lines[..main_end] {
        let line = raw.trim_end();
        if let Some(info) = header_thread(line) {
            if let Some(done) = current.take() {
                dump.threads.push(done);
            }
            current = Some(info);
            in_locks = false;
            continue;
        }
        let Some(thread) = current.as_mut() else {
            continue;
        };
        let trimmed = line.trim_start();
        if let Some(rest) = line.split("java.lang.Thread.State:").nth(1) {
            thread.state = Some(rest.trim().to_owned());
            continue;
        }
        if trimmed.starts_with("Locked ownable synchronizers") {
            in_locks = true;
            continue;
        }
        if in_locks {
            continue;
        }
        if let Some(frame) = trimmed.strip_prefix("at ") {
            if thread.stack.len() < 64 {
                thread.stack.push(frame.trim().to_owned());
            }
        } else if let Some(extra) = trimmed.strip_prefix("- ") {
            if thread.stack.len() < 64 {
                thread.stack.push(format!("- {extra}").trim().to_owned());
            }
        }
    }
    if let Some(done) = current.take() {
        dump.threads.push(done);
    }

    dump.total = dump.threads.len();
    for thread in &dump.threads {
        let key = thread
            .state
            .as_deref()
            .map(|state| state.split_whitespace().next().unwrap_or(state).to_owned())
            .unwrap_or_else(|| "UNKNOWN".to_owned());
        *dump.by_state.entry(key).or_insert(0) += 1;
    }
    dump
}

/// 线程头 `"name" #12 daemon prio=5 os_prio=0 ...` → ThreadInfo；不是线程头返回 `None`。
fn header_thread(line: &str) -> Option<ThreadInfo> {
    if !line.starts_with('"') {
        return None;
    }
    let rest = &line[1..];
    let end = rest.find('"')?;
    let name = rest[..end].to_owned();
    let tail = &rest[end + 1..];
    // 线程头特征：后面跟着 `#id`（部分工具输出没有编号，但一定有 prio= 或 daemon）。
    let looks_like_header =
        tail.contains("prio=") || tail.contains(" daemon ") || tail.trim_start().starts_with('#');
    if !looks_like_header {
        return None;
    }
    let daemon =
        tail.contains(" daemon ") || tail.contains(" daemon prio=") || tail.starts_with(" daemon");
    Some(ThreadInfo {
        name,
        daemon,
        state: None,
        stack: Vec::new(),
    })
}

// ---------------------------------------------------------------------------
// heap_histo
// ---------------------------------------------------------------------------

/// 类直方图一行。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ClassHisto {
    pub class_name: String,
    pub instances: u64,
    pub bytes: u64,
}

/// 解析 `jcmd <pid> GC.class_histogram` 输出（按行取 `序号: 实例数 字节数 类名`）。
pub fn parse_class_histogram(text: &str) -> Vec<ClassHisto> {
    let mut rows = Vec::new();
    let mut started = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("-----") {
            started = true;
            continue;
        }
        if !started || trimmed.is_empty() || trimmed.starts_with("Total") {
            continue;
        }
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        if tokens.len() < 4 {
            continue;
        }
        let index = tokens[0];
        if !index.ends_with(':') {
            continue;
        }
        let (Ok(instances), Ok(bytes)) = (tokens[1].parse::<u64>(), tokens[2].parse::<u64>())
        else {
            continue;
        };
        // 类名里可能跟 `(module)`，原样保留（多词用单个空格拼回）。
        let class_name = tokens[3..].join(" ");
        if class_name.is_empty() {
            continue;
        }
        rows.push(ClassHisto {
            class_name,
            instances,
            bytes,
        });
    }
    rows.sort_by(|a, b| b.bytes.cmp(&a.bytes));
    rows
}

// ---------------------------------------------------------------------------
// 诊断入口（由 mcp.rs 调用）
// ---------------------------------------------------------------------------

/// 采集 `jvm_info`：堆/GC 利用率（jstat，不停顿）+ VM 版本与参数（jcmd）。
pub fn jvm_info(app: &crate::App, id: &str) -> Result<serde_json::Value, String> {
    let project = app
        .projects
        .iter()
        .find(|p| p.id == id)
        .cloned()
        .ok_or("项目不存在")?;
    let pid = running_pid(app, id)?;
    let jstat = jdk_tool(app, &project, "jstat")?;
    let jcmd = jdk_tool(app, &project, "jcmd")?;

    let pid_text = pid.to_string();
    let gc_out = run_tool(
        &jstat,
        &["-gcutil", &pid_text],
        Duration::from_secs(3),
        64 * 1024,
    )?;
    if gc_out.timed_out {
        return Err("jstat 超时（3s）：目标 JVM 可能已挂起（可用 thread_dump 确认）".into());
    }
    let gc = parse_gcutil(&gc_out.stdout)
        .ok_or_else(|| format!("jstat -gcutil 输出无法解析：{}", tool_text(&gc_out)))?;

    let flags_out = run_tool(
        &jcmd,
        &[&pid_text, "VM.flags"],
        Duration::from_secs(3),
        64 * 1024,
    )?;
    let version_out = run_tool(
        &jcmd,
        &[&pid_text, "VM.version"],
        Duration::from_secs(3),
        64 * 1024,
    )?;

    let flags = tool_text(&flags_out);
    let version = parse_vm_version(&version_out.stdout);
    let uptime = app
        .slots
        .get(id)
        .and_then(|slot| slot.java.as_ref())
        .map(|java| java.uptime());

    Ok(serde_json::json!({
        "project": project.name,
        "pid": pid,
        "uptime": uptime,
        "javaVersion": version,
        "vmFlags": flags,
        "maxHeapBytes": parse_max_heap(&flags),
        "gc": gc,
        "gcNote": "百分比为堆使用率；ygc/fgc 为次数，ygct/fgct/gct 为累计秒数（jstat -gcutil，不触发 GC）"
    }))
}

/// 参数对 `thread_dump` 输出的裁剪：默认只留非 RUNNABLE 线程（+ 死锁），`all=true` 才全给。
pub fn shape_thread_dump(
    dump: &ThreadDump,
    all: bool,
    filter: &str,
    max_threads: usize,
    max_frames: usize,
) -> serde_json::Value {
    let needle = filter.to_lowercase();
    let mut listed: Vec<serde_json::Value> = Vec::new();
    for thread in &dump.threads {
        let state_key = thread
            .state
            .as_deref()
            .map(|state| state.split_whitespace().next().unwrap_or(state))
            .unwrap_or("UNKNOWN");
        let interesting = all
            || state_key == "BLOCKED"
            || (!needle.is_empty() && thread.name.to_lowercase().contains(&needle));
        if !interesting {
            continue;
        }
        if !needle.is_empty() && !thread.name.to_lowercase().contains(&needle) {
            continue;
        }
        if listed.len() >= max_threads {
            break;
        }
        let stack: Vec<&String> = thread.stack.iter().take(max_frames).collect();
        listed.push(serde_json::json!({
            "name": thread.name,
            "daemon": thread.daemon,
            "state": thread.state,
            "stack": stack,
            "stackTruncated": thread.stack.len() > max_frames
        }));
    }
    let omitted = dump.total.saturating_sub(listed.len());
    serde_json::json!({
        "total": dump.total,
        "byState": dump.by_state,
        "deadlocked": dump.deadlocked,
        "deadlock": dump.deadlock_text,
        "threads": listed,
        "omittedThreads": omitted,
        "note": "默认只列 BLOCKED 与名称命中 filter 的线程；要全部线程传 all=true"
    })
}

/// `thread_dump`：抓一次线程转储并裁剪返回。
pub fn thread_dump(
    app: &crate::App,
    id: &str,
    all: bool,
    filter: &str,
    max_threads: usize,
    max_frames: usize,
) -> Result<serde_json::Value, String> {
    let project = app
        .projects
        .iter()
        .find(|p| p.id == id)
        .cloned()
        .ok_or("项目不存在")?;
    let pid = running_pid(app, id)?;
    let jcmd = jdk_tool(app, &project, "jcmd")?;
    let pid_text = pid.to_string();
    let out = run_tool(
        &jcmd,
        &[&pid_text, "Thread.print", "-l"],
        Duration::from_secs(8),
        4 * 1024 * 1024,
    )?;
    if out.timed_out {
        return Err("jcmd Thread.print 超时（8s）：JVM 可能处于长时间 STW 或已失去响应".into());
    }
    let text = if out.stdout.trim().is_empty() {
        out.stderr.clone()
    } else {
        out.stdout.clone()
    };
    if !text.contains("Full thread dump") && !text.contains("\"main\"") {
        // jcmd 失败时（如 attach 被拒）把原始错误带出来。
        let detail: String = text.trim().chars().take(600).collect();
        return Err(format!("抓取线程转储失败：{detail}"));
    }
    let dump = parse_thread_dump(&text);
    let mut shaped = shape_thread_dump(&dump, all, filter, max_threads, max_frames);
    shaped["project"] = serde_json::json!(project.name);
    shaped["pid"] = serde_json::json!(pid);
    Ok(shaped)
}

/// `heap_histo`：类直方图 Top N（会触发一次 Full GC，调用方须先确认）。
pub fn heap_histo(app: &crate::App, id: &str, top: usize) -> Result<serde_json::Value, String> {
    let project = app
        .projects
        .iter()
        .find(|p| p.id == id)
        .cloned()
        .ok_or("项目不存在")?;
    let pid = running_pid(app, id)?;
    let jcmd = jdk_tool(app, &project, "jcmd")?;
    let pid_text = pid.to_string();
    let out = run_tool(
        &jcmd,
        &[&pid_text, "GC.class_histogram"],
        Duration::from_secs(20),
        8 * 1024 * 1024,
    )?;
    if out.timed_out {
        return Err("jcmd GC.class_histogram 超时（20s）".into());
    }
    let rows = parse_class_histogram(&out.stdout);
    if rows.is_empty() {
        let detail: String = tool_text(&out).chars().take(600).collect();
        return Err(format!("类直方图为空或解析失败：{detail}"));
    }
    let total_bytes: u64 = rows.iter().map(|row| row.bytes).sum();
    let total_instances: u64 = rows.iter().map(|row| row.instances).sum();
    let top_rows: Vec<&ClassHisto> = rows.iter().take(top).collect();
    Ok(serde_json::json!({
        "project": project.name,
        "pid": pid,
        "classCount": rows.len(),
        "totalInstances": total_instances,
        "totalBytes": total_bytes,
        "top": top_rows,
        "note": "GC.class_histogram 默认先做一次 Full GC 只统计存活对象"
    }))
}

/// `list_java_processes`：`jcmd -l` 列出本机 JVM，并标注是否由 javamgr 管理。
pub fn list_java_processes(app: &crate::App) -> Result<serde_json::Value, String> {
    let jcmd = any_jdk_tool("jcmd")?;
    let out = run_tool(&jcmd, &["-l"], Duration::from_secs(5), 1024 * 1024)?;
    if out.timed_out {
        return Err("jcmd -l 超时（5s）".into());
    }
    let self_pid = std::process::id();
    let mut processes = Vec::new();
    for line in out.stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((pid_text, label)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        let Ok(pid) = pid_text.trim().parse::<u32>() else {
            continue;
        };
        if pid == self_pid || label.contains("jcmd") || label.contains("JCmd") {
            continue;
        }
        let managed = app
            .slots
            .iter()
            .find_map(|(id, slot)| {
                slot.java
                    .as_ref()
                    .filter(|java| java.pid == pid)
                    .map(|_| id.clone())
            })
            .and_then(|id| {
                app.projects
                    .iter()
                    .find(|p| p.id == id)
                    .map(|p| p.name.clone())
            });
        let ports = crate::procman::listen_ports(pid);
        processes.push(serde_json::json!({
            "pid": pid,
            "label": label.trim(),
            "managed": managed.is_some(),
            "project": managed,
            "ports": ports
        }));
    }
    Ok(serde_json::json!({
        "count": processes.len(),
        "processes": processes,
        "jcmd": jcmd.display().to_string()
    }))
}

/// `diagnose`：一次取齐现场（jvm_info + 线程摘要 + 最近 ERROR 日志），给智能体一键诊断。
pub fn diagnose(app: &crate::App, id: &str) -> Result<serde_json::Value, String> {
    let project = app
        .projects
        .iter()
        .find(|p| p.id == id)
        .cloned()
        .ok_or("项目不存在")?;
    let pid = running_pid(app, id)?;
    let mut bundle = serde_json::Map::new();
    bundle.insert("project".into(), serde_json::json!(project.name));
    bundle.insert("pid".into(), serde_json::json!(pid));
    bundle.insert("state".into(), serde_json::json!(mcp_state(app, id)));

    match jvm_info(app, id) {
        Ok(info) => {
            bundle.insert("info".into(), info);
        }
        Err(err) => {
            bundle.insert("infoError".into(), serde_json::json!(err));
        }
    }

    let jcmd = jdk_tool(app, &project, "jcmd")?;
    let pid_text = pid.to_string();
    match run_tool(
        &jcmd,
        &[&pid_text, "Thread.print", "-l"],
        Duration::from_secs(8),
        4 * 1024 * 1024,
    ) {
        Ok(out) if !out.timed_out => {
            let text = if out.stdout.trim().is_empty() {
                out.stderr.clone()
            } else {
                out.stdout.clone()
            };
            let dump = parse_thread_dump(&text);
            let shaped = shape_thread_dump(&dump, false, "", 10, 15);
            bundle.insert("threads".into(), shaped);
        }
        Ok(out) if out.timed_out => {
            bundle.insert(
                "threadsError".into(),
                serde_json::json!("Thread.print 超时（8s）：JVM 可能卡在 STW"),
            );
        }
        Ok(out) => {
            let detail: String = tool_text(&out).chars().take(400).collect();
            bundle.insert("threadsError".into(), serde_json::json!(detail));
        }
        Err(err) => {
            bundle.insert("threadsError".into(), serde_json::json!(err));
        }
    }

    let errors = app.read_log_lines(id, Some(crate::logbuf::Level::Error), "", 30);
    bundle.insert("recentErrors".into(), serde_json::json!(errors));
    bundle.insert("errorLineCount".into(), serde_json::json!(errors.len()));

    let ports = crate::procman::listen_ports(pid);
    bundle.insert("ports".into(), serde_json::json!(ports));

    Ok(serde_json::Value::Object(bundle))
}

fn mcp_state(app: &crate::App, id: &str) -> String {
    match app.slots.get(id).and_then(|slot| slot.java.as_ref()) {
        Some(java) if java.killed_at.is_some() => "stopping".into(),
        Some(java) if java.confirmed => "running".into(),
        Some(_) => "starting".into(),
        None => {
            if app.slots.get(id).is_some_and(|slot| slot.build.is_some()) {
                "building".into()
            } else if app.slots.get(id).is_some_and(|slot| slot.test.is_some()) {
                "testing".into()
            } else {
                "stopped".into()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_jstat_gcutil_jdk17_and_jdk8() {
        let jdk17 = "S0     S1     E      O      M     CCS    YGC     YGCT     FGC    FGCT     CGC    CGCT       GCT\n  0.00  12.50  45.10  33.20  92.30  88.10      7     0.120     2     0.400     1     0.010     0.530\n";
        let gc = parse_gcutil(jdk17).expect("jdk17");
        assert_eq!(gc.eden, Some(45.1));
        assert_eq!(gc.old, Some(33.2));
        assert_eq!(gc.meta, Some(92.3));
        assert_eq!(gc.ygc, Some(7.0));
        assert_eq!(gc.fgc, Some(2.0));
        assert_eq!(gc.gct, Some(0.53));
        assert_eq!(gc.perm, None);

        let jdk8 = " S0     S1     E      O      P     YGC     YGCT    FGC    FGCT     GCT\n  0.00   0.00  66.67  12.00  95.00      3     0.045     0     0.000     0.045\n";
        let gc = parse_gcutil(jdk8).expect("jdk8");
        assert_eq!(gc.eden, Some(66.67));
        assert_eq!(gc.perm, Some(95.0));
        assert_eq!(gc.fgct, Some(0.0));
        assert!(parse_gcutil("garbage").is_none());
    }

    #[test]
    fn parses_max_heap_and_version() {
        let flags = "-XX:MaxHeapSize=536870912 -XX:+UseG1GC -XX:InitialHeapSize=268435456";
        assert_eq!(parse_max_heap(flags), Some(536870912));
        let version = "12345:\nOpenJDK 64-Bit Server VM version 17.0.12+7\nJDK 17.0.12\n";
        assert_eq!(
            parse_vm_version(version).unwrap(),
            "OpenJDK 64-Bit Server VM version 17.0.12+7（JDK 17.0.12）"
        );
    }

    #[test]
    fn parses_thread_dump_with_deadlock() {
        let text = r#"2026-01-01 10:00:00
Full thread dump OpenJDK 64-Bit Server VM (17.0.12+7 mixed mode):

"main" #1 prio=5 os_prio=0 cpu=10.00ms elapsed=1.00s tid=0x1 nid=0x1 waiting on condition  [0x0]
   java.lang.Thread.State: WAITING (parking)
	at jdk.internal.misc.Unsafe.park(Native Method)
	- parking to wait for  <0x1> (a java.util.concurrent.CountDownLatch)
	at java.util.concurrent.CountDownLatch.await(CountDownLatch.java:230)
	at com.demo.App.main(App.java:12)

"worker-1" #12 daemon prio=5 os_prio=0 cpu=5.00ms elapsed=1.00s tid=0x2 nid=0x2 runnable  [0x0]
   java.lang.Thread.State: RUNNABLE
	at java.net.SocketInputStream.socketRead0(Native Method)
	at com.demo.Worker.run(Worker.java:30)
	at java.lang.Thread.run(Thread.java:840)

"pool-1" #13 prio=5 os_prio=0 cpu=1.00ms elapsed=1.00s tid=0x3 nid=0x3 waiting for monitor entry  [0x0]
   java.lang.Thread.State: BLOCKED (on object monitor)
	at com.demo.Service.lock(Service.java:50)
	- waiting to lock <0x9> (a java.lang.Object)
	at com.demo.App.main(App.java:15)

JNI global refs: 21, weak refs: 0

Found one Java-level deadlock:
=============================
"Thread-1":
  waiting to lock monitor 0x10 (object 0x9, a java.lang.Object),
  which is held by "Thread-2"
"Thread-2":
  waiting to lock monitor 0x11 (object 0xa, a java.lang.Object),
  which is held by "Thread-1"

Java stack information for the threads listed above:
===================================================
"Thread-1":
	at com.demo.A.foo(A.java:1)
"#;
        let dump = parse_thread_dump(text);
        assert_eq!(dump.total, 3);
        assert!(dump.deadlocked);
        assert!(
            dump.deadlock_text
                .as_ref()
                .unwrap()
                .contains("held by \"Thread-2\"")
        );
        assert!(
            !dump
                .deadlock_text
                .as_ref()
                .unwrap()
                .contains("Java stack information")
        );
        assert_eq!(dump.by_state.get("WAITING"), Some(&1));
        assert_eq!(dump.by_state.get("RUNNABLE"), Some(&1));
        assert_eq!(dump.by_state.get("BLOCKED"), Some(&1));
        let worker = dump.threads.iter().find(|t| t.name == "worker-1").unwrap();
        assert!(worker.daemon);
        assert_eq!(worker.stack.len(), 3);
        let main = dump.threads.iter().find(|t| t.name == "main").unwrap();
        assert!(
            main.stack
                .iter()
                .any(|frame| frame.starts_with("- parking to wait"))
        );
    }

    #[test]
    fn shapes_thread_dump_filters_blocked_by_default() {
        let mut dump = ThreadDump::default();
        dump.threads.push(ThreadInfo {
            name: "pool-1".into(),
            daemon: false,
            state: Some("BLOCKED (on object monitor)".into()),
            stack: vec!["a".into(), "b".into(), "c".into(), "d".into()],
        });
        dump.threads.push(ThreadInfo {
            name: "http-nio-8080-1".into(),
            daemon: true,
            state: Some("RUNNABLE".into()),
            stack: vec!["x".into()],
        });
        dump.total = 2;
        dump.by_state.insert("BLOCKED".into(), 1);
        dump.by_state.insert("RUNNABLE".into(), 1);

        let shaped = shape_thread_dump(&dump, false, "", 10, 2);
        assert_eq!(shaped["threads"].as_array().unwrap().len(), 1);
        assert_eq!(shaped["threads"][0]["name"], "pool-1");
        assert_eq!(shaped["threads"][0]["stack"].as_array().unwrap().len(), 2);
        assert_eq!(shaped["threads"][0]["stackTruncated"], true);

        let all = shape_thread_dump(&dump, true, "", 10, 10);
        assert_eq!(all["threads"].as_array().unwrap().len(), 2);

        let named = shape_thread_dump(&dump, false, "http", 10, 10);
        assert_eq!(named["threads"].as_array().unwrap().len(), 1);
        assert_eq!(named["threads"][0]["name"], "http-nio-8080-1");
    }

    #[test]
    fn parses_class_histogram_sorted_by_bytes() {
        let text = " num     #instances         #bytes  class name (module)\n-------------------------------------------------------\n   1:         10000         900000  [B (java.base@17.0.12)\n   2:         50000        1200000  java.lang.String (java.base@17.0.12)\n   3:           300          40000  com.demo.Foo\nTotal         60300        2140000\n";
        let rows = parse_class_histogram(text);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].class_name, "java.lang.String (java.base@17.0.12)");
        assert_eq!(rows[0].bytes, 1_200_000);
        assert_eq!(rows[2].instances, 300);
    }
}
