# Changelog

## 0.3.0

- **日志拦截管线重写（参考 openidea）**：新增 `javamgr/src/logpipe.rs` —— stdout/stderr 独立读取线程（16 KiB 块）→ 有界队列（64 块 ≈1 MiB，写满对读取端形成背压，日志洪峰不撑爆内存）→ 单泵线程按行切分并逐行解码（UTF-8 优先、GBK 回退，跨块半个汉字拼完整）→ 写入日志缓冲并落盘；单行超 64 KiB 截断并附标记；进程退出先排空管线（最多 500 ms）再发 `Exited`，不再丢退出前的尾部输出；删除旧的逐行 `pipe_lines`
- **日志读取改为流式 + 游标**：`read_logs` 重写为逐行扫描（`BufReader`），不再整文件读入 10 MiB 级字符串；新增 `source: runtime|test` 与 `sinceSeq` 游标（返回 `totalLines` / `nextSeq` / `missing`），支持增量拉取与测试日志独立读取；文件缺失时运行日志回退内存缓冲、测试日志附提示
- **MCP 调用审计**：每次 `tools/call` 结束写一行 `<数据目录>/mcp-audit.jsonl`（时间、客户端 `clientInfo.name/version`、工具名、脱敏参数、成败、耗时、错误）；键名含 `pass`/`secret`/`token` 的值替换为 `***`、代理串密码打码、超长文本留头尾；超过 5 MiB 轮转为 `mcp-audit.1.jsonl`；新增 `get_audit_log` 查询（`limit` 默认 50 最大 500，`tool` 过滤）
- **多引擎支持（5 种）**：`mysql` / `postgres` / `doris` / `redis` / `es`（Elasticsearch）——默认端口 3306/5432/9030/6379/9200，接受 pg/pgsql/apache-doris/dorisdb/elasticsearch 别名；数据库 Tab 类型筛选（全部 / mysql / postgres / doris / redis / es）与表单引擎选项同步扩展；Redis/ES 允许用户名留空（Redis ACL、ES 匿名/Basic）；统一 `db::open_target` 让 Redis / ES 与 SQL 库共享 SSH 隧道、SOCKS5 / HTTP 普通代理（复用已开隧道）
- **Redis 工具**：手写 RESP2 客户端（`redis.rs`，零新增依赖，AUTH 单参/ACL、SELECT 数字库号、10 s 连接 / 30 s 读写超时）——新增 `redis_command`（`command` 命令行或 `args` 数组；FLUSHALL/FLUSHDB/SHUTDOWN/DEBUG/SLAVEOF/REPLICAOF/SWAPDB/MONITOR/MIGRATE/RESET、CONFIG SET/RESETSTAT/REWRITE、SCRIPT FLUSH、CLIENT KILL、ACL SETUSER/DELUSER 须 `confirm=true`）、`redis_eval`（`script` 走 EVAL、`sha` 走 EVALSHA + keys/args）；`db_query` 在 Redis 配置上按空格拆分命令行执行单条命令；`db_test` / `db_version` 支持 Redis（PING + INFO server）
- **Elasticsearch 工具**：手写 HTTP/1.1 客户端（`es.rs`，Basic 认证、chunked 响应解析、8 MiB 响应上限）——新增 `es_search`（`index` 可省（用配置索引或全部），`body` / `query` / `queryString`，`size` 默认 10 最大 200，`from` 最大 100000；索引与请求路径校验防注入）、`es_request`（任意 GET/POST/PUT/DELETE/HEAD/PATCH 路径，如 `/_cat/indices?format=json`、`/{index}/_mapping`）、`db_version`（GET / 版本/集群信息）；`db_test` 探测 `GET /`；`db_query` 在 ES 配置上返回改用 ES 工具的指引
- **JVM 诊断（5 工具，零新增 crate 依赖）**：全部外部短命进程采集（`jstat`/`jcmd`，从项目绑定 JDK → `JAVA_HOME` → `PATH` 查找，缺工具报「JRE 缺工具」），`try_wait` 轮询超时 + 强制结束进程 + 有界输出捕获（最多 4 MiB）：`jvm_info`（jstat -gcutil 不 STW + jcmd VM.flags/VM.version，解析 MaxHeapSize 与各代使用率/GC 次数与耗时）、`thread_dump`（Thread.print -l：线程总数/状态统计/死锁检测与死锁链，默认只列 BLOCKED 与名称命中 filter，`maxThreads` 默认 40 最大 200、`maxFrames` 默认 30 最大 100）、`heap_histo`（GC.class_histogram 按字节降序 Top N，**会触发一次 Full GC**，必须 `confirm=true`）、`diagnose`（jvm_info + 线程摘要 + 最近 30 条 ERROR 日志 + 监听端口）、`list_java_processes`（jcmd -l，标注是否 javamgr 管理/项目名/监听端口）
- **P0 闭环工具**：`wait_project`（等日志子串 `logPattern` / 端口可连 / 进程退出 `untilExit`，`timeoutSeconds` 默认 30 最大 120，200 ms 轮询并以 512 KiB 滑动窗口扫日志，返回状态/端口/日志尾部，替代 Agent 反复轮询）、`health_check`（进程存活 + 监听/配置端口可连 + 可选 `httpPath` HTTP GET 探测，返回 `healthy` 与耗时明细）、`get_test_report`（`tests/<id>.json` + 解析 `target/surefire-reports/TEST-*.xml`：用例总数/失败/错误/跳过/耗时与失败用例类名、方法名、断言消息、异常类型，最多 100 条）、`list_projects` 增加 `port` / `ports` / `configuredPort` 与 `testStatus` / `testExitCode` / `lastTestAt`
- **MCP 工具 19 → 33**（新增 14 个：`wait_project` / `health_check` / `get_test_report` / `get_audit_log` / `jvm_info` / `thread_dump` / `heap_histo` / `diagnose` / `list_java_processes` / `db_version` / `redis_command` / `redis_eval` / `es_search` / `es_request`）；`initialize` 版本同步为 0.3.0（`plugin.json` 0.3.0）；`db_query` 结果增加 `engine`，`db_query` / `redis_command` schema 补 `confirm`
- **面板布局（A 方案）**：顶部工具栏末尾新增「日志设置」按钮，点开后以浅底卡片展开（默认收起，不再常驻主操作区）：复选框「保存日志文件到磁盘」（`config.json` 的 `persistLogs`，默认开；关闭后日志只进内存缓冲、不写运行/测试日志、不读文件，「打开日志文件」与日志目录按钮置灰，页底说明切为「日志仅保留内存」）+「日志目录」输入框 / 保存路径 / 恢复默认 logs；页底说明按落盘状态显示两种文案
- **新增第三个 Tab「MCP 审计」**：表格展示最近 100 条 `tools/call` 记录（时间 UTC、客户端、工具、结果 ✓/✗、耗时、脱敏参数或错误摘要，最新在上），带「刷新记录」「打开审计文件」按钮，顶部显示审计文件路径；进入 Tab 自动加载，`tab_index` 支持字符串「MCP 审计」/「2」；数据库表单「数据库名」字段按引擎切换文案（SQL 库名 / Redis 库号 0–15 / ES 默认索引）
- **宽度自适应布局（不写死宽度/列数）**：项目卡片列数由写死 2 列改为按页面宽度换算（`page::card_cols`：每列至少约 460px，宽度未知时按 2 列，上限 3 列——1142 宽 2 列、约 956 宽以下 1 列、约 1650 宽以上 3 列），每张卡片 `grow` 平分行宽；普通日志折行列数同步按自适应列数换算每列宽度；`winc/pageResized` 在普通视图也触发重绘（原先仅放大视图重绘），缩放窗口即时重排列数与折行；日志关键字过滤输入框加 `grow` 撑满工具行剩余宽度
- **修复（MCP 阻塞工具事件泵）**：主循环改为由 `App::next_event/attach_events` 驱动，`wait_project` 轮询期间调用 `App::pump_events()` 处理积压的 `Output` / `Exited`（日志实时入内存并落盘、进程退出清理槽位，MCP 新消息/关 stdin/Reload 延后按序处理）；修复 MCP 模式下调用阻塞工具期间事件循环被卡住导致「`wait_project` 等日志子串基本必然超时、日志不落盘、构建/测试状态不推进」的缺陷
- **修复（`wait_project` untilExit 目标）**：项目 java 同时在跑时，`untilExit` 优先等构建 / 测试进程结束（`build → test → java`），不再误盯常驻的 java 进程导致永远等不到
- **新增全工具端到端测试脚本** `scripts/mcp_tools_e2e.py`：33 个工具逐项真实调用、118 项断言（真实 Java 进程监听端口 + 假 Redis/ES/mvn + 假 surefire 报告），覆盖协议层、P0 闭环、JVM 诊断、5 引擎数据库、Redis/ES 协议与审计脱敏；全部写临时目录
- **MCP 信号策略**：`restart_project` 新增 `restart` 信号（在 Java 管理页时切到启动日志视图并提示「MCP 已重启…」）；面板位于「数据库配置」「MCP 审计」等其它 Tab 时，启动 / 重启 / 构建 / 单元测试信号一律不切 Tab、不展开日志、不关闭放大视图、不清关键字过滤与暂停状态，只后台刷新数据并提示「当前在其它 Tab，未切换日志视图」；工具描述与返回值说明同步标注「面板在 Java 管理页时自动切换」
- **JVM 诊断增强（P1，零新增依赖）**：`jvm_info` 新增 `samples`（1-30）× `intervalMs`（100-2000）连续采样（单次 `jstat -gcutil` 完成），返回 `gcSamples` 与 `gcDelta`（老年代使用率增长百分点、YGC/FGC 次数与耗时增量）；`thread_dump` 新增 `samples`（1-10）× `intervalMs`（200-5000）多次采样（分片睡眠并泵事件，不阻塞面板事件循环），返回 `recurring` 跨采样同栈热点线程（RUNNABLE 优先，BLOCKED 锁竞争，最多 20 条）；新增 `jfr` 工具（MCP 工具 33 → 34）：`jcmd JFR.start/dump/stop/check` 控制目标 JVM 内建 JFR（`settings=default|profile`、`durationMs` 1000-3600000 到时自动停），录制文件固定写数据目录 `jfr/`，`summary` 用 JDK `jfr summary`（JDK 11+）输出事件摘要，`path` 限制在 `jfr/` 内防路径穿越
- **查询区库 / schema 选择**：面板 SQL 查询区新增数据库下拉框（默认「（配置默认）」）与「刷新库 / schema」按钮（PostgreSQL 额外显示 schema 下拉，切换库时自动按新库重拉 schema），后台线程经 `db::load_catalog` 实时从服务器拉取列表，隧道/连接失效自动重建，不改动已保存配置；MySQL/Doris 配置默认库已被删除时降级为无默认库连接 `SHOW DATABASES`。`db_query` MCP 工具新增可选参数 `useDatabase` / `useSchema`（`db::query_via_with` 本次执行覆盖，`SET search_path` 标识符双引号包裹防注入），PG 错误信息展开服务器 message 与 SQLSTATE
- **数据库查询区 MyBatis 日志还原 SQL**：SQL 引擎（MySQL/PostgreSQL/Doris）查询卡片新增「MyBatis 日志还原 SQL」多行输入框、「解析生成完整 SQL」与「复制 SQL」按钮（`javamgr/src/mybatis.rs`）：解析 `==> Preparing:` / `==> Parameters:`（兼容时间戳/logger 前缀、SQL 折行、一次多组日志），按参数类型生成 SQL 字面量（数值原样、布尔 TRUE/FALSE、时间日期与字符串单引号包裹并转义 `'`、null → NULL，支持值中含逗号/括号），状态机跳过单引号/双引号/反引号/行注释/块注释内的 `?`，`Parameters:` 后为空直接换行、参数写在下一行（或首参数在上一行逗号结尾折行）时继续收集后续行，不丢参也不多带前导换行；参数值自身含换行时自动跨行续接（保留真实换行到 SQL 字面量，一旦闭合到 `(类型)` 后缀即停止，避免吞并后续普通日志）；参数不匹配时提示告警并保留未匹配的 `?`（无参数且无 `?` 的 SQL 不误报缺参数行）；支持全限定类型后缀（如 `java.sql.Timestamp`）与原生数组后缀；解析成功自动填入 SQL 查询输入框可直接执行，「复制 SQL」写入系统剪贴板
- **回归**：`cargo test` 125 passed（另含 2 条 `#[ignore]` 真实库用例，已在本地 MariaDB 10.11 与 PostgreSQL 16 实跑通过）；`scripts/mcp_tools_e2e.py` **125/125 PASS**；`scripts/mcp_stability.py` 20 个套件 259 场景全部 PASS（修正 Linux 夹具数据目录：子进程设 `XDG_DATA_HOME` 指向夹具的 `Library/Application Support`；更新引擎错误文案断言与 33 工具清单断言）；端到端验证 Redis/ES（本地假 RESP2/HTTP 服务端）与审计脱敏全部通过

## 0.2.0

- **日志折行改为按容器宽度自适应（放大视图 + 普通日志框）**：按 Winc 上报的面板宽度与实测字符宽度（6.93 逻辑像素/列；面板 1142 时放大视图约 157 列、两列卡片普通框约 72 列，中文/全角按 2 列）动态计算折行列数，超出边界才折行，修正此前 96 列硬上限导致右侧大片留白就提前折行的问题；续行前缀「  ↩ 」占用的 4 列已从续行正文宽度中扣除，避免续行超宽
- **放大日志视图改为自动折行 + 命中跳转**：不再按列切片（原来超宽行被截断、撑出页面横向滚动条，搜索栏会跟着左右移动）；现自动折行（续行以「  ↩ 」开头），内容完整展示、无横向滚动，移除「◀ 左移 / 右移 ▶」按钮与平移状态；搜索后显示以命中为中心的一屏窗口，「上一个 / 下一个」在全部命中之间循环跳转（头部显示「第 i / n 个匹配 · 窗口 a–b 行」）
- **修复更新插件后 Winc 面板打不开**：原地覆写安装目录下的 `javamgr` 会改写正在运行的 inode，内核加载新进程时页校验 code signature 失败（`CODESIGNING / Invalid Page`）并被 SIGKILL。新增 `scripts/install.sh`：临时文件 → sync → 启动自检 → `mv` 原子替换，杜绝半写/破坏中的二进制被 Winc 拉起
- **修复长日志展示不完整 / 停止刷新**：宿主对单个 text 节点有 100_000 字符上限，原先整份日志塞进一个节点，日志变长后节点被丢弃或 `winc/update` 被拒绝；现按行把日志切成每块 48_000 字符以内的多个文本节点（首块 id 仍为 `logview:{id}`，后续 `logview:{id}:N`），块数变化时整页重渲染，模态日志只更新被放大项目
- **新增 MCP 工具 `build_project`（编译/构建项目）**：执行 `mvn <构建参数>`，输出并入项目日志；可选 `buildArgs`（别名 `args`）覆盖本次参数，缺省使用项目 `build_args` 或全局构建参数 `clean package -DskipTests`，显式空/空白报错；与 `run_tests`/面板构建共用互斥（同项目同时只跑一个 Maven 进程）；成功返回 `started`/`buildArgs`/`state` 并写 `kind: "build"` 的 UI 信号，面板自动切换到该项目启动日志视图；MCP 工具数 18 → 19，稳定性套件新增 `build_project`（22 场景全部 PASS）
- **MCP 全工具稳定性修复（23 项测试问题 P0–P18 全部修复）**：
  - 数据文件容错：`projects.json` / `databases.json` 损坏时不再静默当作空列表，MCP 返回可读错误并把原文件保留为 `*.corrupt` 备份（禁止后续写操作覆盖丢失数据）
  - 进程生命周期：`stop_project` / `stop_all_projects` 同时终止 java 与测试/构建 mvn；`delete_project` 在测试/构建进行中同样要求 `confirm=true` 并在删除时强制清理子进程树（孤儿 mvn 修复）；`restart_project` 启动失败不再假成功；启动前校验 jar 存在
  - 解析与唯一性：项目/数据库按重名精确匹配报歧义（列出候选），`db_remove` 复用 `resolve_db` 统一 `id`/名称/大小写/唯一前缀规则；资源参数去首尾空白；新建/更新项目校验名称不重复
  - 参数校验：`optional_*` 类型错误直接报错（不再静默忽略）；`update_project` 支持空串清空字段；`create_project` / `update_project` 校验 `jar` 为文件、`jdk` 含 `bin/java`；`db_add` 端口严格 1–65535（`port`/`jumpPort`/`toPort` 不再截断回绕）；`read_logs` 非法 `level` 报错、`lines` 必须为非负整数；`delete_project` 的 `confirm` 必须为布尔值
  - 可观测性：`list_projects` 返回 `buildArgs`；`db_list` 返回数据库 `hasPassword`；`stop_project` 返回 `stoppedJava/stoppedTesting/stoppedBuild/notRunning`；`start_all_projects` 失败/跳过明细（`failed`/`skipped`）；`scan_jars` 校验目录并按 `count`/`truncated` 标明 500 上限；`run_tests` 运行中重复触发也先校验 `testArgs`；`initialize` 版本同步为 0.2.0
  - 回归：`cargo test` 72 passed、`scripts/mcp_stability.py` 237/237 PASS、`scripts/smoke.py` 与 `scripts/mcp_smoke.py` 全部通过

- **放大日志顶部空白修复 + 全量可滚动**：模态视图不再按目标行数前补空行，改为显示全部（过滤后）
  日志行（无前导空行，顶部正常贴合），历史行由日志框自身滚动条上下查看；未知页面尺寸时仍为
  `maxHeight=540`、`anchor:"end"`，已知高度时 `grow` 撑满；普通日志框同步改为「不足 26 行前补空行
  贴底、超出保留全部行」，滚动只发生在日志框内（宿主优先消费内层滚动容器的滚轮，不联动外层编辑器）
- **点击「测试」自动进入测试日志视图**：`start_test` 启动 mvn 成功后自动展开该项目日志区并切到
  测试日志视图（此前需再点「测试日志」）
- **卡片搜索增加「查询」按钮 + 回车**：输入只更新草稿（`proj_query`），点 **查询**（`proj-search-btn`）
  或在输入框按 **回车**（宿主 `winc/submit`）才把草稿生效为查询条件（`proj_applied`）；仍支持
  名称 / PID / 端口模糊匹配、清空恢复与 MCP 切视图自动清空
- **数据库列表模糊搜索 + 类型筛选**：数据库 Tab 新增搜索框（按配置名称 / 主机 IP / 端口 / 用户名
  模糊匹配，名称与主机忽略大小写子序列，主机与端口按子串）、类型下拉（全部 / mysql / postgres）、
  **查询** 与 **清空筛选** 按钮；输入草稿不改列表，按 **回车** 或点 **查询** 生效；类型筛选即时
  生效并可与关键字组合；有筛选时显示「显示 X / N 个数据库配置（类型：…）」，无匹配显示空状态；
  清空筛选同时重置关键字、生效词与类型
- **SSH 隧道跳板机密码认证**：`Tunnel` 新增 `password`（明文存本机），表单新增「跳板机密码」输入框
  （隐藏/明文切换）与 `dbf-tunnel-password-toggle`，MCP `db_add` 新增 `jumpPassword`（兼容
  `sshPassword`）；无可用密钥时经临时 `SSH_ASKPASS` 脚本（0700、不含明文、建好/超时即删）非交互
  认证，密码不进命令行并加 `-o NumberOfPasswordPrompts=1`；**修复** `tunnel_args` 把跳板机端口拼成
  `user@host:port` 被 OpenSSH 当成主机名、导致隧道 4 秒超时的问题，改为 `-p <port> <user@host>`
- **启动 / 重启前清空上一次启动日志**：`start_java` 真正启动新进程前清空内存缓冲并截断
  `<项目 id>.log`（保留文件、不删除，不追加旧日志）；经停止后自动重启（`pending_restart`）走同一
  路径；日志文件存在时视图与 `read_logs` 以文件为准（文件为空即显示空，不回显旧内存缓存）；
  单元测试每次开始仍清空重写 `<id>.test.log`；面板冒烟补启动 / 重启清空与文件保留断言
- **两列卡片布局**：项目卡片改为每行 2 张（`grow` 平分宽度），页面继续以 `width: "wide"` 自适应宽度
- **卡片模糊搜索**：Java 管理 Tab 新增搜索框与「清空搜索」按钮，实时按项目名称（忽略大小写子序列）、
  PID、端口（运行中监听端口与启动参数配置端口，数字按子串）过滤卡片；支持空格分隔多词组合；
  无匹配显示空状态提示；搜索生效时「全选」与批量启停只作用于可见卡片；无结果时不显示全选；
  MCP 信号切换日志视图时自动清空搜索，保证目标项目卡片可见
- **文档：MCP 客户端配置**：README / OVERVIEW 补充 MCP 配置说明——MCP 无需在 Winc 内配置，
  由 MCP 客户端以绝对路径 + `--mcp` 拉起同一二进制；给出通用 `mcpServers` JSON（含 `env`
  补 `JAVA_HOME`/`PATH`，因为 MCP 进程拿不到面板设置）、Windows 路径、Claude Code `-e`
  写法与自检命令
- **MCP 触发自动切换日志视图**：MCP 的 `start_project` / `run_tests` 成功后写入 `mcp-signal.json`
  （纳秒 `seq` 去重），面板轮询信号自动切回「Java 管理」Tab、展开目标项目日志区并切换到
  **启动日志视图** / 该次**单元测试日志视图**并通知；失败调用（如 java 启动失败、参数非法）不写
  信号，重复触发保持同一测试 run 的视图
- **单元测试配置隔离**：面板「测试」按钮仍使用插件设置 `testArgs`（默认 `test`）；MCP `run_tests`
  直接使用本次调用传入的 `testArgs` / `args`（缺省 `test`），不读取手动设置、不影响手动模式；
  显式空白参数报错；重复触发且测试在跑时复用现有运行（`started=false, alreadyRunning=true`，
  返回原 `runId` 与参数，不重新启动 mvn）；构建/测试仍互斥；MCP 返回
  `started` / `alreadyRunning` / `runId` / `testArgs` / `state`
- **启动 / 测试双日志视图**：项目卡片新增「测试日志」按钮，日志工具行新增「启动日志 / 测试日志」
  视图切换与当前视图提示，放大模态标题带视图后缀；每次单元测试写入 `tests/<id>.json` 运行记录
  （runId、mvn 参数、来源 `mcp`/`panel`、状态 running/passed/failed、退出码与起止时间）与
  `logs/<id>.test.log` 专用测试日志（开始清空，带时间/级别前缀及开始/结束标记行），测试视图头部
  显示状态、来源、参数与 runId；清空 / 打开日志文件按当前视图作用于对应文件，删除项目一并清理
  记录与测试日志；另一侧（MCP）更新测试记录或日志时面板自动刷新状态与输出；启动日志视图优先
  读取共享 `<id>.log`（MCP 启动的进程与被接管进程的输出也能看到）
- **MCP 稳定性**：`initialize` 回显客户端协议版本；MCP（headless）在客户端断开 stdin 后立即干净
  退出，不因运行中的子进程挂起；被接管进程退出时仅当运行记录仍指向该 PID 才清理记录；MCP 启动
  失败不留运行记录；测试记录变化触发日志视图刷新

- **放大日志不折行（按列宽切片 + 左右平移）**：放大后的模态日志视图按宿主告知的页面宽度换算每行
  列数（`modal_cols`，宽度未知时退回 130 列），超宽行截断加 `…` 不再折行；新增「◀ 左移 / 右移 ▶」
  按钮与「当前显示第 a–b 列」提示，横向平移查看被截断的列；还原时偏移归零
- **jar 卡片显示端口**：项目卡片信息行新增端口显示——运行中优先显示进程实际监听的 TCP 端口
  （轮询探测，多个端口以 `/` 分隔），未探测到时回退启动参数配置的端口（`-Dserver.port=` /
  `--server.port=` / `--port` 等），均无则显示「端口 —」
- **大幅宽屏布局 + 每行 4 个 jar**：项目卡片改为每行最多 4 张（`grow` 平分宽度），整页继续以
  `width: "wide"` 请求不限宽渲染，宽屏下一屏可见 4 个 jar 配置
- **按 Esc 还原放大日志**：放大后的日志模态视图自动聚焦声明了 `escape` 键的关键字输入框
  （`winc/focus`），按 Esc 由宿主发出 `winc/key` 即还原回原位置的固定尺寸日志框
- **数据库「测试连接」**：数据库卡片与新增/编辑表单均新增「测试连接」按钮，后台逐段探测 SSH 隧道 /
  普通代理握手 → 数据库连通与 `SELECT VERSION()`，界面展示每步 ✓/✗ 详情与总耗时；MCP 新增
  `db_test` 工具返回同样的逐段报告
- **密码可见切换**：数据库密码与代理密码输入框旁新增「显示」/「隐藏」按钮，点「显示」即切换为
  明文输入框查看已填密码（节点 id 随之切换以避免宿主在密码框类型变化时清空内容），再点「隐藏」
  切回密码框且内容保留
- **普通代理支持（SOCKS5 / HTTP CONNECT）**：数据库配置可与 SSH 隧道二选一启用普通代理，支持无
  认证与用户名/密码认证（HTTP 走 Basic）；本地回环转发对数据库驱动透明，`db_add` 支持 `proxy`
  参数，`db_query` 返回 `viaProxy`
- **日志关键字高亮**：日志视图对搜索命中的关键字以黄底黑字加粗 span 高亮（随实时刷新与暂停快照
  保持），无命中退回普通文本
- **布局调整**：普通日志框加高为固定 420px（固定 26 行），更贴近卡片底部；Java 管理 Tab 工具栏
  下方新增「日志路径」配置（默认 `logs`，支持绝对路径 / `~/...`，保存写入数据目录 `config.json`
  并即时切换落盘目录，「恢复默认 logs」一键切回，已有日志文件不迁移）
- **入口精简**：去掉状态栏「Java」文字项（不再发送 `winc/setStatus`）与面板工具栏「放大到编辑区」
  按钮；`editor` 页面仍可通过快捷键 `ctrl+alt+shift+j` 或命令面板 `page:javamgr.editor` 打开

- **多项目展开互不收起**：日志展开、参数内联编辑改为按项目独立维护（各自独立的过滤/关键字/
  暂停/草稿状态与节点 id），点击另一个 jar 的「日志」或「参数」时，已展开的项目保持原样不
  收起；收起其中一个也不影响其它项目

- **日志框固定尺寸 + 模态放大/还原**：普通日志外框固定 260px（固定 22 个物理行、`anchor: end`
  贴底），不随日志行数与窗口宽度变化；「放大」切换为整页日志模态卡片（背景隐藏），宿主告知
  页面尺寸（`pageOpened`/`pageResized`/`pageMoved` 的 `height`）时卡片与日志框以 `grow` 撑满
  屏幕，框内行数随屏幕高度换算；未拿到尺寸时退回固定 540px、38 行；「还原」回到原项目卡片内
  固定尺寸位置
- **日志查询按钮**：日志关键字过滤框旁新增「查询」按钮，按当前关键字立即重新检索并回到第 1 个
  匹配（输入框仍保留实时过滤）
- **日志刷新控制**：新增「停止日志刷新」「实时刷新日志」按钮；暂停只冻结界面显示（后台缓冲与
  落盘继续），暂停时手动过滤/级别/匹配导航仍即时更新一次
- **数据库独立 Tab + 手动配置页**：顶部改为「Java 管理 / 数据库配置」双 Tab；数据库 Tab 仅展示
  数据库连接配置（密码隐藏、不含 Java 配置项），提供新增/编辑表单（引擎联动默认端口、可选 SSH
  隧道），保存到 `databases.json`
- **查询入口按配置点击显示**：默认不显示查询框，点「选择并查询」后仅在该配置卡片内展开查询区；
  支持多语句脚本，多结果集逐段展示
- **MCP 数据库能力完善**：`db_list` 列出当前可用数据库；`db_query` 支持任意命令与脚本（`sql` /
  `command` / `script` 三选一），PostgreSQL 改用简单查询协议支持多语句与函数体，MySQL 遍历多
  结果集，工具数共 17 个
- **放大到编辑区**：声明 `editor` 页面，新增快捷键 **`ctrl+alt+shift+j`** 走内置命令
  `page:javamgr.editor`（原版宿主免补丁直接可用，状态栏保持单按钮不冗余）；面板内「放大到
  编辑区」按钮与点击状态栏文字项走新增的最小宿主请求 `winc/openPage`（仅允许打开/关闭本插件
  声明的页面，无需新权限），支持「关闭编辑区面板」还原；旧版宿主回 `-32601` 时自动提示上述
  免补丁快捷键
- 宿主 `page_column` 对 `width: "wide"` 页面去掉 1200px 上限，编辑区放大页与日志宽表格更舒展
- **复制名称**：项目卡片操作行「复制名称」按钮——把项目名放进系统剪贴板
  （macOS `pbcopy` / Windows `clip` / Linux `wl-copy`、`xclip`、`xsel`），
  删除确认框要求输入项目名时粘贴即可，免去照抄

## 0.1.0

- **数据库查询（全局，支持 SSH 隧道）**：`databases.json` 配置库列表（明文本机存储），
  面板「数据库」区块选库、输入 SQL、表格展示结果（SELECT 返回表格，写语句/DDL 返回
  影响行数）；引擎支持 **mysql 与 postgres**（`db_add` 的 `kind` 参数，别名 pg/pgsql）；
  隧道经 `ssh -L`（跳板机 user@host、端口、私钥、目标 host:port），进程生命周期由插件管理
  （退出回收）；MCP 工具 `db_list` / `db_query`（任意 SQL）/ `db_add` / `db_remove`
- **双侧实时同步**：面板进程监视 projects.json（500ms），MCP 的注册 / 修改 / 删除
  实时出现在面板；MCP 每次工具调用前也重读，反向同样实时
- **单元测试**：面板「测试」按钮与 MCP `run_tests` 工具——`mvn <测试参数>`
  （设置 testArgs，默认 test），输出并入项目日志，完成 / 失败通知；同一项目
  构建与测试互斥（同时只跑一个 Maven 进程）
- **参数编辑改为面板内联多行输入框**：原单行对话框无法放大（Winc 组件，插件不可调），
  现改为卡片内两个多行输入框（JVM 参数 / 程序参数）+ 保存 / 取消
- **入口收敛到状态栏**：侧栏与标签栏不再有任何入口；状态栏两件套——
  「层叠」按钮（打开文件后显示）+ **常驻文字项**（「Java」/「● Java N」，不受打开文档
  影响，进程因此免于空闲回收、时刻在线）；另有全局键位 **ctrl+alt+j** 直开面板
  （任何状态可用，含起始页）。点常驻文字项会提示打开方式（插件协议无「打开页面」
  请求，无法点击直达）
- 面板以标签页打开（无侧栏/收缩栏形态）
- **扫描 Winc 目录注册**：面板「扫描目录」按钮——收集 Winc 当前打开的全部目录
  （主工作区 + 附加目录，跟随 `winc/foldersChanged` 实时更新）下的 jar，快速面板选择
  单个注册或「全部注册」，已注册的带标注；多项目工作区一次纳管
- 项目面板：注册 jar（多选对话框）、状态红绿灯（● 运行 / ◐ 进行 / ○ 停止 / ✗ 失败）、
  批量勾选与批量启停
- **JVM 参数**：每个项目可配 JVM 参数（`-Xmx512m -Dfoo=bar`），拼在 `-jar` 之前；
  面板「参数」按钮分两步编辑（JVM 参数 → 程序参数），卡片信息行展示
- 启动 / 停止 / 重启：幂等启动、进程树终止（Unix 进程组 SIGTERM → 3 秒 SIGKILL；
  Windows `taskkill /T /F`）、重启原子组合
- 实时日志：stdout / stderr 合并捕获、UTF-8 / GBK 按行判定解码、级别与关键字过滤、
  落盘轮转（10 MiB × 2）、编辑器内查看全文
- JDK：扫描 JAVA_HOME 与系统安装目录，快速面板绑定
- Maven：构建按钮，输出并入项目日志，完成 / 失败通知
- 设置：默认 JDK、Maven 程序、构建参数
- **MCP 模式**（`--mcp`）：stdio 版 MCP 服务器，12 个工具（项目增删查改、启停、日志、
  JDK 列表、目录扫描），供 Claude Code 等 Agent 全管控；与 GUI 插件共享数据与运行记录
- **运行记录重识别**：启动的 java 进程写入 `runs/<id>.json`，重启编辑器或 MCP 后
  跨进程接管显示与停止
