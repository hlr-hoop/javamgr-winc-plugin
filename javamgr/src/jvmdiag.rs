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
    parse_gcutil_lines(text).into_iter().next()
}

/// 解析 `jstat -gcutil` 的全部数据行（多次采样时每个采样点一行）。
pub fn parse_gcutil_lines(text: &str) -> Vec<GcUtil> {
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let Some(header_line) = lines.find(|line| line.split_whitespace().any(|token| token == "YGC"))
    else {
        return Vec::new();
    };
    let headers: Vec<&str> = header_line.split_whitespace().collect();
    lines
        .filter(|line| !line.starts_with('-'))
        .filter_map(|data_line| {
            let values: Vec<&str> = data_line.split_whitespace().collect();
            parse_gcutil_row(&headers, &values)
        })
        .collect()
}

/// 按表头把一行 `jstat -gcutil` 数据解析成 `GcUtil`。
fn parse_gcutil_row(headers: &[&str], values: &[&str]) -> Option<GcUtil> {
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

/// 多次采样之间的增量统计：老年代使用率增长（百分点）、GC 次数与累计耗时增量。
fn compute_gc_delta(rows: &[GcUtil], interval_ms: usize) -> serde_json::Value {
    let diff = |a: Option<f64>, b: Option<f64>| -> Option<f64> {
        a.zip(b).map(|(first, last)| (last - first) * 100.0).map(|v| v.round() / 100.0)
    };
    let first = &rows[0];
    let last = &rows[rows.len() - 1];
    serde_json::json!({
        "oldGrowthPercent": diff(first.old, last.old),
        "ygcIncrease": diff(first.ygc, last.ygc),
        "ygctIncreaseSeconds": diff(first.ygct, last.ygct),
        "fgcIncrease": diff(first.fgc, last.fgc),
        "fgctIncreaseSeconds": diff(first.fgct, last.fgct),
        "gctIncreaseSeconds": diff(first.gct, last.gct),
        "sampleCount": rows.len(),
        "elapsedMs": (rows.len() as u64 - 1) * interval_ms as u64,
        "note": "oldGrowthPercent 为老年代使用率增长百分点；持续增长且 fgcIncrease=0 时有内存泄漏倾向"
    })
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
/// `samples > 1` 时执行 `jstat -gcutil <pid> <intervalMs> <samples>` 连续采样，
/// 额外返回 `gcSamples`（每个采样点一行）与 `gcDelta`（老年代增长、GC 次数/耗时增量）。
pub fn jvm_info(
    app: &crate::App,
    id: &str,
    samples: usize,
    interval_ms: usize,
) -> Result<serde_json::Value, String> {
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
    let (gc, gc_samples, gc_delta) = if samples > 1 {
        let total_ms = samples as u64 * interval_ms as u64;
        let interval = interval_ms.to_string();
        let count = samples.to_string();
        let gc_out = run_tool(
            &jstat,
            &["-gcutil", &pid_text, &interval, &count],
            Duration::from_millis(total_ms + 5_000),
            256 * 1024,
        )?;
        if gc_out.timed_out {
            return Err(format!(
                "jstat 采样超时（{total_ms}ms + 5s）：目标 JVM 可能已挂起（可用 thread_dump 确认）"
            ));
        }
        let rows = parse_gcutil_lines(&gc_out.stdout);
        if rows.len() < samples {
            return Err(format!(
                "jstat 采样输出不足（期望 {samples} 行，得到 {}）：{}",
                rows.len(),
                tool_text(&gc_out)
            ));
        }
        let delta = compute_gc_delta(&rows, interval_ms);
        let gc = rows[samples - 1].clone();
        (gc, Some(rows), Some(delta))
    } else {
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
        (gc, None, None)
    };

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

    let mut info = serde_json::json!({
        "project": project.name,
        "pid": pid,
        "uptime": uptime,
        "javaVersion": version,
        "vmFlags": flags,
        "maxHeapBytes": parse_max_heap(&flags),
        "gc": gc,
        "gcNote": "百分比为堆使用率；ygc/fgc 为次数，ygct/fgct/gct 为累计秒数（jstat -gcutil，不触发 GC）"
    });
    if let Some(rows) = gc_samples {
        info["samples"] = serde_json::json!(samples);
        info["intervalMs"] = serde_json::json!(interval_ms);
        info["gcSamples"] = serde_json::json!(rows);
        info["gcDelta"] = serde_json::json!(gc_delta);
    }
    Ok(info)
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

/// 抓一次 `jcmd <pid> Thread.print -l` 并解析（失败时带出 attach 错误）。
fn capture_thread_dump(jcmd: &Path, pid: u32) -> Result<ThreadDump, String> {
    let pid_text = pid.to_string();
    let out = run_tool(
        jcmd,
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
    Ok(parse_thread_dump(&text))
}

/// 分片睡眠并泵事件：多次采样之间的等待不阻塞事件循环（面板日志 / 进程事件照常处理）。
fn sleep_with_pump(app: &mut crate::App, total_ms: u64) {
    let deadline = Instant::now() + Duration::from_millis(total_ms);
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(50)));
        app.pump_events();
    }
}

/// `thread_dump`：抓线程转储并裁剪返回；`samples > 1` 时按 `interval_ms` 间隔多次采样，
/// 返回跨采样重复出现的同栈线程（RUNNABLE → 疑似忙等/自旋/死循环，BLOCKED → 锁竞争）。
#[allow(clippy::too_many_arguments)]
pub fn thread_dump(
    app: &mut crate::App,
    id: &str,
    all: bool,
    filter: &str,
    max_threads: usize,
    max_frames: usize,
    samples: usize,
    interval_ms: usize,
) -> Result<serde_json::Value, String> {
    let project = app
        .projects
        .iter()
        .find(|p| p.id == id)
        .cloned()
        .ok_or("项目不存在")?;
    let pid = running_pid(app, id)?;
    let jcmd = jdk_tool(app, &project, "jcmd")?;
    let mut dumps: Vec<ThreadDump> = Vec::new();
    for index in 0..samples {
        dumps.push(capture_thread_dump(&jcmd, pid)?);
        if index + 1 < samples {
            sleep_with_pump(app, interval_ms as u64);
        }
    }
    let dump = dumps.last().expect("至少完成一次采样").clone();
    let mut shaped = shape_thread_dump(&dump, all, filter, max_threads, max_frames);
    shaped["project"] = serde_json::json!(project.name);
    shaped["pid"] = serde_json::json!(pid);
    shaped["samples"] = serde_json::json!(samples);
    if samples > 1 {
        shaped["intervalMs"] = serde_json::json!(interval_ms);
        shaped["recurring"] = analyze_recurring(&dumps);
    }
    Ok(shaped)
}

/// 跨采样热点线程：以（线程名 + 归一化栈，栈去行号与括号内信息）为 key 统计出现次数。
/// 连续多次采样仍停在同一位置的 RUNNABLE 线程是忙等 / 自旋 / 死循环的典型特征；
/// BLOCKED 则是锁竞争。返回按 RUNNABLE 优先、出现次数降序的前 20 条。
pub fn analyze_recurring(dumps: &[ThreadDump]) -> serde_json::Value {
    use std::collections::{BTreeMap, HashSet};

    struct Recur {
        name: String,
        count: usize,
        last_state: Option<String>,
        frames: Vec<String>,
    }

    let mut seen: BTreeMap<String, Recur> = BTreeMap::new();
    for dump in dumps {
        let mut keys_this_dump: HashSet<String> = HashSet::new();
        for thread in &dump.threads {
            let normalized: Vec<String> = thread
                .stack
                .iter()
                .take(10)
                .map(|frame| frame.split('(').next().unwrap_or(frame).to_owned())
                .collect();
            let key = format!("{}\u{1}{}", thread.name, normalized.join("\u{1}"));
            // 同一次采样内同 key 只计一次。
            if !keys_this_dump.insert(key.clone()) {
                continue;
            }
            let entry = seen.entry(key).or_insert_with(|| Recur {
                name: thread.name.clone(),
                count: 0,
                last_state: None,
                frames: normalized.iter().take(5).cloned().collect(),
            });
            entry.count += 1;
            entry.last_state = thread.state.clone();
        }
    }
    let mut rows: Vec<serde_json::Value> = seen
        .into_values()
        .filter(|recurring| recurring.count >= 2)
        .map(|recurring| {
            serde_json::json!({
                "name": recurring.name,
                "samplesSeen": recurring.count,
                "state": recurring.last_state,
                "frames": recurring.frames,
            })
        })
        .collect();
    rows.sort_by(|a, b| {
        let runnable = |v: &serde_json::Value| v["state"].as_str().unwrap_or("").starts_with("RUNNABLE");
        runnable(b).cmp(&runnable(a)).then_with(|| {
            b["samplesSeen"].as_u64().unwrap_or(0).cmp(&a["samplesSeen"].as_u64().unwrap_or(0))
        })
    });
    rows.truncate(20);
    serde_json::json!({
        "count": rows.len(),
        "note": "跨采样停在同一栈位置的线程：RUNNABLE → 疑似忙等/自旋/死循环；BLOCKED → 锁竞争。栈已去掉行号，frames 为方法序列前 5 帧",
        "threads": rows,
    })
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

// ---------------------------------------------------------------------------
// JFR（Java Flight Recorder）
// ---------------------------------------------------------------------------

/// 数据目录下存放 JFR 录制文件的子目录。
const JFR_DIR: &str = "jfr";
/// JFR 录制会话名（同一 JVM 重复 start 会因重名失败，需先 stop）。
const JFR_SESSION: &str = "javamgr";

/// 数据目录下的 JFR 目录（不存在则创建）。
fn jfr_dir(app: &crate::App) -> Result<std::path::PathBuf, String> {
    let dir = app.data_base().join(JFR_DIR);
    std::fs::create_dir_all(&dir).map_err(|err| format!("无法创建 JFR 目录：{err}"))?;
    Ok(dir)
}

/// `jcmd` 输出是否表示目标 JDK 不支持内建 JFR（JDK 11+ / OpenJDK 8u262+ 才有）。
fn jfr_unsupported(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("unknown diagnostic command")
        || lower.contains("unrecognized diagnostic command")
}

/// `jcmd` 输出是否为 JFR 命令失败（区别于成功的启动/停止确认文本）。
fn jfr_failed(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("exception")
        || lower.contains("error")
        || lower.contains("could not")
        || lower.contains("unable to")
        || lower.contains("no recordings")
}

/// `jfr`：控制目标 JVM 的内建 JFR 录制。录制文件固定写到插件数据目录 `jfr/` 下。
/// `start`（settings=default|profile，可选 durationMs 到时自动停止）；
/// `dump`（录制中导出快照，录制继续）；`stop`（停止并导出）；
/// `status`（查看录制状态）；`summary`（用 JDK 的 `jfr` 工具输出事件摘要，需 JDK 11+）。
pub fn jfr(
    app: &crate::App,
    id: &str,
    action: &str,
    settings: &str,
    duration_ms: Option<u64>,
    path: Option<&str>,
) -> Result<serde_json::Value, String> {
    let project = app
        .projects
        .iter()
        .find(|p| p.id == id)
        .cloned()
        .ok_or("项目不存在")?;
    let dir = jfr_dir(app)?;
    let stamp = crate::runs::now_ms();
    let named = |kind: &str| dir.join(format!("{}-{kind}-{stamp}.jfr", project.id));

    let run_jcmd = |app: &crate::App, project: &crate::store::Project, cmd: &[&str]| {
        let jcmd = jdk_tool(app, project, "jcmd")?;
        let out = run_tool(&jcmd, cmd, Duration::from_secs(15), 256 * 1024)?;
        if out.timed_out {
            return Err("jcmd JFR 命令超时（15s）".into());
        }
        let text = tool_text(&out);
        if jfr_unsupported(&text) {
            return Err(format!(
                "目标 JDK 不支持内建 JFR（需 JDK 11+ 或 OpenJDK 8u262+）：{text}"
            ));
        }
        Ok(text)
    };
    let pid_text_of = |app: &crate::App, id: &str| -> Result<u32, String> {
        running_pid(app, id)
    };

    match action {
        "start" => {
            if !matches!(settings, "default" | "profile") {
                return Err("settings 仅支持 default（低开销）或 profile（事件更全，开销略高）".into());
            }
            if let Some(ms) = duration_ms
                && !(1000..=3_600_000).contains(&ms)
            {
                return Err("durationMs 范围 1000-3600000（1 秒到 1 小时）".into());
            }
            let pid = pid_text_of(app, id)?;
            let file = named("start");
            let filename = file.display().to_string();
            let mut args = vec![
                pid.to_string(),
                "JFR.start".to_owned(),
                format!("name={JFR_SESSION}"),
                format!("settings={settings}"),
                format!("filename={filename}"),
            ];
            if let Some(ms) = duration_ms {
                args.push(format!("duration={}s", (ms / 1000).max(1)));
            }
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            let text = run_jcmd(app, &project, &refs)?;
            if jfr_failed(&text) {
                let detail: String = text.chars().take(600).collect();
                return Err(format!(
                    "JFR.start 失败（若已有同名录制先 stop）：{detail}"
                ));
            }
            Ok(serde_json::json!({
                "project": project.name,
                "action": "start",
                "started": true,
                "settings": settings,
                "durationMs": duration_ms,
                "file": filename,
                "output": text,
                "note": "带 durationMs 时到时自动停止并写文件；否则持续录制，用 stop 结束并导出"
            }))
        }
        "dump" => {
            let pid = pid_text_of(app, id)?;
            let file = named("dump");
            let filename = file.display().to_string();
            let dump_file = format!("filename={filename}");
            let name_arg = format!("name={JFR_SESSION}");
            let text = run_jcmd(app, &project, &[&pid.to_string(), "JFR.dump", &name_arg, &dump_file])?;
            if jfr_failed(&text) {
                let detail: String = text.chars().take(600).collect();
                return Err(format!("JFR.dump 失败（确认先 start）：{detail}"));
            }
            let size = std::fs::metadata(&file).ok().map(|meta| meta.len());
            Ok(serde_json::json!({
                "project": project.name,
                "action": "dump",
                "file": filename,
                "sizeBytes": size,
                "output": text
            }))
        }
        "stop" => {
            let pid = pid_text_of(app, id)?;
            let name_arg = format!("name={JFR_SESSION}");
            let text = run_jcmd(app, &project, &[&pid.to_string(), "JFR.stop", &name_arg])?;
            if text.to_lowercase().contains("no recording") {
                return Err(format!("没有进行中的 JFR 录制（先 start）：{text}"));
            }
            if jfr_failed(&text) {
                let detail: String = text.chars().take(600).collect();
                return Err(format!("JFR.stop 失败（确认先 start）：{detail}"));
            }
            // stop 输出通常含 `written to: <路径>` / `dumped to: <路径>`。
            let file = text.lines().rev().find_map(|line| {
                line.split_once("written to:")
                    .or_else(|| line.split_once("dumped to:"))
                    .map(|(_, after)| after.trim().trim_end_matches('.').to_owned())
            });
            let size = file
                .as_deref()
                .and_then(|f| std::fs::metadata(f).ok())
                .map(|meta| meta.len());
            Ok(serde_json::json!({
                "project": project.name,
                "action": "stop",
                "stopped": true,
                "file": file,
                "sizeBytes": size,
                "output": text
            }))
        }
        "status" => {
            let pid = pid_text_of(app, id)?;
            let name_arg = format!("name={JFR_SESSION}");
            let text = run_jcmd(app, &project, &[&pid.to_string(), "JFR.check", &name_arg])?;
            Ok(serde_json::json!({
                "project": project.name,
                "action": "status",
                "output": text
            }))
        }
        "summary" => {
            let file = match path {
                Some(name) => {
                    let name = name.trim();
                    if name.is_empty()
                        || name.contains('/')
                        || name.contains('\\')
                        || name.contains("..")
                    {
                        return Err("path 只能是 jfr 目录下的文件名（不允许路径分隔符）".into());
                    }
                    let candidate = dir.join(name);
                    if !candidate.is_file() {
                        return Err(format!("文件不存在：{}", candidate.display()));
                    }
                    candidate
                }
                None => {
                    let prefix = format!("{}-", project.id);
                    let mut best: Option<(std::time::SystemTime, std::path::PathBuf)> = None;
                    let entries = std::fs::read_dir(&dir)
                        .map_err(|err| format!("无法读取 JFR 目录：{err}"))?;
                    for entry in entries.flatten() {
                        let candidate = entry.path();
                        if candidate.extension().and_then(|e| e.to_str()) != Some("jfr") {
                            continue;
                        }
                        let Some(name) = candidate.file_name().and_then(|n| n.to_str()) else {
                            continue;
                        };
                        if !name.starts_with(&prefix) {
                            continue;
                        }
                        let Ok(mtime) = entry.metadata().and_then(|meta| meta.modified()) else {
                            continue;
                        };
                        if best.as_ref().is_none_or(|(time, _)| mtime > *time) {
                            best = Some((mtime, candidate));
                        }
                    }
                    best.map(|(_, candidate)| candidate)
                        .ok_or_else(|| "jfr 目录下没有该项目的录制文件（先 start）".to_owned())?
                }
            };
            let jfr_bin = any_jdk_tool("jfr")?;
            let filename = file.display().to_string();
            let out = run_tool(&jfr_bin, &["summary", &filename], Duration::from_secs(15), 1024 * 1024)?;
            if out.timed_out {
                return Err("jfr summary 超时（15s）".into());
            }
            let text = tool_text(&out);
            if text.is_empty() {
                return Err(
                    "jfr summary 无输出：JDK 11+ 才有 jfr 命令行工具；低版本请直接下载 .jfr 文件用 JMC 分析"
                        .into(),
                );
            }
            let size = std::fs::metadata(&file).ok().map(|meta| meta.len());
            Ok(serde_json::json!({
                "project": project.name,
                "action": "summary",
                "file": filename,
                "sizeBytes": size,
                "summary": text
            }))
        }
        _ => Err(format!(
            "未知 action：{action}（支持 start / dump / stop / status / summary）"
        )),
    }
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

    match jvm_info(app, id, 1, 1000) {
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
    fn parses_gcutil_lines_for_sampling() {
        let text = "S0     S1     E      O      M     CCS    YGC     YGCT     FGC    FGCT     CGC    CGCT       GCT\n  0.00  12.50  45.10  33.20  92.30  88.10      7     0.120     2     0.400     1     0.010     0.530\n  0.00  12.50  61.00  40.50  92.30  88.10      9     0.160     2     0.400     1     0.010     0.570\n";
        let rows = parse_gcutil_lines(text);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].old, Some(33.2));
        assert_eq!(rows[1].old, Some(40.5));
        assert_eq!(rows[1].ygc, Some(9.0));
        assert!(parse_gcutil_lines("no header here").is_empty());
    }

    #[test]
    fn computes_gc_delta_across_samples() {
        let rows = parse_gcutil_lines(
            "S0 S1 E O M CCS YGC YGCT FGC FGCT CGC CGCT GCT\n 0 0 45.1 33.2 92.3 88.1 7 0.120 2 0.400 1 0.010 0.530\n 0 0 61.0 40.5 92.3 88.1 9 0.160 2 0.400 1 0.010 0.570\n",
        );
        let delta = compute_gc_delta(&rows, 500);
        assert_eq!(delta["oldGrowthPercent"], serde_json::json!(7.3));
        assert_eq!(delta["ygcIncrease"], serde_json::json!(2.0));
        assert_eq!(delta["fgcIncrease"], serde_json::json!(0.0));
        assert_eq!(delta["gctIncreaseSeconds"], serde_json::json!(0.04));
        assert_eq!(delta["sampleCount"], serde_json::json!(2));
        assert_eq!(delta["elapsedMs"], serde_json::json!(500));
    }

    #[test]
    fn recurring_threads_detected_across_samples() {
        let thread = |name: &str, state: &str, frames: &[&str]| ThreadInfo {
            name: name.to_owned(),
            daemon: false,
            state: Some(state.to_owned()),
            stack: frames.iter().map(|f| format!("{f}(Foo.java:1)")).collect(),
        };
        let spin_frames = ["a.b.C.run", "a.b.D.loop"];
        let dump = |other_stack: &[&str]| ThreadDump {
            threads: vec![
                thread("spin", "RUNNABLE", &spin_frames),
                thread("other", "WAITING", other_stack),
            ],
            ..Default::default()
        };
        let dumps = vec![
            dump(&["x.Y.wait"]),
            dump(&["x.Y.wait2"]),
            dump(&["x.Y.wait3"]),
        ];
        let out = analyze_recurring(&dumps);
        let threads = out["threads"].as_array().expect("threads array");
        assert_eq!(threads.len(), 1, "只有跨采样同栈的 spin 线程入选：{out}");
        assert_eq!(threads[0]["name"], "spin");
        assert_eq!(threads[0]["samplesSeen"], 3);
        assert_eq!(threads[0]["state"], "RUNNABLE");
        assert_eq!(threads[0]["frames"][0], "a.b.C.run");
        // 单次采样不产生 recurring。
        let out = analyze_recurring(&dumps[..1].to_vec());
        assert_eq!(out["count"], serde_json::json!(0));
    }

    #[test]
    fn jfr_unsupported_detector() {
        assert!(jfr_unsupported("Unknown diagnostic command"));
        assert!(!jfr_unsupported("Recording 1 started"));
        assert!(jfr_failed("java.lang.IllegalStateException"));
        assert!(!jfr_failed("Recording 1 started"));
    }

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
