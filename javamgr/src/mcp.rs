//! MCP 模式（`javamgr --mcp`）：经 stdio 以 MCP 协议暴露进程管理，供 Agent（如
//! Claude Code）全管控。消息为行分隔的 JSON-RPC（MCP stdio 规约）。
//!
//! 与 Winc 插件进程共享同一份 projects.json 与 runs/ 运行记录：任一侧启动的 java 进程
//! 都会被另一侧重识别（接管显示与停止，stdout 不接管）。

use serde_json::{Value, json};

use crate::logbuf::Level;
use crate::App;

/// 本服务器声明的协议版本。
const PROTOCOL_VERSION: &str = "2024-11-05";
/// 服务器信息。
const SERVER_NAME: &str = "javamgr";
/// 与 plugin/plugin.json 的版本保持同步。
const SERVER_VERSION: &str = "0.2.0";

/// 工具清单：名称、说明、入参 schema。
fn tools() -> Vec<(&'static str, &'static str, Value)> {
    vec![
    (
        "list_projects",
        "列出全部已注册的 jar 项目与实时状态（运行中含 PID 与运行时长）",
        json!({ "type": "object", "properties": {} }),
    ),
    (
        "start_project",
        "启动一个项目（java -jar，幂等：已在运行时返回当前 PID）",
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
        "重启一个项目（先杀树再启动，原子组合）",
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
        "运行项目的单元测试（mvn <测试参数>）。MCP 模式直接使用本工具传入的 testArgs（缺省 test）决定测试配置，不依赖面板手动设置；重复触发且已有测试在跑时复用当前运行（started=false）",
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
        "编译/构建项目（mvn <构建参数>，输出并入项目日志）。不传 buildArgs/args 时使用项目 build_args（缺省全局构建参数 clean package -DskipTests）；同一项目同时只运行一个 Maven 进程（构建或测试互斥）；成功后面板自动切换到该项目的启动日志视图",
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
        "读取项目日志（持久化文件尾部，可按级别与关键字过滤）",
        json!({
            "type": "object",
            "properties": {
                "project": { "type": "string" },
                "level": { "type": "string", "enum": ["INFO", "WARN", "ERROR"] },
                "keyword": { "type": "string" },
                "lines": { "type": "integer", "description": "返回的行数上限，默认 100，最大 1000" }
            },
            "required": ["project"]
        }),
    ),
    (
        "db_list",
        "列出当前可用的数据库连接配置（id、名称、引擎 mysql/postgres、主机、端口、用户、库名与 SSH 隧道/普通代理；不含密码），供后续 db_query / db_test 选择目标库",
        json!({ "type": "object", "properties": {} }),
    ),
    (
        "db_query",
        "在指定数据库执行任意数据库命令及多语句 SQL 脚本：支持 DDL/DML/DCL、SHOW、EXPLAIN、CALL 存储过程及分号分隔的多条语句脚本（PostgreSQL 支持 dollar-quoted 函数体脚本；MySQL 自动遍历多结果集）。单条查询返回 columns/rows；脚本执行多条语句时额外按序返回 results 数组（每项含 index/columns/rows/affected/truncated）",
        json!({
            "type": "object",
            "properties": {
                "database": { "type": "string", "description": "配置的数据库 id 或名称（先用 db_list 查看）" },
                "sql": { "type": "string", "description": "要执行的 SQL 命令或脚本（也可用 command / script 字段传入）" },
                "command": { "type": "string", "description": "同 sql：数据库命令" },
                "script": { "type": "string", "description": "同 sql：多语句脚本" }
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
        "添加一个数据库连接配置（全局共享，可选 SSH 隧道或普通代理 SOCKS5/HTTP CONNECT）",
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "显示名称" },
                "host": { "type": "string", "description": "数据库主机（隧道/代理时为代理视角的目标主机）" },
                "port": { "type": "integer", "description": "端口，缺省 3306" },
                "user": { "type": "string" },
                "password": { "type": "string" },
                "database": { "type": "string", "description": "库名" },
                "kind": { "type": "string", "enum": ["mysql", "postgres"], "description": "数据库引擎，缺省 mysql" },
                "jump": { "type": "string", "description": "SSH 跳板机 user@host（提供即启用 SSH 隧道）" },
                "jumpPort": { "type": "integer", "description": "跳板机 SSH 端口，缺省 22" },
                "key": { "type": "string", "description": "SSH 私钥路径（缺省走 agent/默认密钥）" },
                "jumpPassword": { "type": "string", "description": "SSH 跳板机密码（可选；非空且无可用密钥时经 SSH_ASKPASS 做密码认证）" },
                "toHost": { "type": "string", "description": "跳板机视角的目标主机（缺省同 host）" },
                "toPort": { "type": "integer", "description": "跳板机视角的目标端口（缺省同 port）" },
                "proxy": { "type": "string", "description": "普通代理（SOCKS5 / HTTP CONNECT），格式 [socks5|http]://[user[:pass]@]host[:port]，如 socks5://127.0.0.1:1080" }
            },
            "required": ["name", "host", "user"]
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
            let result = dispatch(app, &name, &arguments);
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
                    "该项目已有单元测试进行中，未重复启动；已保持/切换到当前测试的日志视图"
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
                "note": "构建在后台运行：用 read_logs 轮询输出，list_projects 的 state 为 building 时表示进行中；面板已切换到启动日志视图"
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
            Ok(json!({
                "project": name_of(app, &id),
                "lines": app.read_log_lines(&id, level, &keyword, lines)
            }))
        }
        "db_list" => Ok(json!({
            "databases": app.dbs.iter().map(|d| {
                json!({
                    "id": d.id,
                    "name": d.name,
                    "kind": if d.is_postgres() { "postgres" } else { "mysql" },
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
            let config = resolve_db(app, &query)?;
            let existing = app.tunnels.get(&config.id).map(|(_, port)| *port);
            let (outcome, new_tunnel) = crate::db::query_via(&config, &sql, existing)?;
            if let Some((pid, port)) = new_tunnel.map(|h| (h.pid, h.local_port)) {
                if let Some((old, _)) = app.tunnels.insert(config.id.clone(), (pid, port)) {
                    crate::procman::kill_pid(old);
                }
            }
            let mut out = json!({
                "database": config.name,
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
            let kind = match optional_typed_str(args, "kind")?.filter(|s| !s.is_empty()) {
                None => "mysql".to_owned(),
                Some(kind) => match kind.trim().to_lowercase().as_str() {
                    "mysql" => "mysql".to_owned(),
                    "postgres" | "pgsql" | "pg" => "postgres".to_owned(),
                    other => {
                        return Err(format!(
                            "不支持的引擎「{other}」（可选 mysql / postgres）"
                        ));
                    }
                },
            };
            let port = optional_port_arg(args, "port")?
                .unwrap_or_else(|| crate::db::default_port_for(&kind));
            let password = optional_typed_str(args, "password")?.unwrap_or_default();
            let database = optional_typed_str(args, "database")?.unwrap_or_default();
            let jump = optional_typed_str(args, "jump")?.filter(|s| !s.is_empty());
            let proxy_spec = optional_typed_str(args, "proxy")?.filter(|s| !s.is_empty());
            if let Some(jump) = jump {
                if proxy_spec.is_some() {
                    return Err("SSH 隧道（jump）与普通代理（proxy）只能启用一种".into());
                }
                let jump_port = optional_port_arg(args, "jumpPort")?.unwrap_or(22);
                let to_port = optional_port_arg(args, "toPort")?.unwrap_or(0);
                let key = optional_typed_str(args, "key")?.unwrap_or_default();
                let tunnel_password = match optional_typed_str(args, "jumpPassword")? {
                    Some(value) => value,
                    None => optional_typed_str(args, "sshPassword")?.unwrap_or_default(),
                };
                let to_host = optional_typed_str(args, "toHost")?.unwrap_or_default();
                let config = crate::db::Database {
                    id: crate::new_id(),
                    name: arg_str(args, "name")?,
                    kind,
                    host: arg_str(args, "host")?,
                    port,
                    user: arg_str(args, "user")?,
                    password,
                    database,
                    tunnel: Some(crate::db::Tunnel {
                        jump,
                        port: jump_port,
                        key,
                        password: tunnel_password,
                        to_host,
                        to_port,
                    }),
                    proxy: None,
                };
                let id = config.id.clone();
                let name = config.name.clone();
                app.dbs.push(config);
                let path = app.data_base().join("databases.json");
                crate::db::save(&path, &app.dbs).map_err(|e| format!("保存失败：{e}"))?;
                return Ok(json!({ "id": id, "name": name, "added": true }));
            }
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
                user: arg_str(args, "user")?,
                password,
                database,
                tunnel: None,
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

/// 通知面板进程切换视图（启动 → 启动日志视图；构建 → 启动日志视图；单元测试 → 测试日志视图）。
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

/// 全部项目的状态列表。
fn list_projects(app: &App) -> Value {
    let items: Vec<Value> = app
        .projects
        .iter()
        .map(|p| {
            json!({
                "id": p.id,
                "name": p.name,
                "jar": p.jar.display().to_string(),
                "jdk": p.jdk,
                "jvmArgs": p.jvm_args,
                "buildArgs": p.build_args,
                "programArgs": p.program_args,
                "state": state_of(app, &p.id),
                "pid": app.slots.get(&p.id).and_then(|s| s.java.as_ref()).map(|j| j.pid),
                "uptime": app.slots.get(&p.id).and_then(|s| s.java.as_ref()).map(|j| j.uptime())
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
