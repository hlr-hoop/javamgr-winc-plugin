//! MCP 模式（`javamgr --mcp`）：经 stdio 以 MCP 协议暴露进程管理，供 Agent（如
//! Claude Code）全管控。消息为行分隔的 JSON-RPC（MCP stdio 规约）。
//!
//! 与 Winc 插件进程共享同一份 projects.json 与 runs/ 运行记录：任一侧启动的 java 进程
//! 都会被另一侧重识别（接管显示与停止，stdout 不接管）。

use std::io::{Read, Seek, SeekFrom};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::logbuf::Level;
use crate::App;

/// 本服务器声明的协议版本。
const PROTOCOL_VERSION: &str = "2024-11-05";
/// 服务器信息。
const SERVER_NAME: &str = "javamgr";
/// 与 plugins/javamgr/plugin.json 的版本保持同步。
const SERVER_VERSION: &str = "0.3.0";

/// 工具清单：名称、说明、入参 schema。
fn tools() -> Vec<(&'static str, &'static str, Value)> {
    vec![
    (
        "list_projects",
        "列出全部已注册的 jar 项目与实时状态（运行中含 PID、运行时长、监听端口/配置端口，以及最近一次测试状态）",
        json!({ "type": "object", "properties": {} }),
    ),
    (
        "start_project",
        "启动一个项目（java -jar，幂等：已在运行时返回当前 PID）；面板在 Java 管理页时自动切换到该项目的启动日志视图",
        json!({
            "type": "object",
            "properties": { "project": { "type": "string", "description": "项目 id 或名称（支持唯一前缀）" } },
            "required": ["project"]
        }),
    ),
    (
        "stop_project",
        "停止一个项目（终止整个进程树）",
        json!({
            "type": "object",
            "properties": { "project": { "type": "string" } },
            "required": ["project"]
        }),
    ),
    (
        "restart_project",
        "重启一个项目（先杀树再启动，原子组合）；面板在 Java 管理页时自动切换到该项目的启动日志视图",
        json!({
            "type": "object",
            "properties": { "project": { "type": "string" } },
            "required": ["project"]
        }),
    ),
    (
        "start_all_projects",
        "启动全部项目（已运行的跳过）",
        json!({ "type": "object", "properties": {} }),
    ),
    (
        "stop_all_projects",
        "停止全部运行中的项目",
        json!({ "type": "object", "properties": {} }),
    ),
    (
        "list_jdks",
        "列出扫描到的 JDK（JAVA_HOME 与系统安装目录）",
        json!({ "type": "object", "properties": {} }),
    ),
    (
        "create_project",
        "注册一个 jar 项目",
        json!({
            "type": "object",
            "properties": {
                "jar": { "type": "string", "description": "jar 的绝对路径" },
                "name": { "type": "string", "description": "显示名称，缺省取文件名" },
                "jdk": { "type": "string", "description": "JDK home，缺省跟随默认" },
                "jvmArgs": { "type": "string", "description": "JVM 参数（-Xmx512m -Dfoo=bar），拼在 -jar 之前" },
                "buildArgs": { "type": "string", "description": "mvn 构建参数" },
                "programArgs": { "type": "string", "description": "java -jar 之后的程序参数" }
            },
            "required": ["jar"]
        }),
    ),
    (
        "run_tests",
        "运行项目的单元测试（mvn <测试参数>）。MCP 模式直接使用本工具传入的 testArgs（缺省 test）决定测试配置，不依赖面板手动设置；重复触发且已有测试在跑时复用当前运行（started=false）；面板在 Java 管理页时自动切换到测试日志视图",
        json!({
            "type": "object",
            "properties": {
                "project": { "type": "string" },
                "testArgs": {
                    "type": "string",
                    "description": "本次测试使用的 Maven 参数（如 \"test -Dtest=UserServiceTest\"），缺省 test；也可用 args 字段传入"
                },
                "args": { "type": "string", "description": "同 testArgs：本次测试的 Maven 参数" }
            },
            "required": ["project"]
        }),
    ),
    (
        "update_project",
        "部分更新项目（缺省字段沿用现值），改参数后需重启进程生效",
        json!({
            "type": "object",
            "properties": {
                "project": { "type": "string" },
                "name": { "type": "string" },
                "jdk": { "type": "string" },
                "jvmArgs": { "type": "string" },
                "buildArgs": { "type": "string" },
                "programArgs": { "type": "string" }
            },
            "required": ["project"]
        }),
    ),
    (
        "build_project",
        "编译/构建项目（mvn <构建参数>，输出并入项目日志）。不传 buildArgs/args 时使用项目 build_args（缺省全局构建参数 clean package -DskipTests）；同一项目同时只运行一个 Maven 进程（构建或测试互斥）；面板在 Java 管理页时自动切换到该项目的启动日志视图",
        json!({
            "type": "object",
            "properties": {
                "project": { "type": "string" },
                "buildArgs": { "type": "string", "description": "本次构建的 Maven 参数（如 \"clean package -DskipTests\"），缺省用项目/全局构建配置；也可用 args 字段传入" },
                "args": { "type": "string", "description": "同 buildArgs：本次构建的 Maven 参数" }
            },
            "required": ["project"]
        }),
    ),
    (
        "delete_project",
        "删除项目（运行中须 confirm=true：先停再删）",
        json!({
            "type": "object",
            "properties": {
                "project": { "type": "string" },
                "confirm": { "type": "boolean", "description": "项目在运行时必须为 true" }
            },
            "required": ["project"]
        }),
    ),
    (
        "read_logs",
        "读取项目日志（流式按行扫描、不整文件读入）。source 可选 runtime（默认，<id>.log，含启动/构建/测试输出）或 test（仅测试日志 <id>.test.log）；可按级别与关键字过滤；用 sinceSeq 从指定行号增量拉取（返回 nextSeq / totalLines，避免重复读同一批行）",
        json!({
            "type": "object",
            "properties": {
                "project": { "type": "string" },
                "source": { "type": "string", "enum": ["runtime", "test"], "description": "日志来源：runtime（默认）或 test" },
                "level": { "type": "string", "enum": ["INFO", "WARN", "ERROR"] },
                "keyword": { "type": "string", "description": "忽略大小写的子串匹配" },
                "lines": { "type": "integer", "description": "返回的行数上限，默认 100，最大 1000" },
                "sinceSeq": { "type": "integer", "description": "从第几行（0 起）开始增量读取；不传则返回尾部若干行" }
            },
            "required": ["project"]
        }),
    ),
    (
        "wait_project",
        "等待项目达到某个状态（替代反复轮询 read_logs）：可等日志出现指定子串（logPattern，忽略大小写）、端口可连接（port，缺省按启动参数/实际监听自动判定）、或进程退出（untilExit=true）。最多等待 120 秒，返回是否命中、耗时、当前状态与日志尾部",
        json!({
            "type": "object",
            "properties": {
                "project": { "type": "string" },
                "logPattern": { "type": "string", "description": "日志中出现该子串（忽略大小写）即成功，如 \"Started Application in\"" },
                "port": { "type": "integer", "description": "TCP 可连接即成功；不传且没给 logPattern/untilExit 时按配置端口或实际监听端口等待" },
                "untilExit": { "type": "boolean", "description": "等进程退出（如测试/构建结束）" },
                "timeoutSeconds": { "type": "integer", "description": "最长等待秒数，默认 30，最大 120" }
            },
            "required": ["project"]
        }),
    ),
    (
        "health_check",
        "探测项目是否真的可用：进程是否存活、监听/配置端口是否可连；传 httpPath 时再发一次 HTTP GET 并返回状态码与耗时",
        json!({
            "type": "object",
            "properties": {
                "project": { "type": "string" },
                "httpPath": { "type": "string", "description": "可选，如 /actuator/health；只对自动探测到的端口发请求" },
                "expectStatus": { "type": "integer", "description": "期望的 HTTP 状态码，缺省 2xx/3xx 视为成功" },
                "timeoutMs": { "type": "integer", "description": "HTTP 探测超时毫秒，默认 3000，最大 10000" }
            },
            "required": ["project"]
        }),
    ),
    (
        "get_test_report",
        "取单元测试结果：tests/<id>.json（状态/退出码/耗时）+ 解析 target/surefire-reports/TEST-*.xml，给出用例总数、失败/错误/跳过、失败用例的类名/方法名/断言消息/异常类型",
        json!({ "type": "object", "properties": { "project": { "type": "string" } }, "required": ["project"] }),
    ),
    (
        "get_audit_log",
        "读取 MCP 调用审计日志（<数据目录>/mcp-audit.jsonl）：时间、客户端、工具名、脱敏参数、成败、耗时，可按 tool 过滤",
        json!({
            "type": "object",
            "properties": {
                "limit": { "type": "integer", "description": "返回最近多少条，默认 50，最大 500" },
                "tool": { "type": "string", "description": "只返回该工具的记录" }
            }
        }),
    ),
    (
        "jvm_info",
        "查看运行中 JVM 的概况：Java 版本、VM 参数与生效的最大堆（jcmd VM.flags / VM.version）、堆各代使用率与 GC 次数/累计耗时（jstat -gcutil，不触发 GC、不 STW）；samples>1 时按 intervalMs 连续采样，返回 gcSamples 与 gcDelta（老年代增长百分点、GC 次数/耗时增量）",
        json!({
            "type": "object",
            "properties": {
                "project": { "type": "string" },
                "samples": { "type": "integer", "description": "jstat 采样次数，默认 1，最大 30；>1 时额外返回 gcSamples/gcDelta" },
                "intervalMs": { "type": "integer", "description": "采样间隔毫秒，默认 1000，100-2000；samples×intervalMs 不超过 30000" }
            },
            "required": ["project"]
        }),
    ),
    (
        "thread_dump",
        "抓一次线程转储（jcmd Thread.print -l）：线程总数、按状态统计、死锁检测与死锁链、线程栈（默认只列 BLOCKED 与名称命中 filter 的线程，all=true 给全部）",
        json!({
            "type": "object",
            "properties": {
                "project": { "type": "string" },
                "all": { "type": "boolean", "description": "true 时列出全部线程（默认只列 BLOCKED / 名称命中 filter 的）" },
                "filter": { "type": "string", "description": "线程名子串过滤（忽略大小写）" },
                "maxThreads": { "type": "integer", "description": "最多列出的线程数，默认 40，最大 200" },
                "maxFrames": { "type": "integer", "description": "每个线程最多栈帧数，默认 30，最大 100" },
                "samples": { "type": "integer", "description": "采样次数，默认 1，最大 10；>1 时按 intervalMs 连续采样并返回 recurring（跨采样同栈线程：RUNNABLE → 忙等/自旋/死循环，BLOCKED → 锁竞争）" },
                "intervalMs": { "type": "integer", "description": "采样间隔毫秒，默认 3000，200-5000" }
            },
            "required": ["project"]
        }),
    ),
    (
        "heap_histo",
        "类直方图 Top N（jcmd GC.class_histogram）：按内存占用排序的类名/实例数/字节数。注意：会先触发一次 Full GC（STW），必须传 confirm=true 确认",
        json!({
            "type": "object",
            "properties": {
                "project": { "type": "string" },
                "top": { "type": "integer", "description": "返回前多少个类，默认 20，最大 200" },
                "confirm": { "type": "boolean", "description": "确认接受一次 Full GC 暂停：必须为 true" }
            },
            "required": ["project"]
        }),
    ),
    (
        "diagnose",
        "一键取现场：jvm_info + 线程摘要（含死锁/阻塞线程）+ 最近 30 条 ERROR 日志 + 监听端口。排查卡顿、无响应、启动异常时优先调这一个",
        json!({ "type": "object", "properties": { "project": { "type": "string" } }, "required": ["project"] }),
    ),
    (
        "list_java_processes",
        "列出本机全部 Java 进程（jcmd -l）：PID、主类/jar、是否由 javamgr 管理及其项目名、监听端口；用于定位端口占用和残留进程",
        json!({ "type": "object", "properties": {} }),
    ),
    (
        "jfr",
        "Java Flight Recorder 录制（目标 JVM 内建功能，零注入、不改启动参数）：action=start 开始录制（settings=default 低开销 | profile 事件更全，可选 durationMs 到时自动停止并写文件）；action=dump 录制中导出快照（录制继续）；action=stop 停止并导出；action=status 查看录制状态；action=summary 用 JDK 的 jfr 工具输出事件摘要（JDK 11+）。录制文件固定写到数据目录 jfr/ 下",
        json!({
            "type": "object",
            "properties": {
                "project": { "type": "string" },
                "action": { "type": "string", "enum": ["start", "dump", "stop", "status", "summary"] },
                "settings": { "type": "string", "enum": ["default", "profile"], "description": "start 时有效，默认 default（低开销）" },
                "durationMs": { "type": "integer", "description": "start 时可选：录制时长毫秒（1000-3600000），到时自动停止；缺省持续到 stop" },
                "path": { "type": "string", "description": "summary 时可选：jfr 目录下的文件名，缺省取该项目最新的 .jfr" }
            },
            "required": ["project", "action"]
        }),
    ),
    (
        "db_version",
        "获取任意数据库配置的服务端版本：MySQL/Doris 用 SELECT VERSION()，PostgreSQL 用 version()，Redis 用 INFO server（含 mode/os/role/dbSize），Elasticsearch 用 GET /（含集群名/节点名/Lucene 版本）",
        json!({
            "type": "object",
            "properties": { "database": { "type": "string", "description": "配置 id 或名称（先用 db_list 查看）" } },
            "required": ["database"]
        }),
    ),
    (
        "redis_command",
        "在 Redis 配置上执行一条命令（在目标侧直接执行，经配置的直连 / SSH 隧道 / 代理）。command 传完整命令行（如 \"GET user:1\" / \"HGETALL cfg\"，支持双引号），或 args 传字符串数组；破坏性命令（FLUSHALL/SHUTDOWN/CONFIG SET 等）须 confirm=true",
        json!({
            "type": "object",
            "properties": {
                "database": { "type": "string", "description": "Redis 配置 id 或名称" },
                "command": { "type": "string", "description": "命令行字符串，如 \"GET user:1\" 或 \"SET k v EX 60\"" },
                "args": { "type": "array", "items": { "type": "string" }, "description": "命令与参数数组（与 command 二选一，优先）" },
                "confirm": { "type": "boolean", "description": "破坏性命令必须为 true" }
            },
            "required": ["database"]
        }),
    ),
    (
        "redis_eval",
        "在 Redis 配置上执行 Lua 脚本（EVAL，或传 sha 走 EVALSHA）：keys 与 args 为字符串数组，返回脚本结果（嵌套数组转 JSON）",
        json!({
            "type": "object",
            "properties": {
                "database": { "type": "string", "description": "Redis 配置 id 或名称" },
                "script": { "type": "string", "description": "Lua 脚本正文（EVAL）" },
                "sha": { "type": "string", "description": "已加载脚本的 SHA1（传了就改用 EVALSHA，可不传 script）" },
                "keys": { "type": "array", "items": { "type": "string" }, "description": "KEYS 数组（会在脚本前作为 numkeys 声明）" },
                "args": { "type": "array", "items": { "type": "string" }, "description": "ARGV 数组" }
            },
            "required": ["database"]
        }),
    ),
    (
        "es_search",
        "在 Elasticsearch 配置上做检索（POST /{index}/_search）。可传完整 body，或用 query（JSON 的 query 对象）或 queryString（Lucene 查询串）；支持 size/from 分页；index 留空检索全部索引",
        json!({
            "type": "object",
            "properties": {
                "database": { "type": "string", "description": "ES 配置 id 或名称" },
                "index": { "type": "string", "description": "索引或表达式（如 logs-*、a,b）；缺省用配置里的 index 或全部" },
                "query": { "type": "string", "description": "query 对象的 JSON 字符串，如 {\"term\":{\"level\":\"ERROR\"}}" },
                "queryString": { "type": "string", "description": "Lucene 查询串，如 level:ERROR AND service:pay" },
                "body": { "type": "string", "description": "完整请求体 JSON（优先于 query/queryString）" },
                "size": { "type": "integer", "description": "返回条数，默认 10，最大 200" },
                "from": { "type": "integer", "description": "偏移量，默认 0" }
            },
            "required": ["database"]
        }),
    ),
    (
        "es_request",
        "对 Elasticsearch 发任意 HTTP 请求（GET/POST/PUT/DELETE/HEAD/PATCH）：如 GET /_cat/indices?format=json、GET /{index}/_mapping、GET /{index}/_count、POST /_search/scroll。返回 HTTP 状态与响应体（JSON 自动解析）",
        json!({
            "type": "object",
            "properties": {
                "database": { "type": "string", "description": "ES 配置 id 或名称" },
                "method": { "type": "string", "description": "HTTP 方法，默认 GET" },
                "path": { "type": "string", "description": "以 / 开头的路径（可带查询串）" },
                "body": { "type": "string", "description": "可选请求体（JSON 字符串）" }
            },
            "required": ["database", "path"]
        }),
    ),
    (
        "db_list",
        "列出当前可用的数据库连接配置（id、名称、引擎 kind（mysql/postgres/doris/redis/es）与 kindLabel、主机、端口、用户、库名、hasPassword 与 SSH 隧道/普通代理；不含密码），供后续 db_query / db_test / db_version / redis_command / es_search 选择目标库",
        json!({ "type": "object", "properties": {} }),
    ),
    (
        "db_query",
        "在指定数据库执行任意数据库命令及多语句 SQL 脚本：SQL 引擎（MySQL/PostgreSQL/Doris）支持 DDL/DML/DCL、SHOW、EXPLAIN、CALL 存储过程及分号分隔的多条语句脚本（PostgreSQL 支持 dollar-quoted 函数体脚本；MySQL 自动遍历多结果集）；可用 useDatabase 临时切换到其它库执行（不改保存的配置，也可先用 sql=SHOW DATABASES / SELECT datname FROM pg_database 查看服务器库列表）、useSchema 在 PostgreSQL 下临时 SET search_path；Redis 配置按空格拆分命令行执行单条命令（FLUSHALL/SHUTDOWN/CONFIG SET 等破坏性命令须 confirm=true）；Elasticsearch 配置请改用 es_search / es_request。单条查询返回 columns/rows 与 engine；脚本执行多条语句时额外按序返回 results 数组（每项含 index/columns/rows/affected/truncated）",
        json!({
            "type": "object",
            "properties": {
                "database": { "type": "string", "description": "配置的数据库 id 或名称（先用 db_list 查看）" },
                "sql": { "type": "string", "description": "要执行的 SQL 命令或脚本（也可用 command / script 字段传入）" },
                "command": { "type": "string", "description": "同 sql：数据库命令" },
                "script": { "type": "string", "description": "同 sql：多语句脚本" },
                "useDatabase": { "type": "string", "description": "可选：本次执行临时连接的库名（MySQL/Doris 库名、PostgreSQL dbname），留空用配置默认库；不修改已保存配置" },
                "useSchema": { "type": "string", "description": "可选：PostgreSQL 本次执行前执行 SET search_path 到该 schema；其它引擎忽略" },
                "confirm": { "type": "boolean", "description": "Redis 配置下的破坏性命令（FLUSHALL/SHUTDOWN/CONFIG SET 等）必须为 true" }
            },
            "required": ["database"]
        }),
    ),
    (
        "db_test",
        "测试一个数据库配置的连接是否成功（逐段检查 SSH 隧道 / 普通代理 / 数据库连接），返回 ok、route 与各步骤结果",
        json!({
            "type": "object",
            "properties": {
                "database": { "type": "string", "description": "配置的数据库 id 或名称（先用 db_list 查看）" }
            },
            "required": ["database"]
        }),
    ),
    (
        "db_add",
        "添加一个数据库/中间件连接配置（全局共享，可选 SSH 隧道或普通代理 SOCKS5/HTTP CONNECT）。引擎 kind：mysql（默认）/ postgres / doris（FE 默认 9030）/ redis（默认 6379）/ es（Elasticsearch，默认 9200，仅 http）",
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "显示名称" },
                "host": { "type": "string", "description": "主机（隧道/代理时为代理视角的目标主机）" },
                "port": { "type": "integer", "description": "端口，缺省按引擎：3306 / 5432 / 9030 / 6379 / 9200" },
                "user": { "type": "string", "description": "用户名（mysql/postgres/doris 必填；redis 的 ACL 用户名、es 的 Basic 用户名可留空）" },
                "password": { "type": "string" },
                "database": { "type": "string", "description": "库名（Redis 填数字库号 0-15；ES 可填默认索引）" },
                "kind": { "type": "string", "enum": ["mysql", "postgres", "doris", "redis", "es"], "description": "引擎，缺省 mysql；postgres 接受 pg/pgsql，es 接受 elasticsearch" },
                "jump": { "type": "string", "description": "SSH 跳板机 user@host（提供即启用 SSH 隧道）" },
                "jumpPort": { "type": "integer", "description": "跳板机 SSH 端口，缺省 22" },
                "key": { "type": "string", "description": "SSH 私钥路径（缺省走 agent/默认密钥）" },
                "jumpPassword": { "type": "string", "description": "SSH 跳板机密码（可选；非空且无可用密钥时经 SSH_ASKPASS 做密码认证）" },
                "toHost": { "type": "string", "description": "跳板机视角的目标主机（缺省同 host）" },
                "toPort": { "type": "integer", "description": "跳板机视角的目标端口（缺省同 port）" },
                "proxy": { "type": "string", "description": "普通代理（SOCKS5 / HTTP CONNECT），格式 [socks5|http]://[user[:pass]@]host[:port]，如 socks5://127.0.0.1:1080" }
            },
            "required": ["name", "host"]
        }),
    ),
    (
        "db_remove",
        "删除一个数据库连接配置",
        json!({
            "type": "object",
            "properties": { "database": { "type": "string" } },
            "required": ["database"]
        }),
    ),
    (
        "scan_jars",
        "递归扫描目录下的 jar，返回路径、建议名与是否已注册",
        json!({
            "type": "object",
            "properties": {
                "directory": { "type": "string", "description": "要扫描的目录" }
            },
            "required": ["directory"]
        }),
    )]
}

/// 应答一次调用（工具结果以文本内容返回）。
fn reply_result(app: &mut App, id: &Value, result: Result<Value, String>) {
    let payload = match result {
        Ok(value) => json!({
            "content": [{ "type": "text", "text": serde_json::to_string_pretty(&value).expect("result json") }],
            "isError": false
        }),
        Err(message) => json!({
            "content": [{ "type": "text", "text": message }],
            "isError": true
        }),
    };
    let _ = app.out.send_line(
        &json!({ "jsonrpc": "2.0", "id": id, "result": payload }).to_string().as_bytes(),
    );
}

/// 处理一条 MCP 消息。
pub fn handle_message(app: &mut App, message: Value) {
    let id = message.get("id").cloned().unwrap_or(Value::Null);
    let method = message.get("method").and_then(Value::as_str).unwrap_or_default();
    match method {
        "initialize" => {
            let version = message["params"]["protocolVersion"]
                .as_str()
                .filter(|version| !version.is_empty())
                .unwrap_or(PROTOCOL_VERSION);
            // 记录客户端身份（写进审计日志）：clientInfo.name + version。
            let info = &message["params"]["clientInfo"];
            let name = info["name"].as_str().unwrap_or("").trim();
            let ver = info["version"].as_str().unwrap_or("").trim();
            app.mcp_client = match (name.is_empty(), ver.is_empty()) {
                (false, false) => format!("{name}/{ver}"),
                (false, true) => name.to_owned(),
                _ => "unknown".to_owned(),
            };
            let _ = app.out.send_line(
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": version,
                        "capabilities": { "tools": {} },
                        "serverInfo": { "name": SERVER_NAME, "version": SERVER_VERSION }
                    }
                })
                .to_string()
                .as_bytes(),
            );
        }
        "notifications/initialized" | "notifications/cancelled" | "initialized" => {}
        "tools/list" => {
            let tools: Vec<Value> = tools()
                .into_iter()
                .map(|(name, description, schema)| {
                    json!({ "name": name, "description": description, "inputSchema": schema })
                })
                .collect();
            let _ = app.out.send_line(
                &json!({ "jsonrpc": "2.0", "id": id, "result": { "tools": tools } })
                    .to_string()
                    .as_bytes(),
            );
        }
        "tools/call" => {
            let params = message.get("params").cloned().unwrap_or(json!({}));
            let name = params["name"].as_str().unwrap_or_default().to_owned();
            let arguments = params["arguments"].clone();
            let started = std::time::Instant::now();
            let result = dispatch(app, &name, &arguments);
            let duration_ms = started.elapsed().as_millis() as u64;
            // 审计：每次调用一条 JSONL（参数脱敏），写失败不影响工具返回。
            crate::audit::record(
                &app.data_base(),
                &app.mcp_client,
                &name,
                &arguments,
                &result,
                duration_ms,
            );
            reply_result(app, &id, result);
        }
        "ping" => {
            let _ = app.out.send_line(
                &json!({ "jsonrpc": "2.0", "id": id, "result": {} }).to_string().as_bytes(),
            );
        }
        _ => {
            if id.is_u64() || id.is_string() {
                let _ = app.out.send_line(
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32601, "message": "Method not found" }
                    })
                    .to_string()
                    .as_bytes(),
                );
            }
        }
    }
}

/// 按工具名分发。返回工具结果（`Err` 为带 isError 的失败）。
fn dispatch(app: &mut App, name: &str, args: &Value) -> Result<Value, String> {
    // 另一侧（Winc 面板）可能改过数据文件：每次调用前重读，两侧实时一致。
    app.reload_projects();
    app.reload_databases();
    // 数据文件损坏时不再静默当作空列表：对应工具直接报错（并提示备份位置）。
    let db_tool = matches!(
        name,
        "db_list" | "db_query" | "db_test" | "db_add" | "db_remove"
    );
    if db_tool {
        if let Some(err) = app.dbs_error.clone() {
            return Err(err);
        }
    } else if name != "list_jdks"
        && let Some(err) = app.projects_error.clone()
    {
        return Err(err);
    }
    match name {
        "list_projects" => Ok(list_projects(app)),
        "start_project" => {
            let id = resolve(app, arg_str(args, "project")?)?;
            let started = app.start_java(&id)?;
            signal_ui(app, "start", &id, None);
            let mut status = status_of(app, &id);
            status["started"] = json!(started);
            status["alreadyRunning"] = json!(!started);
            Ok(status)
        }
        "stop_project" => {
            let id = resolve(app, arg_str(args, "project")?)?;
            let (java, testing, building) = app
                .slots
                .get(&id)
                .map(|slot| {
                    (
                        slot.java.is_some(),
                        slot.test.is_some(),
                        slot.build.is_some(),
                    )
                })
                .unwrap_or((false, false, false));
            app.stop_java(&id);
            Ok(json!({
                "project": name_of(app, &id),
                "stopped": true,
                "stoppedJava": java,
                "stoppedTesting": testing,
                "stoppedBuild": building,
                "notRunning": !(java || testing || building)
            }))
        }
        "restart_project" => {
            let id = resolve(app, arg_str(args, "project")?)?;
            app.restart_java(&id)?;
            signal_ui(app, "restart", &id, None);
            Ok(json!({ "project": name_of(app, &id), "restarting": true }))
        }
        "run_tests" => {
            let id = resolve(app, arg_str(args, "project")?)?;
            // MCP 模式：测试配置完全由本次调用传入的参数决定（缺省 `test`），不读手动配置。
            // 显式传入空 / 空白参数字符串时保留原值交给 mcp_run_tests 校验报错，而不是静默退回默认值。
            let requested = if let Some(value) = args.get("testArgs").filter(|v| !v.is_null()) {
                Some(
                    value
                        .as_str()
                        .ok_or("参数 testArgs 必须是字符串")?
                        .to_owned(),
                )
            } else if let Some(value) = args.get("args").filter(|v| !v.is_null()) {
                Some(
                    value
                        .as_str()
                        .ok_or("参数 args 必须是字符串")?
                        .to_owned(),
                )
            } else {
                None
            };
            let outcome = app.mcp_run_tests(&id, requested)?;
            signal_ui(app, "test", &id, outcome.run_id.as_deref());
            Ok(json!({
                "project": name_of(app, &id),
                "id": id,
                "started": outcome.started,
                "alreadyRunning": outcome.already_running,
                "runId": outcome.run_id,
                "testArgs": outcome.args,
                "state": state_of(app, &id),
                "note": if outcome.already_running {
                    "该项目已有单元测试进行中，未重复启动；面板在 Java 管理页时已切换到当前测试的日志视图"
                } else {
                    "测试在后台运行：用 read_logs 轮询输出，list_projects 的 state 为 testing 时表示进行中"
                }
            }))
        }
        "start_all_projects" => {
            let ids: Vec<String> = app.projects.iter().map(|p| p.id.clone()).collect();
            let mut started = 0;
            let mut skipped: Vec<String> = Vec::new();
            let mut failed: Vec<Value> = Vec::new();
            for id in &ids {
                if state_of(app, id) != "stopped" {
                    skipped.push(id.clone());
                    continue;
                }
                match app.start_java(id) {
                    Ok(true) => started += 1,
                    Ok(false) => skipped.push(id.clone()),
                    Err(err) => failed.push(json!({
                        "project": id,
                        "name": name_of(app, id),
                        "error": err
                    })),
                }
            }
            let mut out = json!({ "started": started });
            if !skipped.is_empty() {
                out["skipped"] = json!(skipped);
            }
            if !failed.is_empty() {
                out["failed"] = json!(failed);
            }
            Ok(out)
        }
        "stop_all_projects" => {
            let ids: Vec<String> = app
                .slots
                .iter()
                .filter(|(_, slot)| {
                    slot.java.is_some() || slot.test.is_some() || slot.build.is_some()
                })
                .map(|(id, _)| id.clone())
                .collect();
            for id in &ids {
                app.stop_java(id);
            }
            Ok(json!({ "stopping": ids.len() }))
        }
        "list_jdks" => Ok(json!({
            "jdks": crate::jdk::scan()
                .iter()
                .map(|jdk| json!({ "home": jdk.home.display().to_string(), "version": jdk.version }))
                .collect::<Vec<_>>()
        })),
        "create_project" => {
            let jar = arg_str(args, "jar")?;
            let canonical_path = std::path::PathBuf::from(&jar)
                .canonicalize()
                .map_err(|_| "注册失败（路径不可读或已注册）".to_string())?;
            if !canonical_path.is_file() {
                return Err(format!("注册失败：jar 路径不是文件：{jar}"));
            }
            let name = optional_typed_str(args, "name")?.filter(|s| !s.is_empty());
            let jdk = optional_typed_str(args, "jdk")?;
            let jvm = optional_typed_str(args, "jvmArgs")?;
            let build = optional_typed_str(args, "buildArgs")?;
            let program = optional_typed_str(args, "programArgs")?;
            if let Some(jdk) = jdk.as_deref().filter(|s| !s.is_empty()) {
                validate_jdk(jdk)?;
            }
            let default_name = canonical_path
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_else(|| "未命名".into());
            let final_name = name.clone().unwrap_or(default_name);
            if app
                .projects
                .iter()
                .any(|p| p.name.to_lowercase() == final_name.to_lowercase())
            {
                return Err(format!(
                    "项目名称已存在：{final_name}（请通过 name 指定其它名称）"
                ));
            }
            let canonical_jar = canonical_path.display().to_string();
            if !app.register_jar(&jar) {
                return Err("注册失败（路径不可读或已注册）".into());
            }
            let project = app
                .projects
                .iter_mut()
                .find(|p| p.jar.display().to_string() == canonical_jar)
                .ok_or("注册后找不到项目")?;
            project.name = final_name;
            if let Some(jdk) = jdk {
                project.jdk = jdk;
            }
            if let Some(jvm) = jvm {
                project.jvm_args = jvm;
            }
            if let Some(build) = build {
                project.build_args = build;
            }
            if let Some(program) = program {
                project.program_args = program;
            }
            let saved = project.id.clone();
            app.save_projects();
            Ok(json!({ "id": saved, "registered": true }))
        }
        "update_project" => {
            let id = resolve(app, arg_str(args, "project")?)?;
            update_project_fields(app, &id, args)?;
            let name = name_of(app, &id);
            app.save_projects();
            Ok(json!({
                "id": id,
                "name": name,
                "updated": true,
                "note": "参数变更在下次启动（或重启）进程时生效"
            }))
        }
        "build_project" => {
            let id = resolve(app, arg_str(args, "project")?)?;
            // MCP 模式：构建参数优先取本次传入的 buildArgs / args，缺省用项目/全局构建配置。
            let requested = if let Some(value) = args.get("buildArgs").filter(|v| !v.is_null()) {
                Some(
                    value
                        .as_str()
                        .ok_or("参数 buildArgs 必须是字符串")?
                        .to_owned(),
                )
            } else if let Some(value) = args.get("args").filter(|v| !v.is_null()) {
                Some(
                    value
                        .as_str()
                        .ok_or("参数 args 必须是字符串")?
                        .to_owned(),
                )
            } else {
                None
            };
            let outcome = app.mcp_build_project(&id, requested)?;
            signal_ui(app, "build", &id, None);
            Ok(json!({
                "project": name_of(app, &id),
                "id": id,
                "started": outcome.started,
                "buildArgs": outcome.args,
                "state": state_of(app, &id),
                "note": "构建在后台运行：用 read_logs 轮询输出，list_projects 的 state 为 building 时表示进行中；面板在 Java 管理页时已切换到启动日志视图"
            }))
        }
        "delete_project" => {
            let id = resolve(app, arg_str(args, "project")?)?;
            let confirm = match args.get("confirm") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(value)) => *value,
                Some(_) => return Err("参数 confirm 必须是布尔值".into()),
            };
            let slot = app.slots.get(&id);
            let running = slot.and_then(|s| s.java.as_ref()).is_some();
            let testing = slot.and_then(|s| s.test.as_ref()).is_some();
            let building = slot.and_then(|s| s.build.as_ref()).is_some();
            if (running || testing || building) && !confirm {
                return Err(
                    "项目正在运行或测试/构建进行中：传 confirm=true 先停再删，或先 stop_project"
                        .into(),
                );
            }
            let name = name_of(app, &id);
            app.stop_java(&id);
            app.remove_project_force(&id);
            Ok(json!({
                "deleted": name,
                "was_running": running,
                "was_testing": testing,
                "was_building": building
            }))
        }
        "read_logs" => {
            let id = resolve(app, arg_str(args, "project")?)?;
            let source = match optional_typed_str(args, "source")?.unwrap_or_default().as_str() {
                "" | "runtime" => "runtime",
                "test" => "test",
                other => {
                    return Err(format!(
                        "参数 source 无效：「{other}」（可选 runtime / test）"
                    ));
                }
            };
            let level = match optional_typed_str(args, "level")? {
                None => None,
                Some(text) if text.is_empty() => None,
                Some(text) => Some(match text.as_str() {
                    "INFO" => Level::Info,
                    "WARN" => Level::Warn,
                    "ERROR" => Level::Error,
                    _ => {
                        return Err(format!(
                            "参数 level 无效：「{text}」（可选 INFO / WARN / ERROR）"
                        ));
                    }
                }),
            };
            let keyword = optional_typed_str(args, "keyword")?.unwrap_or_default();
            let lines = match args.get("lines") {
                None | Some(Value::Null) => 100,
                Some(value) => value
                    .as_u64()
                    .ok_or("参数 lines 必须是非负整数")?
                    .min(1000) as usize,
            };
            let since = match args.get("sinceSeq") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    value
                        .as_u64()
                        .ok_or("参数 sinceSeq 必须是非负整数")? as usize,
                ),
            };
            let read = app.read_log_advanced(&id, source, level, &keyword, lines, since);
            let mut out = json!({
                "project": name_of(app, &id),
                "source": read.source,
                "lines": read.lines,
                "totalLines": read.total_lines,
                "nextSeq": read.next_seq,
                "missing": read.missing
            });
            if read.missing {
                out["note"] = json!(if source == "test" {
                    "还没有测试日志（尚未运行过单元测试）"
                } else {
                    "日志文件不存在（项目尚未启动过）"
                });
            }
            Ok(out)
        }
        "db_list" => Ok(json!({
            "databases": app.dbs.iter().map(|d| {
                json!({
                    "id": d.id,
                    "name": d.name,
                    "kind": crate::db::normalize_kind(&d.kind).unwrap_or("mysql"),
                    "kindLabel": d.kind_label(),
                    "host": d.host,
                    "port": d.port,
                    "user": d.user,
                    "hasPassword": !d.password.is_empty(),
                    "database": d.database,
                    "tunnel": d.tunnel.as_ref().map(|t| json!({
                        "jump": t.jump,
                        "port": t.port,
                        "key": t.key,
                        "toHost": t.to_host,
                        "toPort": t.to_port
                    })),
                    "proxy": d.proxy.as_ref().map(|p| json!({
                        "kind": p.kind_name(),
                        "host": p.host,
                        "port": p.port,
                        "user": p.user,
                        "hasPassword": !p.password.is_empty()
                    }))
                })
            }).collect::<Vec<_>>()
        })),
        "db_query" => {
            let query = arg_str(args, "database")?;
            let mut sql = None;
            for key in ["sql", "command", "script"] {
                if let Some(value) = optional_typed_str(args, key)? {
                    if !value.is_empty() {
                        sql = Some(value);
                        break;
                    }
                }
            }
            let sql = sql.ok_or(
                "缺少 SQL 或数据库命令参数：请传 sql（或 command / script），支持多条语句脚本",
            )?;
            let use_db = optional_typed_str(args, "useDatabase")?;
            let use_schema = optional_typed_str(args, "useSchema")?;
            let config = resolve_db(app, &query)?;
            // Redis 配置：db_query 直接当作一条 Redis 命令执行；ES 配置给出工具指引。
            if config.is_redis() {
                let parts = crate::procman::split_args(&sql);
                if parts.is_empty() {
                    return Err("Redis 命令为空".into());
                }
                if let Some(blocked) = redis_needs_confirm(&parts)
                    && !confirm_flag(args)?
                {
                    return Err(format!(
                        "「{blocked}」是破坏性/高危命令：确认执行请传 confirm=true"
                    ));
                }
                return run_redis_command(app, &config, parts);
            }
            if config.is_es() {
                return Err(
                    "Elasticsearch 配置不支持 SQL：请用 es_search（检索）或 es_request（任意路径）工具"
                        .into(),
                );
            }
            let existing = app.tunnels.get(&config.id).map(|(_, port)| *port);
            let (outcome, new_tunnel) = crate::db::query_via_with(
                &config,
                &sql,
                existing,
                use_db.as_deref(),
                use_schema.as_deref(),
            )?;
            if let Some((pid, port)) = new_tunnel.map(|h| (h.pid, h.local_port)) {
                if let Some((old, _)) = app.tunnels.insert(config.id.clone(), (pid, port)) {
                    crate::procman::kill_pid(old);
                }
            }
            let mut out = json!({
                "database": config.name,
                "engine": config.kind_label(),
                "columns": outcome.columns,
                "rows": outcome.rows,
                "affected": outcome.affected,
                "truncated": outcome.truncated,
                "viaTunnel": outcome.via_tunnel,
                "viaProxy": outcome.via_proxy
            });
            if !outcome.results.is_empty() {
                out["statementCount"] = json!(outcome.results.len());
                out["results"] = serde_json::to_value(&outcome.results).unwrap_or(Value::Null);
            }
            if let Some(name) = use_db.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                out["useDatabase"] = json!(name);
            }
            if config.is_postgres()
                && let Some(schema) = use_schema.as_deref().map(str::trim).filter(|s| !s.is_empty())
            {
                out["useSchema"] = json!(schema);
            }
            Ok(out)
        }
        "db_test" => {
            let query = arg_str(args, "database")?;
            let config = resolve_db(app, &query)?;
            let existing = app.tunnels.get(&config.id).map(|(_, port)| *port);
            let (report, tunnel) = crate::db::test_via(&config, existing);
            if let Some((pid, port)) = tunnel.map(|h| (h.pid, h.local_port)) {
                if let Some((old, _)) = app.tunnels.insert(config.id.clone(), (pid, port)) {
                    crate::procman::kill_pid(old);
                }
            }
            Ok(json!({
                "database": config.name,
                "ok": report.ok,
                "route": report.route,
                "routeLabel": report.route_label,
                "elapsedMs": report.elapsed_ms,
                "steps": report.steps
            }))
        }
        "db_add" => {
            let kind_raw = optional_typed_str(args, "kind")?
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "mysql".to_owned());
            let kind = crate::db::normalize_kind(&kind_raw)
                .ok_or_else(|| {
                    format!(
                        "不支持的引擎「{kind_raw}」（可选 mysql / postgres / doris / redis / es）"
                    )
                })?
                .to_owned();
            let port = optional_port_arg(args, "port")?
                .unwrap_or_else(|| crate::db::default_port_for(&kind));
            let password = optional_typed_str(args, "password")?.unwrap_or_default();
            let database = optional_typed_str(args, "database")?.unwrap_or_default();
            let user = optional_typed_str(args, "user")?.unwrap_or_default();
            // MySQL / PostgreSQL / Doris 必须有用户名；Redis（ACL 可空）与 ES（可匿名/Basic）允许留空。
            if user.is_empty() && !matches!(kind.as_str(), "redis" | "es") {
                return Err("缺少参数 user".into());
            }
            let jump = optional_typed_str(args, "jump")?.filter(|s| !s.is_empty());
            let proxy_spec = optional_typed_str(args, "proxy")?.filter(|s| !s.is_empty());
            if jump.is_some() && proxy_spec.is_some() {
                return Err("SSH 隧道（jump）与普通代理（proxy）只能启用一种".into());
            }
            let tunnel = if let Some(jump) = jump {
                let jump_port = optional_port_arg(args, "jumpPort")?.unwrap_or(22);
                let to_port = optional_port_arg(args, "toPort")?.unwrap_or(0);
                let key = optional_typed_str(args, "key")?.unwrap_or_default();
                let tunnel_password = match optional_typed_str(args, "jumpPassword")? {
                    Some(value) => value,
                    None => optional_typed_str(args, "sshPassword")?.unwrap_or_default(),
                };
                let to_host = optional_typed_str(args, "toHost")?.unwrap_or_default();
                Some(crate::db::Tunnel {
                    jump,
                    port: jump_port,
                    key,
                    password: tunnel_password,
                    to_host,
                    to_port,
                })
            } else {
                None
            };
            let proxy = match proxy_spec {
                Some(spec) => Some(crate::db::parse_proxy(&spec)?),
                None => None,
            };
            let config = crate::db::Database {
                id: crate::new_id(),
                name: arg_str(args, "name")?,
                kind,
                host: arg_str(args, "host")?,
                port,
                user,
                password,
                database,
                tunnel,
                proxy,
            };
            let id = config.id.clone();
            let name = config.name.clone();
            app.dbs.push(config);
            let path = app.data_base().join("databases.json");
            crate::db::save(&path, &app.dbs).map_err(|e| format!("保存失败：{e}"))?;
            Ok(json!({ "id": id, "name": name, "added": true }))
        }
        "db_remove" => {
            let query = arg_str(args, "database")?;
            let config = resolve_db(app, &query)?;
            let index = app
                .dbs
                .iter()
                .position(|d| d.id == config.id)
                .ok_or_else(|| format!("没有匹配「{query}」的数据库配置"))?;
            let removed = app.dbs.remove(index);
            let path = app.data_base().join("databases.json");
            crate::db::save(&path, &app.dbs).map_err(|e| format!("保存失败：{e}"))?;
            Ok(json!({ "removed": removed.name }))
        }
        "scan_jars" => {
            let directory = arg_str(args, "directory")?;
            let path = std::path::Path::new(&directory);
            let meta = std::fs::metadata(path)
                .map_err(|_| format!("目录不存在或不可访问：{directory}"))?;
            if !meta.is_dir() {
                return Err(format!("路径不是目录：{directory}"));
            }
            let (jars, truncated) = scan_jars(app, path);
            let count = jars.len();
            Ok(json!({ "jars": jars, "count": count, "truncated": truncated }))
        }
        "get_audit_log" => {
            let limit = optional_uint(args, "limit", 50, 1, 500)?;
            let tool = optional_typed_str(args, "tool")?.filter(|s| !s.is_empty());
            let entries = crate::audit::read_recent(&app.data_base(), limit, tool.as_deref());
            Ok(json!({
                "count": entries.len(),
                "file": crate::audit::audit_path(&app.data_base()).display().to_string(),
                "entries": entries
            }))
        }
        "get_test_report" => {
            let id = resolve(app, arg_str(args, "project")?)?;
            let project = app
                .projects
                .iter()
                .find(|p| p.id == id)
                .cloned()
                .ok_or("项目不存在")?;
            Ok(crate::testreport::build_report(&project, &app.data_base()))
        }
        "wait_project" => {
            let id = resolve(app, arg_str(args, "project")?)?;
            let timeout_secs = optional_uint(args, "timeoutSeconds", 30, 1, 120)?;
            let pattern = optional_typed_str(args, "logPattern")?.filter(|s| !s.is_empty());
            let port = optional_port_arg(args, "port")?;
            let until_exit = flag(args, "untilExit")?.unwrap_or(false);
            let project = app
                .projects
                .iter()
                .find(|p| p.id == id)
                .cloned()
                .ok_or("项目不存在")?;
            wait_project_impl(app, &id, &project, pattern.as_deref(), port, until_exit, timeout_secs)
        }
        "health_check" => {
            let id = resolve(app, arg_str(args, "project")?)?;
            let project = app
                .projects
                .iter()
                .find(|p| p.id == id)
                .cloned()
                .ok_or("项目不存在")?;
            let http_path = optional_typed_str(args, "httpPath")?.filter(|s| !s.is_empty());
            if let Some(path) = &http_path
                && (!path.starts_with('/') || path.chars().any(|c| c.is_whitespace()))
            {
                return Err("httpPath 必须以 / 开头且不能包含空白（如 /actuator/health）".into());
            }
            let expect = optional_port_arg(args, "expectStatus")?;
            let timeout_ms = optional_uint(args, "timeoutMs", 3000, 100, 10_000)? as u64;
            health_check_impl(app, &id, &project, http_path.as_deref(), expect, timeout_ms)
        }
        "jvm_info" => {
            let id = resolve(app, arg_str(args, "project")?)?;
            let samples = optional_uint(args, "samples", 1, 1, 30)?;
            let interval = optional_uint(args, "intervalMs", 1000, 100, 2000)?;
            if samples > 1 && samples * interval > 30_000 {
                return Err("samples × intervalMs 不能超过 30000（总采样时长上限 30 秒）".into());
            }
            crate::jvmdiag::jvm_info(app, &id, samples, interval)
        }
        "thread_dump" => {
            let id = resolve(app, arg_str(args, "project")?)?;
            let all = flag(args, "all")?.unwrap_or(false);
            let filter = optional_typed_str(args, "filter")?.unwrap_or_default();
            let max_threads = optional_uint(args, "maxThreads", 40, 1, 200)?;
            let max_frames = optional_uint(args, "maxFrames", 30, 1, 100)?;
            let samples = optional_uint(args, "samples", 1, 1, 10)?;
            let interval = optional_uint(args, "intervalMs", 3000, 200, 5000)?;
            crate::jvmdiag::thread_dump(app, &id, all, &filter, max_threads, max_frames, samples, interval)
        }
        "jfr" => {
            let id = resolve(app, arg_str(args, "project")?)?;
            let action = arg_str(args, "action")?;
            let settings = optional_typed_str(args, "settings")?.unwrap_or_else(|| "default".to_owned());
            let duration_ms = match args.get("durationMs") {
                None | Some(Value::Null) => None,
                Some(value) => Some(value.as_u64().ok_or("参数 durationMs 必须是非负整数")?),
            };
            let path = optional_typed_str(args, "path")?;
            crate::jvmdiag::jfr(app, &id, &action, &settings, duration_ms, path.as_deref())
        }
        "heap_histo" => {
            let id = resolve(app, arg_str(args, "project")?)?;
            let top = optional_uint(args, "top", 20, 1, 200)?;
            if !confirm_flag(args)? {
                return Err(
                    "heap_histo 会先触发一次 Full GC（STW，可能暂停业务数百毫秒到数秒）：确认执行请传 confirm=true"
                        .into(),
                );
            }
            crate::jvmdiag::heap_histo(app, &id, top)
        }
        "diagnose" => {
            let id = resolve(app, arg_str(args, "project")?)?;
            crate::jvmdiag::diagnose(app, &id)
        }
        "list_java_processes" => crate::jvmdiag::list_java_processes(app),
        "db_version" => {
            let config = resolve_db(app, &arg_str(args, "database")?)?;
            let existing = app.tunnels.get(&config.id).map(|(_, port)| *port);
            if config.is_redis() || config.is_es() {
                let target = crate::db::open_target(&config, existing)?;
                let info = if config.is_redis() {
                    crate::redis::version_info(&config, &target.host, target.port)?
                } else {
                    crate::es::version_info(&config, &target.host, target.port)?
                };
                register_tunnel(app, &config.id, target.tunnel);
                return Ok(json!({
                    "database": config.name,
                    "ok": true,
                    "info": info,
                    "viaTunnel": config.tunnel.is_some(),
                    "viaProxy": config.proxy.is_some()
                }));
            }
            let sql = if config.is_postgres() {
                "SELECT version()"
            } else {
                "SELECT VERSION()"
            };
            let (outcome, tunnel) = crate::db::query_via(&config, sql, existing)?;
            register_tunnel(app, &config.id, tunnel);
            let raw = outcome
                .rows
                .first()
                .and_then(|row| row.first())
                .cloned()
                .unwrap_or_default();
            Ok(json!({
                "database": config.name,
                "ok": true,
                "info": {
                    "engine": crate::db::normalize_kind(&config.kind).unwrap_or("mysql"),
                    "engineLabel": config.kind_label(),
                    "version": raw
                },
                "viaTunnel": config.tunnel.is_some(),
                "viaProxy": config.proxy.is_some()
            }))
        }
        "redis_command" => {
            let config = resolve_db(app, &arg_str(args, "database")?)?;
            if !config.is_redis() {
                return Err(format!(
                    "「{}」不是 Redis 配置（当前引擎：{}）；请用 db_query / es_search 等对应工具",
                    config.name,
                    config.kind_label()
                ));
            }
            let mut parts = string_array(args, "args")?;
            if parts.is_empty()
                && let Some(command) = optional_typed_str(args, "command")?.filter(|s| !s.is_empty())
            {
                parts = crate::procman::split_args(&command);
            }
            if parts.is_empty() {
                return Err("缺少 Redis 命令：传 command（如 \"GET k\"）或 args 数组".into());
            }
            if parts.len() > 1000 {
                return Err("Redis 命令参数过多（上限 1000）".into());
            }
            if let Some(blocked) = redis_needs_confirm(&parts)
                && !confirm_flag(args)?
            {
                return Err(format!(
                    "「{blocked}」是破坏性/高危命令：确认执行请传 confirm=true"
                ));
            }
            run_redis_command(app, &config, parts)
        }
        "redis_eval" => {
            let config = resolve_db(app, &arg_str(args, "database")?)?;
            if !config.is_redis() {
                return Err(format!(
                    "「{}」不是 Redis 配置（当前引擎：{}）",
                    config.name,
                    config.kind_label()
                ));
            }
            let keys = string_array(args, "keys")?;
            let argv = string_array(args, "args")?;
            let sha = optional_typed_str(args, "sha")?.filter(|s| !s.is_empty());
            let script = optional_typed_str(args, "script")?.filter(|s| !s.is_empty());
            let mut parts: Vec<String> = Vec::new();
            match (sha, script) {
                (Some(sha), _) => {
                    parts.push("EVALSHA".into());
                    parts.push(sha);
                }
                (None, Some(script)) => {
                    parts.push("EVAL".into());
                    parts.push(script);
                }
                (None, None) => {
                    return Err("缺少脚本：传 script（Lua 正文）或 sha（已加载脚本的 SHA1）".into());
                }
            }
            parts.push(keys.len().to_string());
            parts.extend(keys);
            parts.extend(argv);
            run_redis_command(app, &config, parts)
        }
        "es_search" => {
            let config = resolve_db(app, &arg_str(args, "database")?)?;
            if !config.is_es() {
                return Err(format!(
                    "「{}」不是 Elasticsearch 配置（当前引擎：{}）",
                    config.name,
                    config.kind_label()
                ));
            }
            let default_index = config.database.trim().to_owned();
            let index_raw = optional_typed_str(args, "index")?
                .filter(|s| !s.is_empty())
                .unwrap_or(default_index);
            let index = crate::es::validate_index(&index_raw)?;
            let body_arg = optional_typed_str(args, "body")?.filter(|s| !s.is_empty());
            let query_arg = optional_typed_str(args, "query")?.filter(|s| !s.is_empty());
            let qs_arg = optional_typed_str(args, "queryString")?.filter(|s| !s.is_empty());
            let size = optional_uint(args, "size", 10, 1, 200)?;
            let from = optional_uint(args, "from", 0, 0, 100_000)?;
            let body = crate::es::build_search_body(
                body_arg.as_deref(),
                query_arg.as_deref(),
                qs_arg.as_deref(),
                size,
                from,
            )?;
            let path = if index.is_empty() {
                "/_search".to_owned()
            } else {
                format!("/{index}/_search")
            };
            run_es_request(app, &config, "POST", &path, Some(&body))
        }
        "es_request" => {
            let config = resolve_db(app, &arg_str(args, "database")?)?;
            if !config.is_es() {
                return Err(format!(
                    "「{}」不是 Elasticsearch 配置（当前引擎：{}）",
                    config.name,
                    config.kind_label()
                ));
            }
            let method_raw = optional_typed_str(args, "method")?
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "GET".to_owned());
            let path_raw = arg_str(args, "path")?;
            let (method, path) = crate::es::validate_request(&method_raw, &path_raw)?;
            let body = optional_typed_str(args, "body")?.filter(|s| !s.is_empty());
            if let Some(body) = &body
                && method != "HEAD"
            {
                serde_json::from_str::<Value>(body)
                    .map_err(|err| format!("body 不是合法 JSON：{err}"))?;
            }
            run_es_request(app, &config, &method, &path, body.as_deref())
        }
        other => Err(format!("未知工具：{other}")),
    }
}

/// 校验并应用项目字段修改（不落盘）：name 空白视为未传；其余文本字段允许传空串清空。
fn update_project_fields(app: &mut App, id: &str, args: &Value) -> Result<(), String> {
    let name = optional_typed_str(args, "name")?.filter(|s| !s.is_empty());
    let jdk = optional_typed_str(args, "jdk")?;
    let jvm = optional_typed_str(args, "jvmArgs")?;
    let build = optional_typed_str(args, "buildArgs")?;
    let program = optional_typed_str(args, "programArgs")?;
    if let Some(jdk) = jdk.as_deref().filter(|s| !s.is_empty()) {
        validate_jdk(jdk)?;
    }
    if let Some(name) = &name
        && app
            .projects
            .iter()
            .any(|p| p.id != id && p.name.to_lowercase() == name.to_lowercase())
    {
        return Err(format!("项目名称已存在：{name}"));
    }
    let project = app
        .projects
        .iter_mut()
        .find(|p| p.id == id)
        .ok_or("项目不存在")?;
    if let Some(name) = name {
        project.name = name;
    }
    if let Some(jdk) = jdk {
        project.jdk = jdk;
    }
    if let Some(jvm) = jvm {
        project.jvm_args = jvm;
    }
    if let Some(build) = build {
        project.build_args = build;
    }
    if let Some(program) = program {
        project.program_args = program;
    }
    Ok(())
}

/// 通知面板进程切换视图（启动 / 重启 / 构建 → 启动日志视图；单元测试 → 测试日志视图）。
/// 面板在其它 Tab（数据库 / 审计）时只刷新数据并提示，不切 Tab、不展开日志。
fn signal_ui(app: &App, kind: &str, project: &str, run_id: Option<&str>) {
    let signal = crate::bridge::UiSignal {
        seq: crate::bridge::next_seq(),
        kind: kind.to_owned(),
        project: project.to_owned(),
        run_id: run_id.map(str::to_owned),
    };
    if let Err(err) = crate::bridge::save_signal(&app.data_base(), &signal) {
        eprintln!("javamgr: write mcp signal failed: {err}");
    }
}

/// 必填字符串参数（去除首尾空白；空白或非字符串统一报缺少参数）。
fn arg_str(args: &Value, key: &str) -> Result<String, String> {
    args[key]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| format!("缺少参数 {key}"))
}

/// 可选字符串参数：未传/null 返回 `None`；字符串返回去首尾空白后的值（允许空串）；
/// 其它 JSON 类型直接报类型错误，不再静默忽略。
fn optional_typed_str(args: &Value, key: &str) -> Result<Option<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.trim().to_owned())),
        Some(_) => Err(format!("参数 {key} 必须是字符串")),
    }
}

/// 可选端口：未传/null 返回 `None`；提供时必须是 1–65535 的整数。
fn optional_port_arg(args: &Value, key: &str) -> Result<Option<u16>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let port = value
                .as_u64()
                .filter(|port| (1..=65535).contains(port))
                .ok_or_else(|| format!("参数 {key} 超出范围（需为 1-65535 的整数）"))?;
            Ok(Some(port as u16))
        }
    }
}

/// 校验 JDK home：非空时必须存在 `bin/java`（Windows 为 `bin/java.exe`）。
fn validate_jdk(jdk: &str) -> Result<(), String> {
    let java = if cfg!(target_os = "windows") {
        "bin/java.exe"
    } else {
        "bin/java"
    };
    if !std::path::Path::new(jdk).join(java).is_file() {
        return Err(format!("jdk 路径无效（找不到 {java}）：{jdk}"));
    }
    Ok(())
}

/// 数据库配置解析：id → 精确名（重名报歧义）→ 忽略大小写 → 唯一前缀。
fn resolve_db(app: &App, query: &str) -> Result<crate::db::Database, String> {
    let query = query.trim();
    if let Some(config) = app.dbs.iter().find(|d| d.id == query) {
        return Ok(config.clone());
    }
    let exact: Vec<_> = app
        .dbs
        .iter()
        .filter(|d| d.name == query)
        .take(10)
        .collect();
    if exact.len() == 1 {
        return Ok(exact[0].clone());
    }
    if exact.len() > 1 {
        return Err(format!("匹配到多个数据库：{}", db_candidates(&exact)));
    }
    let lower = query.to_lowercase();
    let hits: Vec<_> = app
        .dbs
        .iter()
        .filter(|d| d.name.to_lowercase().contains(&lower) || d.id.starts_with(query))
        .take(10)
        .collect();
    match hits.len() {
        1 => Ok(hits[0].clone()),
        0 => Err(format!("没有匹配「{query}」的数据库配置（用 db_list 查看）")),
        _ => Err(format!("匹配到多个数据库：{}", db_candidates(&hits))),
    }
}

fn db_candidates(hits: &[&crate::db::Database]) -> String {
    hits.iter()
        .map(|d| format!("{}（{}）", d.id, d.name))
        .collect::<Vec<_>>()
        .join("、")
}

/// javamgr 的项目解析：id → 精确名（重名报歧义）→ 忽略大小写 → 唯一前缀。
fn resolve(app: &App, query: String) -> Result<String, String> {
    let query = query.trim();
    if let Some(project) = app.projects.iter().find(|p| p.id == query) {
        return Ok(project.id.clone());
    }
    let exact: Vec<_> = app
        .projects
        .iter()
        .filter(|p| p.name == query)
        .take(10)
        .collect();
    if exact.len() == 1 {
        return Ok(exact[0].id.clone());
    }
    if exact.len() > 1 {
        return Err(candidates(&exact));
    }
    let lower = query.to_lowercase();
    let insensitive = app.projects.iter().filter(|p| p.name.to_lowercase() == lower);
    let hits: Vec<_> = collect(insensitive);
    if hits.len() == 1 {
        return Ok(hits[0].id.clone());
    }
    if hits.len() > 1 {
        return Err(candidates(&hits));
    }
    let prefix = app
        .projects
        .iter()
        .filter(|p| p.id.starts_with(query) || p.name.starts_with(query));
    let hits: Vec<_> = collect(prefix);
    match hits.len() {
        1 => Ok(hits[0].id.clone()),
        0 => Err(format!("没有匹配「{query}」的项目")),
        _ => Err(candidates(&hits)),
    }
}

fn collect<'a, I: Iterator<Item = &'a crate::store::Project>>(items: I) -> Vec<&'a crate::store::Project> {
    items.take(10).collect()
}

/// 候选列表文字。
fn candidates(hits: &[&crate::store::Project]) -> String {
    let list = hits
        .iter()
        .map(|p| format!("{}（{}）", p.id, p.name))
        .collect::<Vec<_>>()
        .join("、");
    format!("匹配到多个项目：{list}")
}

/// 项目状态文字。
fn state_of(app: &App, id: &str) -> String {
    let Some(slot) = app.slots.get(id) else {
        return "stopped".into();
    };
    if let Some(java) = &slot.java {
        return if java.killed_at.is_some() {
            "stopping"
        } else if java.confirmed {
            "running"
        } else {
            "starting"
        }
        .into();
    }
    if slot.build.is_some() {
        return "building".into();
    }
    if slot.test.is_some() {
        return "testing".into();
    }
    "stopped".into()
}

/// 单项目状态对象。
fn status_of(app: &App, id: &str) -> Value {
    let slot = app.slots.get(id);
    let java = slot.and_then(|s| s.java.as_ref());
    json!({
        "id": id,
        "name": name_of(app, id),
        "state": state_of(app, id),
        "pid": java.map(|java| java.pid),
        "uptime": java.map(|java| java.uptime()),
        "adopted": java.map(|java| java.adopted).unwrap_or(false)
    })
}

/// 项目名称。
fn name_of(app: &App, id: &str) -> String {
    app.projects
        .iter()
        .find(|p| p.id == id)
        .map(|p| p.name.clone())
        .unwrap_or_default()
}

/// 全部项目的状态列表（含监听/配置端口与最近一次测试状态）。
fn list_projects(app: &App) -> Value {
    let base = app.data_base();
    let items: Vec<Value> = app
        .projects
        .iter()
        .map(|p| {
            let java = app.slots.get(&p.id).and_then(|slot| slot.java.as_ref());
            let configured_port = crate::procman::parse_port_args(&p.jvm_args, &p.program_args);
            let ports: Vec<u16> = java
                .map(|proc| {
                    app.listening
                        .get(&p.id)
                        .filter(|(pid, _)| *pid == proc.pid)
                        .map(|(_, ports)| ports.clone())
                        .filter(|ports| !ports.is_empty())
                        .unwrap_or_else(|| {
                            let detected = crate::procman::listen_ports(proc.pid);
                            if detected.is_empty() {
                                configured_port.into_iter().collect()
                            } else {
                                detected
                            }
                        })
                })
                .unwrap_or_default();
            let test = crate::testreport::load_record(&base, &p.id);
            json!({
                "id": p.id,
                "name": p.name,
                "jar": p.jar.display().to_string(),
                "jdk": p.jdk,
                "jvmArgs": p.jvm_args,
                "buildArgs": p.build_args,
                "programArgs": p.program_args,
                "state": state_of(app, &p.id),
                "pid": java.map(|proc| proc.pid),
                "uptime": java.map(|proc| proc.uptime()),
                "port": ports.first().copied().or(configured_port),
                "ports": ports,
                "configuredPort": configured_port,
                "testStatus": test.as_ref().map(|record| record.status.clone()),
                "testExitCode": test.as_ref().and_then(|record| record.exit_code),
                "lastTestAt": test.as_ref().and_then(|record| record.finished_at)
            })
        })
        .collect();
    json!({ "projects": items })
}

/// 递归收集目录下的 jar（跳过隐藏目录，多收 1 个用于判断是否超过上限 500），
/// 返回（条目列表, 是否被截断）。
fn scan_jars(app: &App, directory: &std::path::Path) -> (Vec<Value>, bool) {
    let mut paths = crate::scan::jars_under(directory, 501);
    let truncated = paths.len() > 500;
    if truncated {
        paths.truncate(500);
    }
    let items = paths
        .into_iter()
        .map(|path| {
            let name = path
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_default();
            json!({
                "path": path.display().to_string(),
                "suggestedName": name,
                "registered": app.projects.iter().any(|p| p.jar == path)
            })
        })
        .collect();
    (items, truncated)
}

/// 可选非负整数参数：缺省用 `default`，超出 [min, max] 报错。
fn optional_uint(args: &Value, key: &str, default: usize, min: usize, max: usize) -> Result<usize, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => {
            let number = value
                .as_u64()
                .ok_or_else(|| format!("参数 {key} 必须是非负整数"))?;
            if number < min as u64 || number > max as u64 {
                return Err(format!("参数 {key} 超出范围（{min}-{max}）"));
            }
            Ok(number as usize)
        }
    }
}

/// 可选布尔参数：未传/null → None；非布尔报错。
fn flag(args: &Value, key: &str) -> Result<Option<bool>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(format!("参数 {key} 必须是布尔值")),
    }
}

/// 危险操作确认标记（`confirm=true`）。
fn confirm_flag(args: &Value) -> Result<bool, String> {
    Ok(flag(args, "confirm")?.unwrap_or(false))
}

/// 可选字符串数组：未传/null → 空；元素必须是字符串。
fn string_array(args: &Value, key: &str) -> Result<Vec<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::String(text) => out.push(text.clone()),
                    other => {
                        return Err(format!("参数 {key} 的元素必须是字符串（收到 {other}）"));
                    }
                }
            }
            Ok(out)
        }
        Some(_) => Err(format!("参数 {key} 必须是字符串数组")),
    }
}

/// 新开的 SSH 隧道登记复用（换掉旧隧道并回收旧进程）。
fn register_tunnel(app: &mut App, db_id: &str, handle: Option<crate::db::TunnelHandle>) {
    if let Some(handle) = handle
        && let Some((old, _)) = app.tunnels.insert(db_id.to_owned(), (handle.pid, handle.local_port))
    {
        crate::procman::kill_pid(old);
    }
}

/// 需要 `confirm=true` 的 Redis 高危命令（返回展示名）；其余返回 `None`。
fn redis_needs_confirm(parts: &[String]) -> Option<String> {
    let cmd = parts.first()?.trim().to_uppercase();
    let sub = parts.get(1).map(|s| s.trim().to_uppercase()).unwrap_or_default();
    let risky = match cmd.as_str() {
        "FLUSHALL" | "FLUSHDB" | "SHUTDOWN" | "DEBUG" | "SLAVEOF" | "REPLICAOF" | "SWAPDB"
        | "MONITOR" | "MIGRATE" | "RESET" => true,
        "CONFIG" => matches!(sub.as_str(), "SET" | "RESETSTAT" | "REWRITE"),
        "SCRIPT" => sub == "FLUSH",
        "CLIENT" => sub == "KILL",
        "ACL" => matches!(sub.as_str(), "SETUSER" | "DELUSER"),
        _ => false,
    };
    risky.then(|| {
        if sub.is_empty() {
            cmd.clone()
        } else {
            format!("{cmd} {sub}")
        }
    })
}

/// 执行一条 Redis 命令（经配置路径），登记隧道并包装返回。
fn run_redis_command(
    app: &mut App,
    config: &crate::db::Database,
    parts: Vec<String>,
) -> Result<Value, String> {
    let existing = app.tunnels.get(&config.id).map(|(_, port)| *port);
    let (reply, tunnel) = crate::redis::run_via(config, &parts, existing)?;
    register_tunnel(app, &config.id, tunnel);
    Ok(json!({
        "database": config.name,
        "engine": "Redis",
        "command": parts.join(" "),
        "reply": reply,
        "viaTunnel": config.tunnel.is_some(),
        "viaProxy": config.proxy.is_some()
    }))
}

/// 发一次 ES 请求，登记隧道并包装返回（状态码 ≥400 也返回响应体，方便看 ES 的错误说明）。
fn run_es_request(
    app: &mut App,
    config: &crate::db::Database,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> Result<Value, String> {
    let existing = app.tunnels.get(&config.id).map(|(_, port)| *port);
    let (response, tunnel) = crate::es::request_via(config, method, path, body, existing)?;
    register_tunnel(app, &config.id, tunnel);
    let parsed: Value = serde_json::from_str(&response.body).unwrap_or_else(|_| {
        let text: String = response.body.chars().take(4000).collect();
        json!(text)
    });
    let mut out = json!({
        "database": config.name,
        "engine": "Elasticsearch",
        "status": response.status,
        "ok": response.status < 400,
        "body": parsed,
        "truncated": response.truncated,
        "viaTunnel": config.tunnel.is_some(),
        "viaProxy": config.proxy.is_some()
    });
    if matches!(response.status, 401 | 403) {
        out["hint"] = json!("认证失败：检查配置的 user / password 或该账号权限");
    }
    Ok(out)
}

/// `health_check` 实现：进程存活 + 端口可连（可选 HTTP GET 探活）。
fn health_check_impl(
    app: &App,
    id: &str,
    project: &crate::store::Project,
    http_path: Option<&str>,
    expect: Option<u16>,
    timeout_ms: u64,
) -> Result<Value, String> {
    let pid = app
        .slots
        .get(id)
        .and_then(|slot| slot.java.as_ref())
        .map(|java| java.pid);
    let alive = pid.map(crate::procman::pid_alive).unwrap_or(false);
    let configured = crate::procman::parse_port_args(&project.jvm_args, &project.program_args);
    let mut ports: Vec<u16> = pid.map(crate::procman::listen_ports).unwrap_or_default();
    if ports.is_empty()
        && let Some(port) = configured
    {
        ports.push(port);
    }
    let mut checks: Vec<Value> = Vec::new();
    let mut any_tcp = false;
    let mut any_http_ok = false;
    for port in &ports {
        let tcp = TcpStream::connect_timeout(&([127, 0, 0, 1], *port).into(), Duration::from_millis(400)).is_ok();
        any_tcp |= tcp;
        let mut item = json!({ "port": port, "tcp": tcp });
        if let Some(path) = http_path.filter(|_| tcp) {
            match crate::es::http_probe(*port, path, Duration::from_millis(timeout_ms)) {
                Ok((status, latency_ms)) => {
                    let ok = match expect {
                        Some(code) => status == code,
                        None => (200..400).contains(&status),
                    };
                    any_http_ok |= ok;
                    item["http"] = json!({ "path": path, "status": status, "ok": ok, "latencyMs": latency_ms });
                }
                Err(err) => {
                    item["http"] = json!({ "path": path, "ok": false, "error": err });
                }
            }
        }
        checks.push(item);
    }
    let healthy = if !alive {
        false
    } else if http_path.is_some() {
        any_http_ok
    } else if ports.is_empty() {
        false
    } else {
        any_tcp
    };
    let note = if ports.is_empty() {
        "未探测到监听端口，也没有配置端口"
    } else if http_path.is_some() {
        "healthy 以 HTTP 探测结果为准"
    } else {
        "healthy 以进程存活且端口可连为准；传 httpPath 可做应用层探活"
    };
    Ok(json!({
        "project": project.name,
        "healthy": healthy,
        "pid": pid,
        "alive": alive,
        "state": state_of(app, id),
        "ports": ports,
        "configuredPort": configured,
        "checks": checks,
        "note": note
    }))
}

/// 日志增量扫描器：起步拍 256 KiB 尾部快照，之后按 offset 只读新增字节；
/// 滑动窗口封顶 512 KiB，内存与日志文件大小无关。
struct LogScan {
    path: Option<PathBuf>,
    offset: u64,
    tail_lower: String,
}

impl LogScan {
    const WINDOW: usize = 512 * 1024;

    fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            offset: 0,
            tail_lower: String::new(),
        }
    }

    fn seed(&mut self) {
        let Some(path) = &self.path else { return };
        let Ok(mut file) = std::fs::File::open(path) else { return };
        let len = file.metadata().map(|meta| meta.len()).unwrap_or(0);
        let start = len.saturating_sub(256 * 1024);
        if start > 0 {
            let _ = file.seek(SeekFrom::Start(start));
        }
        self.offset = len;
        let mut bytes = Vec::new();
        if file.read_to_end(&mut bytes).is_ok() {
            let text = String::from_utf8_lossy(&bytes).to_lowercase();
            self.push(&text);
        }
    }

    fn refresh(&mut self) {
        let Some(path) = &self.path else { return };
        let Ok(mut file) = std::fs::File::open(path) else { return };
        let len = file.metadata().map(|meta| meta.len()).unwrap_or(0);
        if len < self.offset {
            self.offset = 0;
            self.tail_lower.clear();
        }
        if len == self.offset {
            return;
        }
        let _ = file.seek(SeekFrom::Start(self.offset));
        let mut bytes = Vec::new();
        if file.read_to_end(&mut bytes).is_err() {
            return;
        }
        self.offset += bytes.len() as u64;
        let text = String::from_utf8_lossy(&bytes).to_lowercase();
        self.push(&text);
    }

    fn push(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.tail_lower.push_str(text);
        if self.tail_lower.len() > Self::WINDOW {
            let mut cut = self.tail_lower.len() - Self::WINDOW;
            while !self.tail_lower.is_char_boundary(cut) {
                cut += 1;
            }
            self.tail_lower.drain(..cut);
        }
    }

    fn contains(&self, needle_lower: &str) -> bool {
        !needle_lower.is_empty() && self.tail_lower.contains(needle_lower)
    }
}

/// `wait_project` 实现：阻塞轮询（200ms 一次），直接看日志文件 / 端口 / 进程存活，
/// 不依赖事件循环处理事件（等待期间 `Exited` 等事件会在之后补处理）。
#[allow(clippy::too_many_arguments)]
fn wait_project_impl(
    app: &mut App,
    id: &str,
    project: &crate::store::Project,
    pattern: Option<&str>,
    port: Option<u16>,
    until_exit: bool,
    timeout_secs: usize,
) -> Result<Value, String> {
    let started = Instant::now();
    let deadline = started + Duration::from_secs(timeout_secs as u64);
    let configured = crate::procman::parse_port_args(&project.jvm_args, &project.program_args);
    let any_condition = pattern.is_some() || port.is_some() || until_exit;
    let explicit_port = port.or(if any_condition { None } else { configured });
    let auto_port_mode = !any_condition && explicit_port.is_none();
    let watch_pid = |app: &App| -> Option<u32> {
        let slot = app.slots.get(id)?;
        if until_exit {
            // 构建 / 测试进程优先：项目 java 同时在跑时，untilExit 等的是构建或测试结束。
            slot.build
                .as_ref()
                .map(|build| build.pid)
                .or_else(|| slot.test.as_ref().map(|test| test.pid))
                .or_else(|| slot.java.as_ref().map(|java| java.pid))
        } else {
            slot.java.as_ref().map(|java| java.pid)
        }
    };
    if watch_pid(app).is_none() && !until_exit && pattern.is_none() {
        return Err("项目未运行：先 start_project（或用 logPattern 检查历史日志）".into());
    }
    let log_file = app.logs_dir_path().map(|dir| dir.join(format!("{id}.log")));
    let needle = pattern.map(|text| text.to_lowercase());
    let mut scan = LogScan::new(log_file);
    scan.seed();

    let port_open = |p: u16| -> bool {
        TcpStream::connect_timeout(&([127, 0, 0, 1], p).into(), Duration::from_millis(250)).is_ok()
    };

    let mut matched: Option<&'static str> = None;
    let mut last_ports: Vec<u16> = Vec::new();
    let mut last_alive: Option<bool> = watch_pid(app).map(crate::procman::pid_alive);
    let mut timed_out = false;
    loop {
        // 同步阻塞期间主循环无法处理事件：先把积压的子进程输出 / 退出事件泵掉，
        // 保证日志落盘与槽位状态是新的，再读日志 / 判断进程存活。
        app.pump_events();
        scan.refresh();
        let pid = watch_pid(app);
        let alive = pid.map(crate::procman::pid_alive);
        last_alive = alive;
        if let Some(p) = pid {
            let ports = crate::procman::listen_ports(p);
            if !ports.is_empty() {
                last_ports = ports;
            }
        }
        if let Some(needle) = &needle
            && scan.contains(needle)
        {
            matched = Some("logPattern");
            break;
        }
        if until_exit {
            if alive == Some(false) || pid.is_none() {
                matched = Some("exit");
                break;
            }
        } else if let Some(p) = explicit_port {
            if port_open(p) {
                matched = Some("port");
                break;
            }
            if alive == Some(false) {
                matched = Some("exited");
                break;
            }
        } else if auto_port_mode {
            let detected: Vec<u16> = if last_ports.is_empty() {
                configured.into_iter().collect()
            } else {
                last_ports.clone()
            };
            if detected.iter().any(|p| port_open(*p)) {
                matched = Some("port");
                break;
            }
            if alive == Some(false) {
                matched = Some("exited");
                break;
            }
        } else if alive == Some(false) {
            matched = Some("exited");
            break;
        }
        if Instant::now() >= deadline {
            timed_out = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let ok = matches!(matched, Some("logPattern") | Some("port") | Some("exit"));
    let tail = app
        .read_log_advanced(id, "runtime", None, "", 15, None)
        .lines;
    let note = if ok {
        ""
    } else if matched == Some("exited") {
        "进程已退出但等待条件未命中：看 tail 最后几行"
    } else if timed_out {
        "等待超时：条件未命中，可看 tail 或 diagnose"
    } else {
        ""
    };
    Ok(json!({
        "project": project.name,
        "ok": ok,
        "matched": matched,
        "timedOut": timed_out,
        "elapsedMs": started.elapsed().as_millis() as u64,
        "state": state_of(app, id),
        "pid": watch_pid(app),
        "alive": last_alive,
        "ports": last_ports,
        "configuredPort": configured,
        "tail": tail,
        "note": note
    }))
}
