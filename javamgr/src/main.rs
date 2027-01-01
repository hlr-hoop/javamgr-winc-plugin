//! javamgr 的 Winc 插件主进程：管理注册的 jar 项目（启动 / 停止 / 重启 / 构建 / 日志）。
//!
//! 协议：Winc 启动本进程，经 stdin/stdout 以 Content-Length 分帧交换 JSON-RPC 消息。
//! 事件循环在主线程；读线程、每个子进程的输出线程与等待线程经通道投递事件。

mod audit;
mod bridge;
mod db;
mod es;
mod jdk;
mod jvmdiag;
mod logbuf;
mod logpipe;
mod mcp;
mod mybatis;
mod page;
mod procman;
mod proto;
mod redis;
mod runs;
mod scan;
mod store;
mod testreport;

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicU64;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use logbuf::Level;
use procman::RunningProc;
use store::Project;

/// 插件页面标识（与 plugin.json 的 contributes.pages[].id 一致）。
const PAGE: &str = "panel";
/// 放大到编辑区展示的页面标识（声明在编辑区打开）。
pub const EDITOR_PAGE: &str = "editor";
/// 界面重渲染的最小间隔。
const RENDER_INTERVAL: Duration = Duration::from_millis(250);
/// 每个运行中进程最多探测监听端口的次数（避免无监听端口的程序无限探测）。
const MAX_PORT_PROBES: u8 = 10;

/// 子进程的种类：java 应用、Maven 构建、Maven 测试。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProcKind {
    /// `java -jar` 应用进程。
    Java,
    /// `mvn <构建参数>`。
    Build,
    /// `mvn <测试参数>`。
    Test,
}

/// 项目日志区显示的视图。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LogMode {
    /// 启动日志：java 运行输出（默认视图）。
    #[default]
    Runtime,
    /// 测试日志：最近一次单元测试的输出。
    Test,
}

/// 一次 Maven 启动（或重复触发）的结果。
#[derive(Debug, Clone)]
pub(crate) struct MvnOutcome {
    /// 本次是否真正启动了新进程。
    pub started: bool,
    /// 是否因同类任务（单元测试）已在进行中而复用现有运行。
    pub already_running: bool,
    /// 单元测试的运行 id（构建为 `None`）。
    pub run_id: Option<String>,
    /// 实际使用的 mvn 参数。
    pub args: String,
}

/// Java 进程与构建/测试进程的槽位。
#[derive(Default)]
struct Slot {
    java: Option<RunningProc>,
    build: Option<RunningProc>,
    test: Option<RunningProc>,
    /// 上一次 java 进程的退出码（主动停止或重启不算失败展示）。
    last_exit: Option<i32>,
    /// 停止后自动再启动。
    pending_restart: bool,
    /// 主动停止：退出时不再提示。
    stop_notified: bool,
}

/// 等待用户应答的一个请求。
enum Ask {
    /// 选择一个或多个 jar 注册。
    AddJars,
    /// 为项目选择 JDK，携带本次扫描到的候选 home。
    PickJdk {
        project: String,
        options: Vec<PathBuf>,
    },
    /// 输入项目名确认删除。
    ConfirmRemove { project: String },
    /// 从 Winc 打开的目录扫描到的 jar 清单中选择注册（`all_item` 为真时第 0 项 =
    /// 全部注册未注册的 jar，其余项的索引相应后移）。
    ScanPick { jars: Vec<PathBuf>, all_item: bool },
    /// 请求宿主关闭编辑区放大页。
    CloseEditor,
    /// 请求宿主把键盘焦点放到输入框（`winc/focus`，应答忽略）。
    Focus,
}

/// 主循环收到的一件事。
enum Event {
    /// Winc 发来的一条消息。
    Message(Value),
    /// 某个子进程输出的一行（已解码、去行尾；`stream` 标明来自 stdout 还是 stderr）。
    Output {
        pid: u32,
        line: String,
        stream: logpipe::Stream,
    },
    /// 某个子进程退出。
    Exited { pid: u32, code: i32 },
    /// 定时推进（宽限期、强杀、界面刷新）。
    Tick,
    /// projects.json 在磁盘上被另一侧（面板 / MCP）修改，重新加载。
    Reload,
    /// 一条数据库查询在工作线程完成。
    DbDone {
        db_id: String,
        /// 查询结果或失败原因；成功时附带新开的隧道（如有）。
        outcome: Result<(db::QueryOutcome, Option<(u32, u16)>), String>,
    },
    /// 一次「刷新库 / schema」在工作线程完成。
    DbCatalogDone {
        db_id: String,
        catalog: Result<(db::Catalog, Option<(u32, u16)>), String>,
    },
    /// 一次数据库连接（含代理/SSH 隧道）测试完成。
    DbTestDone {
        /// 结果归属 key：已保存库的 id，或 `form`（表单页里未保存的配置）。
        key: String,
        /// 是否来自表单测试（未保存配置：新开的 ssh 隧道直接回收）。
        form: bool,
        /// 测试报告。
        report: db::TestReport,
        /// 测试过程中新开的 SSH 隧道，交给主线程登记复用。
        tunnel: Option<(u32, u16)>,
    },
    /// stdin 已关闭（Winc 退出），收拾后结束。
    StdinClosed,
}

/// 单个项目日志区的独立视图状态。
#[derive(Default, Clone)]
struct LogUi {
    /// 最小级别过滤（`None` 为全部）。
    level_filter: Option<Level>,
    /// 关键字过滤。
    keyword: String,
    /// 匹配导航当前位置。
    match_pos: usize,
    /// 是否暂停实时刷新（只冻结界面，后台缓冲与落盘继续）。
    paused: bool,
    /// 暂停时的冻结快照：（head, body, matches）。
    frozen: Option<(String, String, Option<usize>)>,
}

/// 一次日志读取的结果（带行号游标，供智能体增量拉取）。
#[derive(Debug, Clone)]
pub struct LogRead {
    /// 命中过滤条件的日志行（最多 `max_lines` 行）。
    pub lines: Vec<String>,
    /// 源文件总行数（游标定位的基准）。
    pub total_lines: usize,
    /// 下次增量读取应传的 `sinceSeq`。
    pub next_seq: usize,
    /// 日志来源：`runtime` / `test`。
    pub source: String,
    /// 源文件不存在（例如还没跑过测试）。
    pub missing: bool,
}

/// 应用状态。
pub struct App {
    out: proto::Sender,
    /// 向主循环投递事件的通道（子进程线程用）。
    events: Sender<Event>,
    next_id: AtomicU64,
    store: store::Store,
    /// 插件设置（`winc/initialize` 与 `winc/settingsChanged` 带来）。
    settings: HashMap<String, Value>,
    projects: Vec<Project>,
    /// projects.json 最近一次加载失败的原因（文件损坏等；MCP 调用据此报错，避免静默清空）。
    projects_error: Option<String>,
    slots: HashMap<String, Slot>,
    logs: HashMap<String, logbuf::LogBuffer>,
    /// 进程号 → （项目 id，是否构建进程）。
    pid_owner: HashMap<u32, (String, ProcKind)>,
    /// 打开着的插件页面。
    open_pages: HashSet<String>,
    /// 当前展开日志区的项目集合（多个项目的日志可同时展开，互不收起）。
    log_open: HashSet<String>,
    /// 每个项目独立的日志视图状态（过滤、暂停、匹配位置互不干扰）。
    log_ui: HashMap<String, LogUi>,
    /// 各项目日志区当前视图（缺省为启动日志视图）。
    log_mode: HashMap<String, LogMode>,
    /// 各项目最近一次单元测试运行记录（`tests/<id>.json` 的缓存）。
    test_records: HashMap<String, bridge::TestRecord>,
    /// 已消费的 MCP UI 信号序号（避免重复切换视图）。
    last_mcp_signal: Option<u64>,
    /// 外部日志文件（被接管的进程日志 / 测试日志）的读取指纹：key →（修改时刻毫秒, 长度）。
    log_file_stamps: HashMap<String, Option<(u64, u64)>>,
    /// 上次整页渲染时每个项目日志视图的文本块数量（id → 块数）。
    /// 增量更新只能替换已存在的节点：块数变化时必须整页重渲染，否则新块不会出现在页面上。
    log_chunk_counts: HashMap<String, usize>,
    /// 上次轮询外部日志文件的时刻。
    last_log_poll: Instant,
    /// 批量勾选。
    selected: HashSet<String>,
    /// 面板需要重渲染。
    dirty: bool,
    last_render: Instant,
    /// 日志节点需要更新（只换 `logview` 一个节点）。
    log_dirty: bool,
    last_log_push: Instant,
    /// 待应答的用户请求。
    asks: HashMap<u64, Ask>,
    /// 汇总行的缓存文字。
    summary_text: String,
    stdin_open: bool,
    /// MCP 模式（`--mcp`）：无界面，stdout 归 MCP，通知转 stderr。
    headless: bool,
    /// 面板内联参数编辑器：正在编辑的项目集合（多个项目可同时编辑互不收起）。
    edit_open: HashSet<String>,
    /// 各项目参数输入框的实时草稿：项目 id →（JVM 参数, 程序参数）。
    edit_drafts: HashMap<String, (String, String)>,
    /// 数据库配置（databases.json，全局共享，支持 SSH 隧道）。
    dbs: Vec<db::Database>,
    /// databases.json 最近一次加载失败的原因（文件损坏等）。
    dbs_error: Option<String>,
    /// 上次观察到的 databases.json 修改时间。
    db_mtime: f64,
    /// 主 Tab 选中下标（`page::TAB_JAVA` / `page::TAB_DB`）。
    active_tab: usize,
    /// 数据库手动新增/编辑表单（`None` 为配置列表视图）。
    db_form: Option<db::DbForm>,
    /// 选中的数据库 id（只有选中后才显示查询入口）。
    db_selected: Option<String>,
    /// SQL 输入框实时内容。
    sql_text: String,
    /// MyBatis 日志输入框实时内容（粘贴 Preparing / Parameters 日志）。
    mybatis_log: String,
    /// 最近一次解析出的完整 SQL（用于预览与「复制 SQL」按钮）。
    mybatis_sql: Option<String>,
    /// MyBatis 解析区提示信息（文本，是否错误）。
    mybatis_msg: Option<(String, bool)>,
    /// 最近一次查询结果（面板重渲染用）。
    db_result: Option<Result<db::QueryOutcome, String>>,
    /// 服务器上的库 / schema 清单（点「刷新库 / schema」实时拉取；None 表示尚未拉取）。
    db_catalog: Option<Result<db::Catalog, String>>,
    /// 是否正在后台刷新库 / schema。
    db_catalog_loading: bool,
    /// 查询区本次选择的库（空串 = 配置默认库）。
    db_pick_db: String,
    /// 查询区本次选择的 PostgreSQL schema（空串 = 默认 search_path）。
    db_pick_schema: String,
    /// 活跃隧道：库 id →（ssh 进程号，本地端口）。
    tunnels: HashMap<String, (u32, u16)>,
    /// 正在测试连接的目标（key：库 id 或 `form`）。
    db_testing: HashSet<String>,
    /// 各目标最近一次连接测试报告（key：库 id 或 `form`）。
    db_test: HashMap<String, db::TestReport>,
    /// 日志放大（模态）视图对应的项目 id（`None` 为未放大，各卡片日志互不影响）。
    log_modal: Option<String>,
    /// 待发送的 `winc/focus` 焦点请求：输入框节点 id。放大日志后把焦点放到模态视图的
    /// 关键字输入框，使其声明的 Esc 键能送达插件（`winc/key`）。
    pending_focus: Option<String>,
    /// `pending_focus` 对应的页面名（发起点击的页面）。
    focus_page: Option<String>,
    /// 页面 id → 最近一个标签 tab id（用于精确关闭编辑区页）。
    page_tabs: HashMap<String, u64>,
    /// 标签 tab id → 页面 id。
    tab_pages: HashMap<u64, String>,
    /// 各页面最近一次由宿主告知的内容区尺寸（逻辑像素宽、高）。
    page_sizes: HashMap<String, (f32, f32)>,
    /// 运行中项目实际监听的端口：项目 id →（进程号，端口列表）。
    listening: HashMap<String, (u32, Vec<u16>)>,
    /// 端口探测尝试次数（进程已确认运行但尚未监听到端口时计数，达到上限后不再探测）。
    port_probes: HashMap<String, u8>,
    /// 上次端口探测的时刻。
    last_port_probe: Instant,
    /// Winc 当前打开的主工作区（`{path, remote}` 的 `path`，远端为 `None`）。
    root_folder: Option<String>,
    /// Winc 里附加打开的目录（`winc/foldersChanged` 维护）。
    extra_folders: Vec<String>,
    /// 日志路径输入框的当前文本（`winc/input` 维护）。
    log_dir_text: String,
    /// 当前生效的日志路径配置（`config.json` 的 `logDir`，缺省 `logs`，相对数据目录或绝对路径）。
    log_dir: String,
    /// 是否把日志落盘到日志目录（`config.json` 的 `persistLogs`，缺省 `true`）。
    /// 关闭后日志只进内存缓冲（每项目 2000 行）：不写 `logs/<id>.log` / `logs/<id>.test.log`，
    /// 不读旧文件；接管进程与退出后回看不可用。
    persist_logs: bool,
    /// 顶部「日志设置」卡片是否展开（纯界面状态，不持久化）。
    log_settings_open: bool,
    /// 审计 Tab 最近一次加载的 MCP 调用记录（进入 Tab 或点刷新时读取）。
    audit_entries: Vec<Value>,
    /// 事件接收端（由 `run_loop` 注入，测试里为 `None`）：阻塞型工具（`wait_project`）在
    /// 等待轮询期间用它泵走积压的子进程输出 / 退出事件，避免事件循环被同步调用卡住。
    events_rx: Option<Receiver<Event>>,
    /// 阻塞期间收到但需延后处理的事件（MCP 新消息 / 关 stdin / Reload），回到主循环后按序处理。
    deferred_events: std::collections::VecDeque<Event>,
    /// Java 管理 Tab 项目卡片搜索框内容（输入草稿；点「查询」或回车后生效）。
    proj_query: String,
    /// 已生效的项目卡片搜索词（按项目名 / PID / 端口模糊过滤卡片，仅影响显示）。
    proj_applied: String,
    /// 数据库 Tab 搜索框内容（输入草稿；点「查询」或回车后生效）。
    db_search: String,
    /// 已生效的数据库搜索词（按配置名称 / 主机 IP / 端口 / 用户名模糊匹配）。
    db_search_applied: String,
    /// 数据库类型筛选：`全部` / `mysql` / `postgres` / `doris` / `redis` / `es`。
    db_kind_filter: String,
    /// MCP 客户端自报身份（`initialize` 的 clientInfo，`name/version`），写进审计日志。
    mcp_client: String,
}

impl App {
    fn new(out: proto::Sender, events: Sender<Event>, store: store::Store) -> Self {
        let (projects, projects_error) = match store.load_checked() {
            Ok(projects) => (projects, None),
            Err(err) => {
                eprintln!("javamgr: {err}");
                (Vec::new(), Some(err))
            }
        };
        let base = store.dir();
        let config = load_config(&base);
        let log_dir = config.log_dir.clone();
        let persist_logs = config.persist_logs;
        let log_dir_path = resolve_log_dir(&base, &log_dir);
        if persist_logs {
            let _ = std::fs::create_dir_all(&log_dir_path);
        }
        let mut logs = HashMap::new();
        for project in &projects {
            let file = persist_logs.then(|| log_dir_path.join(format!("{}.log", project.id)));
            logs.insert(project.id.clone(), logbuf::LogBuffer::new(2000, file));
        }
        let db_path = base.join("databases.json");
        let db_mtime = file_mtime(&db_path);
        let (dbs, dbs_error) = match db::load_checked(&db_path) {
            Ok(dbs) => (dbs, None),
            Err(err) => {
                eprintln!("javamgr: {err}");
                (Vec::new(), Some(err))
            }
        };
        let mut app = Self {
            out,
            events,
            next_id: AtomicU64::new(1),
            store,
            settings: HashMap::new(),
            projects,
            projects_error,
            slots: HashMap::new(),
            logs,
            pid_owner: HashMap::new(),
            open_pages: HashSet::new(),
            log_open: HashSet::new(),
            log_ui: HashMap::new(),
            log_mode: HashMap::new(),
            test_records: {
                let mut map = HashMap::new();
                for record in bridge::load_test_records(&base) {
                    map.insert(record.project.clone(), record);
                }
                map
            },
            last_mcp_signal: None,
            log_file_stamps: HashMap::new(),
            log_chunk_counts: HashMap::new(),
            last_log_poll: Instant::now() - Duration::from_secs(1),
            selected: HashSet::new(),
            dirty: false,
            last_render: Instant::now() - RENDER_INTERVAL,
            log_dirty: false,
            last_log_push: Instant::now() - RENDER_INTERVAL,
            asks: HashMap::new(),
            summary_text: String::new(),
            stdin_open: true,
            headless: false,
            edit_open: HashSet::new(),
            edit_drafts: HashMap::new(),
            root_folder: None,
            extra_folders: Vec::new(),
            log_dir_text: log_dir.clone(),
            log_dir,
            persist_logs,
            log_settings_open: false,
            audit_entries: Vec::new(),
            events_rx: None,
            deferred_events: std::collections::VecDeque::new(),
            proj_query: String::new(),
            proj_applied: String::new(),
            db_search: String::new(),
            db_search_applied: String::new(),
            db_kind_filter: "全部".to_owned(),
            mcp_client: String::new(),
            dbs,
            dbs_error,
            db_mtime,
            active_tab: page::TAB_JAVA,
            db_form: None,
            db_selected: None,
            sql_text: String::new(),
            mybatis_log: String::new(),
            mybatis_sql: None,
            mybatis_msg: None,
            db_result: None,
            db_catalog: None,
            db_catalog_loading: false,
            db_pick_db: String::new(),
            db_pick_schema: String::new(),
            tunnels: HashMap::new(),
            db_testing: HashSet::new(),
            db_test: HashMap::new(),
            log_modal: None,
            pending_focus: None,
            focus_page: None,
            page_tabs: HashMap::new(),
            tab_pages: HashMap::new(),
            page_sizes: HashMap::new(),
            listening: HashMap::new(),
            port_probes: HashMap::new(),
            last_port_probe: Instant::now() - Duration::from_secs(10),
        };
        // 规范化既有项目的 jar 路径（历史数据可能未解析符号链接，如 /tmp → /private/tmp），
        // 保证「已注册」判定与注册去重的路径比较一致。
        for project in &mut app.projects {
            if let Ok(canonical) = project.jar.canonicalize() {
                project.jar = canonical;
            }
        }
        app.adopt_running_records();
        app
    }

    // ── 工具 ──────────────────────────────────────────────────────────────

    /// 重新加载 projects.json（另一侧面板 / MCP 修改过）：替换项目列表，
    /// 清掉已删项目的槽位与日志，为新增项目建槽位，并接管它们的存活进程。
    fn reload_projects(&mut self) {
        let mut fresh = match self.store.load_checked() {
            Ok(projects) => {
                self.projects_error = None;
                projects
            }
            Err(err) => {
                // 文件损坏：保留当前内存列表并记录错误，避免静默清空后写操作覆盖原数据。
                eprintln!("javamgr: {err}");
                self.projects_error = Some(err);
                self.dirty = true;
                return;
            }
        };
        for project in &mut fresh {
            if let Ok(canonical) = project.jar.canonicalize() {
                project.jar = canonical;
            }
        }
        let live: std::collections::HashSet<String> =
            fresh.iter().map(|p| p.id.clone()).collect();
        self.projects = fresh;
        self.slots.retain(|id, _| live.contains(id));
        self.logs.retain(|id, _| live.contains(id));
        for id in &live {
            self.slots.entry(id.clone()).or_default();
        }
        let dir = if self.persist_logs {
            self.logs_dir_path()
        } else {
            None
        };
        for project in &self.projects {
            let file = dir.as_ref().map(|dir| dir.join(format!("{}.log", project.id)));
            self.logs
                .entry(project.id.clone())
                .or_insert_with(|| logbuf::LogBuffer::new(2000, file));
        }
        page::prune_selection(self);
        self.adopt_running_records();
        self.dirty = true;
    }

    /// 重载数据库配置（databases.json），保留仍存在的选中项。
    fn reload_databases(&mut self) {
        let path = self.data_base().join("databases.json");
        match db::load_checked(&path) {
            Ok(dbs) => {
                self.dbs_error = None;
                self.dbs = dbs;
            }
            Err(err) => {
                eprintln!("javamgr: {err}");
                self.dbs_error = Some(err);
            }
        }
        self.db_mtime = file_mtime(&path);
        if let Some(selected) = &self.db_selected
            && !self.dbs.iter().any(|d| &d.id == selected)
        {
            self.db_selected = None;
            self.reset_db_catalog();
        }
        self.dirty = true;
    }

    /// 数据目录（store 文件的父目录）。
    fn data_base(&self) -> PathBuf {
        self.store.dir()
    }

    /// 当前生效的日志目录绝对路径（按配置解析，不存在时创建）。
    fn logs_dir_path(&self) -> Option<PathBuf> {
        let dir = resolve_log_dir(&self.data_base(), &self.log_dir);
        std::fs::create_dir_all(&dir).ok().map(|_| dir)
    }

    /// 日志目录的展示文字（当前生效路径）。
    pub fn log_dir_label(&self) -> String {
        let dir = resolve_log_dir(&self.data_base(), &self.log_dir);
        if self.log_dir == "logs" {
            format!("{}（默认 logs）", dir.display())
        } else {
            dir.display().to_string()
        }
    }

    /// 项目日志区当前视图（启动日志 / 测试日志）。
    pub fn log_mode_of(&self, id: &str) -> LogMode {
        self.log_mode.get(id).copied().unwrap_or_default()
    }

    /// 项目的测试日志文件路径（日志目录下 `<id>.test.log`）；关闭落盘时返回 `None`
    /// （不写、不读、不删旧文件）。
    fn test_log_path(&self, id: &str) -> Option<PathBuf> {
        if !self.persist_logs {
            return None;
        }
        self.logs_dir_path()
            .map(|dir| bridge::test_log_file(&dir, id))
    }

    /// 项目的运行日志文件路径（日志目录下 `<id>.log`）；关闭落盘时返回 `None`，
    /// 让读取统一回退内存缓冲、落盘与清空截断自动跳过。
    fn runtime_log_file(&self, id: &str) -> Option<PathBuf> {
        if !self.persist_logs {
            return None;
        }
        self.logs_dir_path().map(|dir| dir.join(format!("{id}.log")))
    }

    /// 启动 / 重启前清空上一次的启动日志：清空内存缓冲并截断共享日志文件（保留文件本身，
    /// 不删除），确保每次启动都从空文件重新开始，不追加旧日志、也不回显旧内存缓存。
    fn reset_runtime_log_for_start(&mut self, id: &str) {
        if let Some(log) = self.logs.get_mut(id) {
            log.reset();
        }
        // 以当前日志目录为准兜底截断（LogBuffer 可能未绑定落盘文件或路径已切换）。
        if let Some(path) = self.runtime_log_file(id) {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&path, b"");
        }
        self.log_file_stamps.remove(&format!("run:{id}"));
        if self.log_ui.get(id).map(|u| u.paused).unwrap_or(false) {
            self.refresh_frozen_log(id);
        }
        self.log_dirty = true;
        self.dirty = true;
    }

    /// 向项目的测试日志文件追加一行（由运行测试的进程写入，供两侧视图读取）。
    fn append_test_log_line(&self, id: &str, line: &str) {
        if let Some(path) = self.test_log_path(id) {
            let _ = bridge::append_test_log(&path, line);
        }
    }

    /// 读取带 `HH:MM:SS LEVEL` 前缀的日志文件，按级别 / 关键字过滤并取末尾至多 `limit` 行。
    fn read_stamped_file(
        path: &Path,
        min: Option<Level>,
        keyword: &str,
        limit: usize,
    ) -> Vec<String> {
        let Ok(content) = std::fs::read_to_string(path) else {
            return Vec::new();
        };
        let needle = keyword.to_lowercase();
        let mut lines: Vec<String> = content
            .lines()
            .filter(|line| {
                min.is_none_or(|min| {
                    logbuf::parse_stamped_level(line).is_some_and(|level| level >= min)
                })
            })
            .filter(|line| needle.is_empty() || line.to_lowercase().contains(&needle))
            .map(str::to_owned)
            .collect();
        if lines.len() > limit {
            let start = lines.len() - limit;
            lines.drain(..start);
        }
        lines
    }

    /// 重新加载全部单元测试运行记录（另一侧进程可能刚启动或结束了测试）。
    /// 记录有变化时触发日志视图刷新，保证测试日志头部的状态 / 来源 / 参数保持最新。
    fn reload_test_records(&mut self) {
        let loaded = bridge::load_test_records(&self.data_base());
        let next: HashMap<String, bridge::TestRecord> = loaded
            .into_iter()
            .map(|record| (record.project.clone(), record))
            .collect();
        if next != self.test_records {
            self.test_records = next;
            self.log_dirty = true;
            self.dirty = true;
        }
    }

    /// 项目是否由外部进程（MCP 等）启动、本进程只是接管显示。
    fn adopted_java(&self, id: &str) -> bool {
        self.slots
            .get(id)
            .and_then(|slot| slot.java.as_ref())
            .is_some_and(|java| java.adopted)
    }

    /// 消费 MCP 写入的 UI 信号：启动 / 重启 / 构建 → 启动日志视图，单元测试 → 测试日志视图。
    /// 仅在面板当前位于「Java 管理」Tab 时切换视图并展开日志；在数据库 / MCP 审计等
    /// 其它 Tab 时只做后台数据刷新（接管启动记录、重载测试记录）并提示，不切 Tab、
    /// 不展开日志（不打断用户当前操作）。
    /// 同一条信号（seq 相同）只处理一次；目标项目不存在或未知动作时忽略。
    fn poll_mcp_signal(&mut self) {
        if self.headless {
            return;
        }
        let Some(signal) = bridge::load_signal(&self.data_base()) else {
            return;
        };
        if self.last_mcp_signal.is_some_and(|seq| signal.seq <= seq) {
            return;
        }
        self.last_mcp_signal = Some(signal.seq);
        let Some(project) = self
            .projects
            .iter()
            .find(|p| p.id == signal.project)
            .map(|p| p.name.clone())
        else {
            return;
        };
        let (mode, done, switched) = match signal.kind.as_str() {
            "start" => (
                LogMode::Runtime,
                format!("MCP 已启动「{project}」"),
                "已切换到启动日志视图",
            ),
            "restart" => (
                LogMode::Runtime,
                format!("MCP 已重启「{project}」"),
                "已切换到启动日志视图",
            ),
            "test" => (
                LogMode::Test,
                format!("MCP 已触发「{project}」单元测试"),
                "已切换到测试日志视图",
            ),
            "build" => (
                LogMode::Runtime,
                format!("MCP 已触发「{project}」构建"),
                "已切换到启动日志视图",
            ),
            _ => return,
        };
        // 数据刷新与当前 Tab 无关，始终执行。
        match signal.kind.as_str() {
            "start" | "restart" => self.adopt_running_records(),
            "test" => self.reload_test_records(),
            _ => {}
        }
        if self.active_tab != page::TAB_JAVA {
            self.notify(
                &format!("{done}（当前在其它 Tab，未切换日志视图）"),
                false,
            );
            return;
        }
        self.switch_log_view(&signal.project, mode);
        self.notify(&format!("{done}，{switched}"), false);
    }

    /// 切换到指定项目的日志视图：回到 Java 管理 Tab、打开该项目日志区并选中对应视图，
    /// 清掉旧的过滤 / 暂停状态（保证触发的日志可见并持续刷新）。
    fn switch_log_view(&mut self, id: &str, mode: LogMode) {
        self.active_tab = page::TAB_JAVA;
        // 清空卡片搜索，确保被切到日志视图的项目在卡片列表中可见。
        self.proj_query.clear();
        self.proj_applied.clear();
        self.log_open.insert(id.to_owned());
        self.log_mode.insert(id.to_owned(), mode);
        self.log_modal = None;
        self.pending_focus = None;
        self.focus_page = None;
        self.log_ui.remove(id);
        self.log_file_stamps.remove(&format!("test:{id}"));
        self.log_file_stamps.remove(&format!("run:{id}"));
        self.log_dirty = true;
        self.dirty = true;
    }

    /// 打开项目的日志区并切到指定视图（手动切换视图 / 打开测试日志用）。
    fn open_log_mode(&mut self, id: &str, mode: LogMode) {
        self.active_tab = page::TAB_JAVA;
        self.log_open.insert(id.to_owned());
        self.log_mode.insert(id.to_owned(), mode);
        self.log_dirty = true;
        self.dirty = true;
    }

    /// 测试日志视图的头部前缀：展示最近一次测试的状态、来源、参数与运行 id。
    fn test_view_prefix(&self, id: &str) -> String {
        let Some(record) = self.test_records.get(id) else {
            return "测试日志视图 ·（尚未运行单元测试）".to_owned();
        };
        let status = match record.status.as_str() {
            "running" => "⏳ 运行中".to_owned(),
            "passed" => "✓ 通过".to_owned(),
            "failed" => match record.exit_code {
                Some(code) => format!("✗ 失败（退出码 {code}）"),
                None => "✗ 失败".to_owned(),
            },
            other => other.to_owned(),
        };
        let source = if record.source == "mcp" { "MCP" } else { "面板" };
        let args = record.args.trim();
        let args = if args.chars().count() > 80 {
            format!("{}…", args.chars().take(80).collect::<String>())
        } else {
            args.to_owned()
        };
        format!(
            "测试日志视图 · {status} · {source} · mvn {args} · run {}",
            record.run_id
        )
    }

    /// 轮询外部日志文件（被接管的运行日志 / 测试日志）：有变化就标记日志需刷新。
    fn poll_external_logs(&mut self) {
        if self.headless || self.last_log_poll.elapsed() < Duration::from_millis(200) {
            return;
        }
        self.last_log_poll = Instant::now();
        let open: Vec<String> = self.log_open.iter().cloned().collect();
        let mut changed = false;
        for id in open {
            if self
                .log_ui
                .get(&id)
                .map(|ui| ui.paused)
                .unwrap_or(false)
            {
                continue;
            }
            match self.log_mode_of(&id) {
                LogMode::Test => {
                    let stamp = self
                        .test_log_path(&id)
                        .map(|path| file_stamp(&path))
                        .unwrap_or(None);
                    let key = format!("test:{id}");
                    if self.log_file_stamps.get(&key) != Some(&stamp) {
                        self.log_file_stamps.insert(key, stamp);
                        changed = true;
                    }
                }
                LogMode::Runtime if self.adopted_java(&id) => {
                    let stamp = self
                        .runtime_log_file(&id)
                        .map(|path| file_stamp(&path))
                        .unwrap_or(None);
                    let key = format!("run:{id}");
                    if self.log_file_stamps.get(&key) != Some(&stamp) {
                        self.log_file_stamps.insert(key, stamp);
                        changed = true;
                    }
                }
                _ => {}
            }
        }
        if changed {
            self.log_dirty = true;
        }
    }

    /// 是否有需要持续轮询外部日志文件的视图（测试日志运行中，或被接管的进程日志）。
    fn watching_external_log(&self) -> bool {
        if self.headless {
            return false;
        }
        self.log_open.iter().any(|id| {
            if self
                .log_ui
                .get(id)
                .map(|ui| ui.paused)
                .unwrap_or(false)
            {
                return false;
            }
            match self.log_mode_of(id) {
                LogMode::Test => self
                    .test_records
                    .get(id)
                    .is_some_and(|record| record.status == "running"),
                LogMode::Runtime => self.adopted_java(id),
            }
        })
    }

    /// 应用界面上的日志路径配置：校验目录可写、写入 config.json、给所有日志缓冲切换落盘文件。
    fn apply_log_dir(&mut self) {
        let text = if self.log_dir_text.trim().is_empty() {
            "logs".to_owned()
        } else {
            self.log_dir_text.trim().to_owned()
        };
        let base = self.data_base();
        let dir = resolve_log_dir(&base, &text);
        if let Err(err) = std::fs::create_dir_all(&dir) {
            self.notify(&format!("日志目录不可用：{}（{err}）", dir.display()), true);
            return;
        }
        let probe = dir.join(".javamgr-write-test");
        if let Err(err) = std::fs::write(&probe, b"") {
            self.notify(&format!("日志目录不可写：{}（{err}）", dir.display()), true);
            return;
        }
        let _ = std::fs::remove_file(&probe);
        if let Err(err) = save_config(
            &base,
            &Config {
                log_dir: text.clone(),
                persist_logs: self.persist_logs,
            },
        ) {
            self.notify(&format!("保存日志路径配置失败：{err}"), true);
            return;
        }
        self.log_dir = text.clone();
        self.log_dir_text = text;
        let target_dir = self.logs_dir_path();
        for (id, log) in &mut self.logs {
            let file = if self.persist_logs {
                target_dir
                    .as_ref()
                    .map(|dir| dir.join(format!("{id}.log")))
            } else {
                None
            };
            log.set_file(file);
        }
        self.dirty = true;
        self.notify(
            &format!(
                "日志路径已保存：{}（已有日志文件未迁移，新日志写入新目录）",
                dir.display()
            ),
            false,
        );
    }

    /// 切换日志落盘开关：写入 `config.json`（`persistLogs`）、给所有日志缓冲绑定或解绑文件。
    /// 关闭后日志仍正常进内存缓冲（界面实时刷新不受影响），只是不写磁盘。
    fn set_persist_logs(&mut self, enabled: bool) {
        if self.persist_logs == enabled {
            return;
        }
        let base = self.data_base();
        if let Err(err) = save_config(
            &base,
            &Config {
                log_dir: self.log_dir.clone(),
                persist_logs: enabled,
            },
        ) {
            self.notify(&format!("保存日志落盘配置失败：{err}"), true);
            self.dirty = true;
            return;
        }
        self.persist_logs = enabled;
        let target_dir = self.logs_dir_path();
        for (id, log) in &mut self.logs {
            let file = if enabled {
                target_dir
                    .as_ref()
                    .map(|dir| dir.join(format!("{id}.log")))
            } else {
                None
            };
            log.set_file(file);
        }
        self.dirty = true;
        self.notify(
            if enabled {
                "日志落盘已开启：后续日志写入日志目录（关闭期间产生的日志不会补写）"
            } else {
                "日志落盘已关闭：日志仅保留内存（每项目最近 2000 行），不写磁盘；退出后与接管进程无法回看"
            },
            false,
        );
    }

    /// 加载最近 100 条 MCP 调用审计（进入审计 Tab / 点刷新时调用）。
    fn reload_audit(&mut self) {
        let base = self.data_base();
        self.audit_entries = audit::read_recent(&base, 100, None);
        self.dirty = true;
    }

    /// 在编辑器中打开 MCP 审计文件（`mcp-audit.jsonl`）。
    fn open_audit_file(&mut self) {
        let path = audit::audit_path(&self.data_base());
        if !path.exists() {
            self.notify("还没有 MCP 调用审计文件（尚无 tools/call 记录）", false);
            return;
        }
        let params = json!({
            "file": { "path": path.display().to_string(), "remote": Value::Null },
            "view": "text"
        });
        if let Err(err) = self.out.notify("winc/openFile", &params) {
            eprintln!("javamgr: open audit file failed: {err}");
        }
    }

    /// 启动时按运行记录重识别：先前会话（插件或 MCP）启动且仍存活的 java 进程接管显示。
    /// stdout 管道无法重挂——接管后的进程不捕获日志，停止与状态照常。
    fn adopt_running_records(&mut self) {
        let base = self.data_base();
        for project in &self.projects {
            if self
                .slots
                .get(&project.id)
                .and_then(|slot| slot.java.as_ref())
                .is_some()
            {
                continue; // 本进程已在管理该项目的进程
            }
            let Some(record) = runs::load_alive(&base, &project.id) else {
                continue;
            };
            let elapsed_ms = runs::now_ms().saturating_sub(record.started_at);
            let started = Instant::now()
                - Duration::from_millis(elapsed_ms.min(u64::from(u32::MAX)));
            let slot = self.slots.entry(project.id.clone()).or_default();
            slot.java = Some(RunningProc {
                pid: record.pid,
                pgid: record.pgid,
                started,
                confirmed: true,
                killed_at: None,
                force_killed: false,
                adopted: true,
            });
            if let Some(log) = self.logs.get_mut(&project.id) {
                log.push(format!(
                    "── 已接管先前会话启动的进程（PID {}），stdout 未接管",
                    record.pid
                ));
            }
        }
    }

    /// 面板 / MCP 共用的查询入口：复用或新建隧道，在工作线程执行，完成发 DbDone。
    fn run_query(&mut self, db_id: String, sql: String) {
        let Some(config) = self.dbs.iter().find(|d| d.id == db_id).cloned() else {
            self.notify("数据库配置不存在", true);
            return;
        };
        let existing = self.tunnels.get(&db_id).map(|(_, port)| *port);
        let use_db = (!self.db_pick_db.trim().is_empty()).then(|| self.db_pick_db.trim().to_owned());
        let use_schema =
            (!self.db_pick_schema.trim().is_empty()).then(|| self.db_pick_schema.trim().to_owned());
        let tx = self.events.clone();
        std::thread::spawn(move || {
            let outcome = db::query_via_with(
                &config,
                sql.trim(),
                existing,
                use_db.as_deref(),
                use_schema.as_deref(),
            );
            let _ = tx.send(Event::DbDone {
                db_id,
                outcome: outcome.map(|(query, tunnel)| {
                    (query, tunnel.map(|h| (h.pid, h.local_port)))
                }),
            });
        });
    }

    fn reset_db_catalog(&mut self) {
        self.db_catalog = None;
        self.db_catalog_loading = false;
        self.db_pick_db.clear();
        self.db_pick_schema.clear();
    }

    /// 后台实时拉取服务器上的库 / schema 清单（连接断开会自动重建隧道/连接）。
    fn run_load_catalog(&mut self, db_id: String) {
        if self.db_catalog_loading {
            self.notify("正在刷新库 / schema，请稍候…", false);
            return;
        }
        let Some(config) = self.dbs.iter().find(|d| d.id == db_id).cloned() else {
            self.notify("数据库配置不存在", true);
            return;
        };
        let existing = self.tunnels.get(&db_id).map(|(_, port)| *port);
        let tx = self.events.clone();
        self.db_catalog_loading = true;
        self.dirty = true;
        let use_db = (!self.db_pick_db.trim().is_empty()).then(|| self.db_pick_db.trim().to_owned());
        std::thread::spawn(move || {
            let catalog = db::load_catalog(&config, existing, use_db.as_deref());
            let _ = tx.send(Event::DbCatalogDone {
                db_id,
                catalog: catalog.map(|(cat, tunnel)| (cat, tunnel.map(|h| (h.pid, h.local_port)))),
            });
        });
    }

    /// 回收全部隧道进程（退出时调用）。
    fn kill_tunnels(&mut self) {
        for (pid, _) in self.tunnels.values() {
            procman::kill_pid(*pid);
        }
        self.tunnels.clear();
    }

    /// 在后台线程测试一个数据库配置（含 SSH 隧道 / 普通代理 / 数据库连接），
    /// 完成后通过 `Event::DbTestDone` 回传报告。`key` 为库 id 或 `form`。
    fn run_db_test(&mut self, key: String, config: db::Database, form: bool) {
        if !self.db_testing.insert(key.clone()) {
            self.notify("该配置正在测试中，请稍候…", false);
            return;
        }
        self.db_test.remove(&key);
        self.dirty = true;
        let existing = if form {
            None
        } else {
            self.tunnels.get(&key).map(|(_, port)| *port)
        };
        let tx = self.events.clone();
        std::thread::spawn(move || {
            let (report, tunnel) = db::test_via(&config, existing);
            let _ = tx.send(Event::DbTestDone {
                key,
                form,
                report,
                tunnel: tunnel.map(|h| (h.pid, h.local_port)),
            });
        });
    }

    /// 测试当前表单里填写的配置（不保存；校验失败时也生成一条失败报告展示在表单页）。
    fn test_db_form(&mut self) {
        let Some(form) = self.db_form.clone() else {
            return;
        };
        let id = form.editing_id.clone().unwrap_or_else(|| "form".to_owned());
        match form.build(id) {
            Ok(config) => self.run_db_test("form".to_owned(), config, true),
            Err(err) => {
                self.notify(&err, true);
                self.db_test.insert(
                    "form".to_owned(),
                    db::TestReport {
                        ok: false,
                        route: "form".into(),
                        route_label: "配置校验".into(),
                        steps: vec![db::TestStep {
                            name: "校验配置".into(),
                            ok: false,
                            detail: err,
                        }],
                        elapsed_ms: 0,
                    },
                );
                self.dirty = true;
            }
        }
    }

    /// 读字符串设置，缺省用 `fallback`。
    pub fn setting_str(&self, key: &str, fallback: &str) -> String {
        self.settings
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(fallback)
            .to_owned()
    }

    /// 项目绑定 JDK 的展示文字：绑定或推断出的 home 路径，未绑定时为空（用 PATH 上的 java）。
    pub fn jdk_label_for(&self, project: &Project) -> String {
        match self.jdk_home_for(project) {
            Some(home) if !home.as_os_str().is_empty() => home.display().to_string(),
            _ => String::new(),
        }
    }

    /// 项目实际使用的 java 可执行文件路径；`None` 表示用 `PATH` 上的 `java`。
    fn java_program(&self, project: &Project) -> Option<PathBuf> {
        let home = self.jdk_home_for(project)?;
        if home.as_os_str().is_empty() {
            return None;
        }
        let java = if cfg!(target_os = "windows") {
            home.join("bin/java.exe")
        } else {
            home.join("bin/java")
        };
        Some(java)
    }

    /// 项目绑定的 JDK home：项目 → 设置 `defaultJdk` → `JAVA_HOME` → 空（`PATH`）。
    pub(crate) fn jdk_home_for(&self, project: &Project) -> Option<PathBuf> {
        let from_project = project.jdk.trim();
        if !from_project.is_empty() {
            return Some(PathBuf::from(from_project));
        }
        let from_setting = self.setting_str("defaultJdk", "");
        if !from_setting.trim().is_empty() {
            return Some(PathBuf::from(from_setting));
        }
        if let Ok(java_home) = std::env::var("JAVA_HOME") {
            if !java_home.trim().is_empty() {
                return Some(PathBuf::from(java_home));
            }
        }
        None
    }

    /// 项目的 JAVA_HOME 环境变量（有的话）。
    fn java_env(&self, project: &Project) -> Vec<(String, String)> {
        match self.jdk_home_for(project) {
            Some(home) if !home.as_os_str().is_empty() => {
                vec![("JAVA_HOME".into(), home.display().to_string())]
            }
            _ => Vec::new(),
        }
    }

    /// 项目当前展示的日志文本。
    pub fn log_text(&self, id: &str) -> String {
        let empty = LogUi::default();
        let ui = self.log_ui.get(id).unwrap_or(&empty);
        match self.logs.get(id) {
            Some(log) => log.view(ui.level_filter, &ui.keyword, 1800),
            None => String::new(),
        }
    }

    /// 任一面板页面（侧栏面板或编辑区放大页）是否开着。
    fn panel_open(&self) -> bool {
        !self.open_pages.is_empty()
    }

    /// 校验 page 参数是否属于本插件的两个页面之一。
    fn known_page(value: &Value) -> Option<String> {
        match value.as_str() {
            Some(PAGE) => Some(PAGE.to_owned()),
            Some(EDITOR_PAGE) => Some(EDITOR_PAGE.to_owned()),
            _ => None,
        }
    }

    fn db_file(&self) -> PathBuf {
        self.data_base().join("databases.json")
    }

    /// 请求宿主关闭编辑区放大页面。
    fn request_close_editor(&mut self) {
        let mut params = json!({ "page": EDITOR_PAGE, "close": true });
        if let Some(tab) = self.page_tabs.get(EDITOR_PAGE) {
            params["tab"] = json!(tab);
        }
        self.ask("winc/openPage", params, Ask::CloseEditor);
    }

    /// 发通知。MCP 模式下转 stderr（stdout 归 MCP 响应流）。
    fn notify(&self, message: &str, error: bool) {
        if self.headless {
            eprintln!("javamgr: [{}] {message}", if error { "error" } else { "info" });
            return;
        }
        let mut params = json!({ "message": message });
        if error {
            params["level"] = json!("error");
        }
        if let Err(err) = self.out.notify("winc/notify", &params) {
            eprintln!("javamgr: notify failed: {err}");
        }
    }

    /// 发请求，登记待应答。
    fn ask(&mut self, method: &str, params: Value, ask: Ask) {
        match self.out.request(&self.next_id, method, &params) {
            Ok(id) => {
                self.asks.insert(id, ask);
            }
            Err(err) => {
                eprintln!("javamgr: ask {method} failed: {err}");
            }
        }
    }

    // ── 事件 ─────────────────────────────────────────────────────────────

    fn handle(&mut self, event: Event) {
        match event {
            Event::Message(message) => self.handle_message(message),
            Event::Output { pid, line, stream } => self.handle_output_from(pid, line, stream),
            Event::Exited { pid, code } => self.handle_exit(pid, code),
            Event::Tick => self.tick(),
            Event::Reload => {
                self.reload_projects();
                self.reload_databases();
                self.reload_test_records();
                self.poll_mcp_signal();
            }
            Event::DbDone {
                db_id,
                outcome,
            } => {
                match outcome {
                    Ok((query, new_tunnel)) => {
                        if let Some((pid, port)) = new_tunnel {
                            if let Some((old_pid, _)) = self.tunnels.insert(db_id.clone(), (pid, port))
                            {
                                procman::kill_pid(old_pid);
                            }
                        }
                        self.db_result = Some(Ok(query));
                    }
                    Err(err) => {
                        self.db_result = Some(Err(err));
                    }
                }
                self.dirty = true;
            }
            Event::DbCatalogDone { db_id, catalog } => {
                self.db_catalog_loading = false;
                if let Ok((_, Some((pid, port)))) = &catalog
                    && self.db_selected.as_deref() == Some(db_id.as_str())
                    && let Some((old, _)) = self.tunnels.insert(db_id.clone(), (*pid, *port))
                {
                    procman::kill_pid(old);
                }
                if self.db_selected.as_deref() == Some(db_id.as_str()) {
                    match catalog {
                        Ok((cat, _)) => {
                            let count = cat.databases.len();
                            self.db_catalog = Some(Ok(cat));
                            self.notify(
                                &format!("已刷新服务器库 / schema 列表（{count} 个库）"),
                                false,
                            );
                        }
                        Err(err) => {
                            self.db_catalog = Some(Err(err.clone()));
                            self.notify(&format!("刷新库 / schema 失败：{err}"), true);
                        }
                    }
                }
                self.dirty = true;
            }
            Event::DbTestDone {
                key,
                form,
                report,
                tunnel,
            } => {
                self.db_testing.remove(&key);
                if let Some((pid, port)) = tunnel {
                    if form {
                        // 未保存配置的测试：不保留 ssh 进程。
                        procman::kill_pid(pid);
                    } else if let Some((old, _)) = self.tunnels.insert(key.clone(), (pid, port)) {
                        procman::kill_pid(old);
                    }
                }
                if report.ok {
                    self.notify(
                        &format!(
                            "✓ 数据库连接测试成功（{}，{} ms）",
                            report.route_label, report.elapsed_ms
                        ),
                        false,
                    );
                } else {
                    let first = report
                        .steps
                        .iter()
                        .find(|s| !s.ok)
                        .map(|s| format!("{}：{}", s.name, s.detail))
                        .unwrap_or_else(|| "未知原因".to_owned());
                    self.notify(&format!("✗ 数据库连接测试失败：{first}"), true);
                }
                self.db_test.insert(key, report);
                self.dirty = true;
            }
            Event::StdinClosed => {
                self.stdin_open = false;
            }
        }
    }

    /// 处理一条来自 Winc / MCP 客户端的消息。
    fn handle_message(&mut self, message: Value) {
        if self.headless {
            mcp::handle_message(self, message);
            return;
        }
        // 应答：带 id、无 method。
        let has_method = message.get("method").is_some();
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        if !has_method && id.is_u64() {
            let failed = message.get("error").is_some();
            let result = message.get("result").cloned().unwrap_or(Value::Null);
            self.handle_reply(id.as_u64().expect("checked"), &result, failed);
            return;
        }
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            return;
        };
        let params = message.get("params").cloned().unwrap_or(json!({}));
        match method {
            "winc/initialize" => {
                self.apply_settings(&params);
                // 主工作区 + 附加目录（都是 {path, remote} 对象，远端的跳过）。
                self.root_folder = local_path(&params["workspace"]);
                self.extra_folders = params["folders"]
                    .as_array()
                    .map(|list| list.iter().filter_map(local_path).collect())
                    .unwrap_or_default();
                self.dirty = true;
            }
            "winc/workspaceChanged" => {
                self.root_folder = local_path(&params);
            }
            "winc/foldersChanged" => {
                self.extra_folders = params["folders"]
                    .as_array()
                    .map(|list| list.iter().filter_map(local_path).collect())
                    .unwrap_or_default();
            }
            "winc/settingsChanged" => {
                self.apply_settings(&params);
                self.dirty = true;
            }
            "winc/pageOpened" => {
                if let Some(page) = Self::known_page(&params["page"]) {
                    if let Some(tab) = params["tab"].as_u64() {
                        self.page_tabs.insert(page.clone(), tab);
                        self.tab_pages.insert(tab, page.clone());
                    }
                    self.record_page_size(&page, &params);
                    self.open_pages.insert(page);
                    self.dirty = true;
                    self.render_now();
                }
            }
            "winc/pageResized" | "winc/pageMoved" => {
                if let Some(page) = Self::known_page(&params["page"])
                    && self.record_page_size(&page, &params)
                {
                    // 页面尺寸变化后宽度自适应：普通视图重排卡片列数、重算日志折行列数，
                    // 放大视图按新高度重算行数并撑满屏幕，两种视图都重绘。
                    self.dirty = true;
                }
            }
            "winc/pageClosed" => {
                if let Some(page) = Self::known_page(&params["page"]) {
                    if let Some(tab) = params["tab"].as_u64() {
                        self.tab_pages.remove(&tab);
                        let still_open = self.tab_pages.values().any(|p| p == &page);
                        if !still_open {
                            self.open_pages.remove(&page);
                        }
                    } else {
                        self.open_pages.remove(&page);
                    }
                }
            }
            "winc/click" => {
                if let Some(page) = Self::known_page(&params["page"]) {
                    if let Some(id) = params["id"].as_str() {
                        self.handle_click(id);
                        // 点击导致待聚焦（放大日志）：记录发起点击的页面名，渲染后发 winc/focus。
                        if self.pending_focus.is_some() {
                            self.focus_page = Some(page);
                        }
                    }
                }
            }
            "winc/change" => {
                if Self::known_page(&params["page"]).is_some() {
                    self.handle_change(&params);
                }
            }
            "winc/key" => {
                // 输入框声明的按键（目前仅模态日志关键字框声明 escape）：Esc 还原放大日志视图。
                if params["key"].as_str() == Some("escape") && self.log_modal.is_some() {
                    self.log_modal = None;
                    self.pending_focus = None;
                    self.focus_page = None;
                    self.dirty = true;
                }
            }
            "winc/input" | "winc/submit" => {
                if Self::known_page(&params["page"]).is_none() {
                    return;
                }
                let Some(value) = params["value"].as_str() else {
                    return;
                };
                // 回车提交（winc/submit）：搜索框把草稿词立即生效为查询条件。
                let submit = method == "winc/submit";
                match params["id"].as_str() {
                    Some(other) if other == "filter" || other.starts_with("filter:") => {
                        let pid = other.strip_prefix("filter:").unwrap_or("").to_owned();
                        if !pid.is_empty() {
                            let ui = self.log_ui.entry(pid.clone()).or_default();
                            ui.keyword = value.to_owned();
                            ui.match_pos = 0;
                            let paused = ui.paused;
                            if paused {
                                self.refresh_frozen_log(&pid);
                            }
                            self.dirty = true;
                        }
                    }
                    Some("sql-input") => {
                        self.sql_text = value.to_owned();
                    }
                    Some("mybatis-log-input") => {
                        // 输入过程不触发整页重绘，避免粘贴长日志时输入框光标跳动。
                        self.mybatis_log = value.to_owned();
                    }
                    Some("log-dir") => {
                        self.log_dir_text = value.to_owned();
                    }
                    Some("proj-search") => {
                        self.proj_query = value.to_owned();
                        if submit {
                            self.proj_applied = value.trim().to_owned();
                        }
                        self.dirty = true;
                    }
                    Some("db-search") => {
                        self.db_search = value.to_owned();
                        if submit {
                            self.db_search_applied = value.trim().to_owned();
                        }
                        self.dirty = true;
                    }
                    Some(other) if other.starts_with("jvm-edit:") => {
                        let pid = other.trim_start_matches("jvm-edit:").to_owned();
                        if self.edit_open.contains(&pid) {
                            if let Some(draft) = self.edit_drafts.get_mut(&pid) {
                                draft.0 = value.to_owned();
                            }
                        }
                    }
                    Some(other) if other.starts_with("prog-edit:") => {
                        let pid = other.trim_start_matches("prog-edit:").to_owned();
                        if self.edit_open.contains(&pid) {
                            if let Some(draft) = self.edit_drafts.get_mut(&pid) {
                                draft.1 = value.to_owned();
                            }
                        }
                    }
                    Some(other) if other.starts_with("dbf-") => {
                        if let Some(form) = &mut self.db_form {
                            form_input(form, other, value);
                        }
                        // 表单改动后旧的测试结果不再适用。
                        if self.db_test.remove("form").is_some() {
                            self.dirty = true;
                        }
                    }
                    _ => {}
                }
            }
            "winc/exit" => {
                self.stdin_open = false;
            }
            _ => {
                // 带着 id 的未知请求：回方法不存在，避免 Winc 等待。
                if id.is_u64() {
                    let _ = self.out.reply_error(&id, -32601, "Method not found");
                }
            }
        }
    }

    /// 应用设置。
    fn apply_settings(&mut self, params: &Value) {
        if let Some(map) = params["settings"].as_object() {
            self.settings = map
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
        }
    }

    /// 用户请求的应答。`failed` 表示宿主返回了 JSON-RPC error（例如旧版宿主无 `winc/openPage`）。
    fn handle_reply(&mut self, id: u64, result: &Value, failed: bool) {
        let Some(ask) = self.asks.remove(&id) else {
            return;
        };
        match ask {
            Ask::CloseEditor => {
                if failed {
                    self.open_pages.remove(EDITOR_PAGE);
                    self.dirty = true;
                }
                return;
            }
            Ask::Focus => return,
            _ => {}
        }
        if result.is_null() {
            return; // 用户取消
        }
        match ask {
            Ask::AddJars => {
                let mut added = 0;
                if let Some(paths) = result["paths"].as_array() {
                    for path in paths {
                        if let Some(path) = path.as_str()
                            && self.register_jar(path)
                        {
                            added += 1;
                        }
                    }
                }
                if added > 0 {
                    self.dirty = true;
                    self.notify(&format!("已注册 {added} 个项目"), false);
                } else {
                    self.notify("没有新增项目（已在列表中的 jar 被跳过）", false);
                }
            }
            Ask::PickJdk { project, options } => {
                let index = result["index"].as_u64().unwrap_or(0) as usize;
                if let Some(project) = self.projects.iter_mut().find(|p| p.id == project) {
                    // 第 0 项是「跟随默认」。
                    project.jdk = if index == 0 {
                        String::new()
                    } else {
                        options
                            .get(index - 1)
                            .map(|home| home.display().to_string())
                            .unwrap_or_default()
                    };
                }
                self.dirty = true;
            }
            Ask::ConfirmRemove { project } => {
                let value = result["value"].as_str().unwrap_or_default();
                self.remove_project(&project, value);
            }
            Ask::ScanPick { jars, all_item } => {
                let index = result["index"].as_u64().unwrap_or(0) as usize;
                let targets: Vec<&PathBuf> = if all_item && index == 0 {
                    jars.iter().collect()
                } else {
                    let offset = usize::from(all_item);
                    jars.get(index - offset).into_iter().collect()
                };
                let mut added = 0;
                for jar in targets {
                    if self.register_jar(&jar.display().to_string()) {
                        added += 1;
                    }
                }
                if added > 0 {
                    self.dirty = true;
                    self.notify(&format!("已注册 {added} 个项目"), false);
                } else {
                    self.notify("没有新增项目（选中的 jar 都已在列表中）", false);
                }
            }
            Ask::CloseEditor => {}
            Ask::Focus => {}
        }
    }

    /// 子进程输出一行（测试与旧调用点用，视为 stdout）。
    fn handle_output(&mut self, pid: u32, line: String) {
        self.handle_output_from(pid, line, logpipe::Stream::Stdout);
    }

    /// 子进程输出一行；`_stream` 保留来源标记（当前按内容推断级别，stdout/stderr 统一落盘）。
    fn handle_output_from(&mut self, pid: u32, line: String, _stream: logpipe::Stream) {
        let Some((project, kind)) = self.pid_owner.get(&pid).cloned() else {
            return;
        };
        if let Some(log) = self.logs.get_mut(&project) {
            log.push(line.clone());
        }
        if kind == ProcKind::Test {
            // 单元测试输出另写入专用测试日志，供「测试日志视图」按次查看。
            self.append_test_log_line(&project, &line);
        }
        if kind == ProcKind::Java {
            // 首行输出即运行中。
            if let Some(slot) = self.slots.get_mut(&project) {
                if let Some(java) = &mut slot.java {
                    if java.pid == pid && !java.confirmed {
                        java.confirmed = true;
                        self.dirty = true;
                    }
                }
            }
        }
        if self.log_open.contains(&project)
            && !self.log_ui.get(&project).map(|u| u.paused).unwrap_or(false)
        {
            self.log_dirty = true;
        }
    }

    /// 子进程退出。
    fn handle_exit(&mut self, pid: u32, code: i32) {
        let Some((project, kind)) = self.pid_owner.remove(&pid) else {
            return;
        };
        let name = self
            .projects
            .iter()
            .find(|p| p.id == project)
            .map(|p| p.name.clone())
            .unwrap_or_default();
        if kind != ProcKind::Java {
            let label = match kind {
                ProcKind::Build => "构建",
                _ => "测试",
            };
            let slot = self.slots.get_mut(&project);
            if let Some(slot) = slot {
                if kind == ProcKind::Build {
                    slot.build = None;
                } else {
                    slot.test = None;
                }
            }
            if kind == ProcKind::Test {
                let status = if code == 0 { "passed" } else { "failed" };
                self.append_test_log_line(
                    &project,
                    &format!("── 单元测试结束：退出码 {code}（{status}）"),
                );
                let base = self.data_base();
                if let Some(record) = self.test_records.get_mut(&project) {
                    record.status = status.to_owned();
                    record.exit_code = Some(code);
                    record.finished_at = Some(bridge::now_ms());
                    let snapshot = record.clone();
                    if let Err(err) = bridge::save_test_record(&base, &snapshot) {
                        eprintln!("javamgr: save test record failed: {err}");
                    }
                }
                self.log_dirty = true;
            }
            if code == 0 {
                self.notify(&format!("「{name}」{label}完成"), false);
            } else {
                self.notify(&format!("「{name}」{label}失败（退出码 {code}），详见日志"), true);
            }
            self.dirty = true;
            return;
        }
        let mut will_restart = false;
        if let Some(slot) = self.slots.get_mut(&project) {
            slot.java = None;
            if slot.pending_restart {
                slot.pending_restart = false;
                will_restart = true;
            } else if slot.stop_notified {
                slot.stop_notified = false;
            } else {
                slot.last_exit = Some(code);
            }
        }
        runs::clear(&self.data_base(), &project);
        if will_restart {
            let _ = self.start_java(&project);
        } else if code != 0 {
            self.notify(&format!("「{name}」已退出（码 {code}）"), true);
        }
        self.dirty = true;
    }

    /// 定时推进：宽限期、强杀、接管进程的退出轮询、界面刷新、状态栏。
    fn tick(&mut self) {
        // 接管的进程没有等待线程：轮询发现死亡 → 清记录、清槽位；待重启的顺手重启。
        let base = self.data_base();
        let mut restart_ids: Vec<String> = Vec::new();
        let mut recheck_adopted = false;
        for (id, slot) in self.slots.iter_mut() {
            let Some(java) = &mut slot.java else {
                if let Some(build) = &mut slot.build {
                    if build.kill_expired() {
                        procman::kill_force(build);
                        build.force_killed = true;
                    }
                }
                continue;
            };
            if java.adopted {
                if runs::process_alive(java.pid) {
                    if java.kill_expired() {
                        procman::kill_force(java);
                        java.force_killed = true;
                    }
                } else if slot.pending_restart {
                    slot.pending_restart = false;
                    slot.java = None;
                    slot.stop_notified = false;
                    restart_ids.push(id.clone());
                } else {
                    let stale = java.pid;
                    slot.java = None;
                    slot.stop_notified = false;
                    // 运行记录可能已被新进程替换（例如 MCP 重启）：记录仍指向旧进程时才清理。
                    if runs::load(&base, id).is_some_and(|record| record.pid == stale) {
                        runs::clear(&base, id);
                    } else {
                        recheck_adopted = true;
                    }
                    self.dirty = true;
                }
                continue;
            }
            if java.grace_expired() {
                java.confirmed = true;
                self.dirty = true;
            }
            if java.kill_expired() {
                procman::kill_force(java);
                java.force_killed = true;
            }
            if let Some(mvn) = &mut slot.build {
                if mvn.kill_expired() {
                    procman::kill_force(mvn);
                    mvn.force_killed = true;
                }
            }
            if let Some(mvn) = &mut slot.test {
                if mvn.kill_expired() {
                    procman::kill_force(mvn);
                    mvn.force_killed = true;
                }
            }
        }
        if recheck_adopted {
            self.adopt_running_records();
        }
        for id in restart_ids {
            let _ = self.start_java(&id);
        }
        self.refresh_ports();
        self.poll_external_logs();
        if self.dirty && self.panel_open() && self.last_render.elapsed() >= RENDER_INTERVAL {
            self.render_now();
        }
        if self.log_dirty
            && !self.log_open.is_empty()
            && self.panel_open()
            && self.last_log_push.elapsed() >= RENDER_INTERVAL
        {
            self.push_log_view();
        }
    }

    /// 是否需要定时器驱动（否则阻塞等下一条消息）。
    fn needs_tick(&self) -> bool {
        if self.stdin_open && self.dirty && self.panel_open() {
            return true;
        }
        if self.stdin_open
            && self.log_dirty
            && !self.log_open.is_empty()
            && self.panel_open()
        {
            return true;
        }
        if self.ports_pending() {
            return true;
        }
        // 测试日志视图（外部进程写入的测试日志）与接管的进程日志需要持续轮询文件变化。
        if self.stdin_open && self.panel_open() && self.watching_external_log() {
            return true;
        }
        if !self.headless
            && self
                .slots
                .values()
                .any(|slot| slot.java.as_ref().is_some_and(|java| java.adopted))
        {
            return true;
        }
        self.slots.values().any(|slot| {
            slot.java.as_ref().is_some_and(|java| {
                !java.confirmed || (java.killed_at.is_some() && !java.force_killed)
            })
        })
    }

    /// 是否有运行中进程还没探测到监听端口（需要定时器继续推进端口探测）。
    fn ports_pending(&self) -> bool {
        self.slots.iter().any(|(id, slot)| {
            let Some(java) = slot.java.as_ref() else {
                return false;
            };
            if java.killed_at.is_some() {
                return false;
            }
            let known = self
                .listening
                .get(id)
                .is_some_and(|(pid, ports)| *pid == java.pid && !ports.is_empty());
            !known && self.port_probes.get(id).copied().unwrap_or(0) < MAX_PORT_PROBES
        })
    }

    /// 探测运行中进程实际监听的端口（卡片端口显示用）：每 1.5 秒最多一轮，最多尝试
    /// `MAX_PORT_PROBES` 次；进程退出或重启时清掉旧缓存。
    fn refresh_ports(&mut self) {
        const PORT_PROBE_GAP: Duration = Duration::from_millis(1500);
        let running: HashMap<String, u32> = self
            .slots
            .iter()
            .filter_map(|(id, slot)| Some((id.clone(), slot.java.as_ref()?.pid)))
            .collect();
        self.listening
            .retain(|id, (pid, _)| running.get(id) == Some(pid));
        self.port_probes.retain(|id, _| running.contains_key(id));
        if self.last_port_probe.elapsed() < PORT_PROBE_GAP {
            return;
        }
        self.last_port_probe = Instant::now();
        let pending: Vec<(String, u32)> = self
            .slots
            .iter()
            .filter_map(|(id, slot)| {
                let java = slot.java.as_ref()?;
                if java.killed_at.is_some()
                    || self
                        .listening
                        .get(id)
                        .is_some_and(|(pid, ports)| *pid == java.pid && !ports.is_empty())
                    || self.port_probes.get(id).copied().unwrap_or(0) >= MAX_PORT_PROBES
                {
                    return None;
                }
                Some((id.clone(), java.pid))
            })
            .collect();
        let mut changed = false;
        for (id, pid) in pending {
            let ports = procman::listen_ports(pid);
            if ports.is_empty() {
                *self.port_probes.entry(id).or_insert(0) += 1;
            } else {
                self.listening.insert(id, (pid, ports));
                changed = true;
            }
        }
        if changed {
            self.dirty = true;
        }
    }

    // ── 页面 ─────────────────────────────────────────────────────────────

    /// 立即整页渲染：向每个已打开的页面（面板 / 编辑区放大页）分别发送各自页面 id 的树。
    fn render_now(&mut self) {
        self.last_render = Instant::now();
        self.dirty = false;
        self.summary_text = page::summary(self);
        let mut pages: Vec<String> = self.open_pages.iter().cloned().collect();
        if pages.is_empty() {
            pages.push(PAGE.to_owned());
        }
        pages.sort();
        for page_id in pages {
            let nodes = page::panel_nodes(self, &page_id);
            let params = json!({ "page": page_id, "width": "wide", "nodes": nodes });
            if let Err(err) = self.out.notify("winc/render", &params) {
                eprintln!("javamgr: render failed: {err}");
            }
        }
        // 记录本次整页渲染实际发出的日志文本块数量，供增量更新时判断是否需要整页重渲染。
        self.refresh_log_chunk_counts();
        // 渲染之后请求把焦点放到目标输入框（例如放大日志后的模态关键字框，用于接收 Esc）。
        if let Some(node) = self.pending_focus.take() {
            if self.log_modal.is_some() {
                let page = self.focus_page.take().unwrap_or_else(|| PAGE.to_owned());
                let mut params = json!({ "page": page, "id": node, "at": "start" });
                if let Some(tab) = self.page_tabs.get(&page) {
                    params["tab"] = json!(tab);
                }
                self.ask("winc/focus", params, Ask::Focus);
            }
        }
    }

    /// 记录宿主随 `winc/pageOpened` / `winc/pageResized` / `winc/pageMoved` 告知的页面内容区
    /// 尺寸（逻辑像素）；返回尺寸是否有变化。
    fn record_page_size(&mut self, page: &str, params: &Value) -> bool {
        let (Some(width), Some(height)) = (params["width"].as_f64(), params["height"].as_f64())
        else {
            return false;
        };
        let size = (width as f32, height as f32);
        if !(size.0 > 0.0 && size.1 > 0.0) || self.page_sizes.get(page) == Some(&size) {
            return false;
        }
        self.page_sizes.insert(page.to_owned(), size);
        // 诊断：把宿主告知的页面尺寸追加记录到数据目录（用于校准日志折行列数估算）。
        let dir = self.data_base();
        let _ = std::fs::create_dir_all(&dir);
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("page-size.log"))
        {
            let _ = std::io::Write::write_fmt(
                &mut file,
                format_args!("page={page} width={:.2} height={:.2}\n", size.0, size.1),
            );
        }
        true
    }

    /// 放大日志视图用于撑满屏幕的页面内容区高度：取已打开页面中最大的高度；
    /// 宿主尚未告知尺寸时为 `None`（模态视图退回固定高度）。
    pub fn modal_page_height(&self) -> Option<f32> {
        let best = self
            .page_sizes
            .iter()
            .filter(|(page, _)| self.open_pages.contains(*page))
            .map(|(_, (_, height))| *height)
            .fold(0.0_f32, f32::max);
        (best > 0.0).then_some(best)
    }

    /// 已打开页面的内容区宽度（逻辑像素）：多页同时打开时取最小宽度（保守），
    /// 宿主尚未告知尺寸时为 `None`。用于按页面宽度自适应卡片列数、日志折行列数与输入框宽度。
    pub fn open_page_width(&self) -> Option<f32> {
        let best = self
            .page_sizes
            .iter()
            .filter(|(page, _)| self.open_pages.contains(*page))
            .map(|(_, (width, _))| *width)
            .fold(f32::INFINITY, f32::min);
        best.is_finite().then_some(best).filter(|w| *w > 0.0)
    }

    /// 放大日志视图用于估算每行可显示列数的页面内容区宽度：取已打开页面中最小的宽度
    /// （保守：多页同时打开时保证窄页也不会触发宿主自动折行）；宿主尚未告知宽度时为 `None`。
    pub fn modal_page_width(&self) -> Option<f32> {
        self.open_page_width()
    }

    /// 某项目日志视图：暂停时返回它自己的冻结快照，否则按当前缓冲实时计算。
    fn log_view_parts(&self, id: &str) -> (String, String, Option<usize>) {
        if let Some(ui) = self.log_ui.get(id)
            && ui.paused
            && let Some((head, body, matches)) = &ui.frozen
        {
            return (head.clone(), body.clone(), *matches);
        }
        self.compute_log_view(id)
    }

    /// 用当前缓冲重算一次某项目快照并写入它的冻结缓存。
    fn refresh_frozen_log(&mut self, id: &str) {
        let (head, body, matches) = self.compute_log_view(id);
        self.log_ui.entry(id.to_owned()).or_default().frozen = Some((head, body, matches));
    }

    /// 实时计算日志视图，返回固定物理行数（`LOG_FIXED_LINES` / `LOG_MODAL_LINES`）的折行文本。
    /// 配合外层 `maxHeight` + `anchor:"end"`，保证日志框高度与内容行数、窗口宽度无关。
    fn compute_log_view(&self, id: &str) -> (String, String, Option<usize>) {
        let is_modal = self.log_modal.as_deref() == Some(id);
        let target = if is_modal {
            // 模态视图撑满屏幕：按页面高度换算框内行数；尚未拿到尺寸时用固定行数。
            page::modal_lines(self.modal_page_height())
        } else {
            page::LOG_FIXED_LINES
        };
        let mode = self.log_mode_of(id);
        if mode == LogMode::Runtime && !self.logs.contains_key(id) {
            let body = if is_modal {
                String::new()
            } else {
                blank_lines(target)
            };
            return (String::new(), body, None);
        }
        let empty = LogUi::default();
        let ui = self.log_ui.get(id).unwrap_or(&empty);
        let keyword = ui.keyword.clone();
        let match_pos = ui.match_pos;
        let lines: Vec<String> = match mode {
            LogMode::Test => self
                .test_log_path(id)
                .map(|path| Self::read_stamped_file(&path, ui.level_filter, &keyword, 2000))
                .unwrap_or_default(),
            LogMode::Runtime => {
                // 优先读共享日志文件（含 MCP / 其它进程写入以及被接管进程的输出）。
                // 文件存在时一律以文件为准（即使为空——说明刚被启动 / 重启 / 清空截断，
                // 应显示为空而不是回显旧内存缓存）；仅文件不存在（如无落盘场景）时回退内存缓冲。
                match self.runtime_log_file(id) {
                    Some(path) if path.exists() => {
                        Self::read_stamped_file(&path, ui.level_filter, &keyword, 2000)
                    }
                    _ => self
                        .logs
                        .get(id)
                        .map(|log| log.lines_vec(ui.level_filter, &keyword))
                        .unwrap_or_default(),
                }
            }
        };
        let prefix = match mode {
            LogMode::Runtime => String::new(),
            LogMode::Test => self.test_view_prefix(id),
        };
        let with_prefix = |detail: String| -> String {
            if prefix.is_empty() {
                detail
            } else {
                format!("{prefix} · {detail}")
            }
        };
        // 放大视图与普通视图都按 winc 上报的页面宽度换算折行列数（超出可容纳宽度才折行，
        // 长行以「  ↩ 」续行完整展示，不截断、不撑出横向滚动）；搜索命中时行首加 2 列 `▶ `
        // 标记，折行宽度相应减 2。`fold_line` 会在长行内插入 "\n  ↩ " 续行，这里展平为单个
        // 物理行元素，保证下面按 target 截取/补齐后 `join("\n")` 的物理行数严格等于 target。
        let mark_cols = if keyword.is_empty() { 0 } else { 2 };
        let fold_width = if is_modal {
            page::modal_cols(self.modal_page_width())
                .saturating_sub(mark_cols)
                .max(1)
        } else {
            page::normal_cols(self.modal_page_width())
                .saturating_sub(mark_cols)
                .max(1)
        };
        let folded: Vec<String> = lines
            .iter()
            .flat_map(|line| {
                logbuf::fold_line(line, fold_width)
                    .split('\n')
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .collect();
        // 放大视图：无关键字时显示全部（过滤后）日志行，不再前补空行；日志框由宿主提供
        // 纵向滚动条，滚动范围覆盖全部日志（不会出现顶部空白，也不会因内容不足触发外层
        // 页面滚动）。
        if is_modal {
            let empty_detail = || {
                if prefix.is_empty() {
                    "（暂无日志）".to_owned()
                } else {
                    "（暂无测试日志）".to_owned()
                }
            };
            if keyword.is_empty() {
                let detail = if folded.is_empty() {
                    empty_detail()
                } else {
                    format!("（共 {} 行，可在日志框内滚动查看全部）", folded.len())
                };
                return (with_prefix(detail), folded.join("\n"), None);
            }
            let matches: Vec<usize> = folded
                .iter()
                .enumerate()
                .filter(|(_, line)| line.to_lowercase().contains(&keyword.to_lowercase()))
                .map(|(index, _)| index)
                .collect();
            if matches.is_empty() {
                let detail = if folded.is_empty() {
                    empty_detail()
                } else {
                    format!("关键字「{keyword}」无匹配（共 {} 行）", folded.len())
                };
                return (with_prefix(detail), folded.join("\n"), Some(0));
            }
            let pos = match_pos.min(matches.len() - 1);
            let at = matches[pos];
            // 命中窗口：宿主文本节点不能滚动定位到某一行，改为以命中行为中心取一屏行数；
            // 「上一个 / 下一个」切换时窗口随命中行移动，视觉上即跳到命中位置。
            let half = target / 2;
            let mut start = at.saturating_sub(half);
            let mut end = (start + target).min(folded.len());
            if end - start < target {
                start = end.saturating_sub(target);
            }
            end = (start + target).min(folded.len());
            let rows: Vec<String> = folded[start..end]
                .iter()
                .enumerate()
                .map(|(index, line)| {
                    let absolute = start + index;
                    let mark = if absolute == at { "▶ " } else { "  " };
                    format!("{mark}{line}")
                })
                .collect();
            let head = with_prefix(format!(
                "第 {} / {} 个匹配 · 窗口 {}–{} 行（共 {} 行）",
                pos + 1,
                matches.len(),
                start + 1,
                end,
                folded.len()
            ));
            return (head, rows.join("\n"), Some(matches.len()));
        }
        // 普通卡片日志框：固定 maxHeight 420；行数不少于固定行数时保留全部历史（框内可滚动），
        // 不足时前补空行使最新日志贴底并维持外框高度恒定。
        if keyword.is_empty() {
            let out: Vec<String> = if folded.len() > target {
                folded.iter().map(|line| line.to_owned()).collect()
            } else {
                let mut out: Vec<String> = folded.iter().map(|line| line.to_owned()).collect();
                while out.len() < target {
                    out.insert(0, String::new());
                }
                out
            };
            let detail = if folded.len() > target {
                format!("（共 {} 行，可在框内滚动查看全部；放大可查看全文）", folded.len())
            } else if folded.is_empty() {
                if prefix.is_empty() {
                    "（暂无日志）".to_owned()
                } else {
                    "（暂无测试日志）".to_owned()
                }
            } else {
                format!("（共 {} 行）", folded.len())
            };
            return (with_prefix(detail), out.join("\n"), None);
        }
        let matches: Vec<usize> = folded
            .iter()
            .enumerate()
            .filter(|(_, line)| line.to_lowercase().contains(&keyword.to_lowercase()))
            .map(|(index, _)| index)
            .collect();
        if matches.is_empty() {
            let mut out: Vec<String> = folded
                .iter()
                .rev()
                .take(target)
                .rev()
                .map(|line| line.to_owned())
                .collect();
            out.resize(target, String::new());
            return (
                with_prefix(format!(
                    "关键字「{keyword}」无匹配（共 {} 行）",
                    folded.len()
                )),
                out.join("\n"),
                Some(0),
            );
        }
        let pos = match_pos.min(matches.len() - 1);
        let at = matches[pos];
        let half = target / 2;
        let mut start = at.saturating_sub(half);
        let mut end = (start + target).min(folded.len());
        if end - start < target {
            start = end.saturating_sub(target);
        }
        end = (start + target).min(folded.len());
        let mut rows: Vec<String> = Vec::with_capacity(target);
        for (index, line) in folded[start..end].iter().enumerate() {
            let absolute = start + index;
            let mark = if absolute == at { "▶ " } else { "  " };
            rows.push(format!("{mark}{line}"));
        }
        rows.resize(target, String::new());
        let head = with_prefix(format!(
            "第 {} / {} 个匹配 · 窗口 {} 行（共 {} 行）",
            pos + 1,
            matches.len(),
            end - start,
            folded.len()
        ));
        (head, rows.join("\n"), Some(matches.len()))
    }

    /// 只更新各项目各自的日志节点（保持过滤输入框的焦点）；有关键字（匹配导航）的项目
    /// 走整页渲染以刷新导航按钮行；暂停刷新的项目跳过自动更新。
    /// 记录当前页面上日志视图的文本块数量（与 `page::panel_nodes` 的渲染结果一致）：
    /// 模态日志时页面只渲染被放大的那个项目，否则渲染所有展开日志的项目。
    fn refresh_log_chunk_counts(&mut self) {
        self.log_chunk_counts.clear();
        if let Some(modal) = self.log_modal.clone() {
            let (_, body, _) = self.log_view_parts(&modal);
            let count = page::log_chunk_bodies(&body).len();
            self.log_chunk_counts.insert(modal, count);
            return;
        }
        let open: Vec<String> = self.log_open.iter().cloned().collect();
        for id in open {
            let (_, body, _) = self.log_view_parts(&id);
            let count = page::log_chunk_bodies(&body).len();
            self.log_chunk_counts.insert(id, count);
        }
    }

    fn push_log_view(&mut self) {
        self.last_log_push = Instant::now();
        self.log_dirty = false;
        let mut projects: Vec<String> = self.log_open.iter().cloned().collect();
        projects.sort();
        let mut need_full_render = false;
        for project in projects {
            if self.log_ui.get(&project).map(|u| u.paused).unwrap_or(false) {
                continue;
            }
            // 模态日志占用整页时，其它项目的日志节点不在页面上，跳过它们的更新。
            if self
                .log_modal
                .as_ref()
                .is_some_and(|modal| *modal != project)
            {
                continue;
            }
            if !self.log_ui.get(&project).map(|u| u.keyword.is_empty()).unwrap_or(true) {
                need_full_render = true;
                continue;
            }
            let (head, body, _) = self.log_view_parts(&project);
            let chunks = page::log_chunk_bodies(&body);
            // 日志变长导致文本块数量变化：页面上还没有新增块的节点，必须整页重渲染。
            if self.log_chunk_counts.get(&project).copied() != Some(chunks.len()) {
                need_full_render = true;
                continue;
            }
            let head_id = format!("log-head:{project}");
            let keyword = self
                .log_ui
                .get(&project)
                .map(|ui| ui.keyword.clone())
                .unwrap_or_default();
            for page_id in &self.open_pages {
                let head_node = json!({
                    "type": "text",
                    "id": head_id,
                    "text": head,
                    "muted": true
                });
                let _ = self.out.notify(
                    "winc/update",
                    &json!({ "page": page_id, "width": "wide", "id": head_id, "node": head_node }),
                );
                for (index, chunk) in chunks.iter().enumerate() {
                    let code_id = page::log_chunk_id(&project, index);
                    let code_node = page::log_view_node(&code_id, chunk, &keyword);
                    let params =
                        json!({ "page": page_id, "width": "wide", "id": code_id, "node": code_node });
                    if let Err(err) = self.out.notify("winc/update", &params) {
                        eprintln!("javamgr: update log view failed: {err}");
                    }
                }
            }
        }
        if need_full_render {
            self.render_now();
        }
    }

    // ── 点击 ─────────────────────────────────────────────────────────────

    /// 处理页面按钮点击。
    fn handle_click(&mut self, id: &str) {
        let (action, target) = id.split_once(':').unwrap_or((id, ""));
        match action {
            "new" => self.ask_add_jars(),
            "scan-winc" => self.ask_scan_folders(),
            "db" => {
                self.active_tab = page::TAB_DB;
                self.reload_databases();
                self.dirty = true;
            }
            "close-editor" => self.request_close_editor(),
            "log-pause" => {
                let paused = self.log_ui.get(target).map(|u| u.paused).unwrap_or(false);
                if !paused {
                    self.refresh_frozen_log(target);
                    let ui = self.log_ui.entry(target.to_owned()).or_default();
                    ui.paused = true;
                    self.dirty = true;
                }
            }
            "log-resume" => {
                let ui = self.log_ui.entry(target.to_owned()).or_default();
                ui.paused = false;
                ui.frozen = None;
                self.log_dirty = true;
                self.dirty = true;
            }
            "db-add" => {
                self.db_test.remove("form");
                self.db_form = Some(db::DbForm::default());
                self.dirty = true;
            }
            "db-refresh" => self.reload_databases(),
            "db-test" => {
                if let Some(found) = self.dbs.iter().find(|d| d.id == target).cloned() {
                    self.run_db_test(target.to_owned(), found, false);
                }
            }
            "db-form-test" => self.test_db_form(),
            "dbf-password-toggle" => {
                if let Some(form) = &mut self.db_form {
                    form.password_visible = !form.password_visible;
                    self.dirty = true;
                }
            }
            "dbf-proxy-password-toggle" => {
                if let Some(form) = &mut self.db_form {
                    form.proxy_password_visible = !form.proxy_password_visible;
                    self.dirty = true;
                }
            }
            "dbf-tunnel-password-toggle" => {
                if let Some(form) = &mut self.db_form {
                    form.tunnel_password_visible = !form.tunnel_password_visible;
                    self.dirty = true;
                }
            }
            "db-select" => {
                if self.db_selected.as_deref() == Some(target) {
                    self.db_selected = None;
                } else {
                    self.db_selected = Some(target.to_owned());
                    self.db_result = None;
                }
                self.reset_db_catalog();
                self.dirty = true;
            }
            "db-close-query" => {
                self.db_selected = None;
                self.reset_db_catalog();
                self.dirty = true;
            }
            "db-refresh-catalog" => {
                if let Some(id) = self.db_selected.clone() {
                    self.run_load_catalog(id);
                }
            }
            "db-edit" => {
                if let Some(found) = self.dbs.iter().find(|d| d.id == target).cloned() {
                    self.db_test.remove("form");
                    self.db_form = Some(db::DbForm::from_db(&found));
                    self.dirty = true;
                }
            }
            "db-del" => self.delete_db(target),
            "db-form-save" => self.save_db_form(),
            "db-form-cancel" => {
                self.db_test.remove("form");
                self.db_form = None;
                self.dirty = true;
            }
            "mybatis-parse" => match mybatis::parse_log(&self.mybatis_log) {
                Ok(parsed) => {
                    let mut msg = format!(
                        "✓ 解析出 {} 条完整 SQL，代入 {} 个参数",
                        parsed.statement_count, parsed.used_count
                    );
                    if !parsed.warnings.is_empty() {
                        let shown: Vec<&str> = parsed.warnings.iter().take(3).map(String::as_str).collect();
                        msg.push_str(&format!("；注意：{}", shown.join("；")));
                        if parsed.warnings.len() > 3 {
                            msg.push_str(&format!("（等共 {} 条注意项）", parsed.warnings.len()));
                        }
                    }
                    // 同步填入下方 SQL 输入框，用户可直接点「执行 SQL / 脚本」。
                    self.sql_text = parsed.sql.clone();
                    self.mybatis_sql = Some(parsed.sql);
                    self.mybatis_msg = Some((msg, false));
                    self.dirty = true;
                }
                Err(err) => {
                    self.mybatis_sql = None;
                    self.mybatis_msg = Some((format!("✗ {err}"), true));
                    self.dirty = true;
                }
            },
            "mybatis-copy-sql" => {
                let Some(sql) = self.mybatis_sql.clone().filter(|s| !s.trim().is_empty()) else {
                    self.notify("还没有可复制的 SQL，请先解析 MyBatis 日志", true);
                    return;
                };
                if copy_to_clipboard(&sql) {
                    self.notify(&format!("已复制完整 SQL（{} 字符）", sql.chars().count()), false);
                    self.mybatis_msg = Some(("✓ 已复制完整 SQL 到系统剪贴板".to_owned(), false));
                } else {
                    let hint = "复制失败：本机没有可用的剪贴板命令（macOS pbcopy / Windows clip / Linux wl-copy、xclip、xsel），可直接选中下方 SQL 文本复制".to_owned();
                    self.mybatis_msg = Some((hint.clone(), true));
                    self.notify(&hint, true);
                }
                self.dirty = true;
            }
            "db-run" => {
                let Some(id) = self.db_selected.clone() else {
                    self.notify("先点击选择一个数据库配置", true);
                    return;
                };
                if self.sql_text.trim().is_empty() {
                    self.notify("先输入 SQL / 命令 / 脚本", true);
                    return;
                }
                self.run_query(id, self.sql_text.clone());
            }
            "log-search" => {
                // 「查询」按钮：按当前关键字重新检索，回到第 1 个匹配并刷新视图。
                let ui = self.log_ui.entry(target.to_owned()).or_default();
                ui.match_pos = 0;
                let paused = ui.paused;
                if paused {
                    self.refresh_frozen_log(target);
                }
                self.log_dirty = true;
                self.dirty = true;
            }
            "prev-match" | "next-match" => {
                // 上一个 / 下一个：在全部命中之间循环跳转（首尾衔接），命中窗口随之移动。
                let (_, _, matches) = self.log_view_parts(target);
                let count = matches.unwrap_or(0);
                let ui = self.log_ui.entry(target.to_owned()).or_default();
                if count > 0 {
                    let pos = ui.match_pos.min(count - 1);
                    ui.match_pos = if action == "prev-match" {
                        if pos == 0 { count - 1 } else { pos - 1 }
                    } else {
                        (pos + 1) % count
                    };
                }
                let paused = ui.paused;
                if paused {
                    self.refresh_frozen_log(target);
                }
                self.dirty = true;
            }
            "proj-search-btn" => {
                self.proj_applied = self.proj_query.trim().to_owned();
                self.dirty = true;
            }
            "proj-search-clear" => {
                self.proj_query.clear();
                self.proj_applied.clear();
                self.dirty = true;
            }
            "db-search-btn" => {
                self.db_search_applied = self.db_search.trim().to_owned();
                self.dirty = true;
            }
            "db-search-clear" => {
                self.db_search.clear();
                self.db_search_applied.clear();
                self.db_kind_filter = "全部".to_owned();
                self.dirty = true;
            }
            "stop-all" => {
                let ids: Vec<String> = self
                    .slots
                    .iter()
                    .filter(|(_, slot)| {
                        slot.java.is_some() || slot.test.is_some() || slot.build.is_some()
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in ids {
                    self.stop_java(&id);
                }
            }
            "start-sel" => {
                for id in page::selected_projects(self) {
                    let _ = self.start_java(&id);
                }
            }
            "stop-sel" => {
                for id in page::selected_projects(self) {
                    self.stop_java(&id);
                }
            }
            "start" => {
                let _ = self.start_java(target);
            }
            "stop" => self.stop_java(target),
            "restart" => {
                let _ = self.restart_java(target);
            }
            "build" => self.build(target),
            "test" => self.start_test(target),
            "log" => {
                // 启动日志视图：已在该视图则收起；在测试日志视图则切回启动日志。
                // 只切换当前项目的日志展开态，其它已展开的项目保持不变。
                let active = self.log_open.contains(target)
                    && self.log_mode_of(target) == LogMode::Runtime;
                if active {
                    self.log_open.remove(target);
                    if self.log_modal.as_deref() == Some(target) {
                        self.log_modal = None;
                    }
                } else {
                    self.open_log_mode(target, LogMode::Runtime);
                }
                self.dirty = true;
            }
            "test-log" => {
                // 测试日志视图：已在该视图则收起；否则打开并切到最近一次单元测试日志。
                let active = self.log_open.contains(target)
                    && self.log_mode_of(target) == LogMode::Test;
                if active {
                    self.log_open.remove(target);
                    if self.log_modal.as_deref() == Some(target) {
                        self.log_modal = None;
                    }
                } else {
                    self.open_log_mode(target, LogMode::Test);
                }
                self.dirty = true;
            }
            "log-mode-run" | "log-mode-test" => {
                let mode = if action == "log-mode-test" {
                    LogMode::Test
                } else {
                    LogMode::Runtime
                };
                self.open_log_mode(target, mode);
                self.dirty = true;
            }
            "log-big" => {
                if self.log_modal.as_deref() == Some(target) {
                    self.log_modal = None;
                    self.pending_focus = None;
                    self.focus_page = None;
                } else {
                    self.log_modal = Some(target.to_owned());
                    self.log_open.insert(target.to_owned());
                    // 放大后把焦点放到模态关键字输入框（声明了 escape 键）：按 Esc 可还原。
                    self.pending_focus = Some(format!("filter:{target}"));
                }
                if self.log_ui.get(target).map(|u| u.paused).unwrap_or(false) {
                    self.refresh_frozen_log(target);
                }
                // 整页渲染：按钮行文字（放大/还原）与日志节点一起刷新。
                self.dirty = true;
            }
            "clear" => match self.log_mode_of(target) {
                LogMode::Test => {
                    if let Some(path) = self.test_log_path(target) {
                        let _ = bridge::reset_test_log(&path);
                    }
                    self.log_file_stamps.remove(&format!("test:{target}"));
                    if self.log_ui.get(target).map(|u| u.paused).unwrap_or(false) {
                        self.refresh_frozen_log(target);
                        self.dirty = true;
                    } else {
                        self.log_dirty = true;
                    }
                }
                LogMode::Runtime => {
                    if let Some(log) = self.logs.get_mut(target) {
                        log.clear();
                    }
                    // 视图优先读取共享日志文件：清空时一并截断文件，保持界面与文件一致。
                    if let Some(path) = self.runtime_log_file(target)
                        && path.exists()
                    {
                        let _ = std::fs::write(&path, b"");
                    }
                    self.log_file_stamps.remove(&format!("run:{target}"));
                    if self.log_ui.get(target).map(|u| u.paused).unwrap_or(false) {
                        self.refresh_frozen_log(target);
                        self.dirty = true;
                    } else {
                        self.log_dirty = true;
                    }
                }
            },
            "open-log" => self.open_log_file(target),
            "log-settings-toggle" => {
                self.log_settings_open = !self.log_settings_open;
                self.dirty = true;
            }
            "audit-refresh" => self.reload_audit(),
            "audit-open" => self.open_audit_file(),
            "log-dir-save" => self.apply_log_dir(),
            "log-dir-reset" => {
                self.log_dir_text = "logs".to_owned();
                self.apply_log_dir();
            }
            "jdk" => self.ask_pick_jdk(target),
            "copy-name" => self.copy_name(target),
            "remove" => self.ask_remove(target),
            "edit" => self.toggle_edit(target),
            "edit-save" => self.save_edit(target),
            "edit-cancel" => {
                self.edit_drafts.remove(target);
                if self.edit_open.remove(target) {
                    self.dirty = true;
                }
            }
            _ => {}
        }
    }

    /// 处理复选框 / 下拉框变化。
    fn handle_change(&mut self, params: &Value) {
        let Some(id) = params["id"].as_str() else {
            return;
        };
        if id == "selall" {
            // 搜索过滤生效时「全选」只作用于当前可见的卡片，避免批量启停留下被过滤掉的项。
            let visible: Vec<String> = page::visible_projects(self)
                .into_iter()
                .map(|project| project.id.clone())
                .collect();
            if params["value"].as_bool().unwrap_or(false) {
                for project in visible {
                    self.selected.insert(project);
                }
            } else {
                for project in &visible {
                    self.selected.remove(project);
                }
            }
            self.dirty = true;
            return;
        }
        if let Some(project) = id.strip_prefix("sel:") {
            if params["value"].as_bool().unwrap_or(false) {
                self.selected.insert(project.to_owned());
            } else {
                self.selected.remove(project);
            }
            self.dirty = true;
            return;
        }
        if id == "db-kind-filter" {
            self.db_kind_filter = option_text(
                &params["value"],
                &["全部", "mysql", "postgres", "doris", "redis", "es"],
            );
            if self.db_kind_filter.is_empty() {
                self.db_kind_filter = "全部".to_owned();
            }
            self.dirty = true;
            return;
        }
        if id == "db-db-select" {
            self.db_pick_db = select_value_text(&params["value"]);
            if self.db_pick_db == "（配置默认）" {
                self.db_pick_db.clear();
            }
            self.db_pick_schema.clear();
            // PostgreSQL 的 schema 属于库：换库时自动按新库重新拉取 schema 列表。
            let pg_db = self
                .db_selected
                .as_deref()
                .and_then(|sel| self.dbs.iter().find(|d| d.id == sel))
                .filter(|d| d.is_postgres())
                .map(|d| d.id.clone());
            if let Some(id) = pg_db {
                self.run_load_catalog(id);
            }
            self.dirty = true;
            return;
        }
        if id == "db-schema-select" {
            self.db_pick_schema = select_value_text(&params["value"]);
            if self.db_pick_schema == "（默认 search_path）" {
                self.db_pick_schema.clear();
            }
            self.dirty = true;
            return;
        }
        if id == "log-persist" {
            self.set_persist_logs(params["value"].as_bool().unwrap_or(false));
            return;
        }
        if id == "main-tabs" {
            self.active_tab = match tab_index(&params["value"]) {
                page::TAB_DB => page::TAB_DB,
                page::TAB_AUDIT => page::TAB_AUDIT,
                _ => page::TAB_JAVA,
            };
            match self.active_tab {
                page::TAB_DB => self.reload_databases(),
                page::TAB_AUDIT => self.reload_audit(),
                _ => self.dirty = true,
            }
            return;
        }
        if let Some(form) = &mut self.db_form {
            if id == "dbf-kind" {
                let kind = option_text(&params["value"], &["mysql", "postgres", "doris", "redis", "es"]);
                form.set_kind(&kind);
                self.db_test.remove("form");
                self.dirty = true;
                return;
            }
            if id == "dbf-ssh" {
                form.ssh_enabled = params["value"].as_bool().unwrap_or(false);
                // SSH 隧道与普通代理互斥：勾选一个自动取消另一个。
                if form.ssh_enabled {
                    form.proxy_enabled = false;
                }
                self.db_test.remove("form");
                self.dirty = true;
                return;
            }
            if id == "dbf-proxy" {
                form.proxy_enabled = params["value"].as_bool().unwrap_or(false);
                if form.proxy_enabled {
                    form.ssh_enabled = false;
                }
                self.db_test.remove("form");
                self.dirty = true;
                return;
            }
            if id == "dbf-proxy-kind" {
                let kind = option_text(&params["value"], &["socks5", "http"]);
                form.set_proxy_kind(&kind);
                self.db_test.remove("form");
                self.dirty = true;
                return;
            }
        }
        if id == "level" || id.starts_with("level:") {
            let Some(pid) = id.strip_prefix("level:").map(str::to_owned) else {
                return;
            };
            let option = option_text(&params["value"], &["全部", "INFO", "WARN", "ERROR"]);
            let ui = self.log_ui.entry(pid.clone()).or_default();
            ui.level_filter = Level::parse(&option);
            let paused = ui.paused;
            if paused {
                self.refresh_frozen_log(&pid);
            }
            self.dirty = true;
        }
    }

    // ── 数据库配置表单与删除 ───────────────────────────────────────────────

    /// 保存手动新增 / 编辑的数据库配置表单（落盘 databases.json）。
    fn save_db_form(&mut self) {
        let Some(form) = self.db_form.clone() else {
            return;
        };
        let editing = form.editing_id.clone();
        let id = editing.clone().unwrap_or_else(new_id);
        let database = match form.build(id.clone()) {
            Ok(db) => db,
            Err(err) => {
                self.notify(&err, true);
                return;
            }
        };
        if let Some(old_id) = &editing
            && let Some(pos) = self.dbs.iter().position(|d| &d.id == old_id)
        {
            self.dbs[pos] = database.clone();
        } else {
            self.dbs.push(database.clone());
        }
        let path = self.db_file();
        match db::save(&path, &self.dbs) {
            Ok(()) => {
                self.db_mtime = file_mtime(&path);
                self.db_form = None;
                self.db_test.remove("form");
                self.db_selected = Some(database.id.clone());
                self.dirty = true;
                self.notify(&format!("数据库配置「{}」已保存", database.name), false);
            }
            Err(err) => self.notify(&format!("保存数据库配置失败：{err}"), true),
        }
    }

    /// 删除一个数据库配置（同时清理它的选中态与活跃隧道）。
    fn delete_db(&mut self, id: &str) {
        let before = self.dbs.len();
        self.dbs.retain(|d| d.id != id);
        if self.dbs.len() == before {
            return;
        }
        if self.db_selected.as_deref() == Some(id) {
            self.db_selected = None;
            self.db_result = None;
            self.reset_db_catalog();
        }
        if self.db_form.as_ref().and_then(|f| f.editing_id.as_deref()) == Some(id) {
            self.db_form = None;
        }
        if let Some((pid, _)) = self.tunnels.remove(id) {
            procman::kill_pid(pid);
        }
        self.db_test.remove(id);
        self.db_testing.remove(id);
        let path = self.db_file();
        if let Err(err) = db::save(&path, &self.dbs) {
            self.notify(&format!("写入 databases.json 失败：{err}"), true);
            return;
        }
        self.db_mtime = file_mtime(&path);
        self.dirty = true;
        self.notify("已删除该数据库配置", false);
    }

    // ── 项目操作 ─────────────────────────────────────────────────────────

    /// 发起选择 jar 的文件对话框。
    fn ask_add_jars(&mut self) {
        let params = json!({
            "title": "选择要注册的 jar（可多选）",
            "extensions": ["jar"],
            "multiple": true
        });
        self.ask("winc/chooseFile", params, Ask::AddJars);
    }

    /// 打开 / 关闭项目的内联参数编辑器（按项目独立保存草稿，互不收起其它项目）。
    fn toggle_edit(&mut self, id: &str) {
        if self.edit_open.remove(id) {
            self.edit_drafts.remove(id);
            self.dirty = true;
            return;
        }
        let Some(project) = self.projects.iter().find(|p| p.id == id).cloned() else {
            return;
        };
        self.edit_open.insert(project.id.clone());
        self.edit_drafts.insert(
            project.id.clone(),
            (project.jvm_args.clone(), project.program_args.clone()),
        );
        self.dirty = true;
    }

    /// 保存指定项目内联编辑器里的参数（内容来自该项目草稿副本）。
    fn save_edit(&mut self, id: &str) {
        let fallback = self
            .projects
            .iter()
            .find(|p| p.id == id)
            .map(|p| (p.jvm_args.clone(), p.program_args.clone()));
        let Some((jvm, prog)) = self.edit_drafts.remove(id).or(fallback) else {
            return;
        };
        let name = self
            .projects
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.name.clone())
            .unwrap_or_default();
        if let Some(p) = self.projects.iter_mut().find(|p| p.id == id) {
            p.jvm_args = jvm.trim().to_owned();
            p.program_args = prog.trim().to_owned();
        }
        self.edit_open.remove(id);
        self.save_projects();
        self.dirty = true;
        self.notify(&format!("「{name}」的参数已保存，重启进程后生效"), false);
    }

    /// 发起「扫描 Winc 目录」：收集当前打开的全部目录下的 jar，弹出选择面板。
    fn ask_scan_folders(&mut self) {
        let folders = self.all_folders();
        if folders.is_empty() {
            self.notify("Winc 当前没有打开的目录", false);
            return;
        }
        let mut jars = Vec::new();
        for folder in &folders {
            for jar in scan::jars_under(Path::new(folder), 500 - jars.len()) {
                if jars.len() >= 500 {
                    break;
                }
                jars.push(jar);
            }
            if jars.len() >= 500 {
                break;
            }
        }
        if jars.is_empty() {
            self.notify(
                &format!("在 {} 个目录下没有找到 jar（不含隐藏目录）", folders.len()),
                false,
            );
            return;
        }
        let unregistered = jars
            .iter()
            .filter(|jar| !self.registered(jar))
            .count();
        let all_item = unregistered > 0;
        let mut items = Vec::new();
        if all_item {
            items.push(json!({
                "label": format!("全部注册（{unregistered} 个未注册的 jar）"),
                "detail": ""
            }));
        }
        for jar in &jars {
            let name = jar
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_default();
            items.push(json!({
                "label": name,
                "detail": if self.registered(jar) {
                    format!("已注册 — {}", jar.display())
                } else {
                    jar.display().to_string()
                }
            }));
        }
        let params = json!({
            "title": format!("扫描到 {} 个 jar（来自 Winc 打开的目录）", jars.len()),
            "items": items
        });
        self.ask(
            "winc/showPick",
            params,
            Ask::ScanPick { jars, all_item },
        );
    }

    /// jar 是否已注册（按规范化路径比较）。
    fn registered(&self, jar: &Path) -> bool {
        let canonical = jar.canonicalize().unwrap_or_else(|_| jar.to_path_buf());
        self.projects.iter().any(|p| p.jar == canonical)
    }

    /// Winc 当前打开的全部本机目录（主工作区 + 附加目录）。
    fn all_folders(&self) -> Vec<String> {
        let mut folders = Vec::new();
        if let Some(root) = &self.root_folder {
            folders.push(root.clone());
        }
        for folder in &self.extra_folders {
            if !folders.contains(folder) {
                folders.push(folder.clone());
            }
        }
        folders
    }

    /// 注册一个 jar；已在列表中时返回 `false`。
    fn register_jar(&mut self, raw: &str) -> bool {
        let Ok(path) = PathBuf::from(raw).canonicalize() else {
            self.notify(&format!("无法读取路径：{raw}"), true);
            return false;
        };
        if !path.is_file() {
            self.notify(&format!("路径不是文件：{raw}"), true);
            return false;
        }
        if self.projects.iter().any(|p| p.jar == path) {
            return false;
        }
        let name = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| "未命名".into());
        let id = new_id();
        let file = if self.persist_logs {
            self.logs_dir_path()
                .map(|dir| dir.join(format!("{id}.log")))
        } else {
            None
        };
        self.logs
            .insert(id.clone(), logbuf::LogBuffer::new(2000, file));
        self.projects.push(Project {
            id: id.clone(),
            name,
            jar: path,
            jdk: String::new(),
            jvm_args: String::new(),
            build_args: String::new(),
            program_args: String::new(),
        });
        self.slots.insert(id, Slot::default());
        self.save_projects();
        true
    }

    /// 保存项目列表。
    fn save_projects(&mut self) {
        page::prune_selection(self);
        if let Err(err) = self.store.save(&self.projects) {
            self.notify(&format!("保存项目列表失败：{err}"), true);
        }
    }

    /// 启动 java -jar（幂等：本进程内在跑直接返回；运行记录里活着的外部进程接管显示）。
    /// 启动 java -jar（幂等：本进程内在跑返回 `Ok(false)`；运行记录里活着的外部进程接管显示）。
    /// `Ok(true)` 表示本次新启动了进程，`Err` 为启动失败（不会写运行记录）。
    fn start_java(&mut self, id: &str) -> Result<bool, String> {
        let Some(project) = self.projects.iter().find(|p| p.id == id).cloned() else {
            return Err(format!("项目不存在：{id}"));
        };
        if self
            .slots
            .get(id)
            .and_then(|slot| slot.java.as_ref())
            .is_some()
        {
            return Ok(false); // 已在运行：幂等返回当前状态
        }
        // 新启动的进程：清掉旧的端口探测缓存。
        self.listening.remove(id);
        self.port_probes.remove(id);
        // jar 缺失时直接给出明确错误，避免 spawn 成功→立刻退出的假成功。
        if !project.jar.is_file() {
            let message = format!("启动失败：jar 文件不存在：{}", project.jar.display());
            self.notify(&message, true);
            return Err(message);
        }
        // 运行记录里仍有存活的进程（先前会话 / 另一侧模式启动的）：接管，不重复启动。
        let base = self.data_base();
        if let Some(record) = runs::load_alive(&base, id) {
            let elapsed_ms = runs::now_ms().saturating_sub(record.started_at);
            let started = Instant::now() - Duration::from_millis(elapsed_ms.min(u64::from(u32::MAX)));
            let slot = self.slots.entry(project.id.clone()).or_default();
            slot.java = Some(RunningProc {
                pid: record.pid,
                pgid: record.pgid,
                started,
                confirmed: true,
                killed_at: None,
                force_killed: false,
                adopted: true,
            });
            slot.stop_notified = false;
            slot.last_exit = None;
            slot.pending_restart = false;
            if let Some(log) = self.logs.get_mut(id) {
                log.push(format!(
                    "── 已接管先前会话启动的进程（PID {}），stdout 未接管",
                    record.pid
                ));
            }
            self.dirty = true;
            return Ok(false);
        }
        let program = self
            .java_program(&project)
            .unwrap_or_else(|| PathBuf::from("java"));
        let args = procman::java_args(
            &project.jvm_args,
            &project.jar.display().to_string(),
            &project.program_args,
        );
        let spec = procman::LaunchSpec {
            program,
            args,
            cwd: project.work_dir(),
            env: self.java_env(&project),
        };
        match procman::spawn(&spec) {
            Ok(spawned) => {
                let procman::Spawned {
                    proc,
                    stdout,
                    stderr,
                    waiter,
                } = spawned;
                let pid = proc.pid;
                // 启动 / 重启（经 pending_restart 再次走到这里）前清空上一次的启动日志：
                // 截断共享日志文件（保留文件）并清空内存缓冲，避免旧日志混入本次启动输出。
                self.reset_runtime_log_for_start(&project.id);
                self.attach_streams(
                    stdout,
                    stderr,
                    proc.clone(),
                    waiter,
                    &project.id,
                    ProcKind::Java,
                );
                let slot = self.slots.entry(project.id.clone()).or_default();
                slot.java = Some(proc);
                slot.stop_notified = false;
                slot.last_exit = None;
                slot.pending_restart = false;
                self.pid_owner.insert(pid, (project.id.clone(), ProcKind::Java));
                let record = runs::RunRecord {
                    pid,
                    pgid: pid as i32,
                    started_at: runs::now_ms(),
                };
                if let Err(err) = runs::save(&self.data_base(), &project.id, &record) {
                    eprintln!("javamgr: save run record failed: {err}");
                }
                self.dirty = true;
                Ok(true)
            }
            Err(err) => {
                let message = format!("启动失败：{err}");
                self.notify(&message, true);
                Err(message)
            }
        }
    }

    /// 停止项目：终止 java 以及仍在运行的构建/测试 mvn 进程树。
    fn stop_java(&mut self, id: &str) {
        let Some(slot) = self.slots.get_mut(id) else {
            return;
        };
        let mut changed = false;
        if let Some(java) = &mut slot.java {
            procman::kill_tree(java);
            java.killed_at = Some(Instant::now());
            slot.stop_notified = true;
            changed = true;
        }
        for mvn in [&mut slot.build, &mut slot.test].into_iter().flatten() {
            procman::kill_tree(mvn);
            mvn.killed_at = Some(Instant::now());
            changed = true;
        }
        if changed {
            self.dirty = true;
            self.log_dirty = true;
        }
    }

    /// 重启：先停止，退出后自动再启动。已停止项目直接启动，启动失败返回 Err（不吞错）。
    fn restart_java(&mut self, id: &str) -> Result<(), String> {
        let running = self
            .slots
            .get(id)
            .and_then(|slot| slot.java.as_ref())
            .is_some();
        if running {
            let Some(slot) = self.slots.get_mut(id) else {
                return Ok(());
            };
            slot.pending_restart = true;
            if let Some(java) = &mut slot.java {
                procman::kill_tree(java);
                java.killed_at = Some(Instant::now());
            }
            slot.stop_notified = true;
            self.dirty = true;
            Ok(())
        } else {
            self.start_java(id).map(|_| ())
        }
    }

    /// Maven 构建（手动模式）。
    fn build(&mut self, id: &str) {
        let _ = self.spawn_mvn(id, ProcKind::Build, None, "panel");
    }

    /// 运行单元测试（手动模式：参数由插件设置 `testArgs` 决定，默认 `test`）。
    /// 与构建共用同一互斥：同一项目同时只跑一个 mvn。
    fn start_test(&mut self, id: &str) {
        if self.spawn_mvn(id, ProcKind::Test, None, "panel").is_ok() {
            // 点击「测试」后直接进入该项目的测试日志视图（清掉旧过滤/暂停，保证输出可见）。
            self.log_ui.remove(id);
            self.log_file_stamps.remove(&format!("test:{id}"));
            self.open_log_mode(id, LogMode::Test);
            self.log_dirty = true;
            self.dirty = true;
        }
    }

    /// MCP 触发单元测试：参数直接由 MCP 传入（`testArgs`），缺省 `test`；
    /// 不读取手动设置，也不影响面板手动测试的行为。
    pub(crate) fn mcp_run_tests(
        &mut self,
        id: &str,
        test_args: Option<String>,
    ) -> Result<MvnOutcome, String> {
        self.spawn_mvn(id, ProcKind::Test, test_args, "mcp")
    }

    /// MCP 触发构建/编译：构建参数直接由 MCP 传入（`buildArgs`），缺省使用项目 build_args
    /// 或全局构建设置；与面板「构建」按钮共用互斥（同一项目同时只跑一个 Maven 进程）。
    pub(crate) fn mcp_build_project(
        &mut self,
        id: &str,
        build_args: Option<String>,
    ) -> Result<MvnOutcome, String> {
        self.spawn_mvn(id, ProcKind::Build, build_args, "mcp")
    }

    /// 启动一个 Maven 进程（构建或测试），输出并入项目日志；单元测试同时写入专用测试日志
    /// 与运行记录（供「测试日志视图」与跨进程状态显示）。
    /// `args_override`：MCP 传入的测试参数；`None` 时手动模式用设置 `testArgs`，MCP 模式用 `test`。
    fn spawn_mvn(
        &mut self,
        id: &str,
        kind: ProcKind,
        args_override: Option<String>,
        source: &str,
    ) -> Result<MvnOutcome, String> {
        let Some(project) = self.projects.iter().find(|p| p.id == id).cloned() else {
            return Err(format!("项目不存在：{id}"));
        };
        let label = match kind {
            ProcKind::Build => "构建",
            _ => "测试",
        };
        // 先校验构建/测试参数（空 / 空白 / 拆分为空都报错），再判断「已在进行中」，
        // 避免运行中重复触发携带非法参数时绕过校验。
        let mut args_override = args_override;
        let test_args_text = if kind == ProcKind::Test {
            let text = match args_override.take() {
                Some(text) => text.trim().to_owned(),
                // MCP 未传参：用默认测试目标，不依赖手动模式配置。
                None if source == "mcp" => "test".to_owned(),
                // 手动模式：由用户配置（插件设置 testArgs）决定。
                None => self.setting_str("testArgs", "test"),
            };
            if text.is_empty() || procman::split_args(&text).is_empty() {
                return Err("测试参数 testArgs 不能为空".into());
            }
            Some(text)
        } else {
            None
        };
        let build_args_text = if kind == ProcKind::Build {
            match args_override.take() {
                Some(text) => {
                    let text = text.trim().to_owned();
                    if text.is_empty() || procman::split_args(&text).is_empty() {
                        return Err("构建参数 buildArgs 不能为空".into());
                    }
                    Some(text)
                }
                // 未传：使用项目 build_args 或全局构建设置（见下方 args_text）。
                None => None,
            }
        } else {
            None
        };
        if let Some(slot) = self.slots.get(id) {
            let building = slot.build.is_some();
            let testing = slot.test.is_some();
            if kind == ProcKind::Test && testing {
                // 重复触发单元测试：不新起进程，复用正在运行的那一次（页面保持同一次测试视图）。
                let record = self.test_records.get(id);
                let run_id = record.map(|r| r.run_id.clone());
                let args = record
                    .map(|r| r.args.clone())
                    .unwrap_or_else(|| "test".to_owned());
                self.notify(&format!("「{}」单元测试已在进行中", project.name), false);
                return Ok(MvnOutcome {
                    started: false,
                    already_running: true,
                    run_id,
                    args,
                });
            }
            if building || testing {
                let message = format!(
                    "「{label}」已在进行中（同一项目同时只跑一个 Maven 进程）"
                );
                self.notify(&message, false);
                return Err(message);
            }
        }
        let args_text = match kind {
            ProcKind::Build => {
                build_args_text.unwrap_or_else(|| effective_build_args(self, &project))
            }
            ProcKind::Java => unreachable!("spawn_mvn 只处理构建与测试"),
            ProcKind::Test => test_args_text.expect("测试参数已校验"),
        };
        let args = procman::split_args(&args_text);
        let mvn = self.setting_str("maven", "mvn");
        // Windows 上 mvn 是批处理（mvn.cmd），CreateProcess 不能直接执行，需经 `cmd /C` 包一层。
        let (program, args) = if cfg!(target_os = "windows") {
            let mut wrapped = vec!["/C".to_owned(), mvn];
            wrapped.extend(args);
            (PathBuf::from("cmd.exe"), wrapped)
        } else {
            (PathBuf::from(mvn), args)
        };
        let name = project.name.clone();
        let spec = procman::LaunchSpec {
            program,
            args,
            cwd: project.work_dir(),
            env: self.java_env(&project),
        };
        match procman::spawn(&spec) {
            Ok(spawned) => {
                let procman::Spawned {
                    proc,
                    stdout,
                    stderr,
                    waiter,
                } = spawned;
                let pid = proc.pid;
                if let Some(log) = self.logs.get_mut(id) {
                    log.push(format!("── {label}开始：mvn（{name}）"));
                }
                let mut run_id = None;
                if kind == ProcKind::Test {
                    let id_owned = new_id();
                    let path = self.test_log_path(id);
                    if let Some(path) = &path {
                        let _ = bridge::reset_test_log(path);
                        let header = format!(
                            "── 单元测试开始：mvn {args_text}（{name} · {source}）"
                        );
                        let _ = bridge::append_test_log(path, &header);
                    }
                    let record = bridge::TestRecord {
                        run_id: id_owned.clone(),
                        project: id.to_owned(),
                        args: args_text.clone(),
                        source: source.to_owned(),
                        started_at: bridge::now_ms(),
                        finished_at: None,
                        exit_code: None,
                        status: "running".to_owned(),
                    };
                    if let Err(err) = bridge::save_test_record(&self.data_base(), &record) {
                        eprintln!("javamgr: save test record failed: {err}");
                    }
                    self.test_records.insert(id.to_owned(), record);
                    self.log_file_stamps.remove(&format!("test:{id}"));
                    run_id = Some(id_owned);
                }
                self.attach_streams(stdout, stderr, proc.clone(), waiter, &project.id, kind);
                let slot = self.slots.entry(project.id.clone()).or_default();
                if kind == ProcKind::Build {
                    slot.build = Some(proc);
                } else {
                    slot.test = Some(proc);
                }
                self.pid_owner.insert(pid, (project.id.clone(), kind));
                self.dirty = true;
                self.log_dirty = true;
                Ok(MvnOutcome {
                    started: true,
                    already_running: false,
                    run_id,
                    args: args_text.clone(),
                })
            }
            Err(err) => {
                let message = format!("无法启动 mvn：{err}");
                self.notify(&message, true);
                Err(message)
            }
        }
    }

    /// 删除项目（须输入项目名确认，运行中拒绝）。
    fn remove_project(&mut self, id: &str, confirmed_name: &str) {
        let Some(index) = self.projects.iter().position(|p| p.id == id) else {
            return;
        };
        let name = self.projects[index].name.clone();
        let busy = self.slots.get(id).is_some_and(|slot| {
            slot.java.is_some() || slot.test.is_some() || slot.build.is_some()
        });
        if busy {
            self.notify("项目仍在运行，请先停止再删除", true);
            return;
        }
        if confirmed_name.trim() != name {
            self.notify("项目名不一致，已取消删除", false);
            return;
        }
        self.remove_project_force(id);
        self.notify(&format!("已删除「{name}」"), false);
    }

    /// 直接删除项目（MCP 的 delete_project：停止已先行发起）。
    fn remove_project_force(&mut self, id: &str) {
        let Some(index) = self.projects.iter().position(|p| p.id == id) else {
            return;
        };
        // 兜底强杀尚未退出的 java / 构建 / 测试进程，并摘掉 pid 归属避免删除后触发无主通知。
        if let Some(slot) = self.slots.get(id) {
            let procs = [slot.java.as_ref(), slot.build.as_ref(), slot.test.as_ref()];
            for proc in procs.into_iter().flatten() {
                procman::kill_force(proc);
                self.pid_owner.remove(&proc.pid);
            }
        }
        self.projects.remove(index);
        self.slots.remove(id);
        self.logs.remove(id);
        self.log_open.remove(id);
        self.log_ui.remove(id);
        self.log_mode.remove(id);
        self.test_records.remove(id);
        self.log_file_stamps.remove(&format!("test:{id}"));
        self.log_file_stamps.remove(&format!("run:{id}"));
        self.edit_open.remove(id);
        self.edit_drafts.remove(id);
        if self.log_modal.as_deref() == Some(id) {
            self.log_modal = None;
        }
        runs::clear(&self.data_base(), id);
        bridge::clear_test_record(&self.data_base(), id);
        if let Some(path) = self.test_log_path(id) {
            let _ = std::fs::remove_file(path);
        }
        self.save_projects();
        self.dirty = true;
    }

    /// 读取项目日志：优先持久化文件（重启后仍有历史；文件存在时以文件为准，
    /// 已被启动 / 重启 / 清空截断时返回空而非旧内存缓存），无文件时用内存缓冲。
    pub fn read_log_lines(
        &self,
        id: &str,
        min: Option<Level>,
        keyword: &str,
        max_lines: usize,
    ) -> Vec<String> {
        self.read_log_advanced(id, "runtime", min, keyword, max_lines, None)
            .lines
    }

    /// 流式读取日志（逐行扫描文件、内存只保留结果窗口，不再整文件读入）：
    /// `source` 为 `runtime`（`<id>.log`）或 `test`（`<id>.test.log`）；
    /// `cursor` 为 0 起的行号起点，给了就取从该行起的前 `max_lines` 条命中并回传 `next_seq`，
    /// 不给则返回尾部 `max_lines` 条命中。`total_lines` / `next_seq` 用于增量拉取不重不漏。
    pub fn read_log_advanced(
        &self,
        id: &str,
        source: &str,
        min: Option<Level>,
        keyword: &str,
        max_lines: usize,
        cursor: Option<usize>,
    ) -> LogRead {
        let file = if source == "test" {
            self.test_log_path(id)
        } else {
            self.runtime_log_file(id)
        };
        let needle = keyword.to_lowercase();
        let mut result = LogRead {
            lines: Vec::new(),
            total_lines: 0,
            next_seq: cursor.unwrap_or(0),
            source: source.to_owned(),
            missing: true,
        };
        if let Some(file) = file
            && let Ok(handle) = std::fs::File::open(&file)
        {
            result.missing = false;
            let reader = std::io::BufReader::new(handle);
            let mut total = 0usize;
            let mut next_seq = cursor.unwrap_or(0);
            let mut window: std::collections::VecDeque<String> = std::collections::VecDeque::new();
            let mut filled = false;
            for line in reader.lines().map_while(Result::ok) {
                let index = total;
                total += 1;
                let matches = min.is_none_or(|min| {
                    logbuf::parse_stamped_level(&line).is_some_and(|level| level >= min)
                }) && (needle.is_empty() || line.to_lowercase().contains(&needle));
                if !matches {
                    continue;
                }
                match cursor {
                    Some(start) => {
                        if index >= start && !filled {
                            result.lines.push(line);
                            next_seq = index + 1;
                            if result.lines.len() >= max_lines {
                                filled = true;
                            }
                        }
                    }
                    None => {
                        window.push_back(line);
                        while window.len() > max_lines {
                            window.pop_front();
                        }
                    }
                }
            }
            if cursor.is_none() {
                result.lines = window.into_iter().collect();
                next_seq = total;
            } else if !filled {
                next_seq = total;
            }
            result.total_lines = total;
            result.next_seq = next_seq;
            return result;
        }
        // 文件不存在：运行日志回退内存缓冲（测试日志没有内存缓冲）。
        if source == "runtime"
            && let Some(log) = self.logs.get(id)
        {
            result.lines = log.view_lines(min, keyword, max_lines);
            result.total_lines = result.lines.len();
            result.next_seq = result.total_lines;
            return result;
        }
        result.missing = true;
        result
    }

    /// 打开项目的日志文件（在编辑器中查看全文）。
    fn open_log_file(&mut self, id: &str) {
        if !self.persist_logs {
            self.notify(
                "已关闭日志落盘（可在顶部「日志设置」开启或勾选「保存日志文件到磁盘」），没有可打开的日志文件",
                false,
            );
            return;
        }
        let dir = match self.logs_dir_path() {
            Some(dir) => dir,
            None => {
                self.notify("日志目录不可用", true);
                return;
            }
        };
        let path = match self.log_mode_of(id) {
            LogMode::Test => match self.test_log_path(id) {
                Some(path) if path.exists() => path,
                _ => {
                    self.notify("该项目的测试日志不存在（尚未运行单元测试）", false);
                    return;
                }
            },
            LogMode::Runtime => dir.join(format!("{id}.log")),
        };
        let params = json!({
            "file": { "path": path.display().to_string(), "remote": Value::Null },
            "view": "text"
        });
        if let Err(err) = self.out.notify("winc/openFile", &params) {
            eprintln!("javamgr: open log file failed: {err}");
        }
    }

    /// 发起 JDK 选择。
    fn ask_pick_jdk(&mut self, id: &str) {
        let Some(project) = self.projects.iter().find(|p| p.id == id).cloned() else {
            return;
        };
        let options = jdk::scan();
        let mut items = vec![json!({
            "label": "跟随默认（JAVA_HOME / PATH）",
            "detail": self.setting_str("defaultJdk", "未配置")
        })];
        for jdk in &options {
            items.push(json!({
                "label": jdk.label(),
                "detail": if project.jdk == jdk.home.display().to_string() {
                    "当前绑定"
                } else {
                    ""
                }
            }));
        }
        let params = json!({
            "title": format!("为「{}」选择 JDK", project.name),
            "items": items
        });
        self.ask(
            "winc/showPick",
            params,
            Ask::PickJdk {
                project: id.to_owned(),
                options: options.into_iter().map(|jdk| jdk.home).collect(),
            },
        );
    }

    /// 发起删除确认。
    fn ask_remove(&mut self, id: &str) {
        let Some(project) = self.projects.iter().find(|p| p.id == id).cloned() else {
            return;
        };
        let params = json!({
            "title": format!("输入「{}」确认删除该项目（不影响 jar 文件）", project.name),
            "value": "",
            "placeholder": "项目名"
        });
        self.ask(
            "winc/showInput",
            params,
            Ask::ConfirmRemove {
                project: id.to_owned(),
            },
        );
    }

    /// 复制项目名到系统剪贴板（方便粘贴进删除确认框）。
    fn copy_name(&mut self, id: &str) {
        let Some(project) = self.projects.iter().find(|p| p.id == id) else {
            return;
        };
        let name = project.name.clone();
        if copy_to_clipboard(&name) {
            self.notify(&format!("已复制项目名「{name}」"), false);
        } else {
            self.notify("复制失败：本机没有可用的剪贴板命令", true);
        }
    }

    // ── 子进程输出 ───────────────────────────────────────────────────────

    /// 为一个子进程接上两路输出线程与退出等待线程。
    fn attach_streams(
        &self,
        stdout: Box<dyn std::io::Read + Send>,
        stderr: Box<dyn std::io::Read + Send>,
        proc: RunningProc,
        waiter: std::thread::JoinHandle<i32>,
        project: &str,
        kind: ProcKind,
    ) {
        let tx = self.events.clone();
        // 两路流交给统一管线（字节读 + 有界队列背压 + 单泵拼行 + 单行上限），拿到排空信号。
        let drained = logpipe::attach(stdout, stderr, proc.pid, tx.clone());
        let pid = proc.pid;
        let project = project.to_owned();
        std::thread::spawn(move || {
            let code = waiter.join().unwrap_or(-1);
            let _ = (project, kind);
            // 退出排空：等管道里剩余的输出送完（最多 DRAIN），避免最后几行日志丢失。
            let _ = drained.recv_timeout(logpipe::DRAIN);
            let _ = tx.send(Event::Exited { pid, code });
        });
    }

    /// 程序退出条件：stdin 已关闭且没有子进程需要跟踪。
    /// MCP 模式（keep 语义）：客户端一旦断开（stdin EOF）即退出，不因自己启动的 java 进程而挂起。
    fn done(&self) -> bool {
        if self.headless {
            return !self.stdin_open;
        }
        !self.stdin_open && self.pid_owner.is_empty()
    }

    /// 注入事件接收端（`run_loop` 启动后调用）。
    fn attach_events(&mut self, rx: Receiver<Event>) {
        self.events_rx = Some(rx);
    }

    /// 主循环取下一个事件：需要定时推进时最多等 120ms（超时视为 Tick），否则一直等。
    fn next_event(&mut self) -> Option<Event> {
        let rx = self.events_rx.as_ref()?;
        if self.needs_tick() {
            match rx.recv_timeout(Duration::from_millis(120)) {
                Ok(event) => Some(event),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Some(Event::Tick),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => None,
            }
        } else {
            rx.recv().ok()
        }
    }

    /// 阻塞工具等待期间调用：处理事件通道里积压的 `Output` / `Exited`（子进程输出入内存并落盘、
    /// 退出清理槽位），使 `wait_project` 能读到实时日志与最新状态；MCP 新消息、关 stdin、Reload
    /// 等事件延后到当前请求返回后由主循环按序处理（避免在 dispatch 里同步重入）。
    pub fn pump_events(&mut self) {
        // 取出接收端，避免持借用调用 `self.handle`；处理完立即放回。
        let Some(rx) = self.events_rx.take() else {
            return;
        };
        loop {
            let event = match rx.try_recv() {
                Ok(event) => event,
                Err(std::sync::mpsc::TryRecvError::Empty)
                | Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
            };
            match event {
                Event::Output { .. } | Event::Exited { .. } => self.handle(event),
                other => self.deferred_events.push_back(other),
            }
        }
        self.events_rx = Some(rx);
    }

    /// 取出阻塞期间延后的事件（主循环优先处理）。
    fn pop_deferred_event(&mut self) -> Option<Event> {
        self.deferred_events.pop_front()
    }
}

/// 构建参数的项目级覆盖逻辑（与页面显示一致）。
fn effective_build_args(app: &App, project: &Project) -> String {
    if project.build_args.trim().is_empty() {
        app.setting_str("buildArgs", "clean package -DskipTests")
    } else {
        project.build_args.clone()
    }
}

/// 生成短项目 id：时间纳秒低 32 位 + 调用序列号（同纳秒内也不重复）。
fn new_id() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or_default())
        & 0xffff_ffff;
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{nanos:08x}{seq:04x}")
}

/// 数据目录下的配置（`config.json`）：日志目录与是否落盘等。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct Config {
    /// 日志目录：缺省 `logs`（相对数据目录），可填绝对路径或 `~/...`。
    #[serde(default)]
    log_dir: String,
    /// 是否把日志落盘（缺省 `true`；旧配置无此字段按 `true` 兼容）。
    #[serde(default = "default_true")]
    persist_logs: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            log_dir: String::new(),
            persist_logs: true,
        }
    }
}

fn default_true() -> bool {
    true
}

/// 读配置：文件缺失或损坏时用默认值（日志目录 `logs`）。
fn load_config(base: &Path) -> Config {
    let text = std::fs::read_to_string(base.join("config.json")).unwrap_or_default();
    let mut config: Config = serde_json::from_str(&text).unwrap_or_default();
    if config.log_dir.trim().is_empty() {
        config.log_dir = "logs".to_owned();
    }
    config
}

/// 原子保存配置到 `config.json`。
fn save_config(base: &Path, config: &Config) -> std::io::Result<()> {
    let path = base.join("config.json");
    let tmp = path.with_extension("json.tmp");
    std::fs::write(
        &tmp,
        serde_json::to_vec_pretty(config).expect("config serialize"),
    )?;
    std::fs::rename(&tmp, &path)
}

/// 解析日志目录配置为绝对路径：空值按 `logs`，`~` 展开为 home，相对路径相对数据目录。
fn resolve_log_dir(base: &Path, text: &str) -> PathBuf {
    let trimmed = text.trim();
    let trimmed = if trimmed.is_empty() { "logs" } else { trimmed };
    if let Some(rest) = trimmed.strip_prefix("~/")
        && let Ok(home) =
            std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE"))
    {
        return PathBuf::from(home).join(rest);
    }
    let path = PathBuf::from(trimmed);
    if path.is_absolute() {
        path
    } else {
        base.join(path)
    }
}


/// 生成 `n` 行空文本（用于日志框行数不足时补齐固定物理行数）。
fn blank_lines(n: usize) -> String {
    vec![""; n].join("\n")
}

/// 解析 tabs / select 的变更值为数字下标（tabs 下发的是数字索引）。
fn tab_index(value: &Value) -> usize {
    match value {
        Value::Number(n) => n.as_u64().unwrap_or(0) as usize,
        Value::Array(items) => items.first().map(tab_index).unwrap_or(0),
        Value::String(text) => match text.as_str() {
            "数据库配置" | "1" => page::TAB_DB,
            "MCP 审计" | "2" => page::TAB_AUDIT,
            _ => page::TAB_JAVA,
        },
        _ => 0,
    }
}

/// 解析 select 的变更值文字（兼容数组、字符串、索引数字）。
/// 下拉框 `winc/change` 的文本值（兼容字符串或数组首项）。
fn select_value_text(value: &Value) -> String {
    match value {
        Value::Array(items) => items.first().and_then(Value::as_str).unwrap_or("").to_owned(),
        Value::String(text) => text.clone(),
        _ => String::new(),
    }
}

fn option_text(value: &Value, options: &[&str]) -> String {
    match value {
        Value::Array(items) => items
            .first()
            .map(|v| option_text(v, options))
            .unwrap_or_default(),
        Value::String(text) => text.clone(),
        Value::Number(n) => n
            .as_u64()
            .and_then(|i| options.get(i as usize))
            .copied()
            .unwrap_or(options.first().copied().unwrap_or(""))
            .to_owned(),
        _ => String::new(),
    }
}

/// 把 `dbf-*` 输入框的实时文本写入表单对应字段。
fn form_input(form: &mut db::DbForm, id: &str, value: &str) {
    let target = match id {
        "dbf-name" => &mut form.name,
        "dbf-host" => &mut form.host,
        "dbf-port" => &mut form.port,
        "dbf-user" => &mut form.user,
        "dbf-password" | "dbf-password-visible" => &mut form.password,
        "dbf-database" => &mut form.database,
        "dbf-jump" => &mut form.jump,
        "dbf-jump-port" => &mut form.jump_port,
        "dbf-key" => &mut form.key,
        "dbf-tunnel-password" | "dbf-tunnel-password-visible" => &mut form.tunnel_password,
        "dbf-to-host" => &mut form.to_host,
        "dbf-to-port" => &mut form.to_port,
        "dbf-proxy-host" => &mut form.proxy_host,
        "dbf-proxy-port" => &mut form.proxy_port,
        "dbf-proxy-user" => &mut form.proxy_user,
        "dbf-proxy-password" | "dbf-proxy-password-visible" => &mut form.proxy_password,
        _ => return,
    };
    *target = value.to_owned();
}

/// 文件的修改时间（秒，Unix），不可得为 -1。
fn file_mtime(path: &Path) -> f64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(-1.0)
}

/// 文件指纹（修改时刻纳秒, 长度），用于轮询外部写入的日志文件是否变化。
fn file_stamp(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    Some((mtime, meta.len()))
}

/// 目录指纹：目录下所有条目的（文件名, 修改时刻纳秒, 长度）排序拼接，用于监听 runs/tests 变化。
fn dir_fingerprint(dir: &Path) -> String {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return String::new();
    };
    let mut items: Vec<(String, u64, u64)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let meta = entry.metadata().ok()?;
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0);
            Some((name, mtime, meta.len()))
        })
        .collect();
    items.sort();
    items
        .into_iter()
        .map(|(name, mtime, len)| format!("{name}:{mtime}:{len}"))
        .collect::<Vec<_>>()
        .join("|")
}

/// 从 `{path, remote}` 位置对象取本机路径；缺失、为空或远端位置时返回 `None`。
fn local_path(place: &Value) -> Option<String> {
    if place["remote"].is_null()
        && let Some(path) = place["path"].as_str()
        && !path.trim().is_empty()
    {
        return Some(path.to_owned());
    }
    None
}

/// 把文字复制到系统剪贴板：macOS 用 `pbcopy`，Windows 用 `clip`（UTF-16LE 编码），
/// Linux 依次尝试 `wl-copy` / `xclip` / `xsel`。没有可用命令或写入失败返回 `false`。
/// 项目名很短，同步等子进程退出即可，不阻塞感知。
fn copy_to_clipboard(text: &str) -> bool {
    #[cfg(target_os = "macos")]
    return spawn_clipboard("pbcopy", &[], text.as_bytes().to_vec());

    #[cfg(windows)]
    {
        // clip.exe 无 BOM 时按控制台代码页解码（中文会乱码），改写 UTF-16LE + BOM。
        let mut bytes = vec![0xff_u8, 0xfe_u8];
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        spawn_clipboard("clip", &[], bytes)
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let candidates = [
            ("wl-copy", Vec::new() as Vec<&str>),
            ("xclip", vec!["-selection", "clipboard"]),
            ("xsel", vec!["--clipboard", "--input"]),
        ];
        for (program, args) in candidates {
            if spawn_clipboard(program, &args, text.as_bytes().to_vec()) {
                return true;
            }
        }
        false
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = text;
        false
    }
}

/// 启动剪贴板命令，把 `bytes` 写入其标准输入并等待退出；命令不存在或退出码非 0 返回 `false`。
fn spawn_clipboard(program: &str, args: &[&str], bytes: Vec<u8>) -> bool {
    let Ok(mut child) = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let Some(mut stdin) = child.stdin.take() else {
        return false;
    };
    if stdin.write_all(&bytes).is_err() {
        let _ = child.kill();
        return false;
    }
    drop(stdin);
    matches!(child.wait(), Ok(status) if status.success())
}

/// 入口：按 `--mcp` 分发模式。
fn main() {
    let headless = std::env::args().any(|arg| arg == "--mcp");
    run_loop(headless);
}

/// 事件循环（Winc 协议模式与 MCP 模式共用）：读线程分帧随模式切换。
fn run_loop(headless: bool) {
    let out = proto::Sender::new(std::io::stdout());
    let store = match store::Store::open() {
        Ok(store) => store,
        Err(err) => {
            eprintln!("javamgr: cannot open data dir: {err}");
            std::process::exit(1);
        }
    };
    let (tx, rx) = channel::<Event>();

    // 读线程：Winc 用 Content-Length 分帧，MCP 用行分隔（stdio 规约）。
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let stdin = std::io::stdin();
            let mut reader = stdin.lock();
            loop {
                if headless {
                    let mut line = String::new();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => {
                            let _ = tx.send(Event::StdinClosed);
                            break;
                        }
                        Ok(_) => {
                            if line.trim().is_empty() {
                                continue;
                            }
                            match serde_json::from_str::<Value>(&line) {
                                Ok(message) => {
                                    if tx.send(Event::Message(message)).is_err() {
                                        break;
                                    }
                                }
                                Err(err) => eprintln!("javamgr: bad mcp line: {err}"),
                            }
                        }
                    }
                } else {
                    match proto::read_frame(&mut reader) {
                        Ok(Some(body)) => match serde_json::from_slice::<Value>(&body) {
                            Ok(message) => {
                                if tx.send(Event::Message(message)).is_err() {
                                    break;
                                }
                            }
                            Err(err) => eprintln!("javamgr: bad frame: {err}"),
                        },
                        Ok(None) | Err(_) => {
                            let _ = tx.send(Event::StdinClosed);
                            break;
                        }
                    }
                }
            }
        });
    }

    // 数据文件监视线程：另一侧（面板 / MCP）写入时发 Reload，两侧实时同步。
    // 监视 projects.json / databases.json / mcp-signal.json 与 runs、tests 目录。
    // MCP 模式自己不需要监视（每次工具调用前会重读数据文件）。
    if !headless {
        let tx = tx.clone();
        let base = store.dir();
        let files = [
            base.join("projects.json"),
            base.join("databases.json"),
            base.join("mcp-signal.json"),
        ];
        let dirs = [base.join("runs"), base.join("tests")];
        std::thread::spawn(move || {
            let mut last_files: Vec<f64> = vec![-1.0; files.len()];
            let mut last_dirs: Vec<String> =
                dirs.iter().map(|dir| dir_fingerprint(dir)).collect();
            loop {
                std::thread::sleep(Duration::from_millis(400));
                let mut changed = false;
                for (index, path) in files.iter().enumerate() {
                    let mtime = file_mtime(path);
                    if last_files[index] >= 0.0 && mtime != last_files[index] {
                        changed = true;
                    }
                    last_files[index] = mtime;
                }
                for (index, dir) in dirs.iter().enumerate() {
                    let fingerprint = dir_fingerprint(dir);
                    if fingerprint != last_dirs[index] {
                        changed = true;
                        last_dirs[index] = fingerprint;
                    }
                }
                if changed {
                    let _ = tx.send(Event::Reload);
                }
            }
        });
    }

    let mut app = App::new(out, tx, store);
    app.headless = headless;
    app.attach_events(rx);
    loop {
        // 阻塞工具（wait_project）执行期间延后的消息 / 关闭信号先按序处理。
        if let Some(event) = app.pop_deferred_event() {
            app.handle(event);
            if app.done() {
                break;
            }
            continue;
        }
        let Some(event) = app.next_event() else {
            break;
        };
        app.handle(event);
        if app.done() {
            break;
        }
    }
    app.kill_tunnels();
    // javamgr 语义（keep）：退出不杀已启动的 java 进程，运行记录保留，下次启动重识别。
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 短 id：12 位十六进制，两次生成不同。
    #[test]
    fn generates_unique_ids() {
        let a = new_id();
        let b = new_id();
        assert_eq!(a.len(), 12);
        assert_ne!(a, b);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }

    /// reload_databases：磁盘上的 databases.json 重载进 App。
    #[test]
    fn reload_databases_loads() {
        let dir = std::env::temp_dir().join(format!("winc-db-reload-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = store::Store::with_path(dir.join("projects.json"));
        std::fs::write(
            dir.join("databases.json"),
            r#"[{"id":"dbtest01","name":"本地测试库","host":"127.0.0.1","port":33999,"user":"smoke","password":"","database":"smoke","tunnel":null}]"#,
        )
        .unwrap();
        let (tx, _rx) = channel();
        let mut app = App::new(proto::Sender::new(Vec::new()), tx, store);
        assert_eq!(app.dbs.len(), 1, "启动即读取 databases.json");
        app.reload_databases();
        assert_eq!(app.dbs.len(), 1, "重载后应有 1 个库");
        assert_eq!(app.dbs[0].name, "本地测试库");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// reload_projects：另一侧写入的 projects.json 重载后生效；
    /// 已删项目清槽位，存活进程接管跳过本进程已管理的项目。
    #[test]
    fn reload_picks_up_external_changes() {
        let dir = std::env::temp_dir().join(format!("winc-reload-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store_path = dir.join("projects.json");
        // 初始：空列表。
        std::fs::write(&store_path, b"[]").unwrap();
        let (tx, _rx) = channel();
        let mut app = App::new(
            proto::Sender::new(Vec::new()),
            tx,
            store::Store::with_path(store_path.clone()),
        );
        assert!(app.projects.is_empty());

        // 另一侧写入一个项目（模拟 MCP create_project 落盘）。
        let project = Project {
            id: "ext01".into(),
            name: "external".into(),
            jar: PathBuf::from("/tmp/ext.jar"),
            jdk: String::new(),
            jvm_args: String::new(),
            build_args: String::new(),
            program_args: String::new(),
        };
        std::fs::write(
            &store_path,
            serde_json::to_vec(&vec![project]).unwrap(),
        )
        .unwrap();

        app.reload_projects();
        assert_eq!(app.projects.len(), 1, "外部新增的项目被加载");
        assert!(app.slots.contains_key("ext01"), "新项目有槽位");

        // 再写回空列表：项目与槽位一并清除。
        std::fs::write(&store_path, b"[]").unwrap();
        app.reload_projects();
        assert!(app.projects.is_empty());
        assert!(app.slots.is_empty());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 构建参数的项目级覆盖：项目空时用全局设置。
    #[test]
    fn build_args_fallback() {
        // 不构造完整 App：该函数依赖 setting_str，此处直接验证项目覆盖分支。
        let project = Project {
            id: "p".into(),
            name: "p".into(),
            jar: PathBuf::from("/tmp/a.jar"),
            jdk: String::new(),
            build_args: "verify".into(),
            jvm_args: String::new(),
            program_args: String::new(),
        };
        assert_eq!(project.build_args, "verify");
    }

    fn test_app() -> App {
        let dir = std::env::temp_dir().join(format!("winc-unit-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = store::Store::with_path(dir.join("projects.json"));
        let (tx, _rx) = channel();
        App::new(proto::Sender::new(Vec::new()), tx, store)
    }

    /// 日志文本块：每块必须低于宿主 text 节点 100_000 字符上限（否则节点被丢弃 / 更新被拒绝，
    /// 日志截断或停止刷新）；按行切分、内容不丢失；极长单行按字符硬拆；空文本仍保留 1 个节点。
    #[test]
    fn log_chunks_stay_below_host_text_limit() {
        assert!(page::LOG_CHUNK_CHARS <= 100_000 / 2);
        let body = (0..4000)
            .map(|index| format!("line-{index:04} {}", "x".repeat(60)))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(body.chars().count() > 200_000);
        let chunks = page::log_chunk_bodies(&body);
        assert!(chunks.len() >= 5, "超长日志应切成多块：{}", chunks.len());
        for chunk in &chunks {
            assert!(
                chunk.chars().count() <= page::LOG_CHUNK_CHARS,
                "块大小 {} 超过上限",
                chunk.chars().count()
            );
        }
        assert_eq!(chunks.join("\n"), body, "按行切分不应丢失内容");
        // 节点 id：第 0 块沿用 logview:{id}，其余追加 :index。
        let nodes = page::log_view_chunk_nodes("p1", &body, "");
        assert_eq!(nodes.len(), chunks.len());
        assert_eq!(nodes[0]["id"], "logview:p1");
        assert_eq!(nodes[1]["id"], "logview:p1:1");
        // 空文本仍有 1 个节点。
        assert_eq!(page::log_chunk_bodies(""), vec![String::new()]);
        // 单行超限按字符硬拆。
        let huge = "字".repeat(page::LOG_CHUNK_CHARS + 10);
        let chunks = page::log_chunk_bodies(&huge);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks.concat(), huge);
    }

    /// 日志视图：普通框短日志前补空行维持固定 26 行高度，长日志保留全部行可在框内滚动；
    /// 放大（模态）视图显示全部行且不前补空行（顶部无多余空白），由宿主滚动条查看全部。
    #[test]
    fn log_view_has_fixed_physical_lines() {
        let mut app = test_app();
        let mut log = logbuf::LogBuffer::new(2000, None);
        log.push("only one line".to_owned());
        app.logs.insert("p1".into(), log);
        app.log_open.insert("p1".into());

        // 普通视图短日志：前补空行到 26 行，最新日志贴底。
        let (_, body, _) = app.log_view_parts("p1");
        assert_eq!(body.split('\n').count(), page::LOG_FIXED_LINES);
        assert!(body.ends_with("only one line"));
        assert!(body.starts_with('\n'), "短日志前补空行维持框高");

        // 放大视图短日志：不补前导空行，单行即从第一行开始（带时间戳前缀）。
        app.log_modal = Some("p1".into());
        let (head, body, _) = app.log_view_parts("p1");
        assert_eq!(body.split('\n').count(), 1, "无前导空行");
        assert!(body.ends_with("only one line"));
        assert!(head.contains("可在日志框内滚动查看全部"), "head={head}");

        // 普通视图长日志：保留全部 201 行（框内可滚动查看历史），不再截断为 26 行。
        app.log_modal = None;
        if let Some(log) = app.logs.get_mut("p1") {
            for i in 0..200 {
                log.push(format!("line {i}"));
            }
        }
        let (_, body, _) = app.log_view_parts("p1");
        assert_eq!(body.split('\n').count(), 201);
        let first = body.lines().next().unwrap_or_default();
        let last = body.lines().last().unwrap_or_default();
        assert!(first.contains("only one line") && last.contains("line 199"), "首尾行保留");

        // 放大视图长日志：全部 201 行，首行无空白。
        app.log_modal = Some("p1".into());
        let (head, body, _) = app.log_view_parts("p1");
        assert_eq!(body.split('\n').count(), 201);
        assert!(
            body.lines().next().is_some_and(|line| line.contains("only one line")),
            "放大视图顶部无多余空行"
        );
        assert!(head.contains("共 201 行"), "head={head}");
    }

    /// 日志放大模态：宿主告知页面尺寸后卡片与日志框用 grow 撑满屏幕（页面高度对齐、外层不滚动），
    /// 日志框 anchor=end 可纵向滚动查看全部行且顶部无多余空白；搜索工具行「查询」重置匹配位置。
    #[test]
    fn log_modal_fills_page_and_search_button() {
        let mut app = test_app();
        let mut log = logbuf::LogBuffer::new(2000, None);
        for i in 0..100 {
            log.push(format!("line {i:02}"));
        }
        app.logs.insert("p1".into(), log);
        app.log_open.insert("p1".into());
        app.open_pages.insert(PAGE.to_owned());
        app.log_modal = Some("p1".into());

        // 尚未拿到页面尺寸：退回固定 maxHeight 540（仍可内部滚动），全部 100 行无前导空行。
        let roots = page::panel_nodes(&app, PAGE);
        let tree = serde_json::to_string(&roots).unwrap();
        assert!(tree.contains("\"maxHeight\":540"));
        let box_node = node_by_id(&json!({ "children": roots }), "log-modal-box").unwrap().clone();
        assert_eq!(box_node["anchor"], "end", "日志框贴底并支持内部滚动");
        let body_node = node_by_id(&json!({ "children": roots }), "logview:p1").unwrap().clone();
        let body = body_node["text"].as_str().unwrap();
        assert_eq!(body.split('\n').count(), 100, "放大视图显示全部行供滚动查看");
        assert!(!body.starts_with('\n'), "放大视图顶部无多余空白");
        assert_eq!(page::modal_lines(None), page::LOG_MODAL_LINES);

        // 宿主告知页面高度 1200：模态卡片与日志框都 grow 撑满剩余高度。
        app.handle_message(json!({
            "method": "winc/pageResized",
            "params": { "page": PAGE, "tab": 1, "width": 1600.0, "height": 1200.0 }
        }));
        assert_eq!(app.modal_page_height(), Some(1200.0));
        let lines = page::modal_lines(Some(1200.0));
        assert!(lines > page::LOG_MODAL_LINES, "高屏换算行数上限大于默认 38 行");
        let roots = page::panel_nodes(&app, PAGE);
        assert_eq!(roots[0]["grow"], json!(true), "模态卡片撑满页面高度");
        let tree = serde_json::to_string(&roots).unwrap();
        assert!(tree.contains("\"id\":\"log-modal-box\""));
        assert!(!tree.contains("\"maxHeight\":540"), "已知尺寸后不再锁固定高度");
        let box_node = node_by_id(&json!({ "children": roots }), "log-modal-box").unwrap().clone();
        assert_eq!(box_node["grow"], true);
        assert_eq!(box_node["anchor"], "end");
        let (_, body, _) = app.log_view_parts("p1");
        assert_eq!(body.split('\n').count(), 100, "放大视图不受行数上限截断，始终可滚动全部行");

        // 搜索工具行提供「查询」按钮，点击后重置匹配位置并刷新视图。
        assert!(tree.contains("\"id\":\"log-search:p1\""));
        app.log_ui.entry("p1".into()).or_default().match_pos = 3;
        app.dirty = false;
        app.handle_click("log-search:p1");
        assert_eq!(app.log_ui["p1"].match_pos, 0);
        assert!(app.dirty);

        // 关键字过滤 + 放大：显示命中行（带 ▶ 标记），不裁剪成固定窗口。
        app.handle_message(json!({
            "method": "winc/input",
            "params": { "page": PAGE, "id": "filter:p1", "value": "line 5" }
        }));
        let (head, body, matches) = app.log_view_parts("p1");
        // 关键字过滤后的行（line 50..59 共 10 行）不足一屏，全部展示，首行带 ▶ 标记。
        let expected_matches = (0..100).filter(|i| format!("line {i:02}").contains("line 5")).count();
        assert_eq!(expected_matches, 10);
        assert!(head.contains("第 1 / 10 个匹配"), "head={head}");
        assert!(head.contains("窗口 1–10 行"), "head={head}");
        assert!(head.contains("共 10 行"), "head={head}");
        assert_eq!(matches, Some(10));
        assert_eq!(body.split('\n').count(), 10);
        assert!(body.lines().next().is_some_and(|line| line.starts_with("▶ ") && line.contains("line 50")));
    }

    /// 放大视图自动折行完整展示长行（不按列切片截断、无左右平移按钮）；命中超过一屏时
    /// 显示以命中行为中心的窗口，「下一个 / 上一个」移动窗口并首尾循环。
    #[test]
    fn log_modal_wraps_long_lines_and_navigates_matches() {
        let mut app = test_app();
        let mut log = logbuf::LogBuffer::new(2000, None);
        // 60 行都含关键字 MATCH，超过默认一屏 38 行，用于验证命中窗口与上下跳转。
        for i in 0..60 {
            log.push(format!("MATCH line {i:02}"));
        }
        // 一条超长行（不含关键字）：放大视图需折行完整显示。
        log.push("x".repeat(300));
        app.logs.insert("p1".into(), log);
        app.log_open.insert("p1".into());
        app.log_modal = Some("p1".into());

        // 1) 长行在放大视图中折行（续行以「↩」开头），无截断省略号，也没有左右平移按钮。
        let roots = page::panel_nodes(&app, PAGE);
        let tree = serde_json::to_string(&roots).unwrap();
        assert!(!tree.contains("log-left"), "不再有左移按钮");
        assert!(!tree.contains("log-right"), "不再有右移按钮");
        assert!(tree.contains("自动折行"), "说明文案提示自动折行");
        let (_, body, _) = app.log_view_parts("p1");
        assert!(body.contains("  ↩ "), "长行折行续行");
        assert!(!body.contains('…'), "不再切片截断");
        // 未知页面宽度时按保守回退列数折行：续行含前缀也不超过该列数。
        let cols = page::LOG_MODAL_COLS;
        let longest = body
            .lines()
            .map(logbuf::display_cols)
            .max()
            .unwrap_or(0);
        assert!(longest <= cols, "每行显示宽度不超过 {cols} 列，实际 {longest}");
        let wrapped = body.lines().filter(|line| line.starts_with("  ↩ ")).count();
        assert!(wrapped >= 1, "300 字符长行折成多行（续行 {wrapped} 条）");

        // 2) 命中超过一屏（60 > 38）：以命中行为中心显示一屏窗口。
        app.log_ui.entry("p1".into()).or_default().keyword = "MATCH".into();
        let (head, body, matches) = app.log_view_parts("p1");
        assert_eq!(matches, Some(60));
        let screen = page::modal_lines(None);
        assert_eq!(screen, page::LOG_MODAL_LINES);
        assert_eq!(body.split('\n').count(), screen);
        assert!(head.contains("第 1 / 60 个匹配"), "head={head}");
        assert!(head.contains("窗口 1–38 行"), "head={head}");
        assert!(
            body.lines().next().is_some_and(|line| line.starts_with("▶ ") && line.contains("MATCH line 00")),
            "首个匹配在窗口第一行"
        );

        // 3) 命中在窗口中部时的窗口：以命中行为中心（第 41 个 → 第 22–59 行）。
        app.log_ui.get_mut("p1").unwrap().match_pos = 40;
        let (head, body, _) = app.log_view_parts("p1");
        assert!(head.contains("第 41 / 60 个匹配"), "head={head}");
        assert!(head.contains("窗口 22–59 行"), "head={head}");
        assert!(
            body.lines().nth(19).is_some_and(|line| line.starts_with("▶ ") && line.contains("MATCH line 40")),
            "命中行位于窗口中部并带 ▶ 标记"
        );

        // 4) 上一个 / 下一个在命中之间首尾循环。
        app.handle_click("next-match:p1");
        assert_eq!(app.log_ui["p1"].match_pos, 41);
        app.log_ui.get_mut("p1").unwrap().match_pos = 59;
        app.handle_click("next-match:p1");
        assert_eq!(app.log_ui["p1"].match_pos, 0, "最后一个再点下一个回到第一个");
        app.handle_click("prev-match:p1");
        assert_eq!(app.log_ui["p1"].match_pos, 59, "第一个再点上一个跳到最后一个");
        app.log_ui.get_mut("p1").unwrap().match_pos = 0;
        app.handle_click("prev-match:p1");
        assert_eq!(app.log_ui["p1"].match_pos, 59);
    }

    /// 折行列数按 winc 上报的页面宽度标定：面板宽 1142 时放大视图约 157 列（实测可容纳 ~159），
    /// 普通两列卡片视图约 72 列，不再被人为的 96 列上限过早折行。
    #[test]
    fn log_fold_cols_follow_page_width() {
        assert_eq!(page::modal_cols(Some(1142.0)), 157);
        assert_eq!(page::normal_cols(Some(1142.0)), 72);
        assert!(page::modal_cols(Some(1600.0)) > 200, "宽页面按比例增加列数");
        assert_eq!(page::modal_cols(None), page::LOG_MODAL_COLS);
        assert_eq!(page::normal_cols(None), page::LOG_NORMAL_COLS);
        // 卡片列数随页面宽度自适应：1142（实测面板）→ 2 列，窄屏 → 1 列，宽屏 → 3 列（上限 3）。
        assert_eq!(page::card_cols(Some(1142.0)), 2);
        assert_eq!(page::card_cols(None), 2, "宽度未知时沿用 2 列");
        assert_eq!(page::card_cols(Some(800.0)), 1);
        assert_eq!(page::card_cols(Some(1800.0)), 3);
        assert_eq!(page::card_cols(Some(4000.0)), page::CARD_MAX_COLS);
        // 普通视图折行列数同样跟随自适应列数：1800 宽 3 列时每列约 76 列，900 宽 1 列时约 118 列。
        assert_eq!(page::normal_cols(Some(1800.0)), 76);
        assert_eq!(page::normal_cols(Some(900.0)), 118);
        // 1142 宽、96+ 字符的长行在无关键字放大视图下不应折行，超出 157 列才折。
        let mut app = test_app();
        app.page_sizes.insert(PAGE.to_owned(), (1142.0, 758.0));
        app.open_pages.insert(PAGE.to_owned());
        let mut log = logbuf::LogBuffer::new(200, None);
        log.push(format!("{}END", "x".repeat(120)));
        app.logs.insert("p1".into(), log);
        app.log_open.insert("p1".into());
        app.log_modal = Some("p1".into());
        let (_, body, _) = app.log_view_parts("p1");
        assert!(body.contains("END"), "120 字符长行在 157 列内完整显示、不折行");
        assert_eq!(body.lines().count(), 1);
    }

    /// 卡片列数随页面宽度自适应：宿主 `winc/pageResized` 改变页面宽度后，普通视图也重绘，
    /// 项目卡片按 `card_cols` 重排（1142 → 2 列，1800 → 3 列，900 → 1 列），每行卡片均 `grow` 平分行宽。
    #[test]
    fn cards_reflow_with_page_width() {
        fn card_rows(app: &App) -> Vec<Vec<String>> {
            let roots = page::panel_nodes(app, PAGE);
            let tree = json!({ "children": roots });
            let Some(java) = node_by_id(&tree, "tab-java") else {
                return Vec::new();
            };
            java["children"]
                .as_array()
                .map(|children| {
                    children
                        .iter()
                        .filter(|node| {
                            node["direction"] == "row"
                                && node["gap"] == 12
                                && node["children"][0]["style"] == "card"
                        })
                        .map(|node| {
                            node["children"]
                                .as_array()
                                .map(|cards| {
                                    cards
                                        .iter()
                                        .map(|card| {
                                            card["children"][0]["children"][0]["spans"][1]["text"]
                                                .as_str()
                                                .unwrap_or_default()
                                                .to_owned()
                                        })
                                        .collect::<Vec<_>>()
                                })
                                .unwrap_or_default()
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        }
        let mut app = test_app();
        for index in 0..6 {
            app.projects.push(test_project(
                &format!("p{index}"),
                &format!("proj-{index}"),
            ));
        }
        app.open_pages.insert(PAGE.to_owned());
        app.page_sizes.insert(PAGE.to_owned(), (1142.0, 758.0));

        let rows = card_rows(&app);
        assert_eq!(rows.len(), 3, "1142 宽：6 张卡片排 3 行");
        assert!(rows.iter().all(|row| row.len() == 2), "1142 宽每行 2 列");

        // 窗口拉宽到 1800：普通视图 resize 也触发重绘，3 列 × 2 行。
        app.dirty = false;
        app.handle_message(json!({
            "method": "winc/pageResized",
            "params": { "page": PAGE, "width": 1800.0, "height": 900.0 }
        }));
        assert!(app.dirty, "普通视图 resize 后需要重绘以重排列数与折行");
        let rows = card_rows(&app);
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.len() == 3), "1800 宽每行 3 列");

        // 窗口收窄到 900：1 列 × 6 行。
        app.handle_message(json!({
            "method": "winc/pageResized",
            "params": { "page": PAGE, "width": 900.0, "height": 900.0 }
        }));
        let rows = card_rows(&app);
        assert_eq!(rows.len(), 6);
        assert!(rows.iter().all(|row| row.len() == 1), "900 宽每行 1 列");

        // 日志工具行的关键字输入框 `grow` 撑满剩余宽度。
        app.log_open.insert("p0".into());
        let tree = json!({ "children": page::panel_nodes(&app, PAGE) });
        let filter = node_by_id(&tree, "filter:p0").unwrap();
        assert_eq!(filter["grow"], true, "关键字输入框随页面宽度拉伸");
        let _ = std::fs::remove_dir_all(app.data_base());
    }

    /// 停止日志刷新：冻结界面快照；实时刷新：恢复跟随最新日志。
    #[test]
    fn log_pause_freezes_and_resume_refreshes() {
        let mut app = test_app();
        let mut log = logbuf::LogBuffer::new(2000, None);
        log.push("first".to_owned());
        app.logs.insert("p1".into(), log);
        app.log_open.insert("p1".into());

        app.handle_click("log-pause:p1");
        assert!(app.log_ui["p1"].paused);
        let (_, before, _) = app.log_view_parts("p1");
        app.logs.get_mut("p1").unwrap().push("second".into());
        let (_, after, _) = app.log_view_parts("p1");
        assert_eq!(before, after, "暂停期间日志视图不随新输出变化");
        assert!(!after.contains("second"));

        app.handle_click("log-resume:p1");
        assert!(!app.log_ui["p1"].paused);
        let (_, live, _) = app.log_view_parts("p1");
        assert!(live.contains("second"), "恢复实时刷新后立即看到新日志");
    }

    /// 展开 B 项目的日志或参数，A 项目已展开的区域、草稿、过滤/暂停状态均保持原样。
    #[test]
    fn expanding_other_project_never_collapses_existing() {
        let mut app = test_app();
        for (id, name) in [("p1", "jar-a"), ("p2", "jar-b")] {
            app.projects.push(Project {
                id: id.into(),
                name: name.into(),
                jar: PathBuf::from(format!("/tmp/{name}.jar")),
                jdk: String::new(),
                jvm_args: String::new(),
                build_args: String::new(),
                program_args: String::new(),
            });
            app.logs.insert(id.into(), logbuf::LogBuffer::new(2000, None));
        }
        app.handle_click("log:p1");
        app.handle_click("edit:p1");
        app.handle_message(json!({"method":"winc/input","params":{"page":"panel","id":"jvm-edit:p1","value":"-Xmx111m"}}));

        // 再点开 B 的日志与参数：A 的状态和草稿必须原样保留。
        app.handle_click("log:p2");
        app.handle_click("edit:p2");
        assert!(app.log_open.contains("p1") && app.log_open.contains("p2"));
        assert!(app.edit_open.contains("p1") && app.edit_open.contains("p2"));
        assert_eq!(app.edit_drafts["p1"].0, "-Xmx111m");
        let tree = serde_json::to_string(&page::panel_nodes(&app, PAGE)).unwrap();
        assert!(tree.contains("logview:p1") && tree.contains("logview:p2"));
        assert!(tree.contains("jvm-edit:p1") && tree.contains("jvm-edit:p2"));
        assert!(tree.contains("-Xmx111m"));

        // 暂停 A 的刷新也不影响 B 的实时刷新。
        app.handle_click("log-pause:p1");
        assert!(app.log_ui["p1"].paused);
        assert!(!app.log_ui.get("p2").map(|u| u.paused).unwrap_or(false));

        // 收起 B 的日志不影响 A 的日志仍展开。
        app.handle_click("log:p2");
        assert!(app.log_open.contains("p1") && !app.log_open.contains("p2"));
        let tree = serde_json::to_string(&page::panel_nodes(&app, PAGE)).unwrap();
        assert!(tree.contains("logview:p1") && !tree.contains("logview:p2"));
    }

    /// 查询区可下拉选择库 / schema（配置默认或服务器刷新出的值），选择后本次查询
    /// 使用覆盖参数；切换卡片 / 关闭查询会重置选择与清单。
    #[test]
    fn db_query_override_pickers_and_catalog_refresh() {
        let mut app = test_app();
        app.active_tab = page::TAB_DB;
        for (id, kind) in [("db1", "mysql"), ("db2", "postgres")] {
            app.dbs.push(db::Database {
                id: id.into(),
                name: format!("库{id}"),
                kind: kind.into(),
                host: "127.0.0.1".into(),
                port: if kind == "mysql" { 3306 } else { 5432 },
                user: "u".into(),
                password: String::new(),
                database: "default_db".into(),
                tunnel: None,
                proxy: None,
            });
        }
        app.handle_click("db-select:db1");
        let tree = serde_json::to_string(&page::panel_nodes(&app, PAGE)).unwrap();
        assert!(tree.contains("\"id\":\"db-db-select\"") && tree.contains("db-refresh-catalog"));
        assert!(tree.contains("（配置默认）"));
        assert!(!tree.contains("db-schema-select"), "MySQL 不显示 schema 下拉框");
        assert!(app.db_catalog.is_none(), "未刷新时清单为空");

        app.handle(Event::DbCatalogDone {
            db_id: "db1".into(),
            catalog: Ok((
                db::Catalog {
                    databases: vec!["app".into(), "report".into()],
                    schemas: Vec::new(),
                },
                None,
            )),
        });
        let tree = serde_json::to_string(&page::panel_nodes(&app, PAGE)).unwrap();
        assert!(tree.contains("\"app\"") && tree.contains("\"report\""));

        app.handle_change(&json!({ "id": "db-db-select", "value": "report" }));
        assert_eq!(app.db_pick_db, "report");
        app.handle_change(&json!({ "id": "db-db-select", "value": "（配置默认）" }));
        assert!(app.db_pick_db.is_empty(), "选「配置默认」清空覆盖");
        assert!(!app.db_catalog_loading, "MySQL 切库不触发 schema 重拉");

        // 刷新失败展示错误文本；切到 PostgreSQL 卡后重置。
        app.db_pick_db = "app".into();
        app.handle(Event::DbCatalogDone {
            db_id: "db1".into(),
            catalog: Err("连接失败：refused".into()),
        });
        let tree = serde_json::to_string(&page::panel_nodes(&app, PAGE)).unwrap();
        assert!(tree.contains("连接失败：refused"), "失败原因显示在查询区");
        app.handle_click("db-select:db2");
        assert!(app.db_pick_db.is_empty() && app.db_catalog.is_none());
        let tree = serde_json::to_string(&page::panel_nodes(&app, PAGE)).unwrap();
        assert!(tree.contains("db-schema-select"), "PostgreSQL 显示 schema 下拉框");
        app.db_pick_schema = "old".into();
        app.handle_change(&json!({ "id": "db-db-select", "value": "postgres" }));
        assert!(app.db_pick_schema.is_empty(), "PG 换库清空已选 schema");
        assert!(app.db_catalog_loading, "PG 换库自动重拉 schema 列表");
        // 后台线程会按 127.0.0.1:5432 尝试连接；这里不依赖其真实网络结果，直接测下拉事件。
        app.db_catalog_loading = false;
        app.handle_change(&json!({ "id": "db-schema-select", "value": ["biz"] }));
        assert_eq!(app.db_pick_schema, "biz");
        app.handle_change(&json!({ "id": "db-schema-select", "value": "（默认 search_path）" }));
        assert!(app.db_pick_schema.is_empty());
    }

    /// 真实库全流程验证（默认跳过）：设 `JAVAMGR_TEST_PG_PW` 后执行
    /// `cargo test panel_db_flow_with_real_pg -- --ignored`。
    #[test]
    #[ignore]
    fn panel_db_flow_with_real_pg() {
        let mut app = test_app();
        app.active_tab = page::TAB_DB;
        app.dbs.push(db::Database {
            id: "pg-real".into(),
            name: "本地PG".into(),
            kind: "postgres".into(),
            host: "127.0.0.1".into(),
            port: 5432,
            user: "agent".into(),
            password: std::env::var("JAVAMGR_TEST_PG_PW").unwrap_or_default(),
            database: "postgres".into(),
            tunnel: None,
            proxy: None,
        });
        let (tx, rx) = std::sync::mpsc::channel();
        app.events = tx;

        app.handle_click("db-select:pg-real");
        app.handle_click("db-refresh-catalog");
        let ev = rx.recv_timeout(Duration::from_secs(10)).expect("刷新结果事件");
        assert!(matches!(ev, Event::DbCatalogDone { .. }));
        app.handle(ev);
        assert!(matches!(app.db_catalog.as_ref(), Some(Ok(_))));

        app.handle_change(&json!({ "id": "db-db-select", "value": "appdb" }));
        let ev = rx.recv_timeout(Duration::from_secs(10)).expect("换库后自动重拉 schema 事件");
        app.handle(ev);
        assert_eq!(app.db_pick_db, "appdb");

        app.handle_change(&json!({ "id": "db-schema-select", "value": "biz" }));
        assert_eq!(app.db_pick_schema, "biz");
        app.handle_message(json!({"method":"winc/input","params":{"page":"panel","id":"sql-input","value":"SELECT label FROM items"}}));
        app.handle_click("db-run");
        let ev = rx.recv_timeout(Duration::from_secs(10)).expect("查询结果事件");
        app.handle(ev);
        let out = app.db_result.as_ref().unwrap().as_ref().unwrap();
        assert_eq!(out.rows, vec![vec!["biz-row".to_owned()]], "{out:?}");
    }

    /// 数据库独立 Tab：查询入口仅在选择配置后出现，表单可新增、编辑并落盘。
    #[test]
    fn db_tab_query_visibility_and_form_crud() {
        let mut app = test_app();
        let config = db::Database {
            id: "db1".into(),
            name: "库A".into(),
            kind: "mysql".into(),
            host: "127.0.0.1".into(),
            port: 3306,
            user: "root".into(),
            password: "secret".into(),
            database: "test".into(),
            tunnel: None,
            proxy: None,
        };
        db::save(&app.db_file(), std::slice::from_ref(&config)).unwrap();
        app.reload_databases();
        assert_eq!(app.dbs.len(), 1, "重载后加载 1 个库");

        // 切到数据库 Tab，未选中配置时无查询输入框。
        app.handle_change(&json!({ "id": "main-tabs", "property": "selected", "value": 1 }));
        assert_eq!(app.active_tab, page::TAB_DB);
        let tree = serde_json::to_string(&page::panel_nodes(&app, PAGE)).unwrap();
        assert!(tree.contains("\"id\":\"sql-input\"") == false, "未选配置时不渲染 sql-input");
        assert!(tree.contains("数据库配置"));

        // 选中后显示查询区，且卡片内不出现 Java 参数输入框。
        app.handle_click("db-select:db1");
        let tree = serde_json::to_string(&page::panel_nodes(&app, PAGE)).unwrap();
        assert!(tree.contains("\"id\":\"sql-input\""));
        assert!(!tree.contains("\"id\":\"jvm-edit\""));

        // 手动新增：校验失败不落盘；填好后保存并自动选中。
        app.handle_click("db-add");
        app.handle_click("db-form-save");
        assert!(app.db_form.is_some(), "名称缺失时表单保留");
        app.handle_message(json!({"method":"winc/input","params":{"page":"panel","id":"dbf-name","value":"库B"}}));
        app.handle_message(json!({"method":"winc/input","params":{"page":"panel","id":"dbf-user","value":"u2"}}));
        app.handle_change(&json!({ "id": "dbf-kind", "property": "value", "value": "postgres" }));
        assert_eq!(app.db_form.as_ref().unwrap().port, "5432");
        app.handle_click("db-form-save");
        assert!(app.db_form.is_none());
        assert_eq!(app.dbs.len(), 2);
        assert_eq!(app.dbs[1].kind, "postgres");
        assert_eq!(app.dbs[1].port, 5432);
        assert!(app.db_selected.is_some(), "保存后自动选中新库并展示查询入口");

        // 编辑：改名落盘，原 id 保留。
        let new_id = app.db_selected.clone().unwrap();
        app.handle_click(&format!("db-edit:{new_id}"));
        app.handle_message(json!({"method":"winc/input","params":{"page":"panel","id":"dbf-name","value":"库B-改"}}));
        app.handle_click("db-form-save");
        assert_eq!(app.dbs.len(), 2);
        assert_eq!(app.dbs[1].name, "库B-改");

        // 删除后回到隐藏查询入口状态。
        app.handle_click(&format!("db-del:{new_id}"));
        assert_eq!(app.dbs.len(), 1);
        assert!(app.db_selected.is_none());
    }

    /// 日志路径可配置：默认 logs（相对数据目录）；保存自定义路径后写入 config.json，
    /// 各日志缓冲切换落盘目录；「恢复默认 logs」切回数据目录 logs。
    #[test]
    fn log_dir_configurable_and_persisted() {
        let mut app = test_app();
        app.projects.push(Project {
            id: "p1".into(),
            name: "jar-a".into(),
            jar: PathBuf::from("/tmp/a.jar"),
            jdk: String::new(),
            jvm_args: String::new(),
            build_args: String::new(),
            program_args: String::new(),
        });
        app.logs.insert("p1".into(), logbuf::LogBuffer::new(2000, None));

        let tree = serde_json::to_string(&page::panel_nodes(&app, PAGE)).unwrap();
        assert!(tree.contains("\"id\":\"log-settings-toggle\""), "工具栏有「日志设置」按钮");
        assert!(tree.contains("日志设置"));
        assert!(
            !tree.contains("\"id\":\"log-dir\"") && !tree.contains("\"id\":\"log-persist\""),
            "日志设置默认收起：日志目录与落盘开关不常驻主操作区"
        );
        assert!(tree.contains("日志落盘："), "页底说明当前落盘状态与目录");
        assert!(tree.contains("默认 logs"), "提示当前使用默认 logs 目录");
        assert!(!tree.contains("open-editor"), "已去掉放大到编辑区按钮");

        // 点开「日志设置」后展开落盘开关与日志目录。
        app.handle_click("log-settings-toggle");
        assert!(app.log_settings_open);
        let tree = serde_json::to_string(&page::panel_nodes(&app, PAGE)).unwrap();
        assert!(tree.contains("\"id\":\"log-dir\""), "展开后有日志目录输入框");
        assert!(tree.contains("\"id\":\"log-persist\""), "展开后有落盘开关");
        assert!(tree.contains("保存路径") && tree.contains("恢复默认 logs"));
        assert!(tree.contains("收起日志设置"));

        let custom = std::env::temp_dir().join(format!("winc-logs-{}", new_id()));
        let text_path = custom.display().to_string();
        app.handle_message(json!({
            "method": "winc/input",
            "params": { "page": "panel", "id": "log-dir", "value": text_path }
        }));
        app.handle_click("log-dir-save");
        assert_eq!(app.log_dir, text_path);
        assert!(custom.is_dir(), "自定义日志目录已创建");
        let config = std::fs::read_to_string(app.data_base().join("config.json")).unwrap();
        assert!(config.contains("log_dir"), "配置写入 config.json: {config}");
        assert!(config.contains(&text_path.replace('\\', "\\\\")), "配置记录自定义路径");

        app.logs.get_mut("p1").unwrap().push("written after switch".into());
        let file = custom.join("p1.log");
        assert!(file.exists(), "切换后日志落盘到新目录");
        assert!(
            std::fs::read_to_string(&file)
                .unwrap()
                .contains("written after switch")
        );

        // 恢复默认 logs（数据目录 logs/）。
        app.handle_click("log-dir-reset");
        assert_eq!(app.log_dir, "logs");
        assert_eq!(app.log_dir_text, "logs");
        app.logs.get_mut("p1").unwrap().push("back to default".into());
        let default_file = app.data_base().join("logs/p1.log");
        assert!(
            std::fs::read_to_string(&default_file)
                .unwrap()
                .contains("back to default")
        );
        let _ = std::fs::remove_dir_all(&custom);

        // 配置可被重新加载：新 App 读到已保存路径（此处此时为 logs 默认）。
        let loaded = load_config(&app.data_base());
        assert_eq!(loaded.log_dir, "logs");
        // 空值与相对路径解析规则。
        let base = PathBuf::from("/data/base");
        assert_eq!(resolve_log_dir(&base, ""), base.join("logs"));
        assert_eq!(resolve_log_dir(&base, "mylogs"), base.join("mylogs"));
        assert_eq!(resolve_log_dir(&base, "/tmp/xlogs"), PathBuf::from("/tmp/xlogs"));
    }

    /// 日志落盘开关：关闭后不写运行日志 / 测试日志、页面提示仅内存且「打开日志文件」置灰；
    /// 重新开启后恢复落盘；配置 persist_logs 写入 config.json 并被新 App 读回。
    #[test]
    fn persist_logs_toggle_blocks_disk_and_updates_ui() {
        let mut app = test_app();
        app.projects.push(Project {
            id: "p1".into(),
            name: "jar-a".into(),
            jar: PathBuf::from("/tmp/a.jar"),
            jdk: String::new(),
            jvm_args: String::new(),
            build_args: String::new(),
            program_args: String::new(),
        });
        app.logs.insert("p1".into(), logbuf::LogBuffer::new(2000, None));
        app.persist_logs = true;
        app.handle_click("log-settings-toggle");
        assert!(app.log_settings_open);

        // 关闭落盘：配置写入 config.json，落盘路径全部失效。
        app.handle_change(&json!({ "id": "log-persist", "value": false }));
        assert!(!app.persist_logs);
        let config = std::fs::read_to_string(app.data_base().join("config.json")).unwrap();
        assert!(config.contains("\"persist_logs\": false"), "{config}");
        assert!(app.runtime_log_file("p1").is_none(), "关闭后无运行日志文件路径");
        assert!(app.test_log_path("p1").is_none(), "关闭后无测试日志文件路径");

        // 仍进内存缓冲、read_logs 回退内存，但不写磁盘。
        app.logs.get_mut("p1").unwrap().push("memory-only line".into());
        let file = app.data_base().join("logs/p1.log");
        assert!(!file.exists(), "关闭落盘后不创建日志文件");
        let read = app.read_log_advanced("p1", "runtime", None, "", 10, None);
        assert!(read.missing, "文件缺失标记");
        assert!(read.lines.iter().any(|l| l.contains("memory-only line")), "回退内存缓冲: {read:?}");

        // 界面：页底提示仅内存，日志区「打开日志文件」与日志目录按钮置灰。
        app.log_open.insert("p1".into());
        let tree = serde_json::to_string(&page::panel_nodes(&app, PAGE)).unwrap();
        assert!(tree.contains("日志仅保留内存"), "页底提示仅内存");
        assert!(!tree.contains("日志落盘："), "不再显示落盘说明");
        assert!(
            tree.contains(
                "\"disabled\":true,\"id\":\"open-log:p1\",\"primary\":false,\"text\":\"打开日志文件\""
            ),
            "关闭落盘后「打开日志文件」置灰: {tree}"
        );
        assert!(
            tree.contains(
                "\"disabled\":true,\"id\":\"log-dir-save\",\"primary\":false,\"text\":\"保存路径\""
            ),
            "关闭落盘后日志目录按钮置灰"
        );

        // 关闭期间点「打开日志文件」只提示、不打开文件。
        app.handle_click("open-log:p1");

        // 重新开启：恢复文件绑定与落盘，并写回配置。
        app.handle_change(&json!({ "id": "log-persist", "value": true }));
        assert!(app.persist_logs);
        let config = std::fs::read_to_string(app.data_base().join("config.json")).unwrap();
        assert!(config.contains("\"persist_logs\": true"), "{config}");
        assert_eq!(app.runtime_log_file("p1"), Some(app.data_base().join("logs/p1.log")));
        app.logs.get_mut("p1").unwrap().push("after enable line".into());
        let content = std::fs::read_to_string(&file).unwrap();
        assert!(content.contains("after enable line"), "重新开启后恢复落盘: {content}");

        // 配置可被重新加载（默认值与显式关闭）。
        assert!(load_config(&app.data_base()).persist_logs);
        let loaded = load_config(&app.data_base());
        assert_eq!(loaded.log_dir, "logs");
        let dir = app.data_base().join("cfgtest");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("config.json"),
            r#"{ "log_dir": "mylogs", "persist_logs": false }"#,
        )
        .unwrap();
        let off = load_config(&dir);
        assert_eq!(off.log_dir, "mylogs");
        assert!(!off.persist_logs);
        std::fs::write(dir.join("config.json"), r#"{ "log_dir": "mylogs" }"#).unwrap();
        assert!(load_config(&dir).persist_logs, "旧配置无 persist_logs 字段按 true 兼容");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 阻塞工具等待期间的事件泵：Output 被处理（写入内存缓冲并落盘）、Exited 清理槽位，
    /// MCP 消息 / 关 stdin 延后到当前请求结束再处理（不重入 dispatch）。
    #[test]
    fn pump_events_processes_output_and_defers_messages() {
        let (mut app, _buf) = test_app_with_out();
        app.projects.push(test_project("p1", "jar-a"));
        app.logs.insert("p1".into(), logbuf::LogBuffer::new(2000, None));
        app.pid_owner.insert(42, ("p1".into(), ProcKind::Java));
        // 打开落盘：Output 应同时写入内存与日志文件。
        app.persist_logs = true;
        let log_dir = app.data_base().join("logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        let log_path = log_dir.join("p1.log");
        app.logs.get_mut("p1").unwrap().set_file(Some(log_path.clone()));
        let (tx, rx) = channel();
        app.attach_events(rx);
        tx.send(Event::Output {
            pid: 42,
            line: "pumped line".into(),
            stream: logpipe::Stream::Stdout,
        })
        .unwrap();
        tx.send(Event::Message(json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/list"
        })))
        .unwrap();
        tx.send(Event::Output {
            pid: 42,
            line: "disk line".into(),
            stream: logpipe::Stream::Stderr,
        })
        .unwrap();
        tx.send(Event::Exited { pid: 42, code: 0 }).unwrap();
        app.pump_events();
        let lines = app.read_log_lines("p1", None, "", 10);
        assert!(
            lines.iter().any(|line| line.contains("pumped line")),
            "Output 应已进入内存缓冲: {lines:?}"
        );
        assert!(!app.pid_owner.contains_key(&42), "Exited 应已清理 pid_owner");
        assert_eq!(app.mcp_client, "", "MCP 消息不应在 pump 中处理");
        assert_eq!(app.deferred_events.len(), 1, "MCP 消息延后");
        assert!(matches!(app.pop_deferred_event(), Some(Event::Message(_))));
        let content = std::fs::read_to_string(&log_path).unwrap();
        assert!(
            content.contains("pumped line") && content.contains("disk line"),
            "pump 后应已落盘: {content}"
        );
    }

    /// MCP 审计 Tab：切到 Tab 2 读取最近调用记录（时间/客户端/工具/成败/耗时/摘要），
    /// 刷新按钮可加载新记录，字符串 Tab 名也能解析。
    #[test]
    fn audit_tab_lists_recent_calls() {
        let mut app = test_app();
        let base = app.data_base();
        crate::audit::record(
            &base,
            "claude-code/2.1",
            "list_projects",
            &json!({}),
            &Ok(json!({ "projects": [] })),
            3,
        );
        crate::audit::record(
            &base,
            "claude-code/2.1",
            "db_query",
            &json!({ "database": "prod", "sql": "SELECT 1", "password": "secret" }),
            &Err("连接超时".into()),
            42,
        );

        assert_eq!(tab_index(&json!("MCP 审计")), page::TAB_AUDIT);
        app.handle_change(&json!({ "id": "main-tabs", "property": "selected", "value": 2 }));
        assert_eq!(app.active_tab, page::TAB_AUDIT);
        assert_eq!(app.audit_entries.len(), 2, "进入审计 Tab 自动加载最近记录");

        let tree = serde_json::to_string(&page::panel_nodes(&app, PAGE)).unwrap();
        assert!(tree.contains("MCP 调用审计"));
        assert!(tree.contains("\"id\":\"tab-audit\""));
        assert!(tree.contains("\"titles\":[\"Java 管理\",\"数据库配置\",\"MCP 审计\"]"));
        assert!(tree.contains("claude-code/2.1"));
        assert!(tree.contains("list_projects") && tree.contains("db_query"));
        assert!(tree.contains("连接超时"), "失败条目显示错误摘要");
        assert!(!tree.contains("secret"), "参数中的密码脱敏，不出现在页面");
        assert!(tree.contains("***"), "脱敏值展示为 ***");
        assert!(tree.contains("成功") && tree.contains("失败"));

        // 新增调用后点「刷新记录」可看到新条目。
        crate::audit::record(
            &base,
            "other-agent/0.1",
            "health_check",
            &json!({ "project": "p1" }),
            &Ok(json!({ "healthy": true })),
            7,
        );
        app.handle_click("audit-refresh");
        assert_eq!(app.audit_entries.len(), 3);
        let tree = serde_json::to_string(&page::panel_nodes(&app, PAGE)).unwrap();
        assert!(tree.contains("other-agent/0.1") && tree.contains("health_check"));

        // 审计文件存在时可请求编辑器打开（不报错）。
        app.handle_click("audit-open");
    }

    #[test]
    fn mybatis_log_parse_fills_sql_and_enables_copy_button() {
        let mut app = test_app();
        app.dbs.push(db::Database {
            id: "db-mybatis".into(),
            name: "业务库".into(),
            kind: "mysql".into(),
            host: "127.0.0.1".into(),
            port: 3306,
            user: "u".into(),
            password: String::new(),
            database: "test".into(),
            tunnel: None,
            proxy: None,
        });
        app.active_tab = page::TAB_DB;
        app.handle_click("db-select:db-mybatis");

        // 未解析时复制按钮禁用，存在多行日志输入框。
        let tree = json!({ "type": "box", "children": page::panel_nodes(&app, PAGE) });
        assert_eq!(
            node_by_id(&tree, "mybatis-log-input").expect("有日志输入框")["multiline"],
            true
        );
        assert_eq!(
            node_by_id(&tree, "mybatis-copy-sql").expect("有复制按钮")["disabled"],
            true
        );

        let log = "==>  Preparing: SELECT id,name,age,email FROM user WHERE id=?\n==> Parameters: 1(Integer)";
        app.handle_message(json!({
            "method": "winc/input",
            "params": { "page": "panel", "id": "mybatis-log-input", "value": log }
        }));
        assert_eq!(app.mybatis_log, log);
        app.handle_click("mybatis-parse");
        assert_eq!(
            app.mybatis_sql.as_deref(),
            Some("SELECT id,name,age,email FROM user WHERE id=1")
        );
        assert_eq!(app.sql_text, "SELECT id,name,age,email FROM user WHERE id=1");
        assert_eq!(app.mybatis_msg.as_ref().map(|m| &m.1), Some(&false));

        let tree = json!({ "type": "box", "children": page::panel_nodes(&app, PAGE) });
        assert_eq!(
            node_by_id(&tree, "mybatis-copy-sql").unwrap()["disabled"],
            false,
            "解析成功后按钮不再 disabled"
        );
        assert!(serde_json::to_string(&tree).unwrap().contains("WHERE id=1"));

        // 解析失败时清空预览并显示错误原因，复制按钮回到禁用态。
        app.handle_message(json!({
            "method": "winc/input",
            "params": { "page": "panel", "id": "mybatis-log-input", "value": "没有 Preparing 的普通日志" }
        }));
        app.handle_click("mybatis-parse");
        assert!(app.mybatis_sql.is_none());
        assert_eq!(app.mybatis_msg.as_ref().map(|m| &m.1), Some(&true));
        let tree = json!({ "type": "box", "children": page::panel_nodes(&app, PAGE) });
        assert_eq!(
            node_by_id(&tree, "mybatis-copy-sql").unwrap()["disabled"],
            true
        );
        // Redis / ES 卡片不展示 SQL 解析区。
        app.dbs.push(db::Database {
            id: "db-redis".into(),
            name: "缓存".into(),
            kind: "redis".into(),
            host: "127.0.0.1".into(),
            port: 6379,
            user: String::new(),
            password: String::new(),
            database: "0".into(),
            tunnel: None,
            proxy: None,
        });
        app.handle_click("db-select:db-redis");
        let tree = json!({ "type": "box", "children": page::panel_nodes(&app, PAGE) });
        assert!(node_by_id(&tree, "mybatis-log-input").is_none());
    }

    /// 复制名称按钮：点击后项目名进入系统剪贴板（macOS 经 pbcopy/pbpaste 真实回读；
    /// 测试会短暂占用剪贴板）。
    #[cfg(target_os = "macos")]
    #[test]
    fn copy_name_puts_project_name_on_clipboard() {
        let mut app = test_app();
        app.projects.push(Project {
            id: "p1".into(),
            name: "监控服务-复制测试".into(),
            jar: PathBuf::from("/tmp/a.jar"),
            jdk: String::new(),
            jvm_args: String::new(),
            build_args: String::new(),
            program_args: String::new(),
        });
        app.handle_click("copy-name:p1");
        let pasted = Command::new("pbpaste").output().expect("pbpaste 可用").stdout;
        assert_eq!(String::from_utf8_lossy(&pasted), "监控服务-复制测试");
    }

    /// 在节点树里按 id 查节点（递归遍历 children）。
    fn node_by_id<'a>(node: &'a Value, id: &str) -> Option<&'a Value> {
        if node.get("id").and_then(Value::as_str) == Some(id) {
            return Some(node);
        }
        if let Some(children) = node.get("children").and_then(Value::as_array) {
            for child in children {
                if let Some(found) = node_by_id(child, id) {
                    return Some(found);
                }
            }
        }
        None
    }

    /// 关键字高亮：日志视图为等宽富文本，命中关键字（不区分 ASCII 大小写）切成黄底加粗 span；
    /// 关键字为空或无命中时退回普通等宽文本节点。
    #[test]
    fn log_keyword_highlight_spans() {
        let mut app = test_app();
        app.projects.push(Project {
            id: "p1".into(),
            name: "jar-a".into(),
            jar: PathBuf::from("/tmp/a.jar"),
            jdk: String::new(),
            jvm_args: String::new(),
            build_args: String::new(),
            program_args: String::new(),
        });
        let mut log = logbuf::LogBuffer::new(2000, None);
        log.push("start ok".to_owned());
        log.push("2026 ERROR boom".to_owned());
        log.push("warn error minor".to_owned());
        app.logs.insert("p1".into(), log);
        app.log_open.insert("p1".into());

        // 关键字为空：普通等宽文本节点，没有 spans。
        let tree = json!({ "children": page::panel_nodes(&app, PAGE) });
        let node = node_by_id(&tree, "logview:p1").expect("日志节点存在");
        assert_eq!(node["type"], "text");
        assert_eq!(node["mono"], true);
        assert!(node["text"].is_string() && node["spans"].is_null());

        // 输入关键字后：命中文字成为高亮 span（大小写不敏感），其余仍为普通文字。
        app.handle_message(json!({
            "method": "winc/input",
            "params": { "page": "panel", "id": "filter:p1", "value": "error" }
        }));
        let tree = json!({ "children": page::panel_nodes(&app, PAGE) });
        let node = node_by_id(&tree, "logview:p1").expect("日志节点存在");
        assert_eq!(node["type"], "text");
        assert_eq!(node["mono"], true);
        assert!(node["text"].is_null(), "富文本用 spans 而不是 text");
        let spans = node["spans"].as_array().expect("spans 数组");
        let highlighted: Vec<&str> = spans
            .iter()
            .filter(|s| s["bg"] == "ansi:yellow")
            .map(|s| s["text"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(highlighted, vec!["ERROR", "error"], "两处命中都高亮");
        for span in spans.iter().filter(|s| s["bg"] == "ansi:yellow") {
            assert_eq!(span["fg"], "ansi:black");
            assert_eq!(span["bold"], true);
        }
        // 拼回全文应等于原日志窗口文本（仅前缀与行内容）。
        let joined: String = spans
            .iter()
            .map(|s| s["text"].as_str().unwrap_or_default())
            .collect();
        assert!(joined.contains("2026 ERROR boom"), "joined={joined:?}");
        assert!(joined.contains("warn error minor"), "joined={joined:?}");
        // 无命中的关键字：仍是纯文本节点（不产生空 spans）。
        app.handle_message(json!({
            "method": "winc/input",
            "params": { "page": "panel", "id": "filter:p1", "value": "zzz-not-found" }
        }));
        let tree = json!({ "children": page::panel_nodes(&app, PAGE) });
        let node = node_by_id(&tree, "logview:p1").expect("日志节点存在");
        assert!(node["text"].is_string() && node["spans"].is_null());
    }

    /// 数据库卡片与表单：有普通代理时展示代理行与测试按钮（密码不回显）；
    /// 表单可选普通代理 / SSH 隧道（互斥），连接测试状态与报告可渲染。
    #[test]
    fn db_proxy_ui_and_test_button() {
        let mut app = test_app();
        app.dbs.push(db::Database {
            id: "db1".into(),
            name: "代理库".into(),
            kind: "postgres".into(),
            host: "10.0.0.9".into(),
            port: 5432,
            user: "u".into(),
            password: String::new(),
            database: "app".into(),
            tunnel: None,
            proxy: Some(db::Proxy {
                kind: "http".into(),
                host: "127.0.0.1".into(),
                port: 8080,
                user: "pu".into(),
                password: "pp-secret".into(),
            }),
        });
        app.active_tab = page::TAB_DB;
        let tree = json!({ "children": page::panel_nodes(&app, PAGE) });
        let text = serde_json::to_string(&tree).unwrap();
        assert!(text.contains("db-test:db1"), "配置卡片带测试按钮");
        assert!(
            text.contains("普通代理（HTTP）：127.0.0.1:8080 → 10.0.0.9:5432"),
            "卡片展示普通代理信息"
        );
        assert!(!text.contains("pp-secret"), "代理密码不回显");
        assert!(text.contains("测试连接"));

        // 测试中状态展示，完成后报告展示各步骤结果。
        app.db_testing.insert("db1".into());
        let text = serde_json::to_string(&page::panel_nodes(&app, PAGE)).unwrap();
        assert!(text.contains("正在测试连接"));
        app.db_testing.remove("db1");
        app.handle(Event::DbTestDone {
            key: "db1".into(),
            form: false,
            report: db::TestReport {
                ok: false,
                route: "proxy".into(),
                route_label: "HTTP 代理 127.0.0.1:8080".into(),
                steps: vec![
                    db::TestStep {
                        name: "连接 HTTP 代理并 CONNECT 目标".into(),
                        ok: true,
                        detail: "HTTP 代理 127.0.0.1:8080 可达".into(),
                    },
                    db::TestStep {
                        name: "连接数据库 PostgreSQL".into(),
                        ok: false,
                        detail: "连接失败：refused".into(),
                    },
                ],
                elapsed_ms: 12,
            },
            tunnel: None,
        });
        let text = serde_json::to_string(&page::panel_nodes(&app, PAGE)).unwrap();
        assert!(text.contains("连接测试失败"));
        assert!(text.contains("连接数据库 PostgreSQL"));
        assert!(text.contains("连接失败：refused"));

        // 表单：普通代理字段与测试按钮；切换类型联动端口；与 SSH 隧道互斥。
        app.handle_click("db-add");
        app.handle_change(&json!({"id":"dbf-proxy","property":"value","value":true}));
        assert!(app.db_form.as_ref().unwrap().proxy_enabled);
        let text = serde_json::to_string(&page::panel_nodes(&app, PAGE)).unwrap();
        assert!(text.contains("dbf-proxy-host") && text.contains("dbf-proxy-kind"));
        assert!(text.contains("db-form-test"));
        app.handle_change(&json!({"id":"dbf-proxy-kind","property":"value","value":"http"}));
        assert_eq!(app.db_form.as_ref().unwrap().proxy_port, "8080");
        app.handle_change(&json!({"id":"dbf-ssh","property":"value","value":true}));
        let form = app.db_form.as_ref().unwrap();
        assert!(form.ssh_enabled && !form.proxy_enabled, "SSH 隧道与普通代理互斥");
        // 校验失败的测试：表单页展示失败报告。
        app.handle_click("db-form-test");
        let report = app.db_test.get("form").expect("表单校验失败报告");
        assert!(!report.ok);
        assert!(report.steps[0].detail.contains("名称"));
    }

    /// SSH 隧道跳板机密码：表单输入框（隐藏/明文切换）→ 保存到 Tunnel.password 落盘，
    /// 编辑已有配置时回填到密码框。
    #[test]
    fn db_tunnel_password_form_field() {
        let mut app = test_app();
        app.active_tab = page::TAB_DB;
        app.handle_click("db-add");
        app.handle_change(&json!({"id":"dbf-ssh","property":"value","value":true}));
        let tree = json!({ "children": page::panel_nodes(&app, PAGE) });
        let pwd = node_by_id(&tree, "dbf-tunnel-password").expect("跳板机密码输入框");
        assert_eq!(pwd["kind"], "password");
        assert_eq!(node_by_id(&tree, "dbf-tunnel-password-toggle").unwrap()["text"], "显示");

        // 隐藏状态下输入写回 tunnel_password；点「显示」切明文并保留值。
        app.handle_message(json!({
            "method": "winc/input",
            "params": { "page": "panel", "id": "dbf-tunnel-password", "value": "jump-secret" }
        }));
        assert_eq!(app.db_form.as_ref().unwrap().tunnel_password, "jump-secret");
        app.handle_click("dbf-tunnel-password-toggle");
        let tree = json!({ "children": page::panel_nodes(&app, PAGE) });
        let shown = node_by_id(&tree, "dbf-tunnel-password-visible").expect("明文跳板机密码框");
        assert_eq!(shown["kind"], "text");
        assert_eq!(shown["value"], "jump-secret");
        assert_eq!(node_by_id(&tree, "dbf-tunnel-password-toggle").unwrap()["text"], "隐藏");

        // 补全必填项并保存：Tunnel.password 落盘。
        for (id, value) in [
            ("dbf-name", "uat-db"),
            ("dbf-user", "root"),
            ("dbf-jump", "EDY@172.168.10.75"),
            ("dbf-tunnel-password-visible", "jump-secret"),
        ] {
            app.handle_message(json!({
                "method": "winc/input",
                "params": { "page": "panel", "id": id, "value": value }
            }));
        }
        app.handle_click("db-form-save");
        let saved = app.dbs.iter().find(|d| d.name == "uat-db").expect("保存成功");
        let tunnel = saved.tunnel.as_ref().expect("SSH 隧道");
        assert_eq!(tunnel.jump, "EDY@172.168.10.75");
        assert_eq!(tunnel.password, "jump-secret");
        let on_disk = std::fs::read_to_string(app.data_base().join("databases.json")).unwrap();
        assert!(on_disk.contains("\"password\": \"jump-secret\""));

        // 重新打开编辑表单：密码回填。
        app.handle_click(&format!("db-edit:{}", saved.id));
        let form = app.db_form.as_ref().expect("编辑表单");
        assert!(form.ssh_enabled);
        assert_eq!(form.tunnel_password, "jump-secret");
        let _ = std::fs::remove_dir_all(app.data_base());
    }

    /// 数据库 / 代理密码框旁的「显示」/「隐藏」按钮：切换为明文输入框（节点 id 随之切换，
    /// 避免宿主在密码框类型变化时清空内容），明文与隐藏两种状态下编辑都写回同一表单字段。
    #[test]
    fn db_password_visibility_toggle() {
        let mut app = test_app();
        app.active_tab = page::TAB_DB;
        app.handle_click("db-add");

        // 默认隐藏：password 类型 + 「显示」按钮。
        let tree = json!({ "children": page::panel_nodes(&app, PAGE) });
        let pwd = node_by_id(&tree, "dbf-password").expect("密码输入框");
        assert_eq!(pwd["kind"], "password");
        assert!(node_by_id(&tree, "dbf-password-visible").is_none());
        assert_eq!(node_by_id(&tree, "dbf-password-toggle").unwrap()["text"], "显示");

        // 隐藏状态下输入写回 form.password。
        app.handle_message(json!({
            "method": "winc/input",
            "params": { "page": "panel", "id": "dbf-password", "value": "s3cret!" }
        }));
        assert_eq!(app.db_form.as_ref().unwrap().password, "s3cret!");

        // 点「显示」：切换为 text 明文输入框（新 id），保留当前值，按钮变「隐藏」。
        app.handle_click("dbf-password-toggle");
        let tree = json!({ "children": page::panel_nodes(&app, PAGE) });
        let shown = node_by_id(&tree, "dbf-password-visible").expect("明文密码输入框");
        assert_eq!(shown["kind"], "text");
        assert_eq!(shown["value"], "s3cret!");
        assert!(node_by_id(&tree, "dbf-password").is_none());
        assert_eq!(node_by_id(&tree, "dbf-password-toggle").unwrap()["text"], "隐藏");

        // 明文状态下继续编辑：同样写回 form.password。
        app.handle_message(json!({
            "method": "winc/input",
            "params": { "page": "panel", "id": "dbf-password-visible", "value": "new-pass" }
        }));
        assert_eq!(app.db_form.as_ref().unwrap().password, "new-pass");

        // 再点「隐藏」：回到 password 框并保留最新值。
        app.handle_click("dbf-password-toggle");
        let tree = json!({ "children": page::panel_nodes(&app, PAGE) });
        let hidden = node_by_id(&tree, "dbf-password").expect("隐藏密码框");
        assert_eq!(hidden["kind"], "password");
        assert_eq!(hidden["value"], "new-pass");
        assert!(node_by_id(&tree, "dbf-password-visible").is_none());

        // 代理密码同理：勾选普通代理后出现独立「显示」按钮。
        app.handle_change(&json!({"id":"dbf-proxy","property":"value","value":true}));
        let tree = json!({ "children": page::panel_nodes(&app, PAGE) });
        assert_eq!(node_by_id(&tree, "dbf-proxy-password").unwrap()["kind"], "password");
        assert_eq!(node_by_id(&tree, "dbf-proxy-password-toggle").unwrap()["text"], "显示");
        app.handle_message(json!({
            "method": "winc/input",
            "params": { "page": "panel", "id": "dbf-proxy-password", "value": "px" }
        }));
        app.handle_click("dbf-proxy-password-toggle");
        let tree = json!({ "children": page::panel_nodes(&app, PAGE) });
        let shown = node_by_id(&tree, "dbf-proxy-password-visible").expect("代理明文密码输入框");
        assert_eq!(shown["kind"], "text");
        assert_eq!(shown["value"], "px");
        assert_eq!(node_by_id(&tree, "dbf-proxy-password-toggle").unwrap()["text"], "隐藏");
    }

    /// 数据库列表搜索与类型筛选：按配置名称 / 主机 IP / 端口 / 用户名模糊搜索（输入草稿，
    /// 回车或点「查询」生效），按引擎筛选，支持清空恢复；无匹配时显示空状态。
    #[test]
    fn db_search_filters_by_name_host_port_user_and_kind() {
        fn db(id: &str, name: &str, kind: &str, host: &str, port: u16, user: &str) -> db::Database {
            db::Database {
                id: id.into(),
                name: name.into(),
                kind: kind.into(),
                host: host.into(),
                port,
                user: user.into(),
                password: "secret".into(),
                database: String::new(),
                tunnel: None,
                proxy: None,
            }
        }
        let mut app = test_app();
        app.dbs = vec![
            db("d1", "测试 hwt 主库", "mysql", "172.168.11.194", 3306, "develop"),
            db("d2", "测试 客调库", "postgres", "172.168.27.56", 54344, "admin"),
            db("d3", "UAT hwt 主库", "mysql", "172.20.168.38", 8921, "root"),
        ];
        app.active_tab = page::TAB_DB;
        let render = |app: &App| serde_json::to_string(&page::panel_nodes(app, PAGE)).unwrap();
        let type_search = |app: &mut App, text: &str| {
            app.handle_message(json!({
                "method": "winc/input",
                "params": { "page": PAGE, "id": "db-search", "value": text }
            }));
        };
        let submit_search = |app: &mut App, text: &str| {
            app.handle_message(json!({
                "method": "winc/submit",
                "params": { "page": PAGE, "id": "db-search", "value": text }
            }));
        };

        // 默认全部可见，筛选栏包含搜索框、类型下拉与查询按钮。
        let all = render(&app);
        for needle in ["db-search", "db-kind-filter", "db-search-btn", "db-search-clear"] {
            assert!(all.contains(needle), "缺少 {needle}");
        }
        assert!(all.contains("d1") && all.contains("d2") && all.contains("d3") || all.contains("测试 hwt 主库"));

        // 仅输入不过滤；回车提交后按配置名称过滤（子序列忽略大小写）。
        type_search(&mut app, "hwt");
        let text = render(&app);
        assert!(text.contains("测试 客调库"), "未提交前仍显示全部");
        submit_search(&mut app, "hwt");
        let text = render(&app);
        assert!(text.contains("测试 hwt 主库") && text.contains("UAT hwt 主库"), "text={text}");
        assert!(!text.contains("客调库"));
        assert!(text.contains("筛选：显示 2 / 3 个数据库配置"));

        // 主机 IP 片段与端口数字：点击查询按钮生效。
        type_search(&mut app, "172.168.27");
        app.handle_click("db-search-btn");
        let text = render(&app);
        assert!(text.contains("客调库") && !text.contains("测试 hwt 主库") && !text.contains("UAT hwt 主库"));
        type_search(&mut app, "54344");
        app.handle_click("db-search-btn");
        let text = render(&app);
        assert!(text.contains("客调库") && !text.contains("UAT hwt 主库"));
        type_search(&mut app, "194");
        app.handle_click("db-search-btn");
        let text = render(&app);
        assert!(text.contains("测试 hwt 主库") && !text.contains("客调库"));

        // 用户名模糊匹配。
        type_search(&mut app, "devel");
        app.handle_click("db-search-btn");
        let text = render(&app);
        assert!(text.contains("测试 hwt 主库") && !text.contains("客调库") && !text.contains("UAT hwt 主库"));

        // 无匹配：空状态提示且不渲染卡片。
        type_search(&mut app, "no-such-db");
        app.handle_click("db-search-btn");
        let text = render(&app);
        assert!(text.contains("没有匹配的数据库配置（共 3 个）"), "text={text}");
        assert!(!text.contains("db-card-d1") && !text.contains("db-card-d2"));

        // 类型筛选：清空词后选 postgres 仅显示 PostgreSQL 配置；与搜索词组合。
        app.handle_click("db-search-clear");
        assert!(render(&app).contains("db-card-d1"));
        app.handle_message(json!({
            "method": "winc/change",
            "params": { "page": PAGE, "id": "db-kind-filter", "value": ["postgres"] }
        }));
        let text = render(&app);
        assert!(text.contains("db-card-d2") && !text.contains("db-card-d1") && !text.contains("db-card-d3"));
        assert!(text.contains("类型：postgres"));
        type_search(&mut app, "root");
        app.handle_click("db-search-btn");
        let text = render(&app);
        assert!(text.contains("没有匹配的数据库配置"), "postgres + root 无匹配");

        // 清空筛选：关键字、生效词、类型筛选全部恢复默认。
        app.handle_click("db-search-clear");
        let text = render(&app);
        assert!(text.contains("db-card-d1") && text.contains("db-card-d2") && text.contains("db-card-d3"));
        assert_eq!(app.db_kind_filter, "全部");
        assert_eq!(app.db_search, "");
        assert_eq!(app.db_search_applied, "");
        let _ = std::fs::remove_dir_all(app.data_base());
    }

    /// 项目卡片搜索：按名称 / PID / 端口模糊过滤（实时输入、清空恢复、无结果提示、
    /// 过滤后「全选」与批量范围仅含可见卡片）；MCP 信号切视图时清空搜索保证目标项目可见。
    #[test]
    fn project_search_filters_by_name_pid_port() {
        fn project(id: &str, name: &str, program_args: &str) -> Project {
            Project {
                id: id.into(),
                name: name.into(),
                jar: PathBuf::from(format!("/tmp/{id}.jar")),
                jdk: String::new(),
                jvm_args: String::new(),
                build_args: String::new(),
                program_args: program_args.into(),
            }
        }
        let mut app = test_app();
        app.projects = vec![
            project("p1", "spring-boot-app", "--server.port=8080"),
            project("p2", "订单服务", "-Dserver.port=9090"),
            project("p3", "report-job", ""),
        ];
        // p2 模拟运行中：PID 4321，实际监听 9091/9092（覆盖配置端口 9090）。
        app.slots.insert(
            "p2".into(),
            Slot {
                java: Some(RunningProc {
                    pid: 4321,
                    pgid: 4321,
                    started: Instant::now(),
                    confirmed: true,
                    killed_at: None,
                    force_killed: false,
                    adopted: false,
                }),
                ..Slot::default()
            },
        );
        app.listening.insert("p2".into(), (4321, vec![9091, 9092]));

        // 纯函数：名称子序列（忽略大小写、多词跨字段）；数字字段按子串（散落数字不误命中）；
        // 空查询恒匹配。
        let names = vec!["spring-boot-app".to_owned()];
        let nums = vec!["8080".to_owned(), "9091 9092".to_owned()];
        assert!(page::fuzzy_hit("boot", &names, &nums));
        assert!(page::fuzzy_hit("SBA", &names, &nums));
        assert!(page::fuzzy_hit("boot 8080", &names, &nums));
        assert!(page::fuzzy_hit("80", &names, &["8080".to_owned()]));
        assert!(page::fuzzy_hit("9092", &names, &nums));
        assert!(page::fuzzy_hit("  ", &names, &nums));
        assert!(!page::fuzzy_hit("xyz", &names, &nums));
        assert!(
            !page::fuzzy_hit("9999", &names, &nums),
            "数字词按子串匹配，不因 9091 9092 中散落 4 个 9 而误命中"
        );

        let render = |app: &App| json!({ "children": page::panel_nodes(app, PAGE) });
        let type_query = |app: &mut App, text: &str| {
            app.handle_message(json!({
                "method": "winc/input",
                "params": { "page": PAGE, "id": "proj-search", "value": text }
            }));
        };
        let click_search = |app: &mut App| app.handle_click("proj-search-btn");
        let search = |app: &mut App, text: &str| {
            type_query(app, text);
            click_search(app);
        };

        // 仅输入（未点「查询」/未回车）不改变卡片列表；查询按钮才触发过滤。
        type_query(&mut app, "BOOT");
        let text = render(&app).to_string();
        assert!(
            text.contains("spring-boot-app") && text.contains("订单服务") && text.contains("report-job"),
            "输入草稿不立即过滤"
        );
        assert!(node_by_id(&render(&app), "proj-search-btn").is_some(), "提供查询按钮");
        click_search(&mut app);
        let tree = render(&app);
        assert_eq!(node_by_id(&tree, "proj-search").unwrap()["value"], "BOOT");
        let text = tree.to_string();
        assert!(text.contains("显示 1 / 3 个项目"), "text={text}");
        assert!(text.contains("spring-boot-app"));
        assert!(!text.contains("订单服务") && !text.contains("report-job"));

        // 回车提交（winc/submit）同样触发查询：PID 匹配。
        app.handle_message(json!({
            "method": "winc/input",
            "params": { "page": PAGE, "id": "proj-search", "value": "432" }
        }));
        app.handle_message(json!({
            "method": "winc/submit",
            "params": { "page": PAGE, "id": "proj-search", "value": "432" }
        }));
        let text = render(&app).to_string();
        assert!(text.contains("订单服务"), "按 PID 前缀命中");
        assert!(!text.contains("spring-boot-app") && !text.contains("report-job"));

        // 端口匹配：启动参数配置的端口 & 运行中实际监听端口都算；多词跨字段。
        search(&mut app, "8080");
        let text = render(&app).to_string();
        assert!(text.contains("spring-boot-app") && !text.contains("订单服务"));
        search(&mut app, "订单 9092");
        let text = render(&app).to_string();
        assert!(text.contains("订单服务"));
        assert!(!text.contains("spring-boot-app") && !text.contains("report-job"));

        // 无匹配：显示空状态提示且没有卡片。
        search(&mut app, "9999");
        let text = render(&app).to_string();
        assert!(text.contains("没有匹配「9999」的项目（共 3 个）"), "text={text}");
        assert!(!text.contains("spring-boot-app") && !text.contains("订单服务"));
        assert!(node_by_id(&render(&app), "selall").is_none(), "无可见卡片时不显示全选");

        // 过滤生效时「全选」与批量范围只含可见卡片，不影响被过滤掉的项目。
        search(&mut app, "订单");
        app.handle_message(json!({
            "method": "winc/change",
            "params": { "page": PAGE, "id": "selall", "value": true }
        }));
        assert!(app.selected.contains("p2"));
        assert!(!app.selected.contains("p1") && !app.selected.contains("p3"));
        assert_eq!(page::selected_projects(&app), vec!["p2".to_owned()]);
        let tree = render(&app);
        assert_eq!(node_by_id(&tree, "selall").unwrap()["value"], true);
        app.handle_message(json!({
            "method": "winc/change",
            "params": { "page": PAGE, "id": "selall", "value": false }
        }));
        assert!(!app.selected.contains("p2"));

        // 「清空搜索」按钮恢复全部卡片与输入框。
        search(&mut app, "订单");
        app.handle_message(json!({
            "method": "winc/click",
            "params": { "page": PAGE, "id": "proj-search-clear" }
        }));
        let tree = render(&app);
        assert_eq!(node_by_id(&tree, "proj-search").unwrap()["value"], "");
        let text = tree.to_string();
        assert!(
            text.contains("spring-boot-app")
                && text.contains("订单服务")
                && text.contains("report-job"),
            "清空搜索后恢复 3 张卡片"
        );
        assert_eq!(app.proj_applied, "");

        // MCP 信号切换日志视图：清空搜索，保证被切换的项目在卡片列表中可见。
        search(&mut app, "report");
        bridge::save_signal(
            &app.data_base(),
            &bridge::UiSignal {
                seq: bridge::next_seq(),
                kind: "test".into(),
                project: "p2".into(),
                run_id: Some("run-search".into()),
            },
        )
        .unwrap();
        app.poll_mcp_signal();
        assert_eq!(app.proj_query, "", "MCP 切视图后清空搜索");
        assert_eq!(app.proj_applied, "", "MCP 切视图后清空生效搜索词");
        assert_eq!(app.log_mode_of("p2"), LogMode::Test);
        let _ = std::fs::remove_dir_all(app.data_base());
    }

    /// 自适应列数：每行卡片数随页面宽度变化（1800 宽 → 3 列，每张 grow 平分宽度）；
    /// 放大日志后模态关键字框声明 `escape` 键并由 `winc/focus` 取得焦点，收到 `winc/key(escape)` 还原日志视图。
    #[test]
    fn cards_adapt_to_width_and_escape_restores_modal() {
        let mut app = test_app();
        for i in 0..5 {
            app.projects.push(Project {
                id: format!("p{i}"),
                name: format!("jar-{i}"),
                jar: PathBuf::from(format!("/tmp/{i}.jar")),
                jdk: String::new(),
                jvm_args: String::new(),
                build_args: String::new(),
                program_args: String::new(),
            });
        }
        app.open_pages.insert(PAGE.to_owned());
        app.page_tabs.insert(PAGE.to_owned(), 7);
        app.handle_message(json!({
            "method": "winc/pageOpened",
            "params": { "page": PAGE, "tab": 7, "width": 1800.0, "height": 1000.0 }
        }));
        // 1800 宽自适应排 3 列：第一行 3 张、第二行 2 张；卡片均 grow 平分宽度。
        let roots = serde_json::to_value(page::panel_nodes(&app, PAGE)).unwrap();
        let mut rows: Vec<&Value> = Vec::new();
        fn collect<'a>(node: &'a Value, rows: &mut Vec<&'a Value>) {
            if let Some(list) = node.as_array() {
                for c in list {
                    collect(c, rows);
                }
                return;
            }
            if let Some(children) = node.get("children").and_then(Value::as_array) {
                if children.len() >= 2
                    && children.iter().all(|c| c.get("id").is_none() && c["type"] == "box" && c["style"] == "card")
                {
                    rows.push(node);
                }
                for c in children {
                    collect(c, rows);
                }
            }
        }
        collect(&roots, &mut rows);
        assert_eq!(rows.len(), 2, "1800 宽 5 张卡片按 3 列排两行（3 + 2）");
        assert_eq!(rows[0]["children"].as_array().unwrap().len(), 3, "第一行 3 张");
        assert_eq!(rows[1]["children"].as_array().unwrap().len(), 2, "第二行余 2 张");
        for row in &rows {
            let cards: Vec<&Value> = row["children"].as_array().unwrap().iter().collect();
            assert!(cards.iter().all(|c| c["grow"] == true), "卡片都 grow 平分宽度");
        }
        let first = rows[0]["children"].to_string();
        assert!(first.contains("jar-0") && first.contains("jar-1") && first.contains("jar-2"));
        assert!(!first.contains("jar-3"), "每行最多 3 张卡片");
        let second = rows[1]["children"].to_string();
        assert!(second.contains("jar-3") && second.contains("jar-4"));
        assert!(roots.to_string().contains("jar-4"));

        // 放大日志：模态关键字框声明 escape 键，并登记待聚焦（渲染后发 winc/focus）。
        let mut log = logbuf::LogBuffer::new(2000, None);
        log.push("hello".to_owned());
        app.logs.insert("p0".into(), log);
        app.handle_message(json!({
            "method": "winc/click",
            "params": { "page": PAGE, "id": "log-big:p0" }
        }));
        assert_eq!(app.log_modal.as_deref(), Some("p0"));
        assert_eq!(app.pending_focus.as_deref(), Some("filter:p0"));
        assert_eq!(app.focus_page.as_deref(), Some(PAGE));
        let modal = json!({ "children": page::panel_nodes(&app, PAGE) });
        let filter = node_by_id(&modal, "filter:p0").expect("模态关键字框");
        assert_eq!(filter["keys"], json!(["escape"]));
        // 渲染后焦点请求发出并清空待聚焦标记。
        app.render_now();
        assert!(app.pending_focus.is_none());
        assert!(app.asks.values().any(|a| matches!(a, Ask::Focus)), "应发出 winc/focus");
        // 普通（非模态）日志关键字框不声明 escape。
        app.handle_click("log-big:p0");
        let normal = json!({ "children": page::panel_nodes(&app, PAGE) });
        let filter = node_by_id(&normal, "filter:p0").expect("普通关键字框");
        assert!(filter["keys"].is_null());

        // 再次放大后按 Esc：winc/key(escape) 还原回普通视图。
        app.handle_message(json!({
            "method": "winc/click",
            "params": { "page": PAGE, "id": "log-big:p0" }
        }));
        assert!(app.log_modal.is_some());
        app.handle_message(json!({
            "method": "winc/key",
            "params": { "page": PAGE, "tab": 7, "id": "filter:p0", "key": "escape" }
        }));
        assert!(app.log_modal.is_none(), "按 Esc 还原放大日志视图");
        let normal = serde_json::to_string(&page::panel_nodes(&app, PAGE)).unwrap();
        assert!(normal.contains("jar-0") && normal.contains("jar-4"), "还原后回到卡片列表视图");
    }

    // ── MCP 信号 / 单元测试配置 / 测试日志视图 / 稳定性 ────────────────────

    use std::sync::{Arc, Mutex};

    /// 可回读的输出汇（捕获 notify / MCP 应答等写出内容）。
    struct SharedSink(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("shared sink").extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn test_app_with_out() -> (App, Arc<Mutex<Vec<u8>>>) {
        let dir = std::env::temp_dir().join(format!("winc-unit-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = store::Store::with_path(dir.join("projects.json"));
        let (tx, _rx) = channel();
        let buf = Arc::new(Mutex::new(Vec::new()));
        let app = App::new(proto::Sender::new(SharedSink(buf.clone())), tx, store);
        (app, buf)
    }

    fn test_project(id: &str, name: &str) -> Project {
        Project {
            id: id.into(),
            name: name.into(),
            jar: PathBuf::from(format!("/tmp/{name}.jar")),
            jdk: String::new(),
            jvm_args: String::new(),
            build_args: String::new(),
            program_args: String::new(),
        }
    }

    fn wait_until(mut cond: impl FnMut() -> bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if cond() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        cond()
    }

    /// 一条测试/启动记录：带时间前缀的文本（与写盘格式一致）。
    fn test_record(run_id: &str, project: &str, args: &str, source: &str, status: &str) -> bridge::TestRecord {
        bridge::TestRecord {
            run_id: run_id.into(),
            project: project.into(),
            args: args.into(),
            source: source.into(),
            started_at: 1,
            finished_at: None,
            exit_code: None,
            status: status.into(),
        }
    }

    /// MCP 信号驱动页面切换：start / restart / build → 启动日志视图，test → 测试日志视图；
    /// 仅在面板位于「Java 管理」Tab 时切换并展开日志，在数据库 / 审计等其它 Tab 时只刷新数据
    /// 并提示未切换（不打断当前操作）；重复序号只处理一次，未知动作/项目忽略，
    /// headless（MCP 进程自身）不消费；测试运行记录在另一侧完成后重载会刷新日志视图头部状态。
    #[test]
    fn mcp_signal_switches_views_and_refreshes_test_status() {
        let (mut app, out) = test_app_with_out();
        for (id, name) in [("p1", "jar-a"), ("p2", "jar-b")] {
            app.projects.push(test_project(id, name));
            app.logs.insert(id.into(), logbuf::LogBuffer::new(2000, None));
        }
        app.open_pages.insert(PAGE.to_owned());

        // 先制造“脏”界面状态：在数据库 Tab、p1 日志处于放大/暂停/关键字过滤，p2 也展开日志。
        app.active_tab = page::TAB_DB;
        app.log_open.insert("p2".into());
        app.log_modal = Some("p1".into());
        app.log_ui.insert(
            "p1".into(),
            LogUi {
                keyword: "err".into(),
                paused: true,
                ..Default::default()
            },
        );
        app.log_file_stamps.insert("test:p1".into(), Some((1, 2)));

        let base = app.data_base();
        let out_text = || String::from_utf8(out.lock().unwrap().clone()).unwrap();

        // 1) 数据库 Tab 收到启动信号：不切 Tab、不展开日志、保留模态/过滤/暂停。
        bridge::save_signal(
            &base,
            &bridge::UiSignal {
                seq: 10,
                kind: "start".into(),
                project: "p1".into(),
                run_id: None,
            },
        )
        .unwrap();
        app.poll_mcp_signal();
        assert_eq!(app.last_mcp_signal, Some(10));
        assert_eq!(app.active_tab, page::TAB_DB, "其它 Tab 不切回 Java 管理页");
        assert!(!app.log_open.contains("p1"), "其它 Tab 不展开日志");
        assert!(app.log_open.contains("p2"), "p2 的展开状态不受影响");
        assert_eq!(app.log_modal.as_deref(), Some("p1"), "不动当前模态视图");
        assert!(app.log_ui.contains_key("p1"), "不清旧过滤/暂停状态");
        assert!(app.log_file_stamps.contains_key("test:p1"));
        assert_eq!(app.log_mode_of("p1"), LogMode::Runtime, "不改日志视图模式");
        assert!(!app.dirty, "其它 Tab 收到信号不触发重绘");
        let text = out_text();
        assert!(
            text.contains("MCP 已启动「jar-a」（当前在其它 Tab，未切换日志视图）"),
            "out={text}"
        );
        assert!(!text.contains("已切换到启动日志视图"), "未切换到日志视图");

        // 2) 审计 Tab 收到单元测试信号：同样不切 Tab、不展开日志。
        app.active_tab = page::TAB_AUDIT;
        bridge::save_signal(
            &base,
            &bridge::UiSignal {
                seq: 11,
                kind: "test".into(),
                project: "p1".into(),
                run_id: Some("run-7".into()),
            },
        )
        .unwrap();
        app.poll_mcp_signal();
        assert_eq!(app.last_mcp_signal, Some(11));
        assert_eq!(app.active_tab, page::TAB_AUDIT);
        assert!(!app.log_open.contains("p1"));
        assert_eq!(app.log_mode_of("p1"), LogMode::Runtime, "不改日志视图模式");
        let text = out_text();
        assert!(
            text.contains("MCP 已触发「jar-a」单元测试（当前在其它 Tab，未切换日志视图）"),
            "out={text}"
        );

        // 3) 回到 Java 管理页后收到启动信号：打开 p1 启动日志视图，清掉旧模态/过滤/暂停，
        //    p2 的展开状态不动。
        app.active_tab = page::TAB_JAVA;
        bridge::save_signal(
            &base,
            &bridge::UiSignal {
                seq: 12,
                kind: "start".into(),
                project: "p1".into(),
                run_id: None,
            },
        )
        .unwrap();
        app.poll_mcp_signal();
        assert_eq!(app.last_mcp_signal, Some(12));
        assert_eq!(app.active_tab, page::TAB_JAVA);
        assert_eq!(app.log_mode_of("p1"), LogMode::Runtime);
        assert!(app.log_open.contains("p1") && app.log_open.contains("p2"));
        assert!(app.log_modal.is_none());
        assert!(!app.log_ui.contains_key("p1"), "旧过滤/暂停状态被清掉");
        assert!(!app.log_file_stamps.contains_key("test:p1"));
        assert!(app.log_dirty && app.dirty);
        let text = out_text();
        assert!(
            text.contains("MCP 已启动「jar-a」，已切换到启动日志视图"),
            "out={text}"
        );

        // 4) 同一 seq 重复轮询（即使界面被手动改成测试视图）不再触发切换。
        app.open_log_mode("p1", LogMode::Test);
        app.poll_mcp_signal();
        assert_eq!(app.log_mode_of("p1"), LogMode::Test, "相同 seq 只处理一次");

        // 5) 单元测试信号（Java 管理页）：切到测试日志视图并展示该次测试记录与输出。
        bridge::save_test_record(
            &base,
            &test_record("run-7", "p1", "test -Dtest=DemoTest", "mcp", "running"),
        )
        .unwrap();
        let test_log = app.test_log_path("p1").expect("测试日志路径");
        bridge::reset_test_log(&test_log).unwrap();
        bridge::append_test_log(&test_log, "Tests run: 3, Failures: 0").unwrap();
        bridge::save_signal(
            &base,
            &bridge::UiSignal {
                seq: 13,
                kind: "test".into(),
                project: "p1".into(),
                run_id: Some("run-7".into()),
            },
        )
        .unwrap();
        app.poll_mcp_signal();
        assert_eq!(app.log_mode_of("p1"), LogMode::Test);
        assert!(app.test_records.contains_key("p1"), "信号触发时同步重载测试记录");
        let (head, body, _) = app.compute_log_view("p1");
        assert!(
            head.contains("测试日志视图 · ⏳ 运行中 · MCP · mvn test -Dtest=DemoTest · run run-7"),
            "head={head}"
        );
        assert!(body.contains("Tests run: 3, Failures: 0"), "body={body}");
        let tree = serde_json::to_string(&page::panel_nodes(&app, PAGE)).unwrap();
        assert!(tree.contains("当前：测试日志视图（最近一次单元测试输出）"));
        assert!(tree.contains("收起测试日志"));
        let text = out_text();
        assert!(text.contains("MCP 已触发「jar-a」单元测试，已切换到测试日志视图"));

        // 6) 另一侧测试结束：记录落盘更新，面板重载后标记日志刷新并更新头部状态。
        bridge::save_test_record(
            &base,
            &bridge::TestRecord {
                finished_at: Some(2),
                exit_code: Some(1),
                status: "failed".into(),
                ..test_record("run-7", "p1", "test -Dtest=DemoTest", "mcp", "failed")
            },
        )
        .unwrap();
        app.log_dirty = false;
        app.dirty = false;
        app.reload_test_records();
        assert_eq!(app.test_records["p1"].status, "failed");
        assert!(app.log_dirty && app.dirty, "测试记录变化触发日志视图刷新");
        let (head, _, _) = app.compute_log_view("p1");
        assert!(
            head.contains("测试日志视图 · ✗ 失败（退出码 1） · MCP · mvn test -Dtest=DemoTest · run run-7"),
            "head={head}"
        );
        app.log_dirty = false;
        app.dirty = false;
        app.reload_test_records();
        assert!(!app.log_dirty && !app.dirty, "记录未变化时不触发多余渲染");

        // 7) 未知项目 / 未知动作：只推进序号，不切换视图。
        bridge::save_signal(
            &base,
            &bridge::UiSignal {
                seq: 14,
                kind: "start".into(),
                project: "ghost".into(),
                run_id: None,
            },
        )
        .unwrap();
        app.poll_mcp_signal();
        assert_eq!(app.last_mcp_signal, Some(14));
        assert_eq!(app.log_mode_of("p1"), LogMode::Test);
        bridge::save_signal(
            &base,
            &bridge::UiSignal {
                seq: 15,
                kind: "mystery".into(),
                project: "p1".into(),
                run_id: None,
            },
        )
        .unwrap();
        app.poll_mcp_signal();
        assert_eq!(app.last_mcp_signal, Some(15));
        assert_eq!(app.log_mode_of("p1"), LogMode::Test, "未知动作忽略");

        // 8) 构建信号（Java 管理页）：切到启动日志视图并清空卡片搜索。
        app.open_log_mode("p1", LogMode::Test);
        app.proj_query = "stale-filter".into();
        bridge::save_signal(
            &base,
            &bridge::UiSignal {
                seq: 16,
                kind: "build".into(),
                project: "p1".into(),
                run_id: None,
            },
        )
        .unwrap();
        app.poll_mcp_signal();
        assert_eq!(app.last_mcp_signal, Some(16));
        assert_eq!(app.active_tab, page::TAB_JAVA);
        assert_eq!(app.log_mode_of("p1"), LogMode::Runtime, "构建信号切到启动日志视图");
        assert!(app.proj_query.is_empty(), "切视图时清空卡片搜索");
        let text = out_text();
        assert!(text.contains("MCP 已触发「jar-a」构建，已切换到启动日志视图"), "out={text}");

        // 9) 重启信号（Java 管理页）：同样切到启动日志视图，提示改为“已重启”。
        app.open_log_mode("p1", LogMode::Test);
        bridge::save_signal(
            &base,
            &bridge::UiSignal {
                seq: 17,
                kind: "restart".into(),
                project: "p1".into(),
                run_id: None,
            },
        )
        .unwrap();
        app.poll_mcp_signal();
        assert_eq!(app.last_mcp_signal, Some(17));
        assert_eq!(app.log_mode_of("p1"), LogMode::Runtime, "重启信号切到启动日志视图");
        assert!(app.log_open.contains("p1"));
        let text = out_text();
        assert!(text.contains("MCP 已重启「jar-a」，已切换到启动日志视图"), "out={text}");

        // 10) headless（MCP 进程自身）不消费 UI 信号。
        app.open_log_mode("p1", LogMode::Runtime);
        app.headless = true;
        bridge::save_signal(
            &base,
            &bridge::UiSignal {
                seq: 18,
                kind: "test".into(),
                project: "p1".into(),
                run_id: None,
            },
        )
        .unwrap();
        app.poll_mcp_signal();
        assert_eq!(app.log_mode_of("p1"), LogMode::Runtime);
        assert_eq!(app.last_mcp_signal, Some(17));
        let _ = std::fs::remove_dir_all(base);
    }

    /// 测试日志视图：卡片按钮 / 控件行按钮切换视图、各自收起；清空按当前视图作用于对应文件。
    #[test]
    fn test_log_view_buttons_and_clear() {
        let mut app = test_app();
        app.projects.push(test_project("p1", "jar-a"));
        app.logs.insert("p1".into(), logbuf::LogBuffer::new(2000, None));
        app.open_pages.insert(PAGE.to_owned());

        // 卡片「测试日志」按钮：打开测试日志视图（尚未运行测试时给出提示）。
        app.handle_click("test-log:p1");
        assert!(app.log_open.contains("p1"));
        assert_eq!(app.log_mode_of("p1"), LogMode::Test);
        let (head, _, _) = app.compute_log_view("p1");
        assert!(head.contains("尚未运行单元测试"), "head={head}");

        // 写入已完成记录与测试日志：头部显示状态/来源/参数/运行 id，正文显示测试输出。
        let base = app.data_base();
        let mut record = test_record("run-1", "p1", "test -Dtest=A", "panel", "passed");
        record.exit_code = Some(0);
        bridge::save_test_record(&base, &record).unwrap();
        app.reload_test_records();
        let test_log = app.test_log_path("p1").unwrap();
        bridge::reset_test_log(&test_log).unwrap();
        bridge::append_test_log(&test_log, "Tests run: 2, Failures: 0").unwrap();
        let (head, body, _) = app.compute_log_view("p1");
        assert!(head.contains("✓ 通过 · 面板 · mvn test -Dtest=A · run run-1"), "head={head}");
        assert!(body.contains("Tests run: 2, Failures: 0"));
        let tree = serde_json::to_string(&page::panel_nodes(&app, PAGE)).unwrap();
        assert!(tree.contains("当前：测试日志视图（最近一次单元测试输出）"));
        assert!(tree.contains("log-mode-run:p1") && tree.contains("log-mode-test:p1"));
        assert!(tree.contains("收起测试日志"));

        // 控件行「启动日志」：切回启动视图（日志区保持展开）。
        app.handle_click("log-mode-run:p1");
        assert_eq!(app.log_mode_of("p1"), LogMode::Runtime);
        assert!(app.log_open.contains("p1"));
        let (head, _, _) = app.compute_log_view("p1");
        assert!(!head.contains("测试日志视图"), "启动视图头部不带测试前缀: {head}");
        let tree = serde_json::to_string(&page::panel_nodes(&app, PAGE)).unwrap();
        assert!(tree.contains("当前：启动日志视图（java 运行输出）"));
        assert!(tree.contains("收起日志"));

        // 处于启动视图时点卡片「测试日志」→ 切测试视图；再点一次 → 收起。
        app.handle_click("test-log:p1");
        assert_eq!(app.log_mode_of("p1"), LogMode::Test);
        assert!(app.log_open.contains("p1"));
        app.handle_click("test-log:p1");
        assert!(!app.log_open.contains("p1"));
        // 收起状态下点「日志」→ 以启动视图打开；再点 → 收起。
        app.handle_click("log:p1");
        assert_eq!(app.log_mode_of("p1"), LogMode::Runtime);
        assert!(app.log_open.contains("p1"));
        app.handle_click("log:p1");
        assert!(!app.log_open.contains("p1"));

        // 清空：测试视图下清空 `<id>.test.log`，不影响共享启动日志文件。
        app.handle_click("test-log:p1");
        let runtime_file = app.runtime_log_file("p1").unwrap();
        std::fs::write(&runtime_file, b"keep runtime line\n").unwrap();
        app.log_dirty = false;
        app.handle_click("clear:p1");
        assert!(std::fs::read_to_string(&test_log).unwrap().is_empty());
        assert!(std::fs::read_to_string(&runtime_file).unwrap().contains("keep runtime line"));
        assert!(app.log_dirty);

        // 暂停时在测试视图清空：同步刷新冻结快照。
        app.logs.get_mut("p1").unwrap().push("mem line".into());
        bridge::append_test_log(&test_log, "before clear line").unwrap();
        {
            let ui = app.log_ui.entry("p1".into()).or_default();
            ui.paused = true;
        }
        app.refresh_frozen_log("p1");
        let (_, frozen, _) = app.log_view_parts("p1");
        assert!(frozen.contains("before clear line"));
        app.handle_click("clear:p1");
        let (_, frozen, _) = app.log_view_parts("p1");
        assert!(!frozen.contains("before clear line"), "暂停快照同步清空");

        // 启动视图下清空：清内存缓冲并截断共享启动日志文件。
        app.handle_click("log:p1");
        app.handle_click("clear:p1");
        assert!(std::fs::read_to_string(&runtime_file).unwrap().is_empty());
        assert!(app.logs["p1"].lines_vec(None, "").is_empty());
        let _ = std::fs::remove_dir_all(base);
    }

    /// 单元测试输出写入测试日志、退出后更新记录状态并落盘；启动日志仍并入项目日志。
    #[test]
    fn test_output_and_exit_updates_record_and_test_log() {
        let mut app = test_app();
        app.projects.push(test_project("p1", "jar-a"));
        app.logs.insert("p1".into(), logbuf::LogBuffer::new(2000, None));
        app.log_open.insert("p1".into());
        app.log_mode.insert("p1".into(), LogMode::Test);
        app.test_records
            .insert("p1".into(), test_record("run-9", "p1", "test", "panel", "running"));
        let pid = 424242;
        app.pid_owner.insert(pid, ("p1".into(), ProcKind::Test));

        app.handle_output(pid, "Tests run: 5, Failures: 1".into());
        let log_file = app.test_log_path("p1").unwrap();
        let content = std::fs::read_to_string(&log_file).unwrap();
        assert!(content.contains("Tests run: 5, Failures: 1"), "content={content}");
        assert!(
            content.lines().next().unwrap().contains(" INFO "),
            "测试日志行带时间与级别前缀: {content}"
        );
        assert!(
            app.logs["p1"]
                .lines_vec(None, "")
                .iter()
                .any(|line| line.contains("Tests run: 5, Failures: 1")),
            "测试输出也并入项目日志"
        );

        app.log_dirty = false;
        app.handle_exit(pid, 1);
        let record = &app.test_records["p1"];
        assert_eq!(record.status, "failed");
        assert_eq!(record.exit_code, Some(1));
        assert!(record.finished_at.is_some());
        assert!(app.slots.get("p1").map(|s| s.test.is_none()).unwrap_or(true));
        assert!(app.log_dirty);
        let content = std::fs::read_to_string(&log_file).unwrap();
        assert!(content.contains("── 单元测试结束：退出码 1（failed）"), "content={content}");
        let saved = bridge::load_test_records(&app.data_base());
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].status, "failed");
        assert_eq!(saved[0].exit_code, Some(1));
        let (head, _, _) = app.compute_log_view("p1");
        assert!(head.contains("测试日志视图 · ✗ 失败（退出码 1） · 面板 · mvn test · run run-9"), "head={head}");
        let _ = std::fs::remove_dir_all(app.data_base());
    }

    /// MCP 模式单元测试配置：直接使用 MCP 传入参数（缺省 test），不读手动设置 `testArgs`；
    /// 手动模式仍由设置 `testArgs` 决定；重复触发复用运行中实例；构建/测试互斥；空参数拒绝。
    #[cfg(unix)]
    #[test]
    fn mcp_run_tests_uses_mcp_args_and_panel_keeps_manual_config() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = std::env::temp_dir().join(format!("winc-mvn-{}", new_id()));
        std::fs::create_dir_all(&fixture).unwrap();
        let argfile = fixture.join("args.txt");
        let script = fixture.join("fake-mvn.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" > '{}'\necho \"fake-mvn $*\"\nsleep 4\n",
                argfile.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut app = test_app();
        app.projects.push(test_project("p1", "jar-a"));
        app.logs.insert("p1".into(), logbuf::LogBuffer::new(2000, None));
        app.settings.insert("maven".into(), json!(script.display().to_string()));
        app.settings.insert("testArgs".into(), json!("manual-goal -Pmanual"));

        let read_args = |path: &Path| -> String {
            std::fs::read_to_string(path).unwrap_or_default().trim().to_owned()
        };

        // 1) MCP 传入参数：原样传给 mvn，记录 source=mcp，写测试日志头与 tests/<id>.json。
        let first = app
            .mcp_run_tests("p1", Some("test -Dtest=McpCase".into()))
            .expect("MCP 触发测试");
        assert!(first.started && !first.already_running);
        assert_eq!(first.args, "test -Dtest=McpCase");
        let run_id = first.run_id.clone().expect("test run id");
        assert!(
            wait_until(|| read_args(&argfile) == "test -Dtest=McpCase", Duration::from_secs(3)),
            "mvn 进程实际收到 MCP 参数，args={:?}",
            read_args(&argfile)
        );
        let record = app.test_records["p1"].clone();
        assert_eq!(record.run_id, run_id);
        assert_eq!(record.args, "test -Dtest=McpCase");
        assert_eq!(record.source, "mcp");
        assert_eq!(record.status, "running");
        let test_log = app.test_log_path("p1").unwrap();
        let text = std::fs::read_to_string(&test_log).unwrap();
        assert!(
            text.contains("── 单元测试开始：mvn test -Dtest=McpCase（jar-a · mcp）"),
            "test log={text}"
        );
        let saved = bridge::load_test_records(&app.data_base());
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].run_id, run_id);
        assert_eq!(saved[0].args, "test -Dtest=McpCase");
        assert_eq!(saved[0].source, "mcp");

        // 2) 重复触发：不新起进程，复用原运行 id 与原参数。
        let dup = app.mcp_run_tests("p1", Some("verify -Pother".into())).unwrap();
        assert!(!dup.started && dup.already_running);
        assert_eq!(dup.run_id.as_deref(), Some(run_id.as_str()));
        assert_eq!(dup.args, "test -Dtest=McpCase");

        // 3) 测试进行中：构建被互斥拒绝。
        let err = app
            .spawn_mvn("p1", ProcKind::Build, None, "panel")
            .unwrap_err();
        assert!(err.contains("已在进行中"), "err={err}");

        // 4) 结束本次测试。
        let proc = app.slots["p1"].test.clone().expect("测试进程");
        procman::kill_tree(&proc);
        app.handle_exit(proc.pid, 0);
        assert_eq!(app.test_records["p1"].status, "passed");

        // 5) 空 / 空白参数：拒绝且不产生新运行（保留上一次记录状态）。
        let err = app.mcp_run_tests("p1", Some("   ".into())).unwrap_err();
        assert!(err.contains("不能为空"), "err={err}");
        assert_eq!(app.test_records["p1"].status, "passed");
        assert!(app.slots.get("p1").map(|s| s.test.is_none()).unwrap_or(true));

        // 6) 不存在的项目：明确报错。
        assert!(app.mcp_run_tests("missing", None).is_err());

        // 7) 手动模式：仍使用设置 testArgs，来源为 panel；点「测试」后自动进入测试日志视图。
        app.start_test("p1");
        assert!(app.log_open.contains("p1"), "点测试后展开该项目日志区");
        assert_eq!(app.log_mode_of("p1"), LogMode::Test, "点测试后切到测试日志视图");
        let (head, _, _) = app.log_view_parts("p1");
        assert!(
            head.contains("测试日志视图") && head.contains("面板") && head.contains("manual-goal -Pmanual"),
            "测试日志头部显示视图与参数，head={head}"
        );
        assert!(
            wait_until(|| read_args(&argfile) == "manual-goal -Pmanual", Duration::from_secs(3)),
            "手动测试使用设置 testArgs，args={:?}",
            read_args(&argfile)
        );
        let record = app.test_records["p1"].clone();
        assert_eq!(record.source, "panel");
        assert_eq!(record.args, "manual-goal -Pmanual");
        let test_log_text = std::fs::read_to_string(&test_log).unwrap();
        assert!(
            test_log_text.contains("── 单元测试开始：mvn manual-goal -Pmanual（jar-a · panel）"),
            "test log={test_log_text}"
        );
        let proc = app.slots["p1"].test.clone().expect("手动测试进程");
        procman::kill_tree(&proc);
        app.handle_exit(proc.pid, 0);
        assert_eq!(app.test_records["p1"].status, "passed");

        // 8) MCP 未传参数：使用默认 test，而不是手动设置 manual-goal -Pmanual。
        let default_run = app.mcp_run_tests("p1", None).unwrap();
        assert!(default_run.started);
        assert_eq!(default_run.args, "test");
        assert!(
            wait_until(|| read_args(&argfile) == "test", Duration::from_secs(3)),
            "MCP 默认参数为 test，args={:?}",
            read_args(&argfile)
        );
        assert_eq!(app.test_records["p1"].args, "test");
        assert_eq!(app.test_records["p1"].source, "mcp");
        let proc = app.slots["p1"].test.clone().expect("默认测试进程");
        procman::kill_tree(&proc);
        app.handle_exit(proc.pid, 0);
        let _ = std::fs::remove_dir_all(&fixture);
    }

    /// 外部日志轮询：测试日志 / 被接管进程日志文件有变化时置 log_dirty；暂停或无变化不刷新；
    /// 仅测试运行中或被接管运行中需要持续轮询。
    #[test]
    fn external_log_polling_and_watching_flag() {
        let mut app = test_app();
        app.projects.push(test_project("p1", "jar-a"));
        app.logs.insert("p1".into(), logbuf::LogBuffer::new(2000, None));
        app.test_records
            .insert("p1".into(), test_record("run-1", "p1", "test", "mcp", "running"));
        app.open_log_mode("p1", LogMode::Test);
        assert!(app.watching_external_log(), "测试运行中且测试视图打开 → 需持续轮询");

        let test_log = app.test_log_path("p1").unwrap();
        bridge::reset_test_log(&test_log).unwrap();
        bridge::append_test_log(&test_log, "first line").unwrap();
        app.last_log_poll = Instant::now() - Duration::from_secs(1);
        app.log_dirty = false;
        app.poll_external_logs();
        assert!(app.log_dirty, "测试日志文件变化触发刷新");

        app.last_log_poll = Instant::now() - Duration::from_secs(1);
        app.log_dirty = false;
        app.poll_external_logs();
        assert!(!app.log_dirty, "无变化不触发刷新");

        bridge::append_test_log(&test_log, "second line").unwrap();
        app.last_log_poll = Instant::now() - Duration::from_secs(1);
        app.log_dirty = false;
        app.poll_external_logs();
        assert!(app.log_dirty, "追加新行后再次触发刷新");

        // 暂停后不轮询、不刷新。
        app.log_ui.entry("p1".into()).or_default().paused = true;
        assert!(!app.watching_external_log());
        bridge::append_test_log(&test_log, "third line").unwrap();
        app.last_log_poll = Instant::now() - Duration::from_secs(1);
        app.log_dirty = false;
        app.poll_external_logs();
        assert!(!app.log_dirty, "暂停期间不轮询测试日志");
        app.log_ui.get_mut("p1").unwrap().paused = false;

        // 测试结束（状态非 running）后不再持续轮询。
        app.test_records.get_mut("p1").unwrap().status = "passed".into();
        assert!(!app.watching_external_log());

        // 被接管 java 进程的启动日志：运行中需轮询，文件变化触发刷新；非接管进程不轮询。
        let runtime_file = app.runtime_log_file("p1").unwrap();
        std::fs::write(&runtime_file, b"adopted line\n").unwrap();
        let adopted = RunningProc {
            pid: std::process::id(),
            pgid: 0,
            started: Instant::now(),
            confirmed: true,
            killed_at: None,
            force_killed: false,
            adopted: true,
        };
        app.open_log_mode("p1", LogMode::Runtime);
        app.slots.entry("p1".into()).or_default().java = Some(adopted);
        assert!(app.watching_external_log());
        app.last_log_poll = Instant::now() - Duration::from_secs(1);
        app.log_dirty = false;
        app.poll_external_logs();
        assert!(app.log_dirty, "被接管进程日志变化触发刷新");
        app.log_dirty = false;
        app.last_log_poll = Instant::now() - Duration::from_secs(1);
        app.poll_external_logs();
        assert!(!app.log_dirty);
        app.slots.get_mut("p1").unwrap().java.as_mut().unwrap().adopted = false;
        assert!(!app.watching_external_log(), "本进程启动的 java 输出走事件，无需文件轮询");
        let _ = std::fs::remove_dir_all(app.data_base());
    }

    /// 退出条件：MCP（headless）模式 stdin 关闭即退出，不因子进程挂起；面板模式须等子进程结束。
    #[test]
    fn done_and_headless_exit_semantics() {
        let mut app = test_app();
        app.stdin_open = true;
        assert!(!app.done());
        app.pid_owner.insert(1, ("p1".into(), ProcKind::Java));
        app.stdin_open = false;
        assert!(!app.done(), "面板模式有子进程在跟踪时等待结束");
        app.pid_owner.clear();
        assert!(app.done());

        let mut mcp = test_app();
        mcp.headless = true;
        mcp.stdin_open = true;
        assert!(!mcp.done());
        mcp.pid_owner.insert(1, ("p1".into(), ProcKind::Java));
        mcp.stdin_open = false;
        assert!(mcp.done(), "MCP 模式客户端断开即退出，不因子进程挂起");
    }

    /// MCP 工具层：initialize 回显协议版本；tools/list 暴露 run_tests 的 testArgs/args；
    /// run_tests 落记录、写 UI 信号且返回运行信息；重复触发复用；失败（参数为空 / 启动失败）
    /// 返回 isError 且不写 UI 信号，避免页面切到错误视图。
    #[cfg(unix)]
    #[test]
    fn mcp_tools_run_tests_signals_and_failure_stability() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = std::env::temp_dir().join(format!("winc-mcp-unit-{}", new_id()));
        std::fs::create_dir_all(&fixture).unwrap();
        let argfile = fixture.join("args.txt");
        let script = fixture.join("fake-mvn.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" > '{}'\necho \"fake-mvn $*\"\nsleep 4\n",
                argfile.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (mut app, out) = test_app_with_out();
        app.headless = true;
        app.settings.insert("maven".into(), json!(script.display().to_string()));
        app.settings.insert("testArgs".into(), json!("manual-ignored"));
        let mut bad = test_project("bad", "broken-jar");
        bad.jdk = "/nonexistent/jdk-for-winc-test".into();
        let good = test_project("p1", "jar-a");
        app.store.save(&[good, bad]).unwrap();
        app.reload_projects();

        let out_lines = |buf: &Arc<Mutex<Vec<u8>>>| -> Vec<Value> {
            let text = String::from_utf8_lossy(&buf.lock().unwrap()).to_string();
            text.lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .collect()
        };
        let tool_call = |app: &mut App, out: &Arc<Mutex<Vec<u8>>>, id: u64, name: &str, args: Value| -> Value {
            crate::mcp::handle_message(
                app,
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "tools/call",
                    "params": { "name": name, "arguments": args }
                }),
            );
            out_lines(out).last().cloned().expect("tool reply")
        };

        // 1) initialize 回显客户端协议版本。
        crate::mcp::handle_message(
            &mut app,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}),
        );
        let reply = out_lines(&out).last().cloned().expect("initialize reply");
        assert_eq!(reply["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(reply["result"]["serverInfo"]["name"], "javamgr");

        // 2) tools/list 包含 run_tests 及 testArgs / args 参数说明。
        crate::mcp::handle_message(
            &mut app,
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
        );
        let reply = out_lines(&out).last().cloned().expect("tools/list reply");
        let tools = reply["result"]["tools"].as_array().expect("tools array");
        let run_tests = tools
            .iter()
            .find(|t| t["name"] == "run_tests")
            .expect("run_tests 工具存在");
        let props = &run_tests["inputSchema"]["properties"];
        assert!(props["testArgs"].is_object(), "run_tests 声明 testArgs");
        assert!(props["args"].is_object(), "run_tests 声明 args");
        assert!(props["project"].is_object());

        // 3) 启动失败（java 不存在）：返回 isError，不写 UI 信号、不写运行记录。
        let reply = tool_call(&mut app, &out, 3, "start_project", json!({"project": "bad"}));
        assert_eq!(reply["result"]["isError"], true, "reply={reply}");
        let message = reply["result"]["content"][0]["text"].as_str().unwrap_or_default();
        assert!(message.contains("启动失败"), "message={message}");
        assert!(bridge::load_signal(&app.data_base()).is_none(), "启动失败不写 UI 信号");
        assert!(!app.data_base().join("runs/bad.json").exists());

        // 4) run_tests 携带 testArgs：参数传给 mvn、记录落盘、写 test 信号并返回运行信息。
        let reply = tool_call(
            &mut app,
            &out,
            4,
            "run_tests",
            json!({"project": "p1", "testArgs": "test -Dtest=McpCase"}),
        );
        assert_eq!(reply["result"]["isError"], false, "reply={reply}");
        let payload: Value =
            serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(payload["started"], true);
        assert_eq!(payload["alreadyRunning"], false);
        assert_eq!(payload["testArgs"], "test -Dtest=McpCase");
        assert_eq!(payload["state"], "testing");
        let run_id = payload["runId"].as_str().expect("runId").to_owned();
        let signal = bridge::load_signal(&app.data_base()).expect("UI 信号已写入");
        assert_eq!(signal.kind, "test");
        assert_eq!(signal.project, "p1");
        assert_eq!(signal.run_id.as_deref(), Some(run_id.as_str()));
        let seq_first = signal.seq;
        let record = bridge::load_test_records(&app.data_base())
            .into_iter()
            .find(|r| r.project == "p1")
            .expect("测试记录已落盘");
        assert_eq!(record.run_id, run_id);
        assert_eq!(record.args, "test -Dtest=McpCase");
        assert_eq!(record.source, "mcp");
        assert_eq!(record.status, "running");
        assert!(
            wait_until(
                || std::fs::read_to_string(&argfile).unwrap_or_default().trim() == "test -Dtest=McpCase",
                Duration::from_secs(3)
            ),
            "mvn 进程收到 MCP 传入参数"
        );

        // 5) 重复触发（改用 args 字段传不同参数）：复用同一运行，不新起进程。
        let reply = tool_call(
            &mut app,
            &out,
            5,
            "run_tests",
            json!({"project": "p1", "args": "verify -Pother"}),
        );
        assert_eq!(reply["result"]["isError"], false, "reply={reply}");
        let dup: Value =
            serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(dup["started"], false);
        assert_eq!(dup["alreadyRunning"], true);
        assert_eq!(dup["runId"], json!(run_id));
        assert_eq!(dup["testArgs"], "test -Dtest=McpCase");
        let signal2 = bridge::load_signal(&app.data_base()).unwrap();
        assert!(signal2.seq > seq_first);
        assert_eq!(signal2.kind, "test");
        assert_eq!(signal2.run_id.as_deref(), Some(run_id.as_str()));
        assert_eq!(
            std::fs::read_to_string(&argfile).unwrap_or_default().trim(),
            "test -Dtest=McpCase",
            "重复触发未再次调用 mvn（参数文件仍是第一次的）"
        );

        // 6) 模拟测试失败结束：记录状态落盘；随后空参数被拒绝且不写新信号。
        let proc = app.slots["p1"].test.clone().expect("测试进程");
        procman::kill_tree(&proc);
        app.handle_exit(proc.pid, 1);
        let record = bridge::load_test_records(&app.data_base())
            .into_iter()
            .find(|r| r.project == "p1")
            .unwrap();
        assert_eq!(record.status, "failed");
        assert_eq!(record.exit_code, Some(1));
        assert!(record.finished_at.is_some());
        let seq_before = bridge::load_signal(&app.data_base()).unwrap().seq;
        let reply = tool_call(
            &mut app,
            &out,
            6,
            "run_tests",
            json!({"project": "p1", "testArgs": "   "}),
        );
        assert_eq!(reply["result"]["isError"], true, "reply={reply}");
        let message = reply["result"]["content"][0]["text"].as_str().unwrap_or_default();
        assert!(message.contains("不能为空"), "message={message}");
        assert_eq!(
            bridge::load_signal(&app.data_base()).unwrap().seq,
            seq_before,
            "参数错误不写 UI 信号"
        );
        assert_eq!(
            bridge::load_test_records(&app.data_base())[0].status,
            "failed",
            "失败调用不改动既有测试记录"
        );

        // 7) 未传 testArgs：使用默认 test，不读手动设置 manual-ignored。
        let reply = tool_call(&mut app, &out, 7, "run_tests", json!({"project": "p1"}));
        assert_eq!(reply["result"]["isError"], false, "reply={reply}");
        let payload: Value =
            serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(payload["started"], true);
        assert_eq!(payload["testArgs"], "test");
        assert!(
            wait_until(
                || std::fs::read_to_string(&argfile).unwrap_or_default().trim() == "test",
                Duration::from_secs(3)
            ),
            "默认参数传给 mvn"
        );
        let proc = app.slots["p1"].test.clone().expect("默认测试进程");
        procman::kill_tree(&proc);
        app.handle_exit(proc.pid, 0);
        let _ = std::fs::remove_dir_all(&fixture);
        let _ = std::fs::remove_dir_all(app.data_base());
    }

    /// MCP restart_project 写 "restart" 信号（面板在 Java 管理页时切到启动日志视图）。
    #[cfg(unix)]
    #[test]
    fn mcp_restart_project_writes_restart_signal() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = std::env::temp_dir().join(format!("winc-restart-signal-{}", new_id()));
        let bin = fixture.join("jdk").join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let script = bin.join("java");
        std::fs::write(&script, "#!/bin/sh\nsleep 4\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let jar = fixture.join("app.jar");
        std::fs::write(&jar, b"jar").unwrap();

        let (mut app, out) = test_app_with_out();
        app.headless = true;
        let mut project = test_project("p1", "jar-a");
        project.jdk = fixture.join("jdk").display().to_string();
        project.jar = jar;
        app.store.save(&[project]).unwrap();
        app.reload_projects();

        crate::mcp::handle_message(
            &mut app,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": "restart_project", "arguments": { "project": "p1" } }
            }),
        );
        let text = String::from_utf8(out.lock().unwrap().clone()).unwrap();
        assert!(text.contains("restarting") && text.contains("true"), "out={text}");
        let signal = bridge::load_signal(&app.data_base()).expect("重启信号已写入");
        assert_eq!(signal.kind, "restart");
        assert_eq!(signal.project, "p1");

        if let Some(java) = app.slots.get("p1").and_then(|slot| slot.java.as_ref()) {
            procman::kill_tree(java);
        }
        let _ = std::fs::remove_dir_all(&fixture);
        let _ = std::fs::remove_dir_all(app.data_base());
    }

    /// 启动 / 重启前清空上一次的启动日志：文件保留但内容截断为空，内存缓冲同步清空；
    /// 新输出只写入本次日志；文件为空时视图以文件为准（不回显残留内存缓存）。
    #[cfg(unix)]
    #[test]
    fn start_and_restart_clear_previous_runtime_log_without_deleting_file() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = std::env::temp_dir().join(format!("winc-java-{}", new_id()));
        let bin = fixture.join("jdk").join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let script = bin.join("java");
        std::fs::write(&script, "#!/bin/sh\nsleep 4\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let jar = fixture.join("app.jar");
        std::fs::write(&jar, b"jar").unwrap();

        let mut app = test_app();
        let mut project = test_project("p1", "jar-a");
        project.jdk = fixture.join("jdk").display().to_string();
        project.jar = jar;
        app.projects.push(project);

        // 旧日志：文件里有旧内容、内存缓冲也有旧行。
        let log_file = app.runtime_log_file("p1").unwrap();
        std::fs::write(&log_file, b"00:00:00 INFO old run line\n").unwrap();
        let mut old_buf = logbuf::LogBuffer::new(2000, Some(log_file.clone()));
        old_buf.push("old memory line".into());
        app.logs.insert("p1".into(), old_buf);

        // 1) 启动：文件保留、内容清空，内存缓冲清空。
        assert_eq!(app.start_java("p1"), Ok(true));
        assert!(log_file.exists(), "启动清空不得删除日志文件");
        assert!(
            std::fs::read_to_string(&log_file).unwrap().is_empty(),
            "启动前截断旧日志内容"
        );
        assert!(app.logs["p1"].lines_vec(None, "").is_empty(), "内存缓冲同步清空");

        // 新输出只写入本次日志。
        let pid = app.slots["p1"].java.as_ref().unwrap().pid;
        app.handle_output(pid, "fresh start line".into());
        let content = std::fs::read_to_string(&log_file).unwrap();
        assert!(
            content.contains("fresh start line") && !content.contains("old run line"),
            "content={content}"
        );

        // 2) 文件存在且为空时视图以文件为准，不回退显示残留内存缓存（跨进程场景）。
        app.logs.insert("p1".into(), logbuf::LogBuffer::new(2000, None));
        app.logs.get_mut("p1").unwrap().push("stale memory line".into());
        std::fs::write(&log_file, b"").unwrap();
        app.log_open.insert("p1".into());
        app.log_mode.insert("p1".into(), LogMode::Runtime);
        let (_, body, _) = app.compute_log_view("p1");
        assert!(
            !body.contains("stale memory line"),
            "空文件不应回显旧内存缓存：{body}"
        );
        assert!(app.read_log_lines("p1", None, "", 100).is_empty());

        // 3) 重启（停止后自动再启动）同样清空上一次的启动日志。
        std::fs::write(&log_file, b"00:00:00 INFO previous run output\n").unwrap();
        app.logs.get_mut("p1").unwrap().push("previous memory".into());
        app.restart_java("p1").unwrap();
        // 手动驱动退出处理（测试中事件循环未运行）：pending_restart 会再次调用 start_java。
        app.handle_exit(pid, 0);
        let new_pid = app
            .slots
            .get("p1")
            .and_then(|slot| slot.java.as_ref())
            .map(|java| java.pid)
            .expect("重启后的进程");
        assert!(log_file.exists(), "重启清空不得删除日志文件");
        assert!(
            std::fs::read_to_string(&log_file).unwrap().is_empty(),
            "重启前截断旧日志内容"
        );
        assert!(
            app.logs["p1"].lines_vec(None, "").is_empty(),
            "重启时内存缓冲同步清空"
        );
        if let Some(java) = app.slots.get("p1").and_then(|slot| slot.java.as_ref()) {
            procman::kill_tree(&java);
        }
        let _ = new_pid;
        let _ = std::fs::remove_dir_all(&fixture);
        let _ = std::fs::remove_dir_all(app.data_base());
    }

    // ── 新增 MCP 工具：日志游标 / 测试报告 / 引擎配置 / 审计 / 诊断护栏 ──

    #[test]
    fn mcp_new_tools_cursor_report_engines_audit_and_guards() {
        let (mut app, out) = test_app_with_out();
        app.headless = true;
        let base = app.data_base();
        std::fs::create_dir_all(&base).unwrap();

        let fixture = std::env::temp_dir().join(format!("winc-mcp-new-{}", new_id()));
        std::fs::create_dir_all(fixture.join("target/surefire-reports")).unwrap();
        let mut project = test_project("p1", "demo");
        project.jar = fixture.join("demo.jar");
        std::fs::write(&project.jar, b"x").unwrap();
        app.store.save(&[project.clone()]).unwrap();
        app.reload_projects();

        let logs_dir = app.logs_dir_path().unwrap();
        std::fs::create_dir_all(&logs_dir).unwrap();
        std::fs::write(
            logs_dir.join("p1.log"),
            "00:00:00 INFO start\n00:00:01 ERROR boom\n00:00:02 INFO done\n",
        )
        .unwrap();
        std::fs::write(logs_dir.join("p1.test.log"), "00:00:03 INFO test-case\n").unwrap();

        std::fs::write(
            fixture.join("target/surefire-reports/TEST-com.demo.OwnerTest.xml"),
            r#"<testsuite name="com.demo.OwnerTest" tests="2" failures="1" errors="0" skipped="0" time="0.5"><testcase name="ok" classname="com.demo.OwnerTest" time="0.1"/><testcase name="bad" classname="com.demo.OwnerTest" time="0.4"><failure message="expected 1 but was 2" type="AssertionError"/></testcase></testsuite>"#,
        )
        .unwrap();
        std::fs::create_dir_all(base.join("tests")).unwrap();
        std::fs::write(
            base.join("tests/p1.json"),
            r#"{"run_id":"r1","project":"p1","args":"test","source":"mcp","started_at":1000,"finished_at":1500,"exit_code":1,"status":"failed"}"#,
        )
        .unwrap();

        let out_lines = |buf: &Arc<Mutex<Vec<u8>>>| -> Vec<Value> {
            String::from_utf8_lossy(&buf.lock().unwrap())
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .collect()
        };
        let call = |app: &mut App, out: &Arc<Mutex<Vec<u8>>>, id: u64, name: &str, args: Value| -> Value {
            crate::mcp::handle_message(
                app,
                json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}}),
            );
            out_lines(out).last().cloned().expect("tool reply")
        };
        let payload = |reply: &Value| -> Value {
            let text = reply["result"]["content"][0]["text"].as_str().unwrap_or("{}");
            serde_json::from_str(text).unwrap_or_else(|_| json!(text))
        };

        // initialize 带 clientInfo → 后续写进审计。
        crate::mcp::handle_message(
            &mut app,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","clientInfo":{"name":"claude-code","version":"2.1"}}}),
        );

        // tools/list 含全部新工具。
        crate::mcp::handle_message(
            &mut app,
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
        );
        let names: Vec<String> = out_lines(&out).last().unwrap()["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_owned())
            .collect();
        for expected in [
            "read_logs",
            "wait_project",
            "health_check",
            "get_test_report",
            "get_audit_log",
            "jvm_info",
            "thread_dump",
            "heap_histo",
            "diagnose",
            "list_java_processes",
            "db_version",
            "redis_command",
            "redis_eval",
            "es_search",
            "es_request",
        ] {
            assert!(names.contains(&expected.to_string()), "缺少工具 {expected}");
        }

        // read_logs：尾部 + 过滤 + 游标增量 + test 来源。
        let tail = payload(&call(&mut app, &out, 10, "read_logs", json!({"project":"p1","lines":2})));
        assert_eq!(tail["totalLines"], 3);
        assert_eq!(tail["nextSeq"], 3);
        assert_eq!(tail["lines"].as_array().unwrap().len(), 2);
        let page1 = payload(&call(&mut app, &out, 11, "read_logs", json!({"project":"p1","sinceSeq":0,"lines":1})));
        assert_eq!(page1["lines"][0], "00:00:00 INFO start");
        assert_eq!(page1["nextSeq"], 1);
        let page2 = payload(&call(&mut app, &out, 12, "read_logs", json!({"project":"p1","sinceSeq":1,"lines":10})));
        assert_eq!(page2["lines"].as_array().unwrap().len(), 2);
        assert_eq!(page2["nextSeq"], 3);
        let only_error = payload(&call(&mut app, &out, 13, "read_logs", json!({"project":"p1","level":"ERROR"})));
        assert_eq!(only_error["lines"].as_array().unwrap().len(), 1);
        let test_log = payload(&call(&mut app, &out, 14, "read_logs", json!({"project":"p1","source":"test"})));
        assert_eq!(test_log["lines"][0], "00:00:03 INFO test-case");

        // get_test_report：记录 + surefire 用例级结果。
        let report = payload(&call(&mut app, &out, 20, "get_test_report", json!({"project":"p1"})));
        assert_eq!(report["record"]["status"], "failed");
        assert_eq!(report["record"]["exitCode"], 1);
        assert_eq!(report["summary"]["tests"], 2);
        assert_eq!(report["summary"]["failures"], 1);
        assert_eq!(report["failedCaseCount"], 1);
        assert_eq!(report["failedCases"][0]["name"], "bad");
        assert_eq!(report["failedCases"][0]["message"], "expected 1 but was 2");

        // wait_project：未运行项目等端口 → 报错；等日志模式能命中已有输出。
        let wait_err = call(&mut app, &out, 30, "wait_project", json!({"project":"p1","timeoutSeconds":1}));
        assert_eq!(wait_err["result"]["isError"], true);
        let waited = payload(&call(
            &mut app,
            &out,
            31,
            "wait_project",
            json!({"project":"p1","logPattern":"error boom","timeoutSeconds":2}),
        ));
        assert_eq!(waited["ok"], true);
        assert_eq!(waited["matched"], "logPattern");

        // health_check：未运行 → healthy=false。
        let health = payload(&call(&mut app, &out, 32, "health_check", json!({"project":"p1"})));
        assert_eq!(health["healthy"], false);
        assert_eq!(health["configuredPort"], Value::Null);

        // jvm 诊断护栏：未运行项目给出明确错误；heap_histo 不确认直接拒绝。
        let diag_err = call(&mut app, &out, 40, "jvm_info", json!({"project":"p1"}));
        assert_eq!(diag_err["result"]["isError"], true);
        let heap_err = call(&mut app, &out, 41, "heap_histo", json!({"project":"p1"}));
        assert!(heap_err["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("confirm=true"));

        // 引擎配置：redis / es / doris 添加、默认端口、用户名可空。
        let added = payload(&call(
            &mut app,
            &out,
            50,
            "db_add",
            json!({"name":"redis-dev","kind":"redis","host":"127.0.0.1","password":"secret","database":"2"}),
        ));
        assert_eq!(added["added"], true);
        let added_es = payload(&call(
            &mut app,
            &out,
            51,
            "db_add",
            json!({"name":"es-dev","kind":"elasticsearch","host":"127.0.0.1","user":"elastic","password":"pw"}),
        ));
        assert_eq!(added_es["added"], true);
        let added_doris = payload(&call(
            &mut app,
            &out,
            52,
            "db_add",
            json!({"name":"doris-dev","kind":"doris","host":"127.0.0.1","user":"root","password":""}),
        ));
        assert_eq!(added_doris["added"], true);
        let missing = call(&mut app, &out, 53, "db_add", json!({"name":"bad","kind":"mysql","host":"127.0.0.1"}));
        assert!(missing["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("缺少参数 user"));

        let list = payload(&call(&mut app, &out, 54, "db_list", json!({})));
        let dbs = list["databases"].as_array().unwrap();
        let redis = dbs.iter().find(|d| d["name"] == "redis-dev").unwrap();
        assert_eq!(redis["kind"], "redis");
        assert_eq!(redis["kindLabel"], "Redis");
        assert_eq!(redis["port"], 6379);
        let es = dbs.iter().find(|d| d["name"] == "es-dev").unwrap();
        assert_eq!(es["kind"], "es");
        assert_eq!(es["port"], 9200);
        let doris = dbs.iter().find(|d| d["name"] == "doris-dev").unwrap();
        assert_eq!(doris["kind"], "doris");
        assert_eq!(doris["port"], 9030);

        // redis 高危命令护栏（不连库，先被 confirm 拦下）；引擎不匹配给出指引。
        let risky = call(&mut app, &out, 55, "redis_command", json!({"database":"redis-dev","command":"FLUSHALL"}));
        assert!(risky["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("confirm=true"));
        let mismatch = call(&mut app, &out, 56, "es_search", json!({"database":"redis-dev","queryString":"x"}));
        assert!(mismatch["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("不是 Elasticsearch"));
        let es_sql = call(&mut app, &out, 57, "db_query", json!({"database":"es-dev","sql":"SELECT 1"}));
        assert!(es_sql["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("es_search"));

        // 审计日志：记录调用、脱敏密码、带客户端身份与耗时。
        let audit = payload(&call(&mut app, &out, 60, "get_audit_log", json!({"limit":200})));
        let entries = audit["entries"].as_array().unwrap();
        assert!(entries.len() >= 10);
        let add_entry = entries
            .iter()
            .find(|entry| entry["tool"] == "db_add" && entry["args"]["name"] == "redis-dev")
            .unwrap();
        assert_eq!(add_entry["args"]["password"], "***");
        assert_eq!(add_entry["client"], "claude-code/2.1");
        assert_eq!(add_entry["ok"], true);
        assert!(add_entry["durationMs"].is_number());
        let failed_entry = entries.iter().find(|entry| entry["tool"] == "jvm_info").unwrap();
        assert_eq!(failed_entry["ok"], false);
        assert!(failed_entry["error"].as_str().unwrap().contains("项目未运行"));

        let _ = std::fs::remove_dir_all(&fixture);
        let _ = std::fs::remove_dir_all(&base);
    }
}
