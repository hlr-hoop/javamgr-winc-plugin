# javamgr MCP 工具稳定性测试报告

> **0.3.0 增补（2027-01-01，Linux x86_64 回归）**
>
> - 工具数 19 → 33（新增 14 个：`wait_project` / `health_check` / `get_test_report` / `get_audit_log` /
>   `jvm_info` / `thread_dump` / `heap_histo` / `diagnose` / `list_java_processes` / `db_version` /
>   `redis_command` / `redis_eval` / `es_search` / `es_request`）；`initialize` 的 `serverInfo.version`
>   同步为 `0.3.0`（`plugin.json` 同版本）。下方 0.2.0 明细保留为历史基线。
> - 0.3.0 回归结果：`scripts/mcp_stability.py` 20 个套件 **259 场景全部 PASS**（release 二进制
>   `javamgr/target/release/winc-javamgr`）；`cargo test` **100 passed**；`scripts/mcp_tools_e2e.py` **118/118 PASS**（33 个工具逐项真实调用）；另由端到端脚本验证
>   Redis / Elasticsearch（本地假 RESP2 / HTTP 服务端：AUTH+SELECT、Basic 认证、检索请求体、
>   服务端错误透出、非法参数拒绝）与审计日志（条数、按工具过滤、密码替换为 `***`、客户端标识）
>   全部通过。
> - 面板（A 方案，不改 MCP 协议）：工具栏「日志设置」折叠卡片（「保存日志文件到磁盘」开关写入 `config.json` 的 `persistLogs`，关闭后不落盘、打开日志置灰；日志目录输入与保存/恢复按钮同卡片内）；新增第三个 Tab「MCP 审计」（表格展示最近 100 条调用记录，带刷新 / 打开审计文件）。`cargo test` 已覆盖（100 passed）。
> - 全工具端到端复测：首次跑 `scripts/mcp_tools_e2e.py` 为 107/116，暴露出两个真实缺陷并已修复——① MCP 同步阻塞工具（`wait_project` 最长 120 秒）执行期间事件循环不处理 `Output` / `Exited`，导致日志不落盘、`wait_project(logPattern)` 超时、构建/测试状态不推进（修复：`App::pump_events` 在等待轮询中泵事件，消息延后按序处理）；② `wait_project(untilExit)` 在项目 java 存活时先等 java 而非构建/测试结束（修复：优先级改为 build → test → java）。修复后复测 **118/118 PASS**（含 118 项断言覆盖全部 33 工具）。
> - 脚本更新：①「不支持的引擎」期望文案改为 `（可选 mysql / postgres / doris / redis / es）`；
>   ② `tools/list` 期望清单扩到 33 个；③ Linux 上为子进程补齐 `XDG_DATA_HOME` 指向夹具目录
>   （原夹具按 macOS `Library/Application Support` 写入，Linux 上 `db_list` / `db_add` /
>   `db_query` / `db_test` / `db_remove` 的夹具数据读不到，导致误报 FAIL）。

- 测试时间：2026-12-31 18:2x 初测 / 18:4x 修复后复测 / 19:0x 新增 build_project（本机 macOS，x86_64 运行环境）
- 被测二进制：`plugin/bin/macos/javamgr`，sha256 `cc56532201a11a43da44e2d5fc983467e3b56a0f26bfbba734038069fc66425c`（与安装目录副本一致）
- 测试脚本：`scripts/mcp_stability.py`（每个套件使用独立 HOME 与数据目录，经 stdin/stdout 行分隔 JSON-RPC 直连 `javamgr --mcp`）
- 覆盖方式：正常调用 / 参数组合 / 空值与缺失 / 非法类型与非法值 / 边界值 / 重复调用与幂等 / 错误后恢复 / 外部改文件热重载 / 进程存活与清理
- 基线：初测 237 场景 206 PASS / 31 FAIL；随后按确认修复 P0–P18，复测 **237/237 全部 PASS**；新增 `build_project` 工具后 19 个工具 + 协议层共 259 场景全部 PASS（cargo test 72 passed、smoke/mcp_smoke 全部通过）。以下逐条明细为最新复测结果。

## 一、总体结果

**协议层 + 19 个工具，共 259 个测试场景：259 PASS，0 FAIL，通过率 100.0%。**

| 套件 / 工具 | 复测 PASS/总数 | FAIL | 初测问题（均已修复） |
|---|---|---|---|
| protocol | 17/17 | 0 | —（仅 serverInfo.version 不同步，观察项） |
| list_projects | 6/6 | 0 | P0 文件损坏静默空列表 |
| create_project | 12/12 | 0 | P11 目录可注册；P9 可选参数类型错误被忽略 |
| update_project | 13/13 | 0 | P7 重名取首个；P8 空串无法清空；P9 类型错误被忽略 |
| build_project | 22/22 | 0 | —（新增工具，22/22 PASS） |
| start_project | 17/17 | 0 | P7 重名；P15 不 trim |
| stop_project | 10/10 | 0 | P3 测试中 mvn 仍运行 |
| restart_project | 9/9 | 0 | P1 spawn 失败假成功 |
| start_all_projects | 6/6 | 0 | P12 失败项不可见 |
| stop_all_projects | 5/5 | 0 | — |
| list_jdks | 3/3 | 0 | — |
| run_tests | 21/21 | 0 | P13 测试中绕过参数校验 |
| read_logs | 24/24 | 0 | P10 level 非法静默不过滤、lines 非法回退默认 |
| delete_project | 10/10 | 0 | P2 测试中删除遗留孤儿 mvn；P16 confirm 字符串报错不准确 |
| db_list | 6/6 | 0 | P0 文件损坏静默空列表 |
| db_add | 29/29 | 0 | P4 端口越界回绕/0/非法类型静默接受 |
| db_remove | 11/11 | 0 | P6 解析规则不一致；P5 重名取首个 |
| db_test | 12/12 | 0 | P5 重名取首个 |
| db_query | 16/16 | 0 | P5 重名取首个 |
| scan_jars | 10/10 | 0 | P14 路径不存在静默空、>500 静默截断 |

> `protocol` 套件覆盖：initialize 版本回显/缺省 params、tools/list（18 工具、schema 合法）、ping、未知方法 -32601、通知无应答、非法 JSON 行容错、未知工具、arguments 缺省/数组/字符串、无参工具省略 arguments、流水线按 id 应答、多次错误后存活、stdin 关闭干净退出（0.00s）。

## 二、完整工具清单（tools/list 实际返回 18 个）

| # | 工具 | 说明 | 参数（* 必填） |
|---|---|---|---|
| 1 | `list_projects` | 列出全部已注册的 jar 项目与实时状态（运行中含 PID 与运行时长） | 无（任意多余字段忽略） |
| 2 | `start_project` | 启动一个项目（java -jar，幂等：已在运行时返回当前 PID） | project* |
| 3 | `stop_project` | 停止一个项目（终止整个 java 进程树） | project* |
| 4 | `restart_project` | 重启一个项目（先杀树再启动） | project* |
| 5 | `start_all_projects` | 启动全部项目（已运行的跳过） | 无 |
| 6 | `stop_all_projects` | 停止全部运行中的项目 | 无 |
| 7 | `list_jdks` | 列出扫描到的 JDK（JAVA_HOME 与系统安装目录） | 无 |
| 8 | `create_project` | 注册一个 jar 项目 | jar*；name, jdk, jvmArgs, programArgs, buildArgs 可选 |
| 9 | `build_project` | 编译/构建项目（mvn <构建参数>，输出并入项目日志；面板自动切到启动日志视图） | project*；buildArgs / args 可选（缺省项目/全局构建参数） |
| 10 | `run_tests` | 运行项目的单元测试（mvn <测试参数>），MCP 模式直接使用传入的 testArgs | project*；testArgs, args 可选（testArgs 优先） |
| 11 | `update_project` | 部分更新项目，缺省字段沿用现值 | project*；name, jdk, jvmArgs, programArgs, buildArgs 可选 |
| 12 | `delete_project` | 删除项目（运行中须 confirm=true：先停再删） | project*；confirm 可选布尔 |
| 13 | `read_logs` | 读取项目日志文件尾部，可按级别与关键字过滤 | project*；level(INFO/WARN/ERROR), keyword, lines(默认100,上限1000) 可选 |
| 14 | `db_list` | 列出数据库连接配置（不含密码） | 无 |
| 15 | `db_query` | 在指定数据库执行 SQL/脚本（多语句、多结果集） | database*；sql / command / script 至少一个 |
| 16 | `db_test` | 测试数据库配置连通性（逐段检查隧道/代理/数据库） | database* |
| 17 | `db_add` | 添加数据库连接配置（可选 SSH 隧道或普通代理） | name*, host*, user*；kind(默认mysql), port, database, password, jump, jumpPort, key, jumpPassword, toHost, toPort, proxy 可选 |
| 18 | `db_remove` | 删除一个数据库连接配置 | database* |
| 19 | `scan_jars` | 递归扫描目录下的 jar（上限 500），返回路径/建议名/是否已注册 | directory* |

## 三、逐工具结构化测试记录

### 协议层（JSON-RPC / 生命周期） —— 17/17 PASS

| # | 测试场景 | 输入参数 | 预期结果 | 实际结果 | 状态 | 异常/备注 |
|---|---|---|---|---|---|---|
| 1 | initialize 回显协议版本 | `protocolVersion=2025-03-26` | result.protocolVersion=2025-03-26, capabilities.tools 存在, serverInfo.name=javamgr | {"capabilities": {"tools": {}}, "protocolVersion": "2025-03-26", "serverInfo": {"name": "javamgr", "version": "0.2.0"}} | PASS | serverInfo.version=0.2.0（已同步 plugin.json 0.2.0） |
| 2 | initialize 缺省 params | `无 params` | 回退默认协议版本 2024-11-05，不崩溃 | {"capabilities": {"tools": {}}, "protocolVersion": "2024-11-05", "serverInfo": {"name": "javamgr", "version": "0.2.0"}} | PASS | — |
| 3 | tools/list 工具清单与 schema | `tools/list` | 19 个工具与预期名称完全一致，每个含 description/inputSchema(type=object)/required 均在 properties 内 | count=19 names=['build_project', 'create_project', 'db_add', 'db_list', 'db_query', 'db_remove', 'db_test', 'delete_project', 'list_jdks', 'list_projects', 'read_logs', 'restart_project', 'run_tests', 'scan_jars', 'start_all_projects', 'start_project', 'stop_all_projects', 'stop_project', 'update_project'] schemas_ok=True | PASS | — |
| 4 | ping | `{}` | result={} | {"id": 105, "jsonrpc": "2.0", "result": {}} | PASS | — |
| 5 | 未知方法 | `method=tools/unknown_method` | JSON-RPC error -32601 Method not found | {"error": {"code": -32601, "message": "Method not found"}, "id": 106, "jsonrpc": "2.0"} | PASS | — |
| 6 | notification 无应答 | `notifications/initialized` | 不产生带 id 的响应，服务继续可用 | 新增消息数=0 | PASS | — |
| 7 | 非法 JSON 行容错 | `写入 '{this is not json' 后 ping` | 忽略坏行并继续服务（stderr 记录 bad mcp line） | ping={"id": 107, "jsonrpc": "2.0", "result": {}} stderr含bad=True | PASS | — |
| 8 | tools/call 未知工具 | `{"name": "no_such_tool"}` | isError: 未知工具：no_such_tool | isError: 未知工具：no_such_tool [0.024s] | PASS | — |
| 9 | tools/call 空工具名 | `{"name": ""}` | isError（未知工具），服务不崩溃 | isError: 未知工具： [0.023s] | PASS | — |
| 10 | tools/call 缺 params | `params 省略` | 返回 JSON-RPC result.isError 或 error，不崩溃 | {"id": 110, "jsonrpc": "2.0", "result": {"content": [{"text": "未知工具：", "type": "text"}], "isError": true}} | PASS | — |
| 11 | 必需参数工具省略 arguments | `tools/call start_project 无 arguments` | isError: 缺少参数 project | isError: 缺少参数 project [0.022s] | PASS | — |
| 12 | arguments 为数组 | `arguments=[]` | isError: 缺少参数 project | isError: 缺少参数 project [0.027s] | PASS | — |
| 13 | arguments 为字符串 | `arguments='abc'` | isError: 缺少参数 project | isError: 缺少参数 project [0.023s] | PASS | — |
| 14 | 无参工具省略 arguments | `list_projects 无 arguments` | 正常返回 projects | ok: { "projects": [] } [0.024s] | PASS | — |
| 15 | 流水线请求按 id 应答 | `连续发送 list_projects 与 ping` | 两条均按各自 id 正确响应，无串包 | a_ok=True b={"id": 116, "jsonrpc": "2.0", "result": {}} | PASS | — |
| 16 | 多次错误调用后服务仍存活 | `list_projects` | 正常响应 | ok: { "projects": [] } [0.022s] | PASS | — |
| 17 | stdin 关闭后干净退出 | `关闭 MCP 输入流` | 进程在 2 秒内以退出码 0 退出 | exit_code=0 elapsed=0.00s | PASS | — |

### `list_projects` —— 6/6 PASS

| # | 测试场景 | 输入参数 | 预期结果 | 实际结果 | 状态 | 异常/备注 |
|---|---|---|---|---|---|---|
| 1 | 空项目列表 | `{}` | ok，projects=[] | ok: { "projects": [] } [0.023s] | PASS | — |
| 2 | 预置项目列表与字段 | `{}` | 2 个项目，含 id/name/jar/jdk/jvmArgs/programArgs/state/pid/uptime，初始 stopped | count=2 fields=['buildArgs', 'id', 'jar', 'jdk', 'jvmArgs', 'name', 'pid', 'programArgs', 'state', 'uptime'] | PASS | — |
| 3 | 忽略多余参数 | `{'unexpected':123}` | 与无参调用一致 | ok: { "projects": [ { "buildArgs": "", "id": "lp1", "jar": "/private/tmp/javamgr-stability/assets/app.jar", "jdk": "", "jvmArgs": "", … [0.024s] | PASS | — |
| 4 | 外部修改 projects.json 后立即重读 | `另一侧追加 lp3` | 列表出现 lp3（共 3 个） | ids=['lp1', 'lp2', 'lp3'] | PASS | — |
| 5 | 运行状态与 PID/uptime | `先 start_project lp1 再 list_projects` | lp1 state=running/starting，pid 为整数，uptime 非空 | lp1={'buildArgs': '', 'id': 'lp1', 'jar': '/private/tmp/javamgr-stability/assets/app.jar', 'jdk': '', 'jvmArgs': '', 'name': 'lp-one', 'pid': 63737, 'programArgs': '', 'state': 'running', 'uptime': '0s'} | PASS | — |
| 6 | projects.json 损坏时的容错 | `写入非法 JSON 后调用` | 返回可读错误或保留上一次数据（不应静默变为空列表） | isError: projects.json 数据损坏：invalid type: map, expected a sequence at line 1 column 0（原文件已备份为 /tmp/javamgr-stability/runs/list_projects/home/Library/Application Support/winc-javam… [0.025s] | PASS | 实际被静默当作空项目列表（store::load 对解析失败返回默认空值）；后续任何写操作会覆盖损坏文件，存在数据丢失风险 |

### `create_project` —— 12/12 PASS

| # | 测试场景 | 输入参数 | 预期结果 | 实际结果 | 状态 | 异常/备注 |
|---|---|---|---|---|---|---|
| 1 | 正常注册（含全部可选参数） | `{"jar": "/tmp/javamgr-stability/runs/create_project/files/c1.jar", "name": "created-one", "jvmArgs": "...", "buildArgs": "...", "programArgs": "..."}` | registered=true，返回 id，字段落盘 projects.json | ok: { "id": "038161480000", "registered": true } [0.021s] saved=[{'id': '038161480000', 'name': 'created-one', 'jar': '/private/tmp/javamgr-stability/runs/create_project/files/c1.jar', 'jdk': '', 'jvm_args': '-Xmx128m -Dfoo=bar', 'build_args': 'clean package', 'program_args': '--x 1'}] | PASS | — |
| 2 | 重复注册同一 jar | `{"jar": "/tmp/javamgr-stability/runs/create_project/files/c1.jar"}` | isError（已注册） | isError: 注册失败（路径不可读或已注册） [0.025s] | PASS | — |
| 3 | 缺少 jar 参数 | `{}` | isError: 缺少参数 jar | isError: 缺少参数 jar [0.024s] | PASS | — |
| 4 | jar 为空白字符串 | `{"jar": " "}` | isError: 缺少参数 jar | isError: 缺少参数 jar [0.025s] | PASS | — |
| 5 | jar 路径不存在 | `{"jar": ".../no-such.jar"}` | isError（不可读） | isError: 注册失败（路径不可读或已注册） [0.025s] | PASS | — |
| 6 | jar 非字符串（数字） | `{"jar": 123}` | isError: 缺少参数 jar | isError: 缺少参数 jar [0.026s] | PASS | — |
| 7 | jar 参数指向目录 | `{"jar": "/tmp/javamgr-stability/runs/create_project/looks-like.jar"}` | isError（jar 应为文件，不应注册目录） | isError: 注册失败：jar 路径不是文件：/tmp/javamgr-stability/runs/create_project/looks-like.jar [0.025s] | PASS | 实际把目录注册成了项目（register_jar 仅 canonicalize 不校验是否文件）；启动时才失败 |
| 8 | 相对路径 jar | `{"jar": "rel.jar"}` | 按服务进程 cwd 解析为绝对路径并注册成功 | ok: { "id": "0de863c00001", "registered": true } [0.025s] stored=/private/tmp/javamgr-stability/runs/create_project/work/rel.jar | PASS | — |
| 9 | name / 参数为空串 | `{"jar": "/tmp/javamgr-stability/runs/create_project/files/c-default-name.jar", "name": "", "jvmArgs": ""}` | name 缺省取文件名 c-default-name，参数为空 | ok: { "id": "0f7f43e80002", "registered": true } [0.024s] item={'id': '0f7f43e80002', 'name': 'c-default-name', 'jar': '/private/tmp/javamgr-stability/runs/create_project/files/c-default-name.jar', 'jdk': '', 'jvm_args': '', 'build_args': '', 'program_args': ''} | PASS | — |
| 10 | 可选参数类型错误（jvmArgs 为数字） | `{"jar": "/tmp/javamgr-stability/runs/create_project/files/c-badtype.jar", "jvmArgs": 123}` | isError: 参数 jvmArgs 必须是字符串 | isError: 参数 jvmArgs 必须是字符串 [0.022s] item=None | PASS | 实际忽略非字符串参数并注册成功（静默丢弃）；类型校验缺失（系统性问题） |
| 11 | jdk 指向不存在路径（注册时校验） | `{"jar": "/tmp/javamgr-stability/runs/create_project/files/c-jdk.jar", "jdk": "/no/such/jdk"}` | isError: jdk 路径无效，不注册项目 | isError: jdk 路径无效（找不到 bin/java）：/no/such/jdk [0.025s] | PASS | 已修复：注册/更新时校验 jdk/bin/java 存在，避免延迟到启动阶段才失败 |
| 12 | 错误后恢复 | `{"jar": " "}` | 仍能正常返回参数错误、服务存活 | isError: 缺少参数 jar [0.024s] | PASS | — |

### `update_project` —— 13/13 PASS

| # | 测试场景 | 输入参数 | 预期结果 | 实际结果 | 状态 | 异常/备注 |
|---|---|---|---|---|---|---|
| 1 | 按 id 更新名称与 programArgs | `{"project": "up1", "name": "up-one-new", "programArgs": "--new"}` | updated=true，projects.json 中 name/program_args 更新且其它字段保留 | ok: { "id": "up1", "name": "up-one-new", "note": "参数变更在下次启动（或重启）进程时生效", "updated": true } [0.025s] item={'id': 'up1', 'name': 'up-one-new', 'jar': '/private/tmp/javamgr-stability/assets/app.jar', 'jdk': '', 'jvm_args': '-Xmx64m', 'build_args': 'clean package', 'program_args': '--new'} | PASS | — |
| 2 | 部分更新仅改 jvmArgs（缺省字段沿用） | `{"project": "up1", "jvmArgs": "-Xmx256m"}` | jvm_args 更新，name/build_args/program_args 不变 | ok: { "id": "up1", "name": "up-one-new", "note": "参数变更在下次启动（或重启）进程时生效", "updated": true } [0.026s] item={'id': 'up1', 'name': 'up-one-new', 'jar': '/private/tmp/javamgr-stability/assets/app.jar', 'jdk': '', 'jvm_args': '-Xmx256m', 'build_args': 'clean package', 'program_args': '--new'} | PASS | — |
| 3 | 仅传 project 无字段变更 | `{"project": "up1"}` | ok updated=true，无字段变化 | ok: { "id": "up1", "name": "up-one-new", "note": "参数变更在下次启动（或重启）进程时生效", "updated": true } [0.024s] | PASS | — |
| 4 | 缺少 project | `{}` | isError: 缺少参数 project | isError: 缺少参数 project [0.027s] | PASS | — |
| 5 | project 为空白 | `{"project": " "}` | isError: 缺少参数 project | isError: 缺少参数 project [0.024s] | PASS | — |
| 6 | project 不存在 | `{"project": "no-such"}` | isError: 没有匹配 | isError: 没有匹配「no-such」的项目 [0.025s] | PASS | — |
| 7 | 前缀歧义 | `{"project": "upp"}` | isError: 匹配到多个项目并列出候选 | isError: 匹配到多个项目：upp1（upp-one）、upp2（upp-two） [0.025s] | PASS | — |
| 8 | 重名项目按名称解析 | `{"project": "same-name"}` | isError: 匹配到多个项目（与唯一前缀一致地报歧义） | isError: 匹配到多个项目：upd1（same-name）、upd2（same-name） [0.023s] | PASS | 实际问题：resolve 先做「精确名称」查找并直接取第一个，未检查重名，静默修改了 upd1 |
| 9 | 空白 name（视为未传） | `{"project": "up2", "name": " "}` | name 保持 up-two | ok: { "id": "up2", "name": "up-two", "note": "参数变更在下次启动（或重启）进程时生效", "updated": true } [0.025s] name=up-two | PASS | — |
| 10 | 用空字符串清除字段 | `{"project": "up2", "jvmArgs": "", "buildArgs": "", "programArgs": ""}` | 允许把已设置的参数清空为空串（optional_str 不应过滤空串） | ok: { "id": "up2", "name": "up-two", "note": "参数变更在下次启动（或重启）进程时生效", "updated": true } [0.025s] 落盘值 jvm='' build='' prog='' | PASS | 实际空字符串被 optional_str 过滤视为未传，已有值保持 -Xmx32m/package/--tmp，无法通过 MCP 清空参数 |
| 11 | 参数类型错误（jvmArgs 为数字） | `{"project": "up2", "jvmArgs": 123}` | isError: 参数 jvmArgs 必须是字符串 | isError: 参数 jvmArgs 必须是字符串 [0.021s] | PASS | 实际忽略非字符串字段并返回 updated=true |
| 12 | 多余未知字段 | `{"project": "up1", "unknownField": "zzz"}` | 忽略未知字段，正常成功 | ok: { "id": "up1", "name": "up-one-new", "note": "参数变更在下次启动（或重启）进程时生效", "updated": true } [0.024s] | PASS | — |
| 13 | 运行中更新参数 | `{"project": "up1", "jvmArgs": "-Xmx512m"}` | 更新落盘成功；当前运行进程 PID 不变（重启后生效） | ok: { "id": "up1", "name": "up-one-new", "note": "参数变更在下次启动（或重启）进程时生效", "updated": true } [0.021s] state=running pid=63778 | PASS | — |

### `build_project` —— 22/22 PASS

| # | 测试场景 | 输入参数 | 预期结果 | 实际结果 | 状态 | 异常/备注 |
|---|---|---|---|---|---|---|
| 1 | 按项目 build_args 构建（不传参数） | `{"project": "bp1"}` | ok started=true buildArgs=package -DskipTests state=building，mvn 收到项目构建参数，写 build 信号 | ok: { "buildArgs": "package -DskipTests", "id": "bp1", "note": "构建在后台运行：用 read_logs 轮询输出，list_projects 的 state 为 building 时表示进行中；面板已切换到启动日志视图", "project": "build-one"… [0.025s] mvn_calls=['package -DskipTests'] signal={'seq': 1798713683481008000, 'kind': 'build', 'project': 'bp1'} | PASS | — |
| 2 | 项目 build_args 为空回落全局默认 | `{"project": "bp2"}` | 使用默认构建参数 clean package -DskipTests | ok: { "buildArgs": "clean package -DskipTests", "id": "bp2", "note": "构建在后台运行：用 read_logs 轮询输出，list_projects 的 state 为 building 时表示进行中；面板已切换到启动日志视图", "project": "buil… [0.022s] mvn_calls=['package -DskipTests', 'clean package -DskipTests'] | PASS | — |
| 3 | 显式 buildArgs 覆盖（trim） | `{"project": "bp1", "buildArgs": " verify -Dfoo=bar "}` | buildArgs=verify -Dfoo=bar，mvn 收到该参数 | ok: { "buildArgs": "verify -Dfoo=bar", "id": "bp1", "note": "构建在后台运行：用 read_logs 轮询输出，list_projects 的 state 为 building 时表示进行中；面板已切换到启动日志视图", "project": "build-one", … [0.025s] mvn_calls=['package -DskipTests', 'clean package -DskipTests', 'verify -Dfoo=bar'] | PASS | — |
| 4 | args 别名传入 | `{"project": "bp2", "args": "compile"}` | buildArgs=compile，mvn 收到 compile | ok: { "buildArgs": "compile", "id": "bp2", "note": "构建在后台运行：用 read_logs 轮询输出，list_projects 的 state 为 building 时表示进行中；面板已切换到启动日志视图", "project": "build-two", "started… [0.025s] mvn_calls=['package -DskipTests', 'clean package -DskipTests', 'verify -Dfoo=bar', 'compile'] | PASS | — |
| 5 | buildArgs 与 args 同时传入 | `{"project": "bp2", "buildArgs": "package", "args": "compile"}` | buildArgs 优先，使用 package | ok: { "buildArgs": "package", "id": "bp2", "note": "构建在后台运行：用 read_logs 轮询输出，list_projects 的 state 为 building 时表示进行中；面板已切换到启动日志视图", "project": "build-two", "started… [0.021s] | PASS | — |
| 6 | buildArgs=null 时回退 args | `{"project": "bp2", "buildArgs": null, "args": "verify"}` | 使用 args=verify | ok: { "buildArgs": "verify", "id": "bp2", "note": "构建在后台运行：用 read_logs 轮询输出，list_projects 的 state 为 building 时表示进行中；面板已切换到启动日志视图", "project": "build-two", "started"… [0.024s] | PASS | — |
| 7 | buildArgs 为空串 | `{"project": "bp1", "buildArgs": ""}` | isError: 构建参数 buildArgs 不能为空 | isError: 构建参数 buildArgs 不能为空 [0.023s] | PASS | — |
| 8 | buildArgs 为空白 | `{"project": "bp1", "buildArgs": " "}` | isError: 构建参数 buildArgs 不能为空 | isError: 构建参数 buildArgs 不能为空 [0.025s] | PASS | — |
| 9 | buildArgs 类型错误（数字） | `{"project": "bp1", "buildArgs": 123}` | isError: 参数 buildArgs 必须是字符串 | isError: 参数 buildArgs 必须是字符串 [0.025s] | PASS | — |
| 10 | args 类型错误（数字） | `{"project": "bp1", "args": 123}` | isError: 参数 args 必须是字符串 | isError: 参数 args 必须是字符串 [0.023s] | PASS | — |
| 11 | 缺少 project | `{}` | isError: 缺少参数 project | isError: 缺少参数 project [0.021s] | PASS | — |
| 12 | project 为空白 | `{"project": " "}` | isError: 缺少参数 project | isError: 缺少参数 project [0.024s] | PASS | — |
| 13 | project 不存在 | `{"project": "no-such"}` | isError: 没有匹配 | isError: 没有匹配「no-such」的项目 [0.025s] | PASS | — |
| 14 | 前缀歧义 | `{"project": "bpp"}` | isError: 匹配到多个项目并列出候选 | isError: 匹配到多个项目：bpp1（build-prefix-a）、bpp2（build-prefix-b） [0.022s] | PASS | — |
| 15 | 重名项目按名称解析 | `{"project": "build-dup-name"}` | isError: 匹配到多个项目 | isError: 匹配到多个项目：bd1（build-dup-name）、bd2（build-dup-name） [0.022s] | PASS | — |
| 16 | project 带首尾空格 | `{"project": " bp3 ", "buildArgs": "package"}` | trim 后解析成功并启动构建 | ok: { "buildArgs": "package", "id": "bp3", "note": "构建在后台运行：用 read_logs 轮询输出，list_projects 的 state 为 building 时表示进行中；面板已切换到启动日志视图", "project": "build-three", "start… [0.025s] | PASS | — |
| 17 | 构建中重复触发 | `{"project": "bp1"}` | 第二次 isError: 构建已在进行中；第一次 started=true | first=ok: { "buildArgs": "package", "id": "bp1", "note": "构建在后台运行：用 read_logs 轮询输出，list_projects 的 state 为 building 时表示进行中；面板已切换到启动日志视图", "project": "build-one", "started… [0.025s] second=isError: 「构建」已在进行中（同一项目同时只跑一个 Maven 进程） [0.022s] | PASS | — |
| 18 | 构建中触发 run_tests（互斥） | `{"project": "bp1"}` | isError: 测试已在进行中（同一项目同时只跑一个 Maven 进程） | isError: 「测试」已在进行中（同一项目同时只跑一个 Maven 进程） [0.024s] | PASS | — |
| 19 | stop_project 终止构建 | `{"project": "bp1"}` | stopped=true stoppedBuild=true，mvn 进程退出，state 回到 stopped | ok: { "notRunning": false, "project": "build-one", "stopped": true, "stoppedBuild": true, "stoppedJava": false, "stoppedTesting": false } [0.025s] dead=True state=stopped | PASS | — |
| 20 | 测试中触发 build_project（互斥） | `{"project": "bp2"}` | isError: 「构建」已在进行中（同一项目同时只跑一个 Maven 进程） | isError: 「构建」已在进行中（同一项目同时只跑一个 Maven 进程） [0.025s] | PASS | — |
| 21 | 构建中重复触发且 buildArgs 为空 | `{"project": "bp3", "buildArgs": ""}` | isError: 构建参数 buildArgs 不能为空（先校验参数再判互斥） | isError: 构建参数 buildArgs 不能为空 [0.025s] | PASS | — |
| 22 | 构建输出写入项目日志（失败退出） | `{"project": "bp2", "buildArgs": "verify"}` | 启动成功；mvn 退出码 1 后 state=stopped；日志含构建开始与 simulated test failure 输出 | ok: { "buildArgs": "verify", "id": "bp2", "note": "构建在后台运行：用 read_logs 轮询输出，list_projects 的 state 为 building 时表示进行中；面板已切换到启动日志视图", "project": "build-two", "started"… [0.023s] state=stopped log_tail='── 测试开始：mvn（build-two）\n10:41:24 INFO fake-mvn test\n10:41:24 INFO ── 构建开始：mvn（build-two）\n10:41:24 INFO fake-mvn verify\n10:41:24 INFO ERROR simulated test failure' | PASS | — |

### `start_project` —— 17/17 PASS

| # | 测试场景 | 输入参数 | 预期结果 | 实际结果 | 状态 | 异常/备注 |
|---|---|---|---|---|---|---|
| 1 | 按 id 启动 | `{"project": "sp1"}` | started=true, alreadyRunning=false, pid 整数, state=starting/running | ok: { "adopted": false, "alreadyRunning": false, "id": "sp1", "name": "alpha", "pid": 63818, "started": true, "state": "starting", "uptime": "0s" } [0.025s] | PASS | — |
| 2 | 启动后进入 running | `轮询 list_projects` | state=running 且 pid 不变 | state=running pid=63818 | PASS | — |
| 3 | 重复启动（幂等） | `{"project": "sp1"}` | started=false, alreadyRunning=true, 同一 pid | ok: { "adopted": false, "alreadyRunning": true, "id": "sp1", "name": "alpha", "pid": 63818, "started": false, "state": "running", "uptime": "0s" } [0.025s] | PASS | — |
| 4 | 按项目名称启动 | `{"project": "beta"}` | started=true 并返回 pid | ok: { "adopted": false, "alreadyRunning": false, "id": "sp2", "name": "beta", "pid": 63858, "started": true, "state": "starting", "uptime": "0s" } [0.024s] | PASS | — |
| 5 | 按唯一前缀启动 | `{"project": "run"}` | 解析到 sprun/run-target 并启动 | ok: { "adopted": false, "alreadyRunning": false, "id": "sprun", "name": "run-target", "pid": 63897, "started": true, "state": "starting", "uptime": "0s" } [0.025s] | PASS | — |
| 6 | 按名称精确匹配（spp1） | `{"project": "gamma"}` | started=true | ok: { "adopted": false, "alreadyRunning": false, "id": "spp1", "name": "gamma", "pid": 63936, "started": true, "state": "starting", "uptime": "0s" } [0.025s] | PASS | — |
| 7 | 缺少 project | `{}` | isError: 缺少参数 project | isError: 缺少参数 project [0.025s] | PASS | — |
| 8 | 空白 project | `{"project": " "}` | isError: 缺少参数 project | isError: 缺少参数 project [0.025s] | PASS | — |
| 9 | 不存在的项目 | `{"project": "no-such-project"}` | isError: 没有匹配「...」的项目 | isError: 没有匹配「no-such-project」的项目 [0.024s] | PASS | — |
| 10 | 前缀歧义 | `{"project": "spp"}` | isError: 匹配到多个项目（列出 spp1/spp2） | isError: 匹配到多个项目：spp1（gamma）、spp2（delta） [0.025s] | PASS | — |
| 11 | 重名项目歧义 | `{"project": "dup-same"}` | isError: 匹配到多个项目 | isError: 匹配到多个项目：spd1（dup-same）、spd2（dup-same） [0.025s] | PASS | 实际问题：resolve 精确名称分支直接取第一个重名项目（spd1），未检测重名 |
| 12 | java 可执行文件不存在（spawn 失败） | `{"project": "spbadjava"}` | isError 包含「启动失败」，不写 runs 记录 | isError: 启动失败：No such file or directory (os error 2) [0.023s] | PASS | — |
| 13 | spawn 失败后状态未被污染 | `list_projects spbadjava` | state=stopped 且无 pid | {'buildArgs': '', 'id': 'spbadjava', 'jar': '/private/tmp/javamgr-stability/assets/app.jar', 'jdk': '/no/such/jdk-dir', 'jvmArgs': '', 'name': 'bad-java', 'pid': None, 'programArgs': '', 'state': 'stopped', 'uptime': None} | PASS | — |
| 14 | jar 文件缺失（启动前校验） | `{"project": "spbroken"}` | isError 包含「启动失败」，状态保持 stopped、不产生 pid | isError: 启动失败：jar 文件不存在：/tmp/definitely-missing-javamgr.jar [0.024s] 0.6s后 state=stopped | PASS | 已修复：启动前校验 jar 存在，不再先返回 started=true 后异步退出 |
| 15 | project 带首尾空格 | `{"project": " sp1 "}` | 建议 trim 后解析到 sp1 或明确报参数错误 | ok: { "adopted": false, "alreadyRunning": true, "id": "sp1", "name": "alpha", "pid": 63818, "started": false, "state": "running", "uptime": "1s" } [0.024s] | PASS | 实际未 trim：arg_str 只校验非空，resolve 按原串匹配 → 报「没有匹配」 |
| 16 | 错误后恢复启动其它项目 | `{"project": "sp6"}` | started=true | ok: { "adopted": false, "alreadyRunning": false, "id": "sp6", "name": "recover-target", "pid": 63976, "started": true, "state": "starting", "uptime": "0s" } [0.021s] | PASS | — |
| 17 | 参数名错误（pid 而非 project） | `{"pid": "sp1"}` | isError: 缺少参数 project | isError: 缺少参数 project [0.025s] | PASS | — |

### `stop_project` —— 10/10 PASS

| # | 测试场景 | 输入参数 | 预期结果 | 实际结果 | 状态 | 异常/备注 |
|---|---|---|---|---|---|---|
| 1 | 按 id 停止运行中的项目 | `{"project": "stp1"}` | stopped=true，轮询变 stopped，进程退出 | ok: { "notRunning": false, "project": "stop-one", "stopped": true, "stoppedBuild": false, "stoppedJava": true, "stoppedTesting": false } [0.025s] state=stopped alive=False | PASS | — |
| 2 | 重复停止（已停止项目） | `{"project": "stp1"}` | 幂等：返回 stopped=true 或明确说明未运行 | ok: { "notRunning": true, "project": "stop-one", "stopped": true, "stoppedBuild": false, "stoppedJava": false, "stoppedTesting": false } [0.024s] | PASS | 始终返回 stopped=true；对已停止项目无区分（可接受但语义弱） |
| 3 | 按项目名称停止 | `{"project": "stop-two"}` | stopped=true 且进程退出 | ok: { "notRunning": false, "project": "stop-two", "stopped": true, "stoppedBuild": false, "stoppedJava": true, "stoppedTesting": false } [0.025s] | PASS | — |
| 4 | 按唯一前缀停止 | `{"project": "zst"}` | 解析到 zstop3（id 与名称前缀均唯一）并停止 | ok: { "notRunning": false, "project": "zstop-target", "stopped": true, "stoppedBuild": false, "stoppedJava": true, "stoppedTesting": false } [0.025s] | PASS | — |
| 5 | 缺少 project | `{}` | isError: 缺少参数 project | isError: 缺少参数 project [0.025s] | PASS | — |
| 6 | 空白 project | `{"project": " "}` | isError: 缺少参数 project | isError: 缺少参数 project [0.025s] | PASS | — |
| 7 | 不存在的项目 | `{"project": "no-such"}` | isError: 没有匹配 | isError: 没有匹配「no-such」的项目 [0.025s] | PASS | — |
| 8 | 前缀歧义 | `{"project": "spp"}` | isError: 匹配到多个项目 | isError: 匹配到多个项目：spp1（stop-x）、spp2（stop-y） [0.026s] | PASS | — |
| 9 | 错误恢复：已停止项目可重复调用 | `{"project": "stp2"}` | 仍返回成功且服务存活 | ok: { "notRunning": true, "project": "stop-two", "stopped": true, "stoppedBuild": false, "stoppedJava": false, "stoppedTesting": false } [0.025s] | PASS | — |
| 10 | 测试进行中调用 stop_project | `{"project": "stp4"}` | 应停止项目全部子进程（含测试 mvn）并返回真实停止状态 | ok: { "notRunning": false, "project": "stop-test", "stopped": true, "stoppedBuild": false, "stoppedJava": false, "stoppedTesting": true } [0.025s] state=stopped mvn_alive=False | PASS | 实际 stop_java 只终止 java 槽位：返回 stopped=true 但 mvn 测试进程继续运行（state 仍 testing），语义误导 |

### `restart_project` —— 9/9 PASS

| # | 测试场景 | 输入参数 | 预期结果 | 实际结果 | 状态 | 异常/备注 |
|---|---|---|---|---|---|---|
| 1 | 运行中重启（按名称） | `{"project": "restart-one"}` | restarting=true，旧进程退出，出现新 PID 且进入 running | ok: { "project": "restart-one", "restarting": true } [0.025s] old_pid=64167 old_dead=True new_pid=64206 | PASS | — |
| 2 | 已停止项目执行重启 | `{"project": "rp2"}` | restarting=true 并启动进程进入 running | ok: { "project": "restart-two", "restarting": true } [0.025s] state=running pid=64245 | PASS | — |
| 3 | jar 缺失项目重启（启动前校验） | `{"project": "rpbroken"}` | isError 包含「启动失败」，状态保持 stopped（不再假成功） | isError: 启动失败：jar 文件不存在：/tmp/definitely-missing-javamgr-restart.jar [0.023s] state=stopped | PASS | — |
| 4 | java 可执行文件不存在时重启（spawn 失败） | `{"project": "rpbadjava"}` | isError（与 start_project 一致：启动失败应返回错误，不能返回成功） | isError: 启动失败：No such file or directory (os error 2) [0.025s] state=stopped | PASS | 实际 restart_java 忽略 start_java 的 Err，工具仍返回 restarting=true 成功；同条件下 start_project 返回 isError「启动失败」（假成功/错误被吞） |
| 5 | 缺少 project | `{}` | isError: 缺少参数 project | isError: 缺少参数 project [0.021s] | PASS | — |
| 6 | 不存在的项目 | `{"project": "no-such"}` | isError: 没有匹配 | isError: 没有匹配「no-such」的项目 [0.02s] | PASS | — |
| 7 | 前缀歧义 | `{"project": "rpp"}` | isError: 匹配到多个项目 | isError: 匹配到多个项目：rpp1（rpp-one）、rpp2（rpp-two） [0.023s] | PASS | — |
| 8 | 空白 project | `{"project": " "}` | isError: 缺少参数 project | isError: 缺少参数 project [0.023s] | PASS | — |
| 9 | 错误后服务状态与其它项目不受影响 | `list_projects` | rp1/rp2 running，rpbroken stopped | rp1=running rp2=running broken=stopped | PASS | — |

### `start_all_projects` —— 6/6 PASS

| # | 测试场景 | 输入参数 | 预期结果 | 实际结果 | 状态 | 异常/备注 |
|---|---|---|---|---|---|---|
| 1 | 启动全部（含 1 个 spawn 失败项目） | `{}` | started=2（两个有效项目启动，sabadjava 启动失败跳过） | ok: { "failed": [ { "error": "启动失败：No such file or directory (os error 2)", "name": "all-bad-java", "project": "sabadjava" } ], "started": 2 } [0.022s] | PASS | 注：spawn 失败项目（jdk 路径无效）未被计入；但返回体没有失败信息，见下一条 |
| 2 | 部分失败的可见性（同一调用） | `start_all_projects 返回体` | 返回中应能看出失败项目（如 failed 列表/错误原因），而不是仅成功计数 | 返回体={ "failed": [ { "error": "启动失败：No such file or directory (os error 2)", "name": "all-bad-java", "project": "sabadjava" } ], "started": 2 } | PASS | 实际仅返回 {"started":2}；sabadjava 启动失败（jdk 路径无效）原因完全不可见 |
| 3 | 重复调用（全部已运行） | `{}` | started=0，跳过已运行项目 | ok: { "failed": [ { "error": "启动失败：No such file or directory (os error 2)", "name": "all-bad-java", "project": "sabadjava" } ], "skipped": [ … [0.025s] | PASS | — |
| 4 | 部分停止后再次调用 | `sa1 已停止` | 仅启动 sa1：started=1 | ok: { "failed": [ { "error": "启动失败：No such file or directory (os error 2)", "name": "all-bad-java", "project": "sabadjava" } ], "skipped": [ … [0.024s] | PASS | — |
| 5 | 无项目时调用 | `{}` | started=0 | ok: { "started": 0 } [0.025s] | PASS | — |
| 6 | 忽略多余参数 | `{'unexpected':true}` | 正常返回 started 计数 | ok: { "failed": [ { "error": "启动失败：No such file or directory (os error 2)", "name": "all-bad-java", "project": "sabadjava" } ], "skipped": [ … [0.025s] | PASS | — |

### `stop_all_projects` —— 5/5 PASS

| # | 测试场景 | 输入参数 | 预期结果 | 实际结果 | 状态 | 异常/备注 |
|---|---|---|---|---|---|---|
| 1 | 无运行项目时调用 | `{}` | stopping=0 | ok: { "stopping": 0 } [0.021s] | PASS | — |
| 2 | 停止全部运行中项目 | `sall1/sall2 运行，sall3 停止` | stopping=2，全部变 stopped，进程退出 | ok: { "stopping": 2 } [0.025s] states={'sall1': 'stopped', 'sall2': 'stopped', 'sall3': 'stopped'} dead=True | PASS | — |
| 3 | 重复调用 | `{}` | stopping=0 | ok: { "stopping": 0 } [0.025s] | PASS | — |
| 4 | 仅 1 个运行中项目 | `sall3 运行` | stopping=1 并停止 | ok: { "stopping": 1 } [0.024s] | PASS | — |
| 5 | 忽略多余参数 | `{'x':1}` | stopping=0 | ok: { "stopping": 0 } [0.025s] | PASS | — |

### `list_jdks` —— 3/3 PASS

| # | 测试场景 | 输入参数 | 预期结果 | 实际结果 | 状态 | 异常/备注 |
|---|---|---|---|---|---|---|
| 1 | 列出 JDK（默认环境） | `{}` | 返回 jdks 数组，每项含 home/version 字符串；至少 1 个 | ok: { "jdks": [ { "home": "/Library/Java/JavaVirtualMachines/amazon-corretto-11.jdk/Contents/Home", "version": "11.0.31" }, { "home": "/Librar… [0.049s] | PASS | — |
| 2 | 忽略多余参数 | `{'unexpected':true}` | 结果与无参一致 | ok: { "jdks": [ { "home": "/Library/Java/JavaVirtualMachines/amazon-corretto-11.jdk/Contents/Home", "version": "11.0.31" }, { "home": "/Librar… [0.046s] | PASS | — |
| 3 | 重复调用一致性 | `{}` | 结果稳定一致 | ok: { "jdks": [ { "home": "/Library/Java/JavaVirtualMachines/amazon-corretto-11.jdk/Contents/Home", "version": "11.0.31" }, { "home": "/Librar… [0.048s] | PASS | 注：list_jdks 无失败路径（扫描失败时只返回已发现项） |

### `run_tests` —— 21/21 PASS

| # | 测试场景 | 输入参数 | 预期结果 | 实际结果 | 状态 | 异常/备注 |
|---|---|---|---|---|---|---|
| 1 | 默认参数（不传 testArgs） | `{"project": "rt1"}` | started=true, testArgs='test', runId 非空，mvn 收到 test | ok: { "alreadyRunning": false, "id": "rt1", "note": "测试在后台运行：用 read_logs 轮询输出，list_projects 的 state 为 testing 时表示进行中", "project": "rt-one", "runId": "8b1bf5b80000",… [0.022s] calls=['test'] | PASS | — |
| 2 | 显式 testArgs | `{"project": "rt1", "testArgs": "test -Dtest=Foo"}` | testArgs 回显一致，mvn 收到完全相同的参数 | ok: { "alreadyRunning": false, "id": "rt1", "note": "测试在后台运行：用 read_logs 轮询输出，list_projects 的 state 为 testing 时表示进行中", "project": "rt-one", "runId": "8de4d5d00001",… [0.023s] calls=['test -Dtest=Foo'] | PASS | — |
| 3 | args 别名字段 | `{"project": "rt1", "args": "test -Dtest=Bar"}` | 使用 args 参数，testArgs 回显 test -Dtest=Bar | ok: { "alreadyRunning": false, "id": "rt1", "note": "测试在后台运行：用 read_logs 轮询输出，list_projects 的 state 为 testing 时表示进行中", "project": "rt-one", "runId": "90bfb3600002",… [0.025s] calls=['test -Dtest=Bar'] | PASS | — |
| 4 | testArgs 与 args 同时提供 | `testArgs=Win, args=Lose` | testArgs 优先（Win） | ok: { "alreadyRunning": false, "id": "rt1", "note": "测试在后台运行：用 read_logs 轮询输出，list_projects 的 state 为 testing 时表示进行中", "project": "rt-one", "runId": "93abc7300003",… [0.025s] calls=['test -Dtest=Win'] | PASS | — |
| 5 | testArgs=null 时回退 args | `testArgs=null, args=NullCase` | 使用 args | ok: { "alreadyRunning": false, "id": "rt1", "note": "测试在后台运行：用 read_logs 轮询输出，list_projects 的 state 为 testing 时表示进行中", "project": "rt-one", "runId": "96b25c280004",… [0.025s] calls=['test -Dtest=NullCase'] | PASS | — |
| 6 | testArgs/args 均为 null | `两者 null` | 视为未传，默认 test | ok: { "alreadyRunning": false, "id": "rt1", "note": "测试在后台运行：用 read_logs 轮询输出，list_projects 的 state 为 testing 时表示进行中", "project": "rt-one", "runId": "9960a7900005",… [0.02s] calls=['test'] | PASS | — |
| 7 | testArgs 为空字符串 | `{"testArgs": ""}` | isError: testArgs 不能为空，不调用 mvn | isError: 测试参数 testArgs 不能为空 [0.023s] mvn增量=0 | PASS | — |
| 8 | testArgs 为空白串 | `{"testArgs": " "}` | isError: testArgs 不能为空 | isError: 测试参数 testArgs 不能为空 [0.023s] | PASS | — |
| 9 | args 为空白串 | `{"args": " "}` | isError: testArgs 不能为空 | isError: 测试参数 testArgs 不能为空 [0.023s] | PASS | — |
| 10 | testArgs 类型错误（数字） | `{"testArgs": 123}` | isError: 参数 testArgs 必须是字符串 | isError: 参数 testArgs 必须是字符串 [0.024s] | PASS | — |
| 11 | args 类型错误（数字） | `{"args": 123}` | isError: 参数 args 必须是字符串 | isError: 参数 args 必须是字符串 [0.02s] | PASS | — |
| 12 | 缺少 project | `{}` | isError: 缺少参数 project | isError: 缺少参数 project [0.025s] | PASS | — |
| 13 | 空白 project | `{"project": " "}` | isError: 缺少参数 project | isError: 缺少参数 project [0.022s] | PASS | — |
| 14 | 不存在的项目 | `{"project": "no-such"}` | isError: 没有匹配 | isError: 没有匹配「no-such」的项目 [0.023s] | PASS | — |
| 15 | 前缀歧义 | `{"project": "rtp"}` | isError: 匹配到多个项目 | isError: 匹配到多个项目：rtp1（rtp-one）、rtp2（rtp-two） [0.023s] | PASS | — |
| 16 | 运行中重复触发 | `第一次 Long，第二次 Other（仍在运行）` | 第二次 alreadyRunning=true、started=false、同一 runId、沿用原 testArgs(Long)、mvn 只调用一次 | 第一次=ok: { "alreadyRunning": false, "id": "rt1", "note": "测试在后台运行：用 read_logs 轮询输出，list_projects 的 state 为 testing 时表示进行中", "project": "rt-one", "runId": "a82fbf180006",… [0.022s] 第二次=ok: { "alreadyRunning": true, "id": "rt1", "note": "该项目已有单元测试进行中，未重复启动；已保持/切换到当前测试的日志视图", "project": "rt-one", "runId": "a82fbf180006", "started": false, "state… [0.021s] mvn增量=1 | PASS | — |
| 17 | 运行中重复触发 + 非法空参数 | `测试运行中传 testArgs=' '` | 参数校验应先于幂等复用：isError: testArgs 不能为空 | isError: 测试参数 testArgs 不能为空 [0.024s] | PASS | 实际 spawn_mvn 先判断 testing 并直接返回 alreadyRunning 成功，绕过了空参数校验 |
| 18 | 结束后再次触发新测试 | `上一轮结束后再调用` | started=true，runId 与上一轮不同 | ok: { "alreadyRunning": false, "id": "rt1", "note": "测试在后台运行：用 read_logs 轮询输出，list_projects 的 state 为 testing 时表示进行中", "project": "rt-one", "runId": "627f1eb80007",… [0.023s] | PASS | — |
| 19 | mvn 失败时的记录 | `fake mvn 退出码 1` | 工具异步返回 started=true；tests/rt1.json 更新为 failed/exit_code=1 | ok: { "alreadyRunning": false, "id": "rt1", "note": "测试在后台运行：用 read_logs 轮询输出，list_projects 的 state 为 testing 时表示进行中", "project": "rt-one", "runId": "65488b700008",… [0.025s] record={'run_id': '65488b700008', 'project': 'rt1', 'args': 'test -Dtest=FailCase', 'source': 'mcp', 'started_at': 1798713411703, 'finished_at': 1798713411708, 'exit_code': 1, 'status': 'failed'} | PASS | — |
| 20 | 超长 testArgs（300+ 字符） | `testArgs 长度约 312` | 正常接受并原样传给 mvn | ok: { "alreadyRunning": false, "id": "rt1", "note": "测试在后台运行：用 read_logs 轮询输出，list_projects 的 state 为 testing 时表示进行中", "project": "rt-one", "runId": "6861b2500009",… [0.024s] 长度=312 | PASS | — |
| 21 | 按项目名称触发 | `{"project": "rt-two", "args": "test -Dtest=ByName"}` | 解析到 rt2 并启动 | ok: { "alreadyRunning": false, "id": "rt2", "note": "测试在后台运行：用 read_logs 轮询输出，list_projects 的 state 为 testing 时表示进行中", "project": "rt-two", "runId": "6b7278a8000a",… [0.024s] | PASS | — |

### `read_logs` —— 24/24 PASS

| # | 测试场景 | 输入参数 | 预期结果 | 实际结果 | 状态 | 异常/备注 |
|---|---|---|---|---|---|---|
| 1 | 默认读取（全部级别，100 行） | `{"project": "rl1"}` | 返回 5 行且含 INFO/WARN/ERROR，project 字段为名称 | ok: { "lines": [ "00:00:01 INFO alpha-line-1", "00:00:02 INFO alpha-line-2", "00:00:03 WARN alpha-warn-1", "00:00:04 ERROR alpha-error-1", "00:00:05 INF… [0.025s] count=5 | PASS | — |
| 2 | lines=2（尾部截取） | `{"project": "rl1", "lines": 2}` | 返回最后 2 行 | ok: { "lines": [ "00:00:04 ERROR alpha-error-1", "00:00:05 INFO beta-line-1" ], "project": "log-one" } [0.024s] | PASS | — |
| 3 | lines=1 边界 | `{"project": "rl1", "lines": 1}` | 返回最后 1 行 | ok: { "lines": [ "00:00:05 INFO beta-line-1" ], "project": "log-one" } [0.023s] | PASS | — |
| 4 | lines=0 边界 | `{"project": "rl1", "lines": 0}` | 返回空数组 | ok: { "lines": [], "project": "log-one" } [0.025s] | PASS | — |
| 5 | lines 超上限（5000 → 1000） | `{"project": "rl2", "lines": 5000}` | 上限 1000 行 | ok: { "lines": [ "00:00:20 INFO line-200", "00:00:21 INFO line-201", "00:00:22 INFO line-202", "00:00:23 INFO line-203", "00:00:24 INFO line-204", "… [0.024s] | PASS | — |
| 6 | lines 为负整数 | `{"project": "rl2", "lines": -5}` | isError（参数非法）或至少明确告知修正 | isError: 参数 lines 必须是非负整数 [0.021s] | PASS | 实际 as_u64 失败被静默当作默认 100 行（返回 100 行） |
| 7 | lines 类型错误（字符串/浮点） | `lines='5' / lines=1.5` | isError（应为整数） | 字符串=isError: 参数 lines 必须是非负整数 [0.024s] 浮点=isError: 参数 lines 必须是非负整数 [0.025s] | PASS | 实际均静默回退默认 100 行并返回成功（类型校验缺失） |
| 8 | level=ERROR | `{"level": "ERROR"}` | 仅返回 ERROR 行（1 行） | ok: { "lines": [ "00:00:04 ERROR alpha-error-1" ], "project": "log-one" } [0.022s] | PASS | — |
| 9 | level=WARN（含更高级别） | `{"level": "WARN"}` | 返回 WARN+ERROR 两行 | ok: { "lines": [ "00:00:03 WARN alpha-warn-1", "00:00:04 ERROR alpha-error-1" ], "project": "log-one" } [0.021s] | PASS | — |
| 10 | level=INFO | `{"level": "INFO"}` | 返回全部 5 行 | ok: { "lines": [ "00:00:01 INFO alpha-line-1", "00:00:02 INFO alpha-line-2", "00:00:03 WARN alpha-warn-1", "00:00:04 ERROR alpha-error-1", "00:00:05 INF… [0.025s] | PASS | — |
| 11 | level 非法/小写/未知值 | `level='error' / 'DEBUG' / 'BOGUS'` | isError（枚举仅 INFO/WARN/ERROR），避免用户误以为已过滤 | error=isError: 参数 level 无效：「error」（可选 INFO / WARN / ERROR） [0.025s] DEBUG=isError: 参数 level 无效：「DEBUG」（可选 INFO / WARN / ERROR） [0.025s] BOGUS=isError: 参数 level 无效：「BOGUS」（可选 INFO / WARN / ERROR） [0.024s] | PASS | 实际所有未知 level 都被当作「不过滤」返回全部 5 行，调用方无法察觉过滤失效 |
| 12 | keyword 大小写不敏感 | `{"keyword": "ALPHA"}` | 返回 4 行 alpha 相关 | ok: { "lines": [ "00:00:01 INFO alpha-line-1", "00:00:02 INFO alpha-line-2", "00:00:03 WARN alpha-warn-1", "00:00:04 ERROR alpha-error-1" ], "project": … [0.022s] | PASS | — |
| 13 | keyword 精确匹配 | `{"keyword": "beta"}` | 返回 1 行 beta-line-1 | ok: { "lines": [ "00:00:05 INFO beta-line-1" ], "project": "log-one" } [0.025s] | PASS | — |
| 14 | keyword 无匹配 | `{"keyword": "no-such-keyword"}` | 返回空数组 | ok: { "lines": [], "project": "log-one" } [0.025s] | PASS | — |
| 15 | level + keyword 组合 | `{"level": "ERROR", "keyword": "alpha"}` | 返回 1 行 alpha-error-1 | ok: { "lines": [ "00:00:04 ERROR alpha-error-1" ], "project": "log-one" } [0.022s] | PASS | — |
| 16 | keyword 为空白串 | `{"keyword": " "}` | 视为未传，返回全部 5 行 | ok: { "lines": [ "00:00:01 INFO alpha-line-1", "00:00:02 INFO alpha-line-2", "00:00:03 WARN alpha-warn-1", "00:00:04 ERROR alpha-error-1", "00:00:05 INF… [0.025s] | PASS | — |
| 17 | keyword + lines 尾部截取 | `{"keyword": "alpha", "lines": 2}` | 过滤后 4 行再取尾部 2 行 | ok: { "lines": [ "00:00:03 WARN alpha-warn-1", "00:00:04 ERROR alpha-error-1" ], "project": "log-one" } [0.025s] | PASS | — |
| 18 | 缺少 project | `{}` | isError: 缺少参数 project | isError: 缺少参数 project [0.022s] | PASS | — |
| 19 | 空白 project | `{"project": " "}` | isError: 缺少参数 project | isError: 缺少参数 project [0.024s] | PASS | — |
| 20 | 不存在的项目 | `{"project": "no-such"}` | isError: 没有匹配 | isError: 没有匹配「no-such」的项目 [0.025s] | PASS | — |
| 21 | 前缀歧义 | `{"project": "rlp"}` | isError: 匹配到多个项目 | isError: 匹配到多个项目：rlp1（rlp-one）、rlp2（rlp-two） [0.021s] | PASS | — |
| 22 | 项目无日志文件且未运行 | `{"project": "rlnolog"}` | ok，lines=[] | ok: { "lines": [], "project": "log-nofile" } [0.025s] | PASS | — |
| 23 | 日志文件含无前缀行 | `追加 raw-line-without-stamp` | 无 level 过滤时保留该行；按 level 过滤时无级别行被过滤（内部格式约定） | 默认=6 ERROR=['00:00:04 ERROR alpha-error-1'] | PASS | 行为符合带级别前缀的落盘约定，作为观察记录 |
| 24 | 运行中项目读取实时日志 | `start_project rl2 后轮询 read_logs` | 读到含 mcp-hello 的实时日志行 | count=3 last=['10:36:52 ERROR [ERROR] simulated error line'] | PASS | — |

### `delete_project` —— 10/10 PASS

| # | 测试场景 | 输入参数 | 预期结果 | 实际结果 | 状态 | 异常/备注 |
|---|---|---|---|---|---|---|
| 1 | 删除已停止项目（无 confirm） | `{"project": "dp2"}` | deleted=beta, was_running=false；projects.json 移除；runs/tests/test.log 清理 | ok: { "deleted": "beta", "was_building": false, "was_running": false, "was_testing": false } [0.021s] ids=['dp1', 'dp3', 'dpp1', 'dpp2'] cleaned=True | PASS | — |
| 2 | 运行中项目未带 confirm 删除 | `{"project": "dp1"}` | isError: 正在运行，需 confirm=true；项目与进程保留 | isError: 项目正在运行或测试/构建进行中：传 confirm=true 先停再删，或先 stop_project [0.025s] | PASS | — |
| 3 | confirm 传字符串 "true" | `{"project": "dp1", "confirm": "true"}` | isError（confirm 必须为布尔值，类型错误应提示），项目保留 | isError: 参数 confirm 必须是布尔值 [0.024s] | PASS | 实际 as_bool 对字符串返回 false，按未确认处理并报「项目正在运行」；未提示参数类型错误（可用但报错不准确） |
| 4 | 运行中项目 confirm=true 删除 | `{"project": "dp1", "confirm": true}` | deleted=alpha, was_running=true；进程被终止；runs 记录清理 | ok: { "deleted": "alpha", "was_building": false, "was_running": true, "was_testing": false } [0.025s] dead=True runs_gone=True | PASS | — |
| 5 | 不存在的项目 | `{"project": "no-such"}` | isError: 没有匹配 | isError: 没有匹配「no-such」的项目 [0.023s] | PASS | — |
| 6 | 缺少 project | `{}` | isError: 缺少参数 project | isError: 缺少参数 project [0.025s] | PASS | — |
| 7 | 空白 project | `{"project": " "}` | isError: 缺少参数 project | isError: 缺少参数 project [0.026s] | PASS | — |
| 8 | 前缀歧义 | `{"project": "dpp"}` | isError: 匹配到多个项目 | isError: 匹配到多个项目：dpp1（dpp-one）、dpp2（dpp-two） [0.025s] | PASS | — |
| 9 | 测试进行中删除项目（无 confirm） | `{"project": "dp3"}` | 应识别 testing 状态：要求 confirm 或先停止测试，不能遗留孤儿 mvn 进程 | isError: 项目正在运行或测试/构建进行中：传 confirm=true 先停再删，或先 stop_project [0.025s] mvn_alive=True projects=['dp3', 'dpp1', 'dpp2'] | PASS | 实际仅在 java 进程存在时要求 confirm；测试中（state=testing, java=None）被直接删除，mvn 进程继续运行成为孤儿（slot 被移除后不再受管理） |
| 10 | confirm=false 删除已停止项目 | `{"project": "dpp1", "confirm": false}` | deleted=dpp-one, was_running=false | ok: { "deleted": "dpp-one", "was_building": false, "was_running": false, "was_testing": false } [0.025s] | PASS | — |

### `db_list` —— 6/6 PASS

| # | 测试场景 | 输入参数 | 预期结果 | 实际结果 | 状态 | 异常/备注 |
|---|---|---|---|---|---|---|
| 1 | 无数据库配置 | `{}` | databases=[] | ok: { "databases": [] } [0.025s] | PASS | — |
| 2 | 字段完整性与引擎别名归一化 | `7 条配置（mysql/postgres/pgsql/隧道/代理/重名）` | 返回 id/name/kind/host/port/user/database/tunnel/proxy；pgsql 归一化为 postgres；重名均列出 | ok: { "databases": [ { "database": "db1", "hasPassword": true, "host": "127.0.0.1", "id": "dbl1", "kind": "mysql", "name": "test-mys… [0.025s] count=7 | PASS | — |
| 3 | 密码不回显 | `结果文本全量搜索密码明文` | 不出现任何数据库密码/隧道密码/代理密码 | leaked=[] | PASS | — |
| 4 | 顶层数据库密码状态可见性（观察项） | `dbl1 配置了 password` | 可选：返回 hasPassword 提示是否已设置密码（非密码本身） | dbl1 keys=['database', 'hasPassword', 'host', 'id', 'kind', 'name', 'port', 'proxy', 'tunnel', 'user'] | PASS | db_list 对数据库密码完全不暴露任何已设置标记（仅 proxy 有 hasPassword）；不影响稳定性，仅信息缺失 |
| 5 | 忽略多余参数 | `{'unexpected':true}` | 与无参调用一致 | ok: { "databases": [ { "database": "db1", "hasPassword": true, "host": "127.0.0.1", "id": "dbl1", "kind": "mysql", "name": "test-mys… [0.023s] | PASS | — |
| 6 | databases.json 损坏时的容错 | `写入非法 JSON 后调用` | 返回可读错误或保留上一次数据（不应静默清空） | isError: databases.json 数据损坏：invalid type: map, expected a sequence at line 1 column 0（原文件已备份为 /tmp/javamgr-stability/runs/db_list/home/Library/Application Support/winc-javamgr/da… [0.024s] | PASS | 实际静默返回空列表；随后 db_add/db_remove 保存会覆盖损坏文件，存在配置丢失风险 |

### `db_add` —— 29/29 PASS

| # | 测试场景 | 输入参数 | 预期结果 | 实际结果 | 状态 | 异常/备注 |
|---|---|---|---|---|---|---|
| 1 | 最小必填参数（默认 mysql） | `{"name": "m1", "host": "127.0.0.1", "user": "u"}` | added=true；默认 kind=mysql、port=3306、database=''、tunnel=null、proxy=null | ok: { "added": true, "id": "f031d2f00000", "name": "m1" } [0.022s] item={'database': '', 'hasPassword': False, 'host': '127.0.0.1', 'id': 'f031d2f00000', 'kind': 'mysql', 'name': 'm1', 'port': 3306, 'proxy': None, 'tunnel': None, 'user': 'u'} | PASS | — |
| 2 | postgres 默认端口 | `{"kind": "postgres"}` | port=5432 | ok: { "added": true, "id": "f44ee0f80001", "name": "pg1" } [0.021s] item={'database': '', 'hasPassword': False, 'host': '127.0.0.1', 'id': 'f44ee0f80001', 'kind': 'postgres', 'name': 'pg1', 'port': 5432, 'proxy': None, 'tunnel': None, 'user': 'u'} | PASS | — |
| 3 | 显式端口 3307 | `{"port": 3307}` | port=3307 | ok: { "added": true, "id": "f6df3c500002", "name": "p3307" } [0.025s] port=3307 | PASS | — |
| 4 | 端口上界 65535 | `{"port": 65535}` | port=65535 | ok: { "added": true, "id": "f9d37de00003", "name": "p65535" } [0.024s] port=65535 | PASS | — |
| 5 | 端口越界 65536 | `{"port": 65536}` | isError: 端口非法（1-65535） | isError: 参数 port 超出范围（需为 1-65535 的整数） [0.025s] stored=None | PASS | 实际 `port as u16` 截断回绕：65536 → 0 并保存成功（65536 % 65536 = 0） |
| 6 | 端口越界 70000 | `{"port": 70000}` | isError: 端口非法（1-65535） | isError: 参数 port 超出范围（需为 1-65535 的整数） [0.021s] stored_port=None | PASS | 实际被截断为 4464（70000 % 65536）并保存成功，静默写入错误端口 |
| 7 | 端口 0 | `{"port": 0}` | isError: 端口非法（1-65535） | isError: 参数 port 超出范围（需为 1-65535 的整数） [0.025s] stored_port=None | PASS | 实际接受 port=0 并保存（连接阶段才会失败） |
| 8 | 端口非法类型/负值 | `port=-1 / '3307' / 12.5` | isError: 端口必须是 1-65535 的整数 | isError: 参数 port 超出范围（需为 1-65535 的整数） [0.024s] isError: 参数 port 超出范围（需为 1-65535 的整数） [0.025s] isError: 参数 port 超出范围（需为 1-65535 的整数） [0.025s] stored={'pneg': None, 'pstr': None, 'pfloat': None} | PASS | 实际均成功并静默回退默认端口 3306（stored={'pneg': None, 'pstr': None, 'pfloat': None}），调用方无法察觉参数被忽略 |
| 9 | 必填参数校验：缺少 name | `{"host": "h", "user": "u"}` | isError: 缺少参数 name（或空白） | isError: 缺少参数 name [0.025s] | PASS | — |
| 10 | 必填参数校验：缺少 host | `{"name": "n", "user": "u"}` | isError: 缺少参数 host（或空白） | isError: 缺少参数 host [0.029s] | PASS | — |
| 11 | 必填参数校验：缺少 user | `{"name": "n", "host": "h"}` | isError: 缺少参数 user（或空白） | isError: 缺少参数 user [0.025s] | PASS | — |
| 12 | 必填参数校验：name 为空白 | `{"name": " ", "host": "h", "user": "u"}` | isError: 缺少参数 为空白（或空白） | isError: 缺少参数 name [0.025s] | PASS | — |
| 13 | 必填参数校验：host 为空白 | `{"name": "n", "host": " ", "user": "u"}` | isError: 缺少参数 为空白（或空白） | isError: 缺少参数 host [0.025s] | PASS | — |
| 14 | 不支持的引擎 | `{"kind": "oracle"}` | isError: 不支持的引擎「oracle」（可选 mysql / postgres） | isError: 不支持的引擎「oracle」（可选 mysql / postgres） [0.024s] | PASS | — |
| 15 | kind 大小写/空白归一化 | `{"kind": "POSTGRES"}` | 归一化为 postgres，默认端口 5432 | ok: { "added": true, "id": "146196600009", "name": "upper" } [0.024s] item={'database': '', 'hasPassword': False, 'host': '127.0.0.1', 'id': '146196600009', 'kind': 'postgres', 'name': 'upper', 'port': 5432, 'proxy': None, 'tunnel': None, 'user': 'u'} | PASS | — |
| 16 | kind 别名 pgsql | `{"kind": "pgsql"}` | 接受并展示为 postgres，默认端口 5432 | ok: { "added": true, "id": "17535368000a", "name": "alias" } [0.025s] item={'database': '', 'hasPassword': False, 'host': '127.0.0.1', 'id': '17535368000a', 'kind': 'postgres', 'name': 'alias', 'port': 5432, 'proxy': None, 'tunnel': None, 'user': 'u'} | PASS | — |
| 17 | 普通代理 SOCKS5（无认证） | `{"proxy": "socks5://127.0.0.1:1080"}` | proxy.kind=socks5 host=127.0.0.1 port=1080 user='' hasPassword=false | ok: { "added": true, "id": "1a272448000b", "name": "px1" } [0.027s] proxy={'hasPassword': False, 'host': '127.0.0.1', 'kind': 'socks5', 'port': 1080, 'user': ''} | PASS | — |
| 18 | 普通代理 HTTP（带认证） | `{"proxy": "http://pxu:httpsecret@127.0.0.1:8080"}` | proxy.kind=http host=127.0.0.1 port=8080 user=pxu hasPassword=true，不回显密码 | ok: { "added": true, "id": "1d52f098000c", "name": "px2" } [0.025s] proxy={'hasPassword': True, 'host': '127.0.0.1', 'kind': 'http', 'port': 8080, 'user': 'pxu'} | PASS | — |
| 19 | 代理格式校验：不支持的代理协议 | `{"proxy": "ftp://127.0.0.1:21"}` | isError（代理描述非法） | isError: 不支持的代理类型「ftp」（可选 socks5 / http） [0.023s] | PASS | — |
| 20 | 代理格式校验：缺少主机 | `{"proxy": "socks5://"}` | isError（代理描述非法） | isError: 代理地址缺少主机（格式：[socks5\|http]://[user[:pass]@]host[:port]） [0.025s] | PASS | — |
| 21 | 代理格式校验：端口越界 | `{"proxy": "socks5://127.0.0.1:99999"}` | isError（代理描述非法） | isError: 代理端口「99999」无效 [0.025s] | PASS | — |
| 22 | 代理格式校验：端口为 0 | `{"proxy": "socks5://127.0.0.1:0"}` | isError（代理描述非法） | isError: 代理端口「0」无效 [0.023s] | PASS | — |
| 23 | jump 与 proxy 同时提供 | `{"jump": "u@127.0.0.1", "proxy": "socks5://..."}` | isError: 只能启用一种 | isError: SSH 隧道（jump）与普通代理（proxy）只能启用一种 [0.024s] | PASS | — |
| 24 | SSH 隧道完整参数 | `jump/jumpPort=2222/key/jumpPassword/toHost/toPort` | tunnel 字段完整落盘；db_list 不回显 jumpPassword | ok: { "added": true, "id": "2781b0b8000d", "name": "tun1" } [0.026s] tunnel={'jump': 'u@127.0.0.1', 'key': '/tmp/id', 'port': 2222, 'toHost': '10.0.0.9', 'toPort': 5433} leak=False | PASS | — |
| 25 | 隧道端口越界（jumpPort/toPort=70000） | `{"jumpPort": 70000, "toPort": 70000}` | isError: 端口非法（1-65535） | isError: 参数 jumpPort 超出范围（需为 1-65535 的整数） [0.025s] tunnel=None | PASS | 实际 tunnel.port / toPort 均被截断为 4464 并保存成功 |
| 26 | 多余未知字段 | `{"unknownField": "zzz"}` | 忽略未知字段并成功 | ok: { "added": true, "id": "2d86fef0000e", "name": "extra" } [0.022s] | PASS | — |
| 27 | 连续新增 id 唯一性 | `连续 3 次 db_add` | 返回 3 个互不相同的 id | ids=['2ed10b20000f', '304f90e80010', '31bb88b00011'] | PASS | — |
| 28 | 同名配置重复添加（观察项） | `同一 name 连续添加两次` | 允许同名（按 id 区分）或拒绝重名；记录行为 | 第一次=ok: { "added": true, "id": "33332cc00012", "name": "same-name-add" } [0.024s] 第二次=ok: { "added": true, "id": "349d44100013", "name": "same-name-add" } [0.025s] | PASS | 实际允许重名；后续按名称解析（db_test/db_query/db_remove）对同名配置行为不一致，见对应工具记录 |
| 29 | 落盘一致性 | `读取 databases.json` | 文件条目数与 db_list 相同且字段完整 | saved=15 listed=15 | PASS | — |

### `db_remove` —— 11/11 PASS

| # | 测试场景 | 输入参数 | 预期结果 | 实际结果 | 状态 | 异常/备注 |
|---|---|---|---|---|---|---|
| 1 | 按 id 删除 | `{"database": "dr1"}` | removed=test-mysql；列表剩余 4 条且不含 dr1 | ok: { "removed": "test-mysql" } [0.025s] ids=['dr2', 'dr3', 'dr4', 'dr5'] | PASS | — |
| 2 | 按精确名称删除 | `{"database": "test-pg"}` | removed=test-pg；dr2 被删除 | ok: { "removed": "test-pg" } [0.02s] ids=['dr3', 'dr4', 'dr5'] | PASS | — |
| 3 | 删除不存在的配置 | `{"database": "no-such-db"}` | isError: 没有匹配；列表不变 | isError: 没有匹配「no-such-db」的数据库配置（用 db_list 查看） [0.024s] | PASS | — |
| 4 | 缺少 database | `{}` | isError: 缺少参数 database | isError: 缺少参数 database [0.025s] | PASS | — |
| 5 | 空白 database | `{"database": " "}` | isError: 缺少参数 database | isError: 缺少参数 database [0.025s] | PASS | — |
| 6 | 重复删除同一 id | `连续两次 dr3` | 第一次成功，第二次 isError（没有匹配） | 第一次=ok: { "removed": "unique-db" } [0.025s] 第二次=isError: 没有匹配「dr3」的数据库配置（用 db_list 查看） [0.025s] | PASS | — |
| 7 | 按唯一前缀删除（与 db_test/db_query 一致性） | `{"database": "uniq"}` | 与 resolve_db 一致：唯一前缀应能解析并删除 unique-db | ok: { "removed": "unique-db" } [0.022s] | PASS | 实际 db_remove 仅按 id 或精确 name 匹配（不 trim/不分大小写/不支持前缀），与 db_test/db_query 解析规则不一致 |
| 8 | 按大小写不同名称删除 | `{"database": "UNIQUE-DB"}` | 与 resolve_db 一致：名称大小写不敏感可解析 | ok: { "removed": "unique-db" } [0.026s] | PASS | 实际返回没有匹配（resolve_db 支持忽略大小写包含匹配） |
| 9 | 同名配置按名称删除（歧义） | `{"database": "dup-name"}` | 同名多配置时应报歧义（匹配到多个）或要求用 id，避免误删 | isError: 匹配到多个数据库：dr4（dup-name）、dr5（dup-name） [0.025s] 剩余同名=['dr4', 'dr5'] | PASS | 实际静默删除第一个匹配项（dr4），dr5 保留；与 resolve_db 的歧义报错不一致，存在误删风险 |
| 10 | 错误后恢复与幂等性 | `test-mysql 删除两次` | 第一次成功、第二次明确报错 | 第一次=ok: { "removed": "test-mysql" } [0.026s] 第二次=isError: 没有匹配「test-mysql」的数据库配置（用 db_list 查看） [0.021s] | PASS | — |
| 11 | 落盘一致性 | `db_list 与 databases.json` | 两者条目一致 | listed=3 saved=3 | PASS | — |

### `db_test` —— 12/12 PASS

| # | 测试场景 | 输入参数 | 预期结果 | 实际结果 | 状态 | 异常/备注 |
|---|---|---|---|---|---|---|
| 1 | 缺少 database | `{}` | isError: 缺少参数 database | isError: 缺少参数 database [0.024s] | PASS | — |
| 2 | 空白 database | `{"database": " "}` | isError: 缺少参数 database | isError: 缺少参数 database [0.021s] | PASS | — |
| 3 | database 类型错误（数字） | `{"database": 123}` | isError: 缺少参数 database | isError: 缺少参数 database [0.025s] | PASS | — |
| 4 | 不存在的配置 | `{"database": "no-such-db"}` | isError: 没有匹配「...」的数据库配置 | isError: 没有匹配「no-such-db」的数据库配置（用 db_list 查看） [0.025s] | PASS | — |
| 5 | 重名配置歧义 | `{"database": "same-db"}` | isError: 匹配到多个数据库（列出候选） | isError: 匹配到多个数据库：dt5（same-db）、dt6（same-db） [0.024s] | PASS | — |
| 6 | 名称包含匹配歧义 | `{"database": "test"}` | 匹配到 test-mysql 与 test-pg 两个 → isError 列候选 | isError: 匹配到多个数据库：dt1（test-mysql）、dt2（test-pg） [0.026s] | PASS | — |
| 7 | 按 id 测试不可达 MySQL（直连） | `{"database": "dt1"}` | ok=true（工具成功）、data.ok=false、route=direct、steps 非空且含失败步骤 | ok: { "database": "test-mysql", "elapsedMs": 1, "ok": false, "route": "direct", "routeLabel": "直连（不使用代理/隧道）", "steps": [ { "detail": "连接失败：DriverError {… [0.025s] | PASS | — |
| 8 | 按精确名称测试不可达 PostgreSQL | `{"database": "test-pg"}` | route=direct、data.ok=false、steps 含失败 | ok: { "database": "test-pg", "elapsedMs": 0, "ok": false, "route": "direct", "routeLabel": "直连（不使用代理/隧道）", "steps": [ { "detail": "连接失败：error connecting… [0.023s] | PASS | — |
| 9 | 唯一前缀匹配 + SSH 隧道不可达 | `{"database": "tun-p"}` | resolve_db 唯一包含匹配到 tun-pg；route=ssh；data.ok=false；steps 含隧道失败 | ok: { "database": "tun-pg", "elapsedMs": 4039, "ok": false, "route": "ssh", "routeLabel": "SSH 隧道 u@127.0.0.1:1 → 10.0.0.5:3306", "steps": [ { "detail":… [4.042s] | PASS | — |
| 10 | 普通代理不可达 | `{"database": "dt4"}` | route=proxy；data.ok=false；steps 含代理失败 | ok: { "database": "proxy-pg", "elapsedMs": 0, "ok": false, "route": "proxy", "routeLabel": "SOCKS5 代理 127.0.0.1:1", "steps": [ { "detail": "无法连接代理 127.0… [0.025s] | PASS | — |
| 11 | 重复调用一致性（失败路径） | `dt1 连续两次` | 两次均正常返回结构化失败报告，无挂起/崩溃 | 第一次=ok: { "database": "test-mysql", "elapsedMs": 0, "ok": false, "route": "direct", "routeLabel": "直连（不使用代理/隧道）", "steps": [ { "detail": "连接失败：DriverError {… [0.022s] 第二次=ok: { "database": "test-mysql", "elapsedMs": 0, "ok": false, "route": "direct", "routeLabel": "直连（不使用代理/隧道）", "steps": [ { "detail": "连接失败：DriverError {… [0.024s] | PASS | — |
| 12 | 失败后服务存活 | `连续失败调用后 list_projects` | 正常返回 | ok: { "projects": [] } [0.025s] | PASS | — |

### `db_query` —— 16/16 PASS

| # | 测试场景 | 输入参数 | 预期结果 | 实际结果 | 状态 | 异常/备注 |
|---|---|---|---|---|---|---|
| 1 | 缺少 database | `{}` | isError: 缺少参数 database | isError: 缺少参数 database [0.025s] | PASS | — |
| 2 | 缺少 SQL/脚本参数 | `{"database": "dq1"}` | isError: 缺少 SQL 或数据库命令参数 | isError: 缺少 SQL 或数据库命令参数：请传 sql（或 command / script），支持多条语句脚本 [0.025s] | PASS | — |
| 3 | sql 为空白串 | `{"database": "dq1", "sql": " "}` | isError: 缺少 SQL... | isError: 缺少 SQL 或数据库命令参数：请传 sql（或 command / script），支持多条语句脚本 [0.025s] | PASS | — |
| 4 | sql 类型错误（数字） | `{"database": "dq1", "sql": 123}` | isError（无法解析为 SQL 字符串） | isError: 参数 sql 必须是字符串 [0.023s] | PASS | — |
| 5 | 不存在的数据库配置 | `{"database": "no-such"}` | isError: 没有匹配「...」的数据库配置 | isError: 没有匹配「no-such」的数据库配置（用 db_list 查看） [0.023s] | PASS | — |
| 6 | database 为空白 | `{"database": " "}` | isError: 缺少参数 database | isError: 缺少参数 database [0.025s] | PASS | — |
| 7 | 重名配置歧义 | `{"database": "dupdb"}` | isError: 匹配到多个数据库（列出 dq3/dq4） | isError: 匹配到多个数据库：dq3（dupdb）、dq4（dupdb） [0.025s] | PASS | — |
| 8 | 不可达数据库执行 sql（失败路径） | `{"database": "dq1", "sql": "SELECT 1"}` | isError 且错误信息为连接失败（非「缺少 SQL」），不挂起 | isError: 连接失败：DriverError { Could not connect to address `127.0.0.1:1': Connection refused (os error 61) } [0.025s] | PASS | — |
| 9 | command 别名字段 | `{"database": "dq1", "command": "SHOW DATABASES"}` | 识别为 SQL 并进入连接阶段（错误非「缺少 SQL」） | isError: 连接失败：DriverError { Could not connect to address `127.0.0.1:1': Connection refused (os error 61) } [0.024s] | PASS | — |
| 10 | script 别名字段（多语句） | `{"database": "dq1", "script": "SELECT 1; SELECT 2"}` | 识别为 SQL 并进入连接阶段（错误非「缺少 SQL」） | isError: 连接失败：DriverError { Could not connect to address `127.0.0.1:1': Connection refused (os error 61) } [0.023s] | PASS | — |
| 11 | PostgreSQL 配置失败路径 | `{"database": "dq2", "sql": "SELECT 1"}` | isError 连接失败 | isError: 连接失败：error connecting to server [0.022s] | PASS | — |
| 12 | 按精确名称解析 | `{"database": "q-pg"}` | 解析到 dq2 并返回连接错误 | isError: 连接失败：error connecting to server [0.022s] | PASS | — |
| 13 | 按唯一前缀/包含匹配 | `{"database": "q-my"}` | 解析到 q-mysql 并进入连接阶段 | isError: 连接失败：DriverError { Could not connect to address `127.0.0.1:1': Connection refused (os error 61) } [0.022s] | PASS | — |
| 14 | 重复调用稳定性 | `dq1 连续两次失败调用` | 两次均快速返回错误，无崩溃/挂起 | 第一次=isError: 连接失败：DriverError { Could not connect to address `127.0.0.1:1': Connection refused (os error 61) } [0.025s] 第二次=isError: 连接失败：DriverError { Could not connect to address `127.0.0.1:1': Connection refused (os error 61) } [0.024s] | PASS | — |
| 15 | 超长脚本（约 22KB） | `sql 长度=22500` | 正常接受并快速返回连接错误（不崩溃） | isError: 连接失败：DriverError { Could not connect to address `127.0.0.1:1': Connection refused (os error 61) } [0.026s] | PASS | — |
| 16 | 失败后服务存活 | `连续错误后 list_projects` | 正常返回 | ok: { "projects": [] } [0.022s] | PASS | — |

### `scan_jars` —— 10/10 PASS

| # | 测试场景 | 输入参数 | 预期结果 | 实际结果 | 状态 | 异常/备注 |
|---|---|---|---|---|---|---|
| 1 | 递归扫描 + 过滤 + 隐藏目录 + registered 标记 | `{"directory": "/tmp/javamgr-stability/runs/scan_jars/scan_a"}` | 仅返回 a.jar、b.jar（排除 .hidden 与 .txt）；a.jar registered=true，b.jar=false | ok: { "count": 2, "jars": [ { "path": "/private/tmp/javamgr-stability/runs/scan_jars/scan_a/a.jar", "registered": true, "suggestedName": "a" }, … [0.023s] names=['a.jar', 'b.jar'] registered={'a.jar': True, 'b.jar': False} | PASS | — |
| 2 | 目录不存在 | `{"directory": ".../missing-dir"}` | isError（路径不可读/不存在） | isError: 目录不存在或不可访问：/tmp/javamgr-stability/runs/scan_jars/missing-dir [0.024s] | PASS | 实际静默返回 jars=[]（与「空目录」无法区分，拼写错误会被掩盖） |
| 3 | 路径为普通文件而非目录 | `{"directory": ".../notes.txt"}` | isError（不是目录） | isError: 路径不是目录：/tmp/javamgr-stability/runs/scan_jars/scan_a/notes.txt [0.025s] | PASS | 实际静默返回 jars=[] |
| 4 | 缺少 directory | `{}` | isError: 缺少参数 directory | isError: 缺少参数 directory [0.027s] | PASS | — |
| 5 | directory 为空白 | `{"directory": " "}` | isError: 缺少参数 directory | isError: 缺少参数 directory [0.025s] | PASS | — |
| 6 | 空目录 | `{"directory": ".../empty"}` | jars=[] | ok: { "count": 0, "jars": [], "truncated": false } [0.024s] | PASS | — |
| 7 | 目录末尾带路径分隔符 | `{"directory": "/tmp/javamgr-stability/runs/scan_jars/scan_a/"}` | 与不带分隔符一致 | ok: { "count": 2, "jars": [ { "path": "/private/tmp/javamgr-stability/runs/scan_jars/scan_a/a.jar", "registered": true, "suggestedName": "a" }, … [0.026s] names=['a.jar', 'b.jar'] | PASS | — |
| 8 | 相对路径目录 | `{"directory": "relscan"}` | 按 cwd 解析并扫描到 inner/r.jar | ok: { "count": 1, "jars": [ { "path": "/private/tmp/javamgr-stability/runs/scan_jars/work/relscan/inner/r.jar", "registered": false, "suggestedName"… [0.025s] | PASS | — |
| 9 | 超过 500 个 jar 的上限边界 | `505 个空 .jar 文件` | 不超过 500 条，并建议返回 truncated 标记 | ok: { "count": 500, "jars": [ { "path": "/private/tmp/javamgr-stability/runs/scan_jars/many/f0000.jar", "registered": false, "suggestedName": "f0000… [0.024s] count=500 | PASS | 实际返回 500 条且无任何截断提示（静默截断 5 个） |
| 10 | 忽略多余参数 | `{'unexpected':1}` | 与正常调用一致 | ok: { "count": 2, "jars": [ { "path": "/private/tmp/javamgr-stability/runs/scan_jars/scan_a/a.jar", "registered": true, "suggestedName": "a" }, … [0.02s] | PASS | — |

## 四、问题汇总清单（按严重程度，全部已修复并复测通过）

| 编号 | 严重程度 | 标题 | 复现条件 | 初测实际行为 / 影响范围 | 修复方案（已落地） | 涉及工具 |
|---|---|---|---|---|---|---|
| P0 | 高 | projects.json / databases.json 损坏被静默当作空列表 | list_projects / db_list 读取文件内容非法 JSON（如被截断、手工改坏） | `store::load` 与 `db::load` 用 `unwrap_or_default()` 吞掉解析错误，返回空列表；后续任何写操作（create/update/delete/db_add/db_remove）会以空数据回写，原配置永久丢失，且调用方无任何告警。 | load 解析失败时返回明确错误或自动备份损坏文件（如 *.corrupt.<ts>）并报错；至少在响应中附带 warning 字段。 | list_projects / db_list / 所有写工具 |
| P1 | 高 | restart_project 启动失败仍返回假成功 | 项目已停止且 jdk 指向无效目录（java 可执行文件不存在）时调用 restart_project | `restart_java` 中 `let _ = self.start_java(id)` 吞掉 Err，restart_project 恒返回 `{"project":"…","restarting":true}`，用户以为已重启，实际 state=stopped。 | `restart_java` 传播 start_java 错误，restart_project 在 spawn 失败时返回 isError（如「重启失败：…」）。 | restart_project |
| P2 | 高 | 测试进行中删除项目，mvn 变为孤儿进程 | run_tests 启动测试（state=testing）后调用 delete_project（confirm 缺省/false） | delete_project 仅检查 `slot.java.is_some()` 决定是否需要 confirm；testing 状态被直接删除并返回 deleted/was_running=false，slot 移除后 mvn 子进程不受管理继续运行（实测 mvn_alive=True）。 | 运行判定同时覆盖 `slot.testing`（或任意子进程）；testing 时也要求 confirm，并在删除时调用 stop 逻辑终止 mvn。 | delete_project |
| P3 | 高 | stop_project 在测试中返回 stopped=true 但 mvn 继续运行 | run_tests 启动测试后调用 stop_project | stop_java 仅终止 `slot.java`，返回 `{"stopped":true}`；但 state 仍为 testing、mvn 进程仍存活。stop_all_projects 同样只停 java。 | stop_project 应同时终止测试进程（或返回明确字段如 stoppedTest=false/testing=true），避免调用方误判；stop_all 同理。 | stop_project / stop_all_projects |
| P4 | 高 | db_add 端口校验缺失：越界回绕、0、非法类型均静默接受 | port / jumpPort / toPort 传 65536、70000、0、-1、"3306"、3306.5 | `as_u64().map(\|p\| p as u16)` 发生截断回绕：65536→0、70000→4464 并落盘；port=0 直接保存；负数/字符串/浮点静默回落默认端口（3306/22）。跳板端口同理（70000→tunnel.port=4464）。 | 抽统一 `parse_port`：仅接受 1..=65535 的整数（或数字字符串按约定），否则返回「参数 port 无效：需为 1-65535 的整数」，不要回退默认。 | db_add |
| P5 | 中 | 重名数据库配置在 db_test / db_query / db_remove 静默取第一个 | db_add 两次同一 name（允许同名），随后用该 name 调用 db_test/db_query/db_remove | resolve_db 先按 id/精确 name 命中即返回（`find` 取首个）；db_remove 同样 `position` 取首个。结果：连接测试/查询打到错误库，删除删错条目，均不报歧义；而按包含/前缀匹配多个时又会报歧义，行为不一致。 | 精确 name 命中多条时统一报「匹配到多个数据库：请用 id」；或 db_add 层面禁止重名（推荐）。db_remove 复用同一解析函数。 | db_test / db_query / db_remove |
| P6 | 中 | db_remove 解析规则与 resolve_db 不一致 | 数据库名称为 unique-db，调用 db_remove("uniq") 或 db_remove("UNIQUE-DB") | db_remove 仅支持 id 或精确 name（不去空格、大小写敏感、不支持前缀/包含），返回「没有匹配」；db_test/db_query 同前缀/大小写可解析成功。同一资源标识在不同工具下语义不同。 | db_remove 统一调用 resolve_db（并处理重名歧义）。 | db_remove |
| P7 | 中 | 项目按名称解析命中重名时静默取第一个 | create_project 两次同名项目，随后用该 name 调用 start/stop/restart/update/delete/run_tests/read_logs | `resolve` 的精确 name 分支 `find(\|p\| p.name == q)` 直接取第一个，不检测重名；而 id/name 前缀在多候选时会报歧义。同名项目操作可能落到错误对象。 | resolve 对 exact name 也统计命中数，>1 时报「匹配到多个项目：…请用 id」；或 create_project 拒绝重名（结合 name 唯一约束）。 | start_project / stop_project / restart_project / update_project / delete_project / run_tests / read_logs |
| P8 | 中 | update_project 无法清空已有字段（空串被过滤） | 项目已有 jvmArgs/programArgs/buildArgs/jdk，调用 update_project 传 "" 或 " " | optional_str 过滤空串与纯空白，视为未传，字段保留旧值；create_project 空串同样等同未传，调用方无法表达「清空」。 | 区分「未传/JSON null」与「传空串」：允许显式空串清空，或约定传 null 清空并在 schema 中说明。 | update_project / create_project |
| P9 | 中 | 可选参数类型错误静默忽略，调用成功但参数未生效 | create_project / update_project 传 jvmArgs=123（非字符串） | `as_str()` 失败直接当作未传，返回成功；用户以为配置已生效，实际未写入。可选参数普遍存在该问题。 | 对已声明且在 arguments 中出现的字段做类型校验（非 null 且类型不符即报「参数 jvmArgs 必须是字符串」），参考 run_tests 已对 testArgs/args 做的检查。 | create_project / update_project（及 read_logs 的 lines/level 等） |
| P10 | 中 | read_logs 过滤参数非法值静默失效/回退 | level 传 'error'/'DEBUG'/'BOGUS'；lines 传 -5、'5'、1.5 | level 只精确匹配大写 INFO/WARN/ERROR，其它值静默视为不过滤，返回全量日志，调用方误以为已过滤；lines 非 u64 类型/负数静默回落默认 100。 | level 做规范化（trim + upper）并对未知值报错；lines 对非整数/负数/非数值类型报错，超上限可截断但建议返回 appliedLines 提示。 | read_logs |
| P11 | 中 | create_project 可把目录注册为 jar 项目 | create_project 的 jar 传一个已存在目录的路径 | `canonical` 只做规范化，不校验是否为文件、扩展名/可读性；目录被成功注册为项目，启动时才会异常退出。 | 注册前检查 `is_file()`（可附加 .jar 后缀提示），否则返回「jar 路径不是文件：…」。 | create_project |
| P12 | 中 | start_all_projects 部分失败不可见 | 两个项目可启动 + 一个项目 jdk 无效（spawn 失败）时调用 start_all_projects | 仅返回 `{"started": 2}`；哪个项目失败、失败原因均不返回，失败项目 state 仍为 stopped，调用方无法感知部分失败。 | 返回 `{started:[ids], failed:[{project, error}], skipped:[ids]}`，或在有失败时附带 warnings。 | start_all_projects |
| P13 | 中 | run_tests 测试中重复触发绕过参数校验 | 测试运行中再次调用 run_tests 且 testArgs=""（非法空串） | spawn_mvn 在 testing 早退（alreadyRunning）发生在 testArgs 空白校验之前，非法参数请求被接受并返回 started=false/alreadyRunning=true，掩盖了调用方参数错误。 | 在 dispatch/进入 testing 检查前完成全部参数校验（空串、类型），再判断 alreadyRunning。 | run_tests |
| P14 | 中 | scan_jars 对不存在/非目录路径静默返回空列表；超 500 静默截断 | directory 指向不存在路径或普通文件；目录下 505 个 jar | jars_under 对读取失败静默返回 []，与空目录不可区分（路径拼写错误被掩盖）；超过 500 返回 500 条且无 truncated 标记，用户误以为扫描完整。 | 入口校验 metadata：不存在/非目录报 isError；返回 `{jars, total, truncated}` 标明截断。 | scan_jars |
| P15 | 低 | arg_str 不 trim 资源标识参数 | project 传 " sp1 "（首尾空格） | arg_str 校验用 trim 判断非空但返回原串，resolve 不 trim，返回「没有匹配「 sp1 」的项目」。 | arg_str 返回 `s.trim().to_owned()`（或 resolve/resolve_db 入口 trim）。 | 所有带 project/database 参数的工具 |
| P16 | 低 | delete_project 的 confirm 类型错误提示不准确 | 运行中项目调用 delete_project 传 confirm="true"（字符串） | as_bool 对字符串返回 false，按未确认处理，报「项目正在运行：传 confirm=true 先停再删…」，未提示参数类型错误。 | 对 confirm 出现且非布尔时返回「参数 confirm 必须是布尔值」。 | delete_project |
| P17 | 低 | serverInfo.version 与插件版本不同步 | initialize 握手返回 serverInfo | serverInfo 写死 `{name:"javamgr", version:"0.1.0"}`，而 plugin.json / CHANGELOG 已为 0.2.0。 | 从编译期 env!(CARGO_PKG_VERSION) 或 plugin manifest 读取版本。 | initialize |
| P18 | 低 | 状态与字段表达不完整（多项观察项） | 多处 | ① list_projects 不含 buildArgs（create/update 可设置但列出时看不到）；② db_list 无 hasPassword 标记（配置了密码与无密码不可区分）；③ stop_project 对已停止项目恒返回 stopped=true，无 notRunning 区分；④ jar 缺失项目 start 先返回 started=true，数百毫秒后异步变 stopped；⑤ create/update 与 db_add 均允许同名对象；⑥ jdk 路径不校验存在性；⑦ read_logs 无级别前缀行在 level 过滤时被丢弃。 | 补齐字段（buildArgs/hasPassword/notRunning/alreadyStopped 等）；启动后短暂校验进程存活再返回或明确文档化异步语义；在 schema/文档中说明同名与 jdk 行为。 | list_projects / db_list / stop_project / start_project / create_project / db_add / read_logs |

### 修复优先级建议

1. **第一批（数据安全 / 进程残留）**：P0 配置文件损坏、P2 测试中删除孤儿 mvn、P3 stop 不停 mvn、P1 restart 假成功、P4 端口回绕。
2. **第二批（解析一致性 / 参数校验）**：P5/P6/P7 同名与解析不一致、P8 空串清空、P9/P10 类型与非法值静默、P13 重复触发绕过校验。
3. **第三批（体验与提示）**：P11、P12、P14、P15、P16、P17、P18。

原始逐条 JSON 记录：`/tmp/javamgr-stability/records/<tool>.json`（已备份至 `/tmp/javamgr-stability/records_bak/`）。
