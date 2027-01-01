//! 项目面板页面的节点树构造。节点类型与字段见 Winc 插件协议：
//! heading / text(spans) / separator / box(direction row, style card, maxHeight, anchor) / button /
//! input / select / checkbox / tabs / code / table，文本与标识上限由 Winc 校验。

use std::collections::HashSet;

use serde_json::{Value, json};

use crate::db::{Database, DbForm, QueryOutcome, ScriptResult, is_es_kind, is_redis_kind};
use crate::logbuf::Level;
use crate::store::Project;
use crate::App;

/// 页面主 Tab 下标：Java 管理 / 数据库配置 / MCP 审计。
pub const TAB_JAVA: usize = 0;
pub const TAB_DB: usize = 1;
pub const TAB_AUDIT: usize = 2;

/// 普通日志外框固定高度（逻辑像素）与框内固定折行线数。
/// 外框比原先的 260px 加高（同时更靠下展开）；线数取 26 使内容总高（26×17+52=494）始终超过 420，
/// 保证外框高度恒定钳制在 420px，不随日志条数或窗口宽度变化。
pub const LOG_BOX_HEIGHT: u32 = 420;
pub const LOG_FIXED_LINES: usize = 26;
/// 放大（模态）日志外框：宿主尚未告知页面尺寸时的固定高度与框内固定折行线数。
pub const LOG_MODAL_HEIGHT: u32 = 540;
pub const LOG_MODAL_LINES: usize = 38;
/// 模态日志视图除日志框外的近似占位高度（逻辑像素，按正文 14 号字估算）：
/// 卡片上下内边距 24 + 标题/说明/两行控件/日志头 128 + 间距 40。
const LOG_MODAL_CHROME: f32 = 192.0;
/// 模态日志框内边距（卡片 12×2）与代码块上下留白（2×14）。
const LOG_MODAL_INSET: f32 = 52.0;
/// 代码块一行的高度（14 号字下 round(14 × 0.85 × 1.45) = 17）。
const LOG_CODE_LINE: f32 = 17.0;
/// 模态视图按屏幕高度换算出的框内行数范围。
pub const LOG_MODAL_MIN_LINES: usize = 10;
/// 单个日志文本节点允许承载的最大字符数。宿主对 text 节点有 100_000 字符上限，
/// 超限的节点在整页渲染时会被丢弃、在 `winc/update` 时会被拒绝（日志表现为截断或停止刷新），
/// 因此按行把日志切成多块、每块挂一个文本节点，块大小留在上限内并留出余量。
pub const LOG_CHUNK_CHARS: usize = 48_000;
pub const LOG_MODAL_MAX_LINES: usize = 400;
/// 视图未知页面宽度时的折行列数（保守值，避免超出可视宽度被截断）。
pub const LOG_MODAL_COLS: usize = 80;
/// 普通日志框未知页面宽度时的折行列数。
pub const LOG_NORMAL_COLS: usize = 72;
/// 按页面宽度换算出的每行折行列数范围（只设物理下限，不设偏低的硬上限；
/// 实际可容纳列数由实测的字符宽度与两侧固定留白换算，见 `LOG_CODE_CHAR`）。
const LOG_MIN_COLS: usize = 20;
const LOG_MAX_COLS: usize = 1000;
/// 等宽字符宽度（逻辑像素）。按 macOS 截图实测标定：页面宽 1142 时 96 列文本占约 844 物理像素，
/// 截图缩放 1.2698 → 每列约 6.92 逻辑像素（字体 14 号下代码字号 mono）。
const LOG_CODE_CHAR: f32 = 6.93;
/// 模态视图左右两侧被页面留白、卡片内边距、日志框内边距与滚动条占去的总宽度（逻辑像素）。
/// 实测页面宽 1142 时日志框内可容纳约 159 列，取 157 列留 2 列余量。
const LOG_MODAL_HCHROME: f32 = 50.0;
/// 普通视图：页面左右留白（不含卡片列间距）。
const LOG_NORMAL_PAGE_PAD: f32 = 24.0;
/// 普通视图：每张卡片内被卡片内边距、日志框内边距与滚动条占去的宽度。
const LOG_NORMAL_CARD_CHROME: f32 = 54.0;
/// 项目卡片列间距（与行容器 `gap` 一致），随页面宽度自适应列数。
pub const CARD_GAP: usize = 12;
/// 项目卡片每列的最小可用宽度：页面越宽自动排更多列，避免固定两列在大屏上浪费宽度。
const CARD_MIN_WIDTH: f32 = 460.0;
/// 卡片自适应列数上限：列太多会让每张卡片底部的操作按钮行被挤压。
pub const CARD_MAX_COLS: usize = 3;

/// 项目卡片自适应列数：按宿主上报的页面内容区宽度换算，每列至少约 `CARD_MIN_WIDTH`；
/// 宽度未知时按 2 列（默认面板宽度），列数限制在 1–3 列。
/// 1142 宽（实测面板）→ 2 列，约 956 宽以下 → 1 列，约 1650 宽以上 → 3 列。
pub fn card_cols(page_width: Option<f32>) -> usize {
    let Some(width) = page_width.filter(|w| *w > 0.0) else {
        return 2;
    };
    let gap = CARD_GAP as f32;
    (((width - LOG_NORMAL_PAGE_PAD + gap) / (CARD_MIN_WIDTH + gap)).floor() as usize)
        .clamp(1, CARD_MAX_COLS)
}

/// 模态日志视图在已知页面宽度时，每行可显示的等宽列数（含行首 2 列标记前缀 `▶ `）。
/// 页面宽度未知时退回 `LOG_MODAL_COLS`。
pub fn modal_cols(page_width: Option<f32>) -> usize {
    let Some(width) = page_width.filter(|w| *w > 0.0) else {
        return LOG_MODAL_COLS;
    };
    (((width - LOG_MODAL_HCHROME) / LOG_CODE_CHAR).floor() as usize)
        .clamp(LOG_MIN_COLS, LOG_MAX_COLS)
}

/// 普通日志视图在已知页面宽度时，每行可显示的等宽列数（不含搜索命中标记 `▶ `）：
/// 按 `card_cols` 换算出的每行列数平分可用宽度（页面左右留白 + 列间距）。宽度未知时退回 `LOG_NORMAL_COLS`。
pub fn normal_cols(page_width: Option<f32>) -> usize {
    let Some(width) = page_width.filter(|w| *w > 0.0) else {
        return LOG_NORMAL_COLS;
    };
    let cols = card_cols(Some(width));
    let gap = CARD_GAP as f32 * (cols - 1) as f32;
    let card_width = (width - LOG_NORMAL_PAGE_PAD - gap) / cols as f32 - LOG_NORMAL_CARD_CHROME;
    ((card_width / LOG_CODE_CHAR).floor() as usize).clamp(LOG_MIN_COLS, LOG_MAX_COLS)
}
/// 模态日志视图在已知页面高度时撑满屏幕：按页面高度换算框内行数。
/// 未知页面高度时退回固定行数 `LOG_MODAL_LINES`。
pub fn modal_lines(page_height: Option<f32>) -> usize {
    let Some(height) = page_height.filter(|h| *h > 0.0) else {
        return LOG_MODAL_LINES;
    };
    let room = height - LOG_MODAL_CHROME - LOG_MODAL_INSET;
    ((room / LOG_CODE_LINE).floor() as usize).clamp(LOG_MODAL_MIN_LINES, LOG_MODAL_MAX_LINES)
}

/// 项目状态（面板圆点与按钮组据此变化）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JavaPhase {
    /// 正常运行（宽限期已过或已产出首行日志）。
    Running,
    /// 已启动、尚未确认（宽限期内且无输出）。
    Starting,
    /// 正在终止（已发出杀树信号）。
    Stopping,
    /// Maven 构建进行中。
    Building,
    /// Maven 测试进行中。
    Testing,
    /// 上一次运行异常退出。
    Failed(i32),
    /// 已停止。
    Stopped,
}

/// 状态圆点的字符与颜色。
fn dot(phase: JavaPhase) -> (&'static str, &'static str) {
    match phase {
        JavaPhase::Running => ("●", "ansi:green"),
        JavaPhase::Starting | JavaPhase::Stopping | JavaPhase::Building | JavaPhase::Testing => {
            ("◐", "ansi:yellow")
        }
        JavaPhase::Failed(_) => ("✗", "ansi:red"),
        JavaPhase::Stopped => ("○", "ansi:white"),
    }
}

/// 状态行的文字：`运行中 · PID 123 · 3m20s` 等。
fn phase_text(app: &App, project: &Project, phase: JavaPhase) -> String {
    match phase {
        JavaPhase::Running => {
            let Some(slot) = app.slots.get(&project.id) else {
                return "运行中".into();
            };
            match (&slot.java, &slot.test) {
                (Some(java), Some(_)) => {
                    format!("运行中 · PID {} · {} · 测试中", java.pid, java.uptime())
                }
                (Some(java), None) => {
                    format!("运行中 · PID {} · {}", java.pid, java.uptime())
                }
                _ => "运行中".into(),
            }
        }
        JavaPhase::Starting => "启动中".into(),
        JavaPhase::Stopping => "停止中".into(),
        JavaPhase::Building => "构建中".into(),
        JavaPhase::Testing => "测试中".into(),
        JavaPhase::Failed(code) => format!("已退出（码 {code}）"),
        JavaPhase::Stopped => "已停止".into(),
    }
}

/// 项目端口文字：运行中优先显示进程实际监听的端口（可能多个，用 `/` 分隔）；
/// 未探测到时退回启动参数里配置的端口（`-Dserver.port=`、`--server.port=`、`--port` 等）；
/// 都没有时显示 `端口 —`。
fn port_text(app: &App, project: &Project) -> String {
    let live = app
        .slots
        .get(&project.id)
        .and_then(|slot| slot.java.as_ref())
        .and_then(|java| {
            let (pid, ports) = app.listening.get(&project.id)?;
            (*pid == java.pid && !ports.is_empty()).then(|| {
                ports
                    .iter()
                    .map(u16::to_string)
                    .collect::<Vec<_>>()
                    .join("/")
            })
        });
    if let Some(ports) = live {
        return format!("端口 {ports}");
    }
    if let Some(port) = crate::procman::parse_port_args(&project.jvm_args, &project.program_args) {
        return format!("端口 {port}");
    }
    "端口 —".to_owned()
}

/// 项目当前状态。
pub fn phase_of(app: &App, project: &Project) -> JavaPhase {
    let Some(slot) = app.slots.get(&project.id) else {
        return JavaPhase::Stopped;
    };
    if let Some(java) = &slot.java {
        if java.killed_at.is_some() {
            return JavaPhase::Stopping;
        }
        return if slot.build.is_some() {
            JavaPhase::Building
        } else if slot.test.is_some() {
            JavaPhase::Testing
        } else if java.confirmed {
            JavaPhase::Running
        } else {
            JavaPhase::Starting
        };
    }
    if slot.build.is_some() {
        return JavaPhase::Building;
    }
    if slot.test.is_some() {
        return JavaPhase::Testing;
    }
    match slot.last_exit {
        Some(0) | None => JavaPhase::Stopped,
        Some(code) => JavaPhase::Failed(code),
    }
}

/// 汇总文字：`● 2 · ◐ 1 · ✗ 1`。
pub fn summary(app: &App) -> String {
    let (mut run, mut busy, mut fail, mut stop) = (0, 0, 0, 0);
    for project in &app.projects {
        match phase_of(app, project) {
            JavaPhase::Running => run += 1,
            JavaPhase::Starting | JavaPhase::Stopping | JavaPhase::Building | JavaPhase::Testing => {
                busy += 1
            }
            JavaPhase::Failed(_) => fail += 1,
            JavaPhase::Stopped => stop += 1,
        }
    }
    let mut parts = vec![format!("● {run}")];
    if busy > 0 {
        parts.push(format!("◐ {busy}"));
    }
    if fail > 0 {
        parts.push(format!("✗ {fail}"));
    }
    parts.push(format!("○ {stop}"));
    parts.join("  ")
}

/// 按钮（普通 / 主要）。
fn button(id: &str, text: &str, primary: bool) -> Value {
    json!({ "type": "button", "id": id, "text": text, "primary": primary })
}

/// 带禁用状态的按钮。
fn toggle_button(id: &str, text: &str, primary: bool, disabled: bool) -> Value {
    json!({
        "type": "button",
        "id": id,
        "text": text,
        "primary": primary,
        "disabled": disabled
    })
}

/// 次要文字行。
fn muted(text: &str) -> Value {
    json!({ "type": "text", "text": text, "muted": true })
}

fn row(children: Vec<Value>) -> Value {
    json!({ "type": "box", "direction": "row", "gap": 8, "children": children })
}

/// 构建插件页面的全部节点。
/// `page_id` 为 `"panel"`（原面板页）或 `"editor"`（编辑区放大页）。
/// 日志放大（`log_modal` 有值）时整页切换为模态日志视图，还原后回到原视图与各卡片原展开状态。
pub fn panel_nodes(app: &App, page_id: &str) -> Vec<Value> {
    if let Some(id) = app.log_modal.clone() {
        return log_modal_nodes(app, &id);
    }

    let is_editor = page_id == crate::EDITOR_PAGE;
    // 搜索条件生效时卡片、批量按钮与「全选」都只作用于匹配的项目。
    let visible: Vec<&Project> = visible_projects(app);
    let mut java_tab = vec![
        json!({
            "type": "heading",
            "text": if is_editor { "Java 进程管理器（编辑区）" } else { "Java 进程管理器" }
        }),
        json!({
            "type": "text",
            "spans": [{ "text": &app.summary_text, "dim": true }]
        }),
    ];

    let mut tools = vec![
        button("new", "注册 jar", true),
        button("scan-winc", "扫描目录", false),
        button("stop-all", "停止全部", false),
    ];
    if is_editor {
        tools.push(button("close-editor", "关闭编辑区面板", false));
    }
    if visible.iter().any(|project| app.selected.contains(&project.id)) {
        tools.push(button("start-sel", "启动所选", false));
        tools.push(button("stop-sel", "停止所选", false));
    }
    if !visible.is_empty() {
        let all = visible.iter().all(|project| app.selected.contains(&project.id));
        tools.push(json!({
            "type": "checkbox",
            "id": "selall",
            "label": "全选",
            "value": all
        }));
    }
    tools.push(toggle_button(
        "log-settings-toggle",
        if app.log_settings_open {
            "收起日志设置"
        } else {
            "日志设置"
        },
        false,
        false,
    ));
    java_tab.push(row(tools));
    // 项目卡片模糊搜索：按名称 / PID / 端口过滤；输入后点「查询」或按回车执行，
    // 「清空搜索」同时清空输入与过滤条件恢复全部卡片。
    java_tab.push(row(vec![
        json!({
            "type": "input",
            "id": "proj-search",
            "value": &app.proj_query,
            "placeholder": "搜索项目：名称 / PID / 端口（模糊匹配，回车或点查询）",
            "grow": true
        }),
        button("proj-search-btn", "查询", true),
        toggle_button(
            "proj-search-clear",
            "清空搜索",
            false,
            app.proj_query.trim().is_empty() && app.proj_applied.trim().is_empty(),
        ),
    ]));
    // 「日志设置」卡片：默认收起，点工具栏「日志设置」展开；含落盘开关与日志目录。
    if app.log_settings_open {
        let dir_disabled = !app.persist_logs;
        java_tab.push(json!({
            "type": "box",
            "style": "card",
            "children": [
                json!({
                    "type": "checkbox",
                    "id": "log-persist",
                    "label": "保存日志文件到磁盘",
                    "value": app.persist_logs
                }),
                row(vec![
                    json!({ "type": "text", "text": "日志目录", "muted": true }),
                    json!({
                        "type": "input",
                        "id": "log-dir",
                        "value": &app.log_dir_text,
                        "placeholder": "logs（默认，相对数据目录；也可填绝对路径）",
                        "grow": true
                    }),
                    toggle_button("log-dir-save", "保存路径", false, dir_disabled),
                    toggle_button("log-dir-reset", "恢复默认 logs", false, dir_disabled),
                ]),
                muted("实时日志来自进程 stdout/stderr 管道；落盘用于进程退出后回看、接管进程、测试日志与 read_logs 扫描。关闭后日志只保留内存（每项目最近 2000 行）。"),
            ]
        }));
    }
    java_tab.push(json!({ "type": "separator" }));

    if app.projects.is_empty() {
        java_tab.push(json!({
            "type": "text",
            "text": "还没有项目。点「注册 jar」选择一个可执行的 jar（如 Spring Boot 的 fat jar），\
                     启动即等价于「cd 到 jar 目录执行 java -jar」。"
        }));
    } else if visible.is_empty() {
        java_tab.push(muted(&format!(
            "没有匹配「{}」的项目（共 {} 个）；清空搜索可查看全部。",
            app.proj_applied.trim(),
            app.projects.len()
        )));
    } else {
        if !app.proj_applied.trim().is_empty() {
            java_tab.push(muted(&format!(
                "搜索「{}」：显示 {} / {} 个项目",
                app.proj_applied.trim(),
                visible.len(),
                app.projects.len()
            )));
        }
        let cards: Vec<Value> = visible.iter().map(|p| project_card(app, p)).collect();
        // 卡片列数随页面宽度自适应（1–3 列），每张卡片 grow 平分行宽；
        // 页面窗口缩放后由 `winc/pageResized` 触发重绘并按新宽度重排列数。
        let cols = card_cols(app.open_page_width());
        for row_cards in cards.chunks(cols) {
            java_tab.push(json!({
                "type": "box",
                "direction": "row",
                "gap": CARD_GAP,
                "children": row_cards
            }));
        }
    }
    java_tab.push(json!({ "type": "separator" }));
    java_tab.push(muted(&if app.persist_logs {
        format!(
            "日志落盘：{}（本次运行全量，10 MiB 轮转保留 2 份；可在顶部「日志设置」修改）。可在日志区点「打开日志文件」查看全文。日志展示框高度固定（{LOG_BOX_HEIGHT}px），点「放大」进入模态视图。",
            app.log_dir_label()
        )
    } else {
        format!(
            "日志仅保留内存（每项目最近 2000 行，不落盘）：进程退出 / 重开面板后无法回看，接管进程无历史日志，「打开日志文件」不可用；可在顶部「日志设置」重新开启落盘。日志展示框高度固定（{LOG_BOX_HEIGHT}px），点「放大」进入模态视图。"
        )
    }));

    let db_tab = db_tab_nodes(app);
    let audit_tab = audit_tab_nodes(app);
    vec![json!({
        "type": "tabs",
        "id": "main-tabs",
        "titles": ["Java 管理", "数据库配置", "MCP 审计"],
        "selected": app.active_tab,
        "children": [
            { "type": "box", "id": "tab-java", "children": java_tab },
            { "type": "box", "id": "tab-db", "children": db_tab },
            { "type": "box", "id": "tab-audit", "children": audit_tab }
        ]
    })]
}

/// 一个项目的卡片节点。
fn project_card(app: &App, project: &Project) -> Value {
    let phase = phase_of(app, project);
    let (mark, color) = dot(phase);
    let head = vec![
        json!({ "text": format!("{mark} "), "fg": color }),
        json!({ "text": &project.name, "bold": true }),
    ];
    let meta = phase_text(app, project, phase);
    let mut head_row = vec![
        json!({ "type": "text", "spans": head, "grow": true }),
        json!({
            "type": "checkbox",
            "id": format!("sel:{}", project.id),
            "label": "",
            "value": app.selected.contains(&project.id)
        }),
    ];
    if !meta.is_empty() {
        head_row.insert(
            1,
            json!({
                "type": "text",
                "text": format!("  {meta} · {}", port_text(app, project)),
                "dim": true
            }),
        );
    }

    let mut rows = vec![
        json!({ "type": "box", "direction": "row", "gap": 8, "children": head_row }),
        muted(&project.jar.display().to_string()),
    ];
    let mut info = Vec::new();
    let jdk_label = app.jdk_label_for(project);
    if !jdk_label.is_empty() {
        info.push(jdk_label);
    }
    if !project.jvm_args.trim().is_empty() {
        info.push(format!("JVM：{}", project.jvm_args));
    }
    let build_args = effective_build_args(app, project);
    if !build_args.is_empty() {
        info.push(format!("构建：mvn {build_args}"));
    }
    if !project.program_args.is_empty() {
        info.push(format!("参数：{}", project.program_args));
    }
    if !info.is_empty() {
        rows.push(muted(&info.join("  ·  ")));
    }

    let id = &project.id;
    let mut actions = Vec::new();
    match phase {
        JavaPhase::Running | JavaPhase::Starting => {
            actions.push(button(&format!("stop:{id}"), "停止", true));
            actions.push(button(&format!("restart:{id}"), "重启", false));
        }
        JavaPhase::Stopping | JavaPhase::Building | JavaPhase::Testing => {}
        JavaPhase::Stopped | JavaPhase::Failed(_) => {
            actions.push(button(&format!("start:{id}"), "启动", true));
            actions.push(button(&format!("restart:{id}"), "重启", false));
        }
    }
    if phase != JavaPhase::Building {
        actions.push(button(&format!("build:{id}"), "构建", false));
    }
    if phase != JavaPhase::Testing {
        actions.push(button(&format!("test:{id}"), "测试", false));
    }
    actions.push(button(&format!("test-log:{id}"), test_log_button_label(app, id), false));
    actions.push(button(&format!("log:{id}"), log_button_label(app, id), false));
    actions.push(button(&format!("edit:{id}"), "参数", false));
    actions.push(button(&format!("jdk:{id}"), "JDK", false));
    actions.push(button(&format!("copy-name:{id}"), "复制名称", false));
    actions.push(button(&format!("remove:{id}"), "删除", false));
    rows.push(row(actions));

    if app.edit_open.contains(id.as_str()) {
        let (jvm_val, prog_val) = app
            .edit_drafts
            .get(id)
            .cloned()
            .unwrap_or_else(|| (project.jvm_args.clone(), project.program_args.clone()));
        rows.push(json!({
            "type": "box",
            "style": "card",
            "children": [
                { "type": "text", "text": "JVM 参数（拼在 -jar 之前）", "muted": true },
                { "type": "input", "id": format!("jvm-edit:{id}"), "value": jvm_val, "multiline": true, "placeholder": "-Xmx512m -Dserver.port=9090" },
                { "type": "text", "text": "程序参数（拼在 -jar xxx.jar 之后）", "muted": true },
                { "type": "input", "id": format!("prog-edit:{id}"), "value": prog_val, "multiline": true, "placeholder": "--port 8080 --spring.profiles.active=uat" },
                row(vec![
                    button(&format!("edit-save:{id}"), "保存", true),
                    button(&format!("edit-cancel:{id}"), "取消", false)
                ])
            ]
        }));
    }

    if app.log_open.contains(id.as_str()) {
        rows.extend(log_controls(app, id, false));
        rows.extend(log_view_nodes(app, id, false));
    }

    json!({
        "type": "box",
        "style": "card",
        "grow": true,
        "children": rows
    })
}

/// 启动日志按钮文字：当前正显示启动日志视图时显示「收起日志」。
fn log_button_label(app: &App, id: &str) -> &'static str {
    if app.log_open.contains(id) && app.log_mode_of(id) == crate::LogMode::Runtime {
        "收起日志"
    } else {
        "日志"
    }
}

/// 测试日志按钮文字：当前正显示测试日志视图时显示「收起测试日志」。
fn test_log_button_label(app: &App, id: &str) -> &'static str {
    if app.log_open.contains(id) && app.log_mode_of(id) == crate::LogMode::Test {
        "收起测试日志"
    } else {
        "测试日志"
    }
}

/// 日志区工具行：级别、关键字、清空、放大/还原、日志刷新暂停/恢复（控件 id 均带项目 id）。
fn log_controls(app: &App, id: &str, modal: bool) -> Vec<Value> {
    let empty = crate::LogUi::default();
    let ui = app.log_ui.get(id).unwrap_or(&empty);
    let level_name = ui.level_filter.map(Level::name).unwrap_or("全部");
    let paused = ui.paused;
    // 模态（放大）视图的关键字输入框声明 Esc 键：由宿主发出 `winc/key`，插件据此还原。
    // `grow` 让输入框在工具行里撑满剩余宽度，屏幕变宽时随页面一起拉伸。
    let mut filter = json!({
        "type": "input",
        "id": format!("filter:{id}"),
        "value": &ui.keyword,
        "grow": true,
        "placeholder": if modal { "关键字过滤（按 Esc 还原）" } else { "关键字过滤" }
    });
    if modal {
        filter["keys"] = json!(["escape"]);
    }
    let first = vec![
        json!({
            "type": "select",
            "id": format!("level:{id}"),
            "options": ["全部", "INFO", "WARN", "ERROR"],
            "value": [level_name]
        }),
        filter,
        button(&format!("log-search:{id}"), "查询", true),
        button(&format!("clear:{id}"), "清空", false),
        toggle_button(
            &format!("log-big:{id}"),
            if modal { "还原" } else { "放大" },
            modal,
            false,
        ),
        toggle_button(
            &format!("open-log:{id}"),
            "打开日志文件",
            false,
            !app.persist_logs,
        ),
    ];
    let status = if paused {
        json!({ "type": "text", "text": "⏸ 已停止日志实时刷新（进程日志仍在后台记录）", "fg": "ansi:yellow" })
    } else {
        json!({ "type": "text", "text": "● 实时刷新日志中", "fg": "ansi:green" })
    };
    let second = row(vec![
        toggle_button(&format!("log-pause:{id}"), "停止日志刷新", !paused, paused),
        toggle_button(&format!("log-resume:{id}"), "实时刷新日志", paused, !paused),
        status,
    ]);
    let mode = app.log_mode_of(id);
    let mode_row = row(vec![
        toggle_button(
            &format!("log-mode-run:{id}"),
            "启动日志",
            mode == crate::LogMode::Runtime,
            false,
        ),
        toggle_button(
            &format!("log-mode-test:{id}"),
            "测试日志",
            mode == crate::LogMode::Test,
            false,
        ),
        json!({
            "type": "text",
            "text": match mode {
                crate::LogMode::Runtime => "当前：启动日志视图（java 运行输出）",
                crate::LogMode::Test => "当前：测试日志视图（最近一次单元测试输出）",
            },
            "muted": true
        }),
    ]);
    vec![mode_row, row(first), second]
}

/// 日志视图节点：固定外框高度（`maxHeight`）+ 固定行数折行文本 + `anchor:"end"` 贴底滚动。
/// 高度不随日志行数或窗口尺寸变化；节点 id 带项目 id，多日志同时展开也不冲突。
fn log_view_nodes(app: &App, id: &str, modal: bool) -> Vec<Value> {
    let (head, body, matches) = app.log_view_parts(id);
    let keyword = app
        .log_ui
        .get(id)
        .map(|ui| ui.keyword.clone())
        .unwrap_or_default();
    let mut head_row = Vec::new();
    if matches.is_some() {
        head_row.push(button(&format!("prev-match:{id}"), "上一个", false));
        head_row.push(button(&format!("next-match:{id}"), "下一个", false));
    }
    head_row.push(json!({ "type": "text", "id": format!("log-head:{id}"), "text": head, "muted": true }));
    let height = if modal { LOG_MODAL_HEIGHT } else { LOG_BOX_HEIGHT };
    let box_id = if modal {
        "log-modal-box".to_owned()
    } else {
        format!("log-box-{id}")
    };
    // 模态视图在已知页面尺寸时用 grow 撑满屏幕剩余高度；未知尺寸时退回固定 maxHeight。
    let fill = modal && app.modal_page_height().is_some();
    let mut view_box = json!({
        "type": "box",
        "id": box_id,
        "style": "card",
        "anchor": "end",
        "children": log_view_chunk_nodes(id, &body, &keyword)
    });
    if fill {
        view_box["grow"] = json!(true);
    } else {
        view_box["maxHeight"] = json!(height);
    }
    vec![row(head_row), view_box]
}

/// 日志块节点 id：第 0 块沿用 `logview:{id}`（兼容既有引用），其余为 `logview:{id}:{index}`。
pub fn log_chunk_id(id: &str, index: usize) -> String {
    if index == 0 {
        format!("logview:{id}")
    } else {
        format!("logview:{id}:{index}")
    }
}

/// 把整段日志文本按行切成若干块，每块不超过 `LOG_CHUNK_CHARS` 个字符
/// （单行本身超限时按字符硬拆；空文本仍返回 1 个空块，保证节点存在）。
pub fn log_chunk_bodies(body: &str) -> Vec<String> {
    let mut chunks: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_chars = 0usize;
    let mut cur_lines = 0usize;
    for line in body.split('\n') {
        let sep = usize::from(cur_lines > 0);
        let line_chars = line.chars().count();
        if cur_chars + sep + line_chars <= LOG_CHUNK_CHARS {
            if sep == 1 {
                cur.push('\n');
                cur_chars += 1;
            }
            cur.push_str(line);
            cur_chars += line_chars;
            cur_lines += 1;
            continue;
        }
        if cur_lines > 0 {
            chunks.push(std::mem::take(&mut cur));
            cur_chars = 0;
            cur_lines = 0;
        }
        let mut rest = line;
        while rest.chars().count() > LOG_CHUNK_CHARS {
            let piece: String = rest.chars().take(LOG_CHUNK_CHARS).collect();
            rest = &rest[piece.len()..];
            chunks.push(piece);
        }
        cur.push_str(rest);
        cur_chars = rest.chars().count();
        cur_lines = 1;
    }
    if cur_lines > 0 || chunks.is_empty() {
        chunks.push(cur);
    }
    chunks
}

/// 日志视图节点列表：每块日志一个文本节点（关键字高亮按块内切分 span）。
pub fn log_view_chunk_nodes(id: &str, body: &str, keyword: &str) -> Vec<Value> {
    log_chunk_bodies(body)
        .iter()
        .enumerate()
        .map(|(index, chunk)| log_view_node(&log_chunk_id(id, index), chunk, keyword))
        .collect()
}

/// 日志视图节点：等宽文本（`mono: true`，行高与 `code` 节点一致），关键字命中处切成
/// 高亮 span（黄底黑字加粗，不区分 ASCII 大小写）；关键字为空或无命中时为普通等宽文本。
/// 命中数过多时只高亮前 `MAX_LOG_HIGHLIGHTS` 处，避免超过宿主的 spans 上限。
pub fn log_view_node(id: &str, body: &str, keyword: &str) -> Value {
    const MAX_LOG_HIGHLIGHTS: usize = 500;
    let keyword = keyword.trim();
    if keyword.is_empty() {
        return json!({ "type": "text", "id": id, "mono": true, "text": body });
    }
    let mut spans: Vec<Value> = Vec::new();
    let mut cursor = 0usize;
    let mut pos = 0usize;
    let mut hits = 0usize;
    while pos < body.len() && hits < MAX_LOG_HIGHLIGHTS {
        let Some(ch) = body[pos..].chars().next() else {
            break;
        };
        let rest = &body[pos..];
        let matched = if keyword.is_ascii() {
            rest.get(..keyword.len())
                .is_some_and(|s| s.eq_ignore_ascii_case(keyword))
        } else {
            rest.starts_with(keyword)
        };
        if matched {
            if pos > cursor {
                spans.push(json!({ "text": &body[cursor..pos] }));
            }
            spans.push(json!({
                "text": &body[pos..pos + keyword.len()],
                "fg": "ansi:black",
                "bg": "ansi:yellow",
                "bold": true
            }));
            pos += keyword.len();
            cursor = pos;
            hits += 1;
        } else {
            pos += ch.len_utf8();
        }
    }
    if cursor == 0 {
        // 没有任何命中（如无匹配提示窗口）：保持普通文本节点。
        return json!({ "type": "text", "id": id, "mono": true, "text": body });
    }
    if cursor < body.len() {
        spans.push(json!({ "text": &body[cursor..] }));
    }
    json!({ "type": "text", "id": id, "mono": true, "spans": spans })
}

/// 日志放大模态视图：整页只渲染日志卡片（背景项目与数据库配置暂不渲染），
/// 模拟遮罩层独占视图；点「还原」回到原项目卡片内固定尺寸的日志框。
fn log_modal_nodes(app: &App, id: &str) -> Vec<Value> {
    let project_name = app
        .projects
        .iter()
        .find(|p| p.id == id)
        .map(|p| p.name.clone())
        .unwrap_or_else(|| id.to_owned());
    let mut card_children = vec![
        json!({
            "type": "text",
            "spans": [
                { "text": "日志放大视图（模态）  ", "bold": true },
                { "text": &project_name, "dim": true },
                {
                    "text": match app.log_mode_of(id) {
                        crate::LogMode::Runtime => " · 启动日志",
                        crate::LogMode::Test => " · 测试日志",
                    },
                    "dim": true
                }
            ]
        }),
        muted("背景面板暂时收起。放大视图按窗口宽度自动折行完整显示（无横向滚动），搜索后用「上一个 / 下一个」跳转命中行；点「还原」或按 Esc 返回原位置与尺寸。"),
    ];
    card_children.extend(log_controls(app, id, true));
    card_children.extend(log_view_nodes(app, id, true));

    let mut modal = json!({
        "type": "box",
        "style": "card",
        "id": "log-modal",
        "gap": 10,
        "children": card_children
    });
    // 已知页面尺寸时整张模态卡片撑满屏幕高度，内部日志框再占满卡片剩余空间。
    if app.modal_page_height().is_some() {
        modal["grow"] = json!(true);
    }
    vec![modal]
}

/// 项目实际使用的构建参数（项目覆盖全局设置）。
fn effective_build_args(app: &App, project: &Project) -> String {
    if project.build_args.trim().is_empty() {
        app.setting_str("buildArgs", "clean package -DskipTests")
    } else {
        project.build_args.clone()
    }
}

/// 忽略大小写的子序列模糊匹配：`needle` 的字符按顺序出现在 `haystack` 中即命中
/// （例如 `boot` 命中 `spring-boot-app`，`80` 命中 `8080`）。
fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut rest = haystack.chars();
    needle
        .chars()
        .all(|ch| rest.any(|candidate| candidate == ch))
}

/// 模糊搜索：`query` 按空白切成多个词（忽略大小写），每个词都要命中某一类字段：
/// - 名称字段：按子序列模糊匹配（`boot` 命中 `spring-boot-app`）；
/// - 数字字段（PID、端口）：纯数字的词按子串匹配（`80` 命中 `8080`，但 `9999` 不会
///   因为数字分散出现在 `9091 9092` 里而误命中）。
/// 空白查询视为全部匹配。
pub fn fuzzy_hit(query: &str, names: &[String], nums: &[String]) -> bool {
    let tokens: Vec<String> = query
        .split_whitespace()
        .map(|token| token.to_lowercase())
        .collect();
    if tokens.is_empty() {
        return true;
    }
    tokens.iter().all(|token| {
        let by_name = names
            .iter()
            .any(|name| is_subsequence(token, &name.to_lowercase()));
        let by_number = !token.is_empty()
            && token.chars().all(|ch| ch.is_ascii_digit())
            && nums.iter().any(|num| num.contains(token.as_str()));
        by_name || by_number
    })
}

/// 项目卡片可被搜索的字段：名称列表，以及 PID / 端口等数字字段列表。
fn search_fields(app: &App, project: &Project) -> (Vec<String>, Vec<String>) {
    let names = vec![project.name.clone()];
    let mut nums = Vec::new();
    if let Some(java) = app
        .slots
        .get(&project.id)
        .and_then(|slot| slot.java.as_ref())
    {
        nums.push(java.pid.to_string());
    }
    if let Some((pid, ports)) = app.listening.get(&project.id) {
        nums.push(pid.to_string());
        if !ports.is_empty() {
            nums.push(
                ports
                    .iter()
                    .map(u16::to_string)
                    .collect::<Vec<_>>()
                    .join(" "),
            );
        }
    }
    if let Some(port) = crate::procman::parse_port_args(&project.jvm_args, &project.program_args) {
        nums.push(port.to_string());
    }
    (names, nums)
}

/// 项目是否命中当前搜索词（名称 / PID / 端口，模糊匹配）。
pub fn project_matches(app: &App, project: &Project, query: &str) -> bool {
    if query.trim().is_empty() {
        return true;
    }
    let (names, nums) = search_fields(app, project);
    fuzzy_hit(query, &names, &nums)
}

/// 当前搜索条件下可见的项目（保持注册顺序）。
pub fn visible_projects(app: &App) -> Vec<&Project> {
    app.projects
        .iter()
        .filter(|project| project_matches(app, project, &app.proj_applied))
        .collect()
}

/// 供批量操作使用：当前可见且已勾选的项目 id 列表（搜索过滤后只批量操作匹配的卡片）。
pub fn selected_projects(app: &App) -> Vec<String> {
    visible_projects(app)
        .into_iter()
        .filter(|project| app.selected.contains(&project.id))
        .map(|project| project.id.clone())
        .collect()
}

/// 数据库配置是否命中搜索词与类型筛选：
/// - 搜索词按空白分词，每个词匹配配置名称 / 主机 IP / 用户名（子序列模糊）或端口 / 主机（数字子串）；
///   例如 `194` 命中 `172.168.11.194` 与 `3306` 不相干，`3306` 命中端口；
/// - 类型筛选为 `全部` / `mysql` / `postgres`。
pub fn db_matches(db: &Database, query: &str, kind_filter: &str) -> bool {
    let kind_ok = match kind_filter {
        "mysql" => !db.is_postgres() && !db.is_doris() && !db.is_redis() && !db.is_es(),
        "postgres" => db.is_postgres(),
        "doris" => db.is_doris(),
        "redis" => db.is_redis(),
        "es" => db.is_es(),
        _ => true,
    };
    if !kind_ok {
        return false;
    }
    if query.trim().is_empty() {
        return true;
    }
    let names = vec![db.name.clone(), db.host.clone(), db.user.clone()];
    let nums = vec![db.port.to_string(), db.host.clone()];
    fuzzy_hit(query, &names, &nums)
}

/// 当前搜索词与类型筛选下可见的数据库配置（保持配置顺序）。
pub fn visible_dbs(app: &App) -> Vec<&Database> {
    app.dbs
        .iter()
        .filter(|db| db_matches(db, &app.db_search_applied, &app.db_kind_filter))
        .collect()
}

/// 复选框勾选集合。
pub fn prune_selection(app: &mut App) {
    let live: HashSet<String> = app.projects.iter().map(|p| p.id.clone()).collect();
    app.selected.retain(|id| live.contains(id));
}

// ── 数据库独立 Tab ─────────────────────────────────────────────────────────

/// 数据库独立 Tab：只展示数据库配置（或手动配置表单）；
/// 查询入口仅在用户点击选中某个数据库配置后才在该配置卡片内出现。
fn db_tab_nodes(app: &App) -> Vec<Value> {
    if let Some(form) = &app.db_form {
        return db_form_nodes(app, form);
    }
    let filters_idle = app.db_search.trim().is_empty()
        && app.db_search_applied.trim().is_empty()
        && app.db_kind_filter == "全部";
    let mut nodes = vec![
        json!({ "type": "heading", "text": "数据库配置" }),
        muted("此区域仅展示数据库连接配置（不含 Java 项目配置）。点击某个配置的「选择并查询」后才显示数据库查询入口。"),
        row(vec![
            button("db-add", "新增数据库配置", true),
            button("db-refresh", "刷新配置", false),
        ]),
        row(vec![
            json!({
                "type": "input",
                "id": "db-search",
                "value": &app.db_search,
                "placeholder": "搜索数据库：配置名称 / 主机 IP / 端口 / 用户名（模糊匹配，回车或点查询）",
                "grow": true
            }),
            json!({
                "type": "select",
                "id": "db-kind-filter",
                "options": ["全部", "mysql", "postgres", "doris", "redis", "es"],
                "value": [app.db_kind_filter.clone()]
            }),
            button("db-search-btn", "查询", true),
            toggle_button("db-search-clear", "清空筛选", false, filters_idle),
        ]),
    ];
    if app.dbs.is_empty() {
        nodes.push(muted(
            "还没有数据库配置。点上方「新增数据库配置」手动录入；也可通过 MCP 的 db_add 工具添加（配置存于 databases.json，全局共享）。",
        ));
        return nodes;
    }
    let visible = visible_dbs(app);
    if visible.is_empty() {
        nodes.push(muted(&format!(
            "没有匹配的数据库配置（共 {} 个）；清空筛选可查看全部。",
            app.dbs.len()
        )));
        return nodes;
    }
    if !filters_idle {
        nodes.push(muted(&format!(
            "筛选：显示 {} / {} 个数据库配置（类型：{}）",
            visible.len(),
            app.dbs.len(),
            app.db_kind_filter
        )));
    }
    for db in visible {
        nodes.push(db_card_nodes(app, db));
    }
    if app.db_selected.is_none() {
        nodes.push(muted("尚未选择数据库配置：查询入口当前隐藏。"));
    }
    nodes
}

/// 单个数据库配置卡片（无 Java 字段；密码不明文展示）。
fn db_card_nodes(app: &App, db: &Database) -> Value {
    let selected = app.db_selected.as_deref() == Some(db.id.as_str());
    let engine = db.kind_label();
    let info = format!(
        "{}:{}  ·  库：{}  ·  用户：{}  ·  密码：{}",
        db.host,
        db.port,
        if db.database.is_empty() { "（默认）" } else { &db.database },
        db.user,
        if db.password.is_empty() { "未设置" } else { "已设置（隐藏）" }
    );
    let mut children = vec![
        json!({
            "type": "text",
            "spans": [
                { "text": format!("[{engine}] "), "fg": match db.kind_label() {
                    "PostgreSQL" => "ansi:blue",
                    "Doris" => "ansi:yellow",
                    "Redis" => "ansi:red",
                    "Elasticsearch" => "ansi:cyan",
                    _ => "ansi:green",
                } },
                { "text": &db.name, "bold": true }
            ]
        }),
        muted(&info),
    ];
    if let Some(t) = &db.tunnel {
        children.push(muted(&format!(
            "SSH 隧道：{}:{} → {}:{} {}",
            t.jump,
            t.port,
            if t.to_host.is_empty() { &db.host } else { &t.to_host },
            if t.to_port == 0 { db.port } else { t.to_port },
            app.tunnels
                .get(&db.id)
                .map(|(_, port)| format!("（本地端口 {port}，已连接）"))
                .unwrap_or_else(|| "（首次查询时建立连接）".to_owned())
        )));
    }
    if let Some(p) = &db.proxy {
        children.push(muted(&format!(
            "普通代理（{}）：{}:{} → {}:{}{}",
            p.kind_name().to_uppercase(),
            p.host,
            p.port,
            db.host,
            db.port,
            if p.user.is_empty() {
                String::new()
            } else {
                format!("（认证用户 {}，密码{}）", p.user, if p.password.is_empty() { "未设置" } else { "已设置（隐藏）" })
            }
        )));
    }
    let testing = app.db_testing.contains(&db.id);
    children.push(row(vec![
        toggle_button(
            &format!("db-test:{}", db.id),
            if testing { "测试中…" } else { "测试连接" },
            false,
            testing,
        ),
        toggle_button(
            &format!("db-select:{}", db.id),
            if selected { "收起查询（已选中）" } else { "选择并查询" },
            selected,
            false,
        ),
        button(&format!("db-edit:{}", db.id), "编辑配置", false),
        button(&format!("db-del:{}", db.id), "删除", false),
    ]));
    children.extend(db_test_nodes(app, &db.id));
    if selected {
        children.extend(db_query_section(app, db));
    }
    json!({
        "type": "box",
        "style": "card",
        "id": format!("db-card-{}", db.id),
        "selected": selected,
        "children": children
    })
}

/// 连接测试状态 / 报告节点（数据库卡片与表单页共用）。
fn db_test_nodes(app: &App, key: &str) -> Vec<Value> {
    if app.db_testing.contains(key) {
        return vec![json!({
            "type": "text",
            "text": "⏳ 正在测试连接（代理/隧道 → 数据库）…",
            "fg": "ansi:yellow"
        })];
    }
    let Some(report) = app.db_test.get(key) else {
        return Vec::new();
    };
    let mut nodes = vec![json!({
        "type": "text",
        "text": format!(
            "{} 连接测试{}：{}（共耗时 {} ms）",
            if report.ok { "✓" } else { "✗" },
            if report.ok { "成功" } else { "失败" },
            report.route_label,
            report.elapsed_ms
        ),
        "fg": if report.ok { "ansi:green" } else { "ansi:red" },
        "bold": true
    })];
    for step in &report.steps {
        nodes.push(json!({
            "type": "text",
            "text": format!("  {} {}：{}", if step.ok { "✓" } else { "✗" }, step.name, step.detail),
            "fg": if step.ok { "ansi:green" } else { "ansi:red" }
        }));
    }
    nodes
}

/// 选中数据库配置后展开的查询区（SQL 引擎支持任意命令与多语句脚本；
/// Redis / Elasticsearch 不走 SQL 通道，提示改用对应 MCP 工具）。
fn db_query_section(app: &App, db: &Database) -> Vec<Value> {
    let (placeholder, hint) = if db.is_redis() {
        (
            "面板查询区仅支持 SQL 引擎；Redis 请用 MCP 工具 redis_command / redis_eval",
            "Redis 配置：请在 MCP 侧调用 redis_command（单条命令，如 GET user:1）、redis_eval（Lua 脚本）或 db_version（版本）；破坏性命令需 confirm=true。",
        )
    } else if db.is_es() {
        (
            "面板查询区仅支持 SQL 引擎；Elasticsearch 请用 MCP 工具 es_search / es_request",
            "Elasticsearch 配置：请在 MCP 侧调用 es_search（检索）、es_request（任意路径，如 /_cat/indices?format=json）或 db_version（版本/集群信息）。",
        )
    } else {
        (
            "支持任意 SQL / 数据库命令 / 多语句脚本（多条语句以分号分隔）",
            "",
        )
    };
    let mut nodes = vec![
        json!({ "type": "separator" }),
        json!({
            "type": "text",
            "text": format!("数据库查询 · {}（{}）", db.name, db.kind_label()),
            "bold": true
        }),
    ];
    if !db.is_redis() && !db.is_es() {
        nodes.extend(db_catalog_pickers(app, db));
        nodes.extend(mybatis_parse_nodes(app));
    }
    if !db.is_redis() && !db.is_es() {
        nodes.push(muted("SQL 输入框（解析结果已填入这里，可直接编辑后执行）："));
    }
    nodes.extend([
        json!({
            "type": "input",
            "id": "sql-input",
            "value": &app.sql_text,
            "multiline": true,
            "placeholder": placeholder
        }),
        row(vec![
            button("db-run", "执行 SQL / 脚本", true),
            button("db-close-query", "收起查询", false),
        ]),
    ]);
    if !hint.is_empty() {
        nodes.push(muted(hint));
    }
    match &app.db_result {
        Some(Ok(outcome)) => nodes.extend(db_outcome_nodes(outcome)),
        Some(Err(err)) => {
            nodes.push(json!({ "type": "text", "text": format!("✗ {err}"), "fg": "ansi:red" }));
        }
        None => nodes.push(muted("结果将显示在这里（单条查询每集最多 100 行）。")),
    }
    nodes
}

/// 查询区的库 / schema 下拉选择 + 刷新按钮：不选时用配置默认库；选中下拉项后本次
/// 执行临时切换到该库 / search_path（不改保存的配置）。schema 下拉仅 PostgreSQL 显示。
fn db_catalog_pickers(app: &App, db: &Database) -> Vec<Value> {
    let default_db = "（配置默认）";
    let mut db_options = vec![default_db.to_owned()];
    if let Some(Ok(cat)) = &app.db_catalog {
        db_options.extend(cat.databases.iter().cloned());
    }
    let picked_db = if app.db_pick_db.is_empty() {
        default_db.to_owned()
    } else {
        app.db_pick_db.clone()
    };
    let mut nodes = vec![row(vec![
        json!({
            "type": "select",
            "id": "db-db-select",
            "options": db_options,
            "value": [picked_db]
        }),
        button(
            "db-refresh-catalog",
            if app.db_catalog_loading { "刷新中…" } else { "刷新库 / schema" },
            false
        ),
    ])];
    if db.is_postgres() {
        let default_schema = "（默认 search_path）";
        let mut schema_options = vec![default_schema.to_owned()];
        if let Some(Ok(cat)) = &app.db_catalog {
            schema_options.extend(cat.schemas.iter().cloned());
        }
        let picked_schema = if app.db_pick_schema.is_empty() {
            default_schema.to_owned()
        } else {
            app.db_pick_schema.clone()
        };
        nodes.push(row(vec![json!({
            "type": "select",
            "id": "db-schema-select",
            "options": schema_options,
            "value": [picked_schema]
        })]));
    }
    if let Some(Err(err)) = &app.db_catalog {
        nodes.push(json!({ "type": "text", "text": format!("刷新失败：{err}"), "fg": "ansi:red" }));
    } else {
        nodes.push(muted(
            "库 / schema 下拉默认使用配置里的库；「刷新库 / schema」实时拉取服务器最新列表。",
        ));
    }
    nodes
}

/// MyBatis 日志还原区：粘贴 Preparing / Parameters 日志 → 解析出完整 SQL 预览 → 一键复制。
/// 解析成功后同时把 SQL 填入下方查询输入框，可直接执行。
fn mybatis_parse_nodes(app: &App) -> Vec<Value> {
    let has_sql = app.mybatis_sql.as_deref().is_some_and(|s| !s.trim().is_empty());
    let mut nodes = vec![
        json!({ "type": "separator" }),
        json!({
            "type": "text",
            "text": "MyBatis 日志还原 SQL",
            "bold": true
        }),
        json!({
            "type": "input",
            "id": "mybatis-log-input",
            "value": &app.mybatis_log,
            "multiline": true,
            "placeholder": "粘贴 MyBatis 日志，如：==>  Preparing: SELECT * FROM user WHERE id=?    ==> Parameters: 1(Integer)"
        }),
        row(vec![
            button("mybatis-parse", "解析生成完整 SQL", false),
            toggle_button("mybatis-copy-sql", "复制 SQL", false, !has_sql),
        ]),
        muted("解析后完整 SQL 会自动填入下方 SQL 输入框（可直接执行），也可点「复制 SQL」复制到剪贴板。"),
    ];
    if let Some((msg, is_err)) = &app.mybatis_msg {
        nodes.push(json!({
            "type": "text",
            "text": msg,
            "fg": if *is_err { "ansi:red" } else { "ansi:green" }
        }));
    }
    if let Some(sql) = &app.mybatis_sql {
        // text 节点上限 10 万字符，预览截断到 3 万字符；复制按钮始终复制完整 SQL。
        let total = sql.chars().count();
        let preview: String = if total > 30_000 {
            let head: String = sql.chars().take(30_000).collect();
            format!("{head}\n…（预览过长已省略，点「复制 SQL」可复制完整 {total} 字符 SQL）")
        } else {
            sql.clone()
        };
        nodes.push(json!({ "type": "text", "text": preview, "mono": true }));
    }
    nodes
}

/// 查询/脚本结果渲染：单查询沿用表格或影响行数；多语句脚本逐条列出结果。
fn db_outcome_nodes(outcome: &QueryOutcome) -> Vec<Value> {
    if !outcome.results.is_empty() {
        let mut nodes = vec![json!({
            "type": "text",
            "text": format!(
                "✓ 脚本执行完成：共 {} 个结果集/语句{}{}",
                outcome.results.len(),
                if outcome.affected > 0 { format!("，累计影响 {} 行", outcome.affected) } else { String::new() },
                if outcome.via_tunnel { "（经隧道）" } else { "" }
            ),
            "fg": "ansi:green"
        })];
        for item in &outcome.results {
            nodes.extend(script_item_nodes(item));
        }
        return nodes;
    }
    script_item_nodes(&ScriptResult {
        index: 1,
        columns: outcome.columns.clone(),
        rows: outcome.rows.clone(),
        affected: outcome.affected,
        truncated: outcome.truncated,
    })
    .into_iter()
    .map(|mut v| {
        // 单条语句不重复标序号，保持原界面简洁。
        if let Some(text) = v.get("text").and_then(Value::as_str) {
            if text.starts_with("语句 1：") {
                v["text"] = Value::String(text.replacen("语句 1：", "", 1));
            }
        }
        v
    })
    .collect()
}

fn script_item_nodes(item: &ScriptResult) -> Vec<Value> {
    if item.columns.is_empty() {
        return vec![json!({
            "type": "text",
            "text": format!("语句 {}：✓ 影响 {} 行", item.index, item.affected),
            "muted": true
        })];
    }
    let cols = 20.min(item.columns.len());
    let head: Vec<String> = item.columns[..cols].to_vec();
    let body: Vec<Vec<String>> = item
        .rows
        .iter()
        .map(|row| row[..cols.min(row.len())].to_vec())
        .collect();
    let shown = body.len();
    vec![
        muted(&format!(
            "语句 {}：{} 行 × {} 列{}（显示前 {shown} 行）",
            item.index,
            item.rows.len(),
            item.columns.len(),
            if item.truncated { "，已截断" } else { "" }
        )),
        json!({ "type": "table", "head": head, "body": body }),
    ]
}

/// 「数据库名」字段按引擎切换文案：SQL 引擎填库名，Redis 填库号，ES 填默认索引。
fn db_database_field(form: &DbForm) -> Value {
    let (label, placeholder) = if is_redis_kind(&form.kind) {
        ("库号（0–15，可留空）", "如 0 或 2（Redis SELECT 库号）")
    } else if is_es_kind(&form.kind) {
        ("默认索引（可留空）", "如 logs-* 或 app-logs（es_search 未传 index 时使用）")
    } else {
        ("数据库名", "库名（可留空）")
    };
    json!({
        "type": "input",
        "id": "dbf-database",
        "label": label,
        "value": form.database,
        "placeholder": placeholder
    })
}

/// 「MCP 审计」Tab：展示最近 100 条 `tools/call` 记录（时间、客户端、工具、成败、耗时与参数/错误摘要）。
/// 进入 Tab 或点「刷新记录」时读取 `<数据目录>/mcp-audit.jsonl`。
fn audit_tab_nodes(app: &App) -> Vec<Value> {
    let path = crate::audit::audit_path(&app.data_base());
    let mut nodes = vec![
        json!({ "type": "heading", "text": "MCP 调用审计" }),
        muted("Agent 通过内嵌 MCP（--mcp）调用 tools/call 时自动记录：时间（UTC）、客户端、工具、结果、耗时与参数/错误摘要。敏感参数（密码 / token 等）已脱敏为 ***。文件位于 <数据目录>/mcp-audit.jsonl（超过 5 MiB 轮转为 mcp-audit.1.jsonl），MCP 工具 get_audit_log 也可读取。"),
        row(vec![
            button("audit-refresh", "刷新记录", true),
            button("audit-open", "打开审计文件", false),
        ]),
        muted(&format!(
            "审计文件：{}  ·  当前展示最近 {} 条（最新在上）",
            path.display(),
            app.audit_entries.len()
        )),
    ];
    if app.audit_entries.is_empty() {
        nodes.push(muted(
            "暂无 MCP 调用记录：尚未有 Agent 通过内嵌 MCP 调用工具，或审计文件尚未生成。",
        ));
        return nodes;
    }
    let head: Vec<String> = ["时间(UTC)", "客户端", "工具", "结果", "耗时", "参数 / 错误摘要"]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    let body: Vec<Vec<String>> = app
        .audit_entries
        .iter()
        .rev()
        .map(|entry| {
            let ts = entry["ts"].as_u64().unwrap_or(0);
            let client = entry["client"].as_str().unwrap_or("unknown");
            let tool = entry["tool"].as_str().unwrap_or("");
            let ok = entry["ok"].as_bool().unwrap_or(false);
            let ms = entry["durationMs"].as_u64().unwrap_or(0);
            let detail = entry
                .get("error")
                .and_then(Value::as_str)
                .map(|err| format!("错误：{err}"))
                .unwrap_or_else(|| {
                    entry
                        .get("args")
                        .map(|args| compact_json(args))
                        .unwrap_or_default()
                });
            vec![
                crate::logbuf::line_time(ts),
                shorten(client, 40),
                tool.to_owned(),
                if ok { "✓ 成功" } else { "✗ 失败" }.to_owned(),
                format!("{ms} ms"),
                shorten(&detail, 160),
            ]
        })
        .collect();
    nodes.push(json!({ "type": "table", "head": head, "body": body }));
    nodes
}

/// 紧凑 JSON 文本。
fn compact_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

/// 按字符数截断并加省略号。
fn shorten(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let head: String = text.chars().take(max).collect();
    format!("{head}…")
}

/// 手动新增 / 修改数据库配置页面（表单值由 `winc/input` 维护在 `DbForm` 中）。
fn db_form_nodes(app: &App, form: &DbForm) -> Vec<Value> {
    let title = if form.editing_id.is_some() {
        "编辑数据库配置"
    } else {
        "新增数据库配置"
    };
    let mut nodes = vec![
        json!({ "type": "heading", "text": title }),
        muted("录入或修改连接信息后点「保存配置」，保存到本机 databases.json。此表单页不包含 Java 配置项。"),
        json!({ "type": "input", "id": "dbf-name", "label": "配置名称 *", "value": form.name, "placeholder": "例如：本地测试库" }),
        json!({
            "type": "select",
            "id": "dbf-kind",
            "label": "数据库引擎",
            "options": ["mysql", "postgres", "doris", "redis", "es"],
            "value": [form.kind.clone()]
        }),
        row(vec![
            json!({ "type": "input", "id": "dbf-host", "label": "数据库主机 *", "value": form.host, "placeholder": "127.0.0.1", "grow": true }),
            json!({ "type": "input", "id": "dbf-port", "label": "端口", "value": form.port, "placeholder": "3306 / 5432 / 9030 / 6379 / 9200" }),
        ]),
        row(vec![
            json!({ "type": "input", "id": "dbf-user", "label": "用户名（Redis / ES 可留空）", "value": form.user, "grow": true }),
            json!({
                "type": "input",
                "id": if form.password_visible { "dbf-password-visible" } else { "dbf-password" },
                "label": if form.password_visible { "密码（明文显示）" } else { "密码（输入时隐藏）" },
                "kind": if form.password_visible { "text" } else { "password" },
                "value": form.password,
                "grow": true
            }),
            json!({
                "type": "button",
                "id": "dbf-password-toggle",
                "text": if form.password_visible { "隐藏" } else { "显示" },
                "primary": false
            }),
        ]),
        db_database_field(form),
        json!({
            "type": "checkbox",
            "id": "dbf-ssh",
            "label": "使用 SSH 隧道连接（可选；与普通代理二选一）",
            "value": form.ssh_enabled
        }),
    ];
    if form.ssh_enabled {
        nodes.push(json!({ "type": "input", "id": "dbf-jump", "label": "SSH 跳板机 *", "value": form.jump, "placeholder": "user@jump-host" }));
        nodes.push(row(vec![
            json!({
                "type": "input",
                "id": if form.tunnel_password_visible { "dbf-tunnel-password-visible" } else { "dbf-tunnel-password" },
                "label": if form.tunnel_password_visible { "跳板机密码（可选，明文显示）" } else { "跳板机密码（可选，隐藏）" },
                "kind": if form.tunnel_password_visible { "text" } else { "password" },
                "value": form.tunnel_password,
                "placeholder": "不走密钥时使用（经 SSH_ASKPASS 认证）",
                "grow": true
            }),
            json!({
                "type": "button",
                "id": "dbf-tunnel-password-toggle",
                "text": if form.tunnel_password_visible { "隐藏" } else { "显示" },
                "primary": false
            }),
        ]));
        nodes.push(row(vec![
            json!({ "type": "input", "id": "dbf-jump-port", "label": "SSH 端口", "value": form.jump_port, "grow": true }),
            json!({ "type": "input", "id": "dbf-key", "label": "私钥路径（可选）", "value": form.key, "grow": true }),
        ]));
        nodes.push(row(vec![
            json!({ "type": "input", "id": "dbf-to-host", "label": "隧道目标主机（缺省同主机）", "value": form.to_host, "grow": true }),
            json!({ "type": "input", "id": "dbf-to-port", "label": "隧道目标端口（缺省同端口）", "value": form.to_port, "grow": true }),
        ]));
    }
    nodes.push(json!({
        "type": "checkbox",
        "id": "dbf-proxy",
        "label": "使用普通代理（SOCKS5 / HTTP CONNECT，可选；与 SSH 隧道二选一）",
        "value": form.proxy_enabled
    }));
    if form.proxy_enabled {
        nodes.push(row(vec![
            json!({
                "type": "select",
                "id": "dbf-proxy-kind",
                "label": "代理类型",
                "options": ["socks5", "http"],
                "value": [form.proxy_kind.clone()]
            }),
            json!({ "type": "input", "id": "dbf-proxy-host", "label": "代理主机 *", "value": form.proxy_host, "placeholder": "127.0.0.1", "grow": true }),
            json!({ "type": "input", "id": "dbf-proxy-port", "label": "代理端口", "value": form.proxy_port, "placeholder": "1080 / 8080" }),
        ]));
        nodes.push(row(vec![
            json!({ "type": "input", "id": "dbf-proxy-user", "label": "代理用户名（可选）", "value": form.proxy_user, "grow": true }),
            json!({
                "type": "input",
                "id": if form.proxy_password_visible { "dbf-proxy-password-visible" } else { "dbf-proxy-password" },
                "label": if form.proxy_password_visible { "代理密码（可选，明文显示）" } else { "代理密码（可选，隐藏）" },
                "kind": if form.proxy_password_visible { "text" } else { "password" },
                "value": form.proxy_password,
                "grow": true
            }),
            json!({
                "type": "button",
                "id": "dbf-proxy-password-toggle",
                "text": if form.proxy_password_visible { "隐藏" } else { "显示" },
                "primary": false
            }),
        ]));
        nodes.push(muted("代理视角的目标地址即上方「数据库主机 : 端口」的配置值。"));
    }
    let form_testing = app.db_testing.contains("form");
    nodes.push(row(vec![
        button("db-form-save", "保存配置", true),
        toggle_button(
            "db-form-test",
            if form_testing { "测试中…" } else { "测试连接" },
            false,
            form_testing,
        ),
        button("db-form-cancel", "取消", false),
    ]));
    nodes.extend(db_test_nodes(app, "form"));
    nodes.push(muted(
        "提示：密码以本地明文保存在插件数据目录 databases.json（本机单用户工具）；密码框旁「显示」/「隐藏」可切换明文查看；「测试连接」只检查连通性，不会保存配置。",
    ));
    nodes
}
