# Java Manager for Winc

把 [javamgr](https://github.com/Yuzuru0822/javamgr) 的核心能力搬进 Winc 编辑器：注册可执行 jar、
红绿灯启停、杀进程树、Maven 构建、实时日志。主进程用 **Rust** 编写（单二进制、零运行时依赖），
与编辑器之间走 Winc 代码插件协议（Content-Length 分帧的 JSON-RPC，stdio）。

对应关系（javamgr → 本插件）：

| javamgr 功能 | 本插件 |
| --- | --- |
| 项目面板（卡片 / 状态红绿灯 / 排序） | 「Java 管理器」页面：卡片列表 + 状态圆点 + 批量勾选 |
| 启动 / 停止 / 重启（幂等、杀进程树） | 启动 / 停止 / 重启按钮；Unix 杀进程组，Windows `taskkill /T /F`，3 秒超时强杀 |
| stdout 捕获 + 级别过滤 + 关键字检索 | 内嵌日志区：固定尺寸（420px，不足 26 行补空行贴底、超出保留全部行由框内滚动条查看）+ 级别/关键字过滤/查询按钮 + 命中关键字高亮 + 放大模态（撑满屏幕、显示全部日志行不补空行、按列宽切片不折行 + 左右平移，尺寸未知时 540px） /还原 + 停止/恢复实时刷新 |
| 日志拦截与落盘 | 实时输出经子进程 stdout/stderr 管道捕获（16 KiB 读块 + 有界队列背压 + 单行 64 KiB 截断 + 退出 500 ms 排空，见「日志拦截」）；同时落盘 `logs/<项目id>.log`（时间戳 + 级别前缀），可在顶部「日志设置」中开关落盘（`config.json` 的 `persistLogs`，默认开）并改目录（`logDir`），10 MiB 轮转，保留 2 份（暂停刷新只冻结界面，后台照常记录落盘）。文件用于进程退出后 / 跨 MCP 会话回看、接管进程（管道无法重挂）、`read_logs` 游标与全量过滤、「打开日志文件」 |
| JDK 扫描与绑定 | 「JDK」按钮：扫描 JAVA_HOME / 系统目录，快速面板选择绑定 |
| Maven 管理 + 构建 | 「构建」按钮：`mvn <构建参数>`，输出并入项目日志，完成 / 失败通知 |
| 扫描导入 jar | 「注册 jar」：系统文件对话框多选 jar，去重注册；MCP 侧另有 `scan_jars`（递归目录） |
| **内嵌 MCP（34 工具，Agent 全管控）** | **同一二进制的 `--mcp` 模式**：stdio 版 MCP 服务器，34 个工具（见下）；每次调用写审计日志 `mcp-audit.jsonl` |
| 退出策略 keep + runs.json 重识别 | 同语义：退出不杀 java；`runs/<id>.json` 记 PID，重启后**跨进程重识别接管** |

## 界面与交互（三 Tab + 编辑区放大）

页面顶部是原生三 Tab：**「Java 管理」**、**「数据库配置」** 与 **「MCP 审计」**。

- **日志固定尺寸与模态**：日志外框固定高度 420px（`anchor: "end"` 贴底）：内容不足 26 个物理行时
  顶部补空行维持框高；超过 26 行时**保留全部行**，由日志框自带的纵向滚动条在框内滚动查看（宿主
  优先消费内层滚动容器的滚轮，滚动日志不会带动外层编辑器页面）。点 **「放大」** 整页切换为日志
  模态卡片（背景面板暂时收起）：按宿主告知的页面高度用 `grow` 撑满屏幕（尚未拿到页面尺寸时退回
  固定 540px），**显示全部（过滤后）日志行且不再前补空行**，顶部不会出现多余空白，历史行全部可
  通过日志框滚动条查看；并自动聚焦模态关键字输入框——直接按 **Esc** 即可还原；点 **「还原」**
  回到原项目卡片内固定尺寸的日志框。**放大视图与普通日志框都按容器实际宽度自适应折行**：根据
  Winc 上报的面板宽度与卡片列数换算可用列数（按实测标定：等宽字符 6.93 逻辑像素，面板宽 1142
  时放大视图约 157 列、两列卡片普通框约 72 列；中文/全角按 2 列计），**内容超出边界才折行**（续行以
  「  ↩ 」开头，续行正文自动扣掉前缀占用的 4 列），不截断也不撑出横向滚动（搜索栏不被左右带动）；
  搜索关键字后用 **「上一个 / 下一个」** 按钮在命中行之间跳转（首尾循环），命中超过一屏时以命中
  行为中心显示一屏窗口（`▶ ` 标记当前命中，头部显示「第 i / n 个匹配 · 窗口 a–b 行（共 N 行）」）。
- **点击「测试」自动进入日志**：点项目卡片的「测试」按钮后，自动展开该项目日志区并切到**测试日志
  视图**（实时显示本次测试输出与状态），无需再手动点「测试日志」。
- **jar 卡片显示端口**：卡片信息行在名称后显示端口——运行中优先显示进程实际监听的端口（多个用
  `/` 分隔），否则回退启动参数里的 `-Dserver.port=` / `--server.port=` / `--port` 等配置，均无时
  显示「端口 —」。
- **自适应卡片布局**：项目卡片列数随页面宽度自动变化（`card_cols`：每列至少约 460px，
  宽度未知时按 2 列，上限 3 列）——1142 宽面板 2 列、约 956 宽以下 1 列、约 1650 宽以上 3 列；
  每张卡片 `grow` 平分行宽，页面以 `width: "wide"` 铺满。宿主 `winc/pageResized` 缩放窗口时
  普通视图与放大视图都会重绘，即时重排列数、重算日志折行列数与模态行数；日志关键字输入框
  `grow` 撑满工具行剩余宽度（原版 Winc 宽页上限 1200px，去上限补丁版与编辑区等宽，见「已知限制」）。
- **卡片模糊搜索**：Java 管理 Tab 工具栏下方有搜索框、**「查询」** 按钮与「清空搜索」按钮：输入
  只更新草稿，点 **「查询」** 或在输入框按 **回车** 才生效，按 **项目名称 / PID / 端口**（运行中
  实际监听端口与启动参数配置端口）过滤卡片：名称按忽略大小写的子序列匹配（`boot` 命中
  `spring-boot-app`），PID 与端口按数字子串匹配（`80` 命中 `8080`）；空格分隔多词可组合
  （如 `订单 9092`）；无结果时显示空状态提示；搜索生效时「全选」与批量启动/停止只作用于当前
  可见卡片；MCP 触发启动/测试切视图时自动清空搜索，保证目标项目可见。
- **日志设置（落盘开关 + 日志目录）**：Java 管理 Tab 工具栏末尾有 **「日志设置」** 按钮，点开后
  在搜索行下方展开一张卡片（默认收起，不占主操作区），包含：
  - 复选框 **「保存日志文件到磁盘」**（`config.json` 的 `persistLogs`，缺省 `true`，旧配置无此字段
    按开启兼容）。关闭后日志仍经 stdout/stderr 管道实时进入内存缓冲（每项目最近 2000 行），
    但不写 `logs/<id>.log` / `logs/<id>.test.log`、不读旧文件；页底说明切为「日志仅保留内存」，
    日志区「打开日志文件」与日志目录按钮置灰，点「打开日志文件」只提示不打开；`read_logs` 运行
    日志自动回退内存缓冲，测试日志返回 `missing=true`。
  - **日志目录**：默认 `logs`（相对数据目录），可填绝对路径或 `~/...`；「保存路径」校验可写后写入
    数据目录 `config.json` 并切换各项目日志落盘目录（已有日志文件不迁移），「恢复默认 logs」一键
    切回。关闭落盘时该行按钮置灰。
  实时输出本身走 stdout/stderr 管道捕获（不依赖该目录）；落盘配置控制的是**落盘文件**位置——
  进程退出后回看、接管进程日志、`read_logs` 扫描、「打开日志文件」都读这里（见「日志拦截」一节）。
- **启动 / 重启前清空上次启动日志**：真正启动或重启项目前，清空内存缓冲并把 `<项目 id>.log`
  截断为空（**保留文件、不删除**），本次输出从头写入，不追加旧日志；文件存在但为空时界面与
  `read_logs` 以文件为准，不回显旧内存缓存。单元测试日志每次开始测试同样清空重写。
- **日志检索与高亮**：级别下拉 + 关键字输入框（输入即实时过滤），输入框旁有 **「查询」** 按钮，点击按
  当前关键字重新检索并回到第 1 个匹配；有关键字时提供「上一个 / 下一个」匹配导航。命中的关键字
  在日志视图中以黄底黑字加粗高亮显示（富文本 span，随实时刷新自动保持，暂停时也保持）。
- **暂停 / 恢复实时刷新**：日志区提供 **「停止日志刷新」** 与 **「实时刷新日志」** 两个按钮。
  暂停只冻结界面显示（后台缓冲与磁盘日志继续记录，不丢日志）；暂停期间手动改级别/关键字/
  上下匹配仍会立即重算一次视图；点「实时刷新日志」立即恢复实时推送。
- **放大到编辑区（编辑区页面）**：`plugin.json` 声明了 `editor` 页面后，Winc 自动注册
  内置命令 `page:javamgr.editor`，可通过快捷键 **`ctrl+alt+shift+j`**（或命令面板执行
  `page:javamgr.editor`）打开独立的编辑区标签页（标题「Java 管理器（编辑区）」），点
  **「关闭编辑区面板」**（或直接关标签）即还原。状态栏只保留一个层叠图标按钮（不再有第二个
  按钮，也没有「Java」文字项）；面板工具栏不再放「放大到编辑区」按钮，避免冗余入口。
- **数据库独立 Tab**：只展示数据库配置（引擎、host:port、库名、用户、密码隐藏、隧道状态），
  不含任何 Java 配置项。
  - **手动配置**：「新增数据库配置」/「编辑配置」打开表单（名称、引擎 mysql/postgres/doris/redis/es 联动默认
    端口 3306/5432/9030/6379/9200、主机、端口、用户（Redis / ES 可留空）、密码隐藏输入、库名
    （按引擎切换：SQL 引擎「数据库名」、Redis「库号 0–15」、ES「默认索引」）、可选 SSH 隧道参数或普通代理参数），
    密码框与代理密码框旁有 **「显示」/「隐藏」** 按钮可切换明文查看；「保存配置」落盘
    `databases.json`，支持原位修改与删除。
  - **测试连接**：数据库卡片与配置表单均有 **「测试连接」** 按钮，后台逐段探测并返回分步报告
    （SSH 隧道 / 普通代理握手 → 数据库连通与版本探测：SQL 引擎 `SELECT VERSION()`、Redis `PING` + `INFO server`、ES `GET /`），Redis / ES 同样支持 SSH 隧道与普通代理，UI 内显示每步 ✓/✗ 与耗时。
  - **普通代理（SOCKS5 / HTTP CONNECT）**：与 SSH 隧道二选一；支持无认证与用户名/密码认证
    （HTTP 代理走 Basic），代理视角的目标地址即配置的数据库 host:port。
  - **SSH 隧道与跳板机密码**：表单新增「跳板机密码」输入框（隐藏/明文切换，同样有「显示」/「隐藏」
    按钮），保存为 `Tunnel.password`；未配置可用密钥时经临时 `SSH_ASKPASS` 脚本把密码非交互地交给
    `ssh`（不依赖 sshpass，脚本权限 0700、内容不含明文、认证成功/失败后立即删除），密码不出现在
    命令行；跳板机端口改用 `ssh -p` 传递，修复此前 `user@host:port` 写法被 OpenSSH 误当主机名
    导致隧道 4 秒超时的问题。MCP `db_add` 新增 `jumpPassword` 参数。
  - **数据库搜索与类型筛选**：数据库 Tab 顶部有搜索框、类型下拉（全部 / mysql / postgres / doris / redis / es）、
    **「查询」** 按钮与「清空筛选」按钮。搜索按 **配置名称 / 主机 IP / 端口 / 用户名** 模糊匹配
    （名称与主机忽略大小写子序列、主机与端口按数字/字符子串）；输入只更新草稿，按 **回车** 或点
    **「查询」** 才生效；类型下拉选择后即时筛选，可与关键字组合；有筛选时显示「显示 X / N 个
    数据库配置（类型：…）」，无匹配显示空状态提示；「清空筛选」同时重置关键字、生效词与类型。
  - **查询入口按需显示**：默认不显示查询区；只有点击某个数据库卡片上的 **「选择并查询」** 后，
    才在该卡片内展开 SQL/脚本输入框与结果表（再次点击或「收起查询」即隐藏）。支持多语句脚本并
    按语句展示多个结果集。**库 / schema 选择**：SQL 输入框上方有「数据库」下拉框与「刷新库 / schema」
    按钮——下拉默认是「（配置默认）」，刷新后列出服务器当前实际库名（PostgreSQL 另有 schema 下拉，
    切换数据库时自动按新库重拉 schema 列表）；刷新在后台线程执行，连接断开或隧道失效会自动重建；
    选中某项后**本次执行**临时切换到该库 / `search_path`，不改动已保存的配置。配置里的默认库若在
    服务器上已被删除，MySQL/Doris 的刷新会降级为不带默认库连接 `SHOW DATABASES`，仍能刷出新库。
    **MyBatis 日志还原 SQL**：SQL 引擎查询区内置「MyBatis 日志还原 SQL」区块——直接粘贴
    `==>  Preparing: SELECT ... WHERE id=?` 与 `==> Parameters: 1(Integer)`（可带时间戳/logger 前缀、
    多行 SQL 折行、**参数值自身含换行**（跨行拼接保留换行，参数闭合后自动停止不吃后续日志）、一次多组 SQL），点「解析生成完整 SQL」后把 `?` 替换成带引号/转义的完整可执行 SQL
    （支持数值（含 BigDecimal/BigInteger）、布尔、日期时间（Date/LocalDateTime/Timestamp 等）、null（含 `null(Object)`/`null(VARCHAR)`）、字符串/UUID/枚举/Character 与 JDBC 类型后缀（VARCHAR/BIGINT 等）、字符串内逗号/括号/单引号转义，自动跳过字符串/双引号/反引号/注释里的
    `?`；参数数量不匹配在解析提示中给出告警并保留多余 `?`），结果自动填入下方 SQL 输入框可直接执行，也可点
    **「复制 SQL」** 一键复制到系统剪贴板（macOS `pbcopy` / Windows `clip` / Linux `wl-copy`、`xclip`、`xsel`）。
    查询区面向 SQL 引擎（MySQL / PostgreSQL / Doris）；Redis 与
    Elasticsearch 卡片展开后显示对应提示，查询/操作请用 MCP 工具（`redis_command` / `redis_eval` /
    `es_search` / `es_request`）。

## Agent 接入（MCP）

主进程二进制自带 MCP 服务器（stdio 行分帧），与 Winc 面板插件共享同一份数据目录
（`projects.json` / `databases.json` / `runs/` / `tests/` / `logs/`）。**MCP 不需要在 Winc 里配置**：
插件清单不声明 MCP，Winc 设置里也没有对应项；由外部 MCP 客户端直接把同一二进制作为 stdio
服务器拉起即可，面板与 MCP 可以同时运行、数据实时互通。

### 前置条件

- 二进制路径（任选其一，必须是**绝对路径**，MCP 客户端的工作目录不可控）：
  - 已安装插件：`~/Library/Application Support/winc/plugins/hlr-hoop.javamgr/.winc-bin/javamgr`
    （Windows 为 `<Winc 数据目录>\plugins\javamgr\bin\windows\javamgr.exe`，Linux 为
    `.../plugins/hlr-hoop.javamgr/.winc-bin/javamgr`，以实际安装位置为准）
  - 仓库构建产物：`javamgr/target/release/winc-javamgr`
- 启动参数必须是 `--mcp`（缺省则按 Winc 代码插件协议运行，等不到宿主握手）
- 环境变量：MCP 进程不经过 Winc 的 `initialize`，**读不到面板插件设置里的默认 JDK / Maven
  程序 / 构建参数**。`start_project`、`run_tests` 用到的 `java`、`mvn` 取自 MCP 进程的
  `JAVA_HOME` 与 `PATH`（JDK 也可在 `create_project` 时用 `jdk` 显式指定）。由桌面客户端
  （Claude Desktop、Cursor 等）启动的子进程往往拿不到 shell 里的 `PATH`，建议在 MCP 配置的
  `env` 中补全（见下方示例）。

### 通用配置（`mcpServers` JSON）

适用于 Claude Desktop、Cursor、Windsurf、WorkBuddy（`~/.workbuddy/mcp.json`）等采用
`mcpServers` 格式的客户端：

```json
{
  "mcpServers": {
    "javamgr": {
      "command": "/Users/<you>/Library/Application Support/winc/plugins/javamgr/bin/macos/javamgr",
      "args": ["--mcp"],
      "env": {
        "JAVA_HOME": "/Library/Java/JavaVirtualMachines/temurin-8.jdk/Contents/Home",
        "PATH": "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin"
      }
    }
  }
}
```

Windows（`command` 里的反斜杠需双写）：

```json
{
  "mcpServers": {
    "javamgr": {
      "command": "C:\\Users\\<you>\\AppData\\Roaming\\winc\\plugins\\javamgr\\bin\\windows\\javamgr.exe",
      "args": ["--mcp"]
    }
  }
}
```

`env` 可省略（进程会继承客户端环境）；省去 `JAVA_HOME`/`PATH` 时，`start_project` 要求系统
PATH 上能找到 `java`，`run_tests` 要求能找到 `mvn`。

### Claude Code

```sh
claude mcp add javamgr -- "$HOME/Library/Application Support/winc/plugins/javamgr/bin/macos/javamgr" --mcp
```

需要固定 JDK/PATH 时加 `-e`：

```sh
claude mcp add javamgr \
  -e JAVA_HOME=/Library/Java/JavaVirtualMachines/temurin-8.jdk/Contents/Home \
  -e PATH=/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin \
  -- "$HOME/Library/Application Support/winc/plugins/javamgr/bin/macos/javamgr" --mcp
```

### 自检

```sh
printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"cli","version":"0"}}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' \
  | "$HOME/Library/Application Support/winc/plugins/javamgr/bin/macos/javamgr" --mcp
```

输出里应出现 `"name":"javamgr"` 与 `"tools":[...]`（34 个）；stdin 关闭后进程立即干净退出。
端到端回归可跑：
- `python3 -I scripts/mcp_smoke.py plugins/javamgr/.winc-bin/javamgr`（协议层 + 面板同步冒烟）
- `python3 -I scripts/mcp_stability.py <二进制> <套件...>`（协议层 + 19 个原有工具的 259 场景稳定性套件）
- `python3 scripts/mcp_tools_e2e.py [二进制]`（**34 个工具逐项真实调用**，125 项断言：真实 Java 进程 +
  本地假 Redis / 假 Elasticsearch / 假 mvn，含 wait_project 日志/端口/退出、JVM 诊断、5 引擎数据库、
  Redis/ES 客户端与审计脱敏；全部写临时数据目录，不碰真实数据）

34 个工具分五组：

- **项目与进程（12）**：`list_projects`（含端口 / 测试状态 / 最近测试时间）/ `create_project` /
  `update_project` / `delete_project` / `start_project` / `stop_project` / `restart_project` /
  `start_all_projects` / `stop_all_projects` / `build_project` / `run_tests` / `scan_jars`
- **日志与观测（5）**：`read_logs` / `wait_project` / `health_check` / `get_test_report` / `get_audit_log`
- **JVM 诊断（6）**：`jvm_info` / `thread_dump` / `heap_histo` / `diagnose` / `jfr` / `list_java_processes`
- **数据库与中间件（10）**：`db_list` / `db_test` / `db_query` / `db_add` / `db_remove` /
  `db_version` / `redis_command` / `redis_eval` / `es_search` / `es_request`
- **环境（1）**：`list_jdks`

- `build_project`：编译/构建项目（`mvn <构建参数>`，输出并入项目日志）。参数 `project` 必填；`buildArgs`
  （或别名 `args`）指定本次构建参数，缺省使用项目 `build_args`（项目为空时回落全局构建参数
  `clean package -DskipTests`）；显式空/空白参数报错。与 `run_tests`、面板「构建」按钮共用互斥
  （同一项目同时只运行一个 Maven 进程，构建/测试互斥）；成功返回 `started` / `buildArgs` /
  `state`（`building`），并写 `mcp-signal.json`（`kind: "build"`）；面板在「Java 管理」Tab 时
  自动切换到该项目的**启动日志视图**（在其它 Tab 时只提示、不切换）；构建输出用 `read_logs` /
  `wait_project` 轮询或等待。

- `run_tests`：运行单元测试（`mvn <测试参数>`）。测试配置直接由本次调用的 `testArgs`（或 `args`）
  决定（缺省 `test`），**不读取面板手动设置**且不影响面板「测试」按钮；成功启动后返回
  `started` / `alreadyRunning` / `runId` / `testArgs` / `state`；测试已在运行时重复触发复用当前运行
  （`started=false, alreadyRunning=true`，返回原 `runId` 与参数）；显式空白参数报错且不写信号。
  MCP 触发 `start_project` / `restart_project` / `build_project` / `run_tests` 后，**仅当面板当前在
  「Java 管理」Tab** 时自动展开对应项目的**启动日志视图** / 该次**测试日志视图**（失败调用不切换）；
  面板在「数据库配置」「MCP 审计」等其它 Tab 时不切 Tab、不展开日志、不动当前模态/过滤状态，只刷新
  后台数据并提示「当前在其它 Tab，未切换日志视图」。
- 面板点「测试」后同样自动展开并切到该次**测试日志视图**。单元测试同时写运行记录
  `tests/<id>.json` 与专用测试日志 `logs/<id>.test.log`；项目卡片「测试日志」按钮与日志区
  「启动日志 / 测试日志」按钮可随时切换双视图（头部显示状态、来源、mvn 参数与 runId；
  清空 / 打开日志文件按当前视图作用于对应文件）。

- `read_logs`：读取项目日志（逐行流式扫描，不再把整个 10 MiB 文件读进内存）。参数 `source`
  为 `runtime`（默认，`logs/<id>.log`，含启动/构建/测试输出）或 `test`（仅测试日志
  `logs/<id>.test.log`）；`level`（INFO/WARN/ERROR）、`keyword` 过滤；`lines` 默认 100、最大 1000。
  传 `sinceSeq` 从指定行号增量拉取（返回 `totalLines` / `nextSeq`，Agent 可凭游标只读新增行，
  不必重复读同一批）。文件缺失时 `missing=true`（运行日志回退内存缓冲，测试日志附 `note`）。

- `wait_project`：替代反复轮询的等待原语。参数 `project` 必填，可选 `logPattern`（日志出现该子串，
  忽略大小写）、`port`（TCP 可连接）、`untilExit`（等进程退出，如测试/构建结束）、
  `timeoutSeconds`（默认 30，最大 120）。默认按配置端口或实际监听端口等待；返回 `ok` / `matched` /
  `timedOut` / `elapsedMs` / `state` / `pid` / `alive` / `ports` / `configuredPort` / 日志尾部 `tail`。

- `health_check`：探测项目是否真的可用——进程存活、监听/配置端口可连；传 `httpPath`（如
  `/actuator/health`）时再对自动探测到的端口发一次 HTTP GET，返回状态码与耗时；`expectStatus`
  指定期望状态码（缺省 2xx/3xx 成功），`timeoutMs` 默认 3000、最大 10000。返回 `healthy` 与各项明细。

- `get_test_report`：取单元测试结果——`tests/<id>.json`（状态/退出码/耗时/runId/mvn 参数）+
  解析 `target/surefire-reports/TEST-*.xml`：汇总 `tests` / `failures` / `errors` / `skipped` /
  `timeSeconds`，并列出失败/错误用例的类名、方法名、断言消息、异常类型（最多 100 条，附总数）。

- `get_audit_log`：读取 MCP 调用审计（`<数据目录>/mcp-audit.jsonl`）：时间、客户端
  （`clientInfo.name/version`）、工具名、脱敏参数、成败、耗时与错误信息；`limit` 默认 50、最大 500，
  `tool` 过滤工具名。

- `db_list`：列出当前可用数据库配置（id、名称、引擎 `kind`（mysql/postgres/doris/redis/es）与
  `kindLabel`、host、端口、用户、库名、`hasPassword`（仅是否设置，不回显密码）、SSH 隧道或普通代理
  摘要）。
- `db_test`：测试指定数据库连接（参数 `database` 名称或 id），返回 `ok` / `route`
  （`direct` / `ssh` / `proxy`）/ `routeLabel` / `elapsedMs` 与逐段 `steps`（每步 `name` /
  `ok` / `detail`）。Redis 走 `PING` + `INFO server`、ES 走 `GET /` 探测版本，两者都可经 SSH 隧道
  或普通代理。
- `db_query`：执行任意数据库命令及多语句脚本。参数 `database`（名称或 id）必填，命令文本可传
  `sql`、`command` 或 `script` 任一字段（按此顺序取第一个非空值）。MySQL/PostgreSQL/Doris 走 SQL：
  PostgreSQL 支持多语句与 `$$` 函数体，MySQL 开启多语句遍历结果集。单语句兼容原返回字段
  （`columns` / `rows` / `affected` / `truncated`），并返回 `engine`；多结果时额外返回
  `statementCount` 与 `results` 数组（每个结果集含 `index` / `columns` / `rows` / `affected` /
  `truncated`，每集最多 100 行），并返回 `viaTunnel` / `viaProxy` 标识链路。Redis 配置下 `db_query`
  把命令文本按空格拆分后当一条 Redis 命令执行（FLUSHALL/SHUTDOWN/CONFIG SET 等破坏性命令须
  `confirm=true`）；ES 配置返回指引，改用 `es_search` / `es_request`。可选参数 `useDatabase`
  （本次临时连接的库名，MySQL/Doris 库名或 PostgreSQL dbname）与 `useSchema`（PostgreSQL 连接后先
  `SET search_path`）用于临时换库 / 换 schema 执行而不改配置，返回中会回显实际使用的覆盖值；
  PostgreSQL 执行失败时错误信息包含服务器返回的具体原因与 SQLSTATE。
- `db_add` / `db_remove`：新增（`kind` 支持 `mysql`（默认）/ `postgres` / `doris` / `redis` / `es`，
  接受 `pg`、`pgsql`、`apache-doris`、`dorisdb`、`elasticsearch` 别名；缺省端口
  3306/5432/9030/6379/9200；`jump` SSH 隧道或 `proxy` 普通代理 `socks5|http`，两者互斥；
  `port`/`jumpPort`/`toPort` 须为 1–65535 整数；mysql/postgres/doris 必须带 `user`，
  redis（ACL）/ es（匿名或 Basic）可留空；Redis 的 `database` 填数字库号 0–15，ES 的 `database`
  可填默认索引）与删除数据库配置（与 `db_test`/`db_query` 共用解析规则：id、精确名、忽略大小写/
  唯一前缀；同名配置报歧义）。
- `db_version`：任一数据库配置的服务端版本——MySQL/Doris 用 `SELECT VERSION()`、PostgreSQL 用
  `version()`；Redis 用 `INFO server`（version/mode/os/archBits/tcpPort/uptimeSeconds/dbSize/role/
  connectedSlaves/keyspace）；Elasticsearch 用 `GET /`（version/luceneVersion/buildFlavor/clusterName/
  clusterUuid/nodeName/tagline）。经 SSH 隧道/代理时附 `viaTunnel` / `viaProxy`。
- `redis_command`：在 Redis 配置上执行一条命令（`command` 传命令行字符串，支持双引号，如
  `HGETALL cfg`；或 `args` 传字符串数组，优先）。返回解析后的 JSON 结果；破坏性命令
  （FLUSHALL/FLUSHDB/SHUTDOWN/DEBUG/SLAVEOF/REPLICAOF/SWAPDB/MONITOR/MIGRATE/RESET、
  CONFIG SET/RESETSTAT/REWRITE、SCRIPT FLUSH、CLIENT KILL、ACL SETUSER/DELUSER 等）必须
  `confirm=true`。
- `redis_eval`：在 Redis 配置上执行 Lua 脚本（`script` 走 EVAL；传 `sha` 走 EVALSHA）；`keys` /
  `args` 字符串数组自动拼成 `numkeys` 与 ARGV。
- `es_search`：在 ES 配置上检索（`POST /{index}/_search`）。`index` 可省（用配置的默认索引或全部
  索引，支持 `logs-*`、`a,b` 表达式）；`body` 传完整请求体（JSON 字符串，优先），或 `query`
  （query 对象 JSON）或 `queryString`（Lucene 查询串，如 `level:ERROR AND service:pay`）；
  `size` 默认 10、最大 200，`from` 默认 0、最大 100000。
- `es_request`：对 ES 发任意 HTTP 请求（GET/POST/PUT/DELETE/HEAD/PATCH），如 `GET /_cat/indices?format=json`、
  `GET /{index}/_mapping`、`GET /{index}/_count`；返回 HTTP 状态与响应体（JSON 自动解析）。
  方法、路径均做校验（路径须以 `/` 开头，禁止空白与 `#`）。

### 日志拦截（参考 openidea 的进程输出管线）

javamgr 的实时日志来自子进程 **stdout / stderr 管道捕获**（与 IDE 的运行面板同源），不是去 tail
Spring Boot 的日志文件。`javamgr/src/logpipe.rs` 按 openidea `crates/ide-run/src/process.rs` 的
思路重写了这条管线：独立读取线程以 16 KiB 块从管道读取字节 → 有界队列（64 块，约 1 MiB，
写满即对读取端形成背压，避免日志洪峰撑爆内存）→ 单泵线程按行切分、逐行解码（`logbuf::decode_line`
先试 UTF-8，失败回退 GBK，跨块半个汉字会拼完整）→ 写入项目日志缓冲并落盘；单行上限 64 KiB，超长
截断并附 ` …[单行超 64KB 已截断]`；进程退出后先排空管线（最多等 500 ms）再发 `Exited`，不会丢
退出前最后几行。

**为什么还保留 `logs/` 落盘与「日志设置」**：实时管道解决的是「进程活着时立刻看到」，
落盘解决的是「记下来能回查」——两者不重复：

1. **退出后 / 跨会话回看**：进程退出、MCP 会话结束或面板重开后，内存缓冲（每项目 2000 行）已清空，
   只有 `logs/<id>.log` 还能读；`read_logs` 的过滤/游标扫描也以文件为准。
2. **接管（adopted）进程**：javamgr 重启后按 `runs/<id>.json` 重识别上次启动的 java 进程，管道由
   原会话持有、无法重挂，这类进程没有实时增量，历史日志只能从文件看。
3. **测试日志**：`logs/<id>.test.log` 是独立文件，测试日志视图与「打开日志文件」都按它工作。
4. **全量而不只是尾部**：内存缓冲只留最近 2000 行，文件保留本次运行全部输出（10 MiB 轮转、保留
   2 份），「打开日志文件」可在编辑器里查全文。
5. **可配置落盘位置与开关**：`config.json` 的 `logDir` 让重定向/共享盘/清理策略由用户决定
   （默认 `logs`，数据目录下即可用）；`persistLogs`（顶部「日志设置」卡片的「保存日志文件到磁盘」）
   可完全关闭落盘、只保留内存日志。

### 审计日志（三种查看方式）

每次 `tools/call` 结束后追加一行 JSON 到 `<数据目录>/mcp-audit.jsonl`：`ts` / `client`
（`clientInfo.name/version`）/ `tool` / `ok` / `durationMs` / `args` / `error`（失败时）。`args` 脱敏：
键名含 `pass` / `secret` / `token` 的值替换为 `***`，`proxy` 串里的密码打码，超 2000 字符的字符串
只留头尾。审计写失败不影响工具结果；文件超过 5 MiB 轮转为 `mcp-audit.1.jsonl`。

查看方式：

1. **面板第三个 Tab「MCP 审计」**：切到该 Tab（或点「刷新记录」）时读取最近 100 条，表格列：
   时间（UTC）、客户端、工具、结果（✓ 成功 / ✗ 失败）、耗时、参数 / 错误摘要（参数为脱敏后的紧凑
   JSON，失败时显示错误文案，超长截断）；顶部显示审计文件路径与条数，**「打开审计文件」** 可在
   编辑器中打开原始 JSONL。
2. **MCP 工具 `get_audit_log`**：给 Agent 自己查（`limit` 默认 50、最大 500，`tool` 过滤）。
3. **直接读文件** `<数据目录>/mcp-audit.jsonl`（及轮转档 `mcp-audit.1.jsonl`）。

### JVM 诊断（不新增运行时依赖）

全部通过外部短命进程采集（`jstat` / `jcmd`，从项目绑定的 JDK 或 `JAVA_HOME` / `PATH` 查找，缺工具
时明确报「JRE 缺工具」），javamgr 自身只在采集期间持有 KB 级缓冲区，采集后进程即退出：

- `jvm_info`：`jstat -gcutil`（不触发 GC、不 STW）+ `jcmd VM.flags` / `VM.version`，返回 Java 版本、
  VM 参数、最大堆（解析 `-XX:MaxHeapSize=`）与各代使用率/GC 次数与累计耗时。JRE 缺 `jcmd` 时退回
  `jstat` 结果并给出 `gcNote`。可选 `samples`（1-30）与 `intervalMs`（100-2000）连续采样：返回
  `gcSamples`（每个采样点）与 `gcDelta`（老年代使用率增长百分点、YGC/FGC 次数与耗时增量，
  持续增长且 FGC 不涨时有内存泄漏倾向）；`samples × intervalMs` 不超过 30 秒。
- `thread_dump`：`jcmd <pid> Thread.print -l`（8 秒超时、4 MiB 上限）。返回线程总数、按状态统计、
  死锁检测与死锁链；默认只列 BLOCKED 线程与名称命中 `filter` 的线程（`all=true` 给全部），
  `maxThreads` 默认 40（最大 200）、`maxFrames` 默认 30（最大 100）。可选 `samples`（1-10）与
  `intervalMs`（200-5000）多次采样：返回 `recurring`——跨采样停在同一栈位置（已去行号）的线程，
  RUNNABLE → 疑似忙等/自旋/死循环，BLOCKED → 锁竞争，RUNNABLE 优先、最多 20 条。
- `jfr`：Java Flight Recorder 录制（目标 JVM 内建功能，零注入、不改启动参数，录制文件固定写到
  数据目录 `jfr/` 下）：`action=start`（`settings=default` 低开销 / `profile` 事件更全，可选
  `durationMs` 1000-3600000 到时自动停止并写文件，缺省持续到 stop）；`action=dump` 录制中导出
  快照（录制继续）；`action=stop` 停止并导出（输出含文件路径与大小）；`action=status` 查看录制
  状态；`action=summary` 用 JDK 的 `jfr` 命令（JDK 11+）输出事件类型计数等摘要，`path` 可指定
  `jfr/` 目录下的文件名，缺省取该项目最新录制。目标 JDK 不支持 JFR 时明确报错。
- `heap_histo`：`jcmd <pid> GC.class_histogram`（20 秒超时），按字节降序的类直方图 Top N（`top`
  默认 20、最大 200）。**会先触发一次 Full GC（STW）**，必须传 `confirm=true` 才会执行。
- `diagnose`：一键取现场——`jvm_info` + 线程摘要（含死锁/阻塞）+ 最近 30 条 ERROR 日志 + 监听端口。
- `list_java_processes`：`jcmd -l` 列出本机全部 Java 进程（PID、主类/jar、是否由 javamgr 管理及
  项目名、监听端口），用于定位端口占用和残留进程。

**MCP 稳定性约定**：
- `projects.json` / `databases.json` 损坏时对应工具返回错误（原文件已备份为 `*.corrupt`），不再静默返回空列表；
- `stop_project` / `stop_all_projects` 会同时终止 java 与测试/构建 mvn；测试或构建进行中删除项目同样需要 `confirm=true`；
- 项目/数据库重名按名称操作会报「匹配到多个」并列出候选，请改用 id；资源参数自动去首尾空白；
- 可选参数类型错误（如 `jvmArgs: 123`、`lines: "5"`、`level: "DEBUG"`）直接报错；`update_project` 传空串可清空对应字段；
- `create_project` 校验 `jar` 为文件、`jdk` 包含 `bin/java`；`start_project` / `restart_project` 启动前校验 jar 存在；
- `list_projects` 含 `buildArgs`、`port` / `ports` / `configuredPort` 与 `testStatus` / `testExitCode` / `lastTestAt`；`db_list` 含 `hasPassword`、`kind`、`kindLabel`；`start_all_projects` 返回 `failed` / `skipped`（非空时）；`scan_jars` 返回 `count` / `truncated`（上限 500）；
- `read_logs` 支持 `source=test` 与 `sinceSeq` 游标（非法 `source` / 非整数 `sinceSeq` 报错）；`wait_project` 超时返回 `ok=false, timedOut=true` 而非报错；`heap_histo` 未带 `confirm=true` 报错并说明会触发 Full GC；Redis 破坏性命令（`redis_command` / `db_query` 的 Redis 分支）未带 `confirm=true` 报错；`jvm_info` / `thread_dump` / `heap_histo` / `diagnose` 要求项目正在运行，否则报「项目未运行」；`es_search` 的 `query` / `body` 非法 JSON 报错；`db_add` 的 Redis/ES 允许 `user` 留空、缺 `user` 的 SQL 引擎报「缺少参数 user」。

启动参数分两段：**JVM 参数**（`-Xmx512m -Dfoo=bar`，`create_project`/`update_project` 的
`jvmArgs`，拼在 `-jar` 之前）与**程序参数**（`programArgs`，拼在 `-jar xxx.jar` 之后）。
完整命令行等价于：

```sh
cd <jar 所在目录> && <java> <JVM 参数> -jar <jar> <程序参数>
```

跨侧协同：Winc 插件面板与 MCP 任一侧启动的 java 进程，另一侧重启后都能按运行记录
（`runs/<id>.json` 的 PID）重识别——状态照常显示、可以停止；stdout 管道无法重挂，
接管进程的日志增量不捕获（javamgr 已知限制同款）。

## 使用

1. Winc → **设置 › 插件 › 添加插件** → 选本目录的 `plugins/javamgr/` 文件夹（若用源码本地开发，先执行 `./build.sh` 生成 `.winc-bin/javamgr`）
2. 同意「代码插件激活」与「启动任意程序」权限（插件要运行 java / mvn）
3. 工具栏点「Java 管理器」打开页面
4. 「注册 jar」选一个可执行 jar（如 Spring Boot fat jar）→「启动」

启动语义与 javamgr 一致：子进程工作目录 = jar 所在目录（等价于 `cd` 过去再 `java -jar`）；
首行输出即判 RUNNING，无输出 5 秒兜底；重复点「启动」幂等。

## 构建

```sh
cd javamgr
cargo build --release
cargo test
cp target/release/winc-javamgr ../plugins/javamgr/.winc-bin/javamgr   # macOS / Linux（Windows 拷 javamgr.exe）
```

或直接跑 `./build.sh`（release 构建 + 测试 + 拷贝二进制 + 校验清单）。

同步到已安装的 Winc 插件目录用 `./scripts/install.sh`（原子替换 + 安装前启动校验）。
**不要**直接往 `.winc-bin/javamgr` 原地覆盖写：那会改写正在被 Winc 加载的 inode，内核页校验
code signature 失败（`CODESIGNING / Invalid Page`）会把进程 SIGKILL，面板随之打不开。

## 跨平台

`plugin.json` 的 `main.command` 指向 `${plugin:dir}/.winc-bin/javamgr`（Windows 为 `javamgr.exe`）。
从 Winc Registry 或 Git URL 安装时，Winc 会按 `main.binaries` 从本仓库对应 GitHub Release 下载当前平台 ZIP 并校验 SHA-256 后解压到 `.winc-bin/`。
本地开发时直接运行 `./build.sh`，会把当前平台二进制拷到 `plugins/javamgr/.winc-bin/`（该目录已 gitignore，不进源码仓库）。

## 插件设置

| 设置 | 说明 |
| --- | --- |
| 默认 JDK | 项目未绑定 JDK 时的 home 路径；留空依次回退 `JAVA_HOME` → `PATH` |
| Maven 程序 | `mvn` 路径；留空用 `PATH` 上的 `mvn` |
| 构建参数 | 项目未自定义构建参数时传给 mvn，默认 `clean package -DskipTests` |
| 测试参数 | 面板「测试」按钮传给 mvn 的参数，默认 `test`（MCP `run_tests` 改用调用传入的 `testArgs`，不读此项） |

## 已知限制（v0.3.0）

1. 接管（重识别）的进程不捕获日志增量：stdout 管道由启动它的会话持有，管道无法重挂
   （javamgr 已知限制同款）；历史日志已落盘可查，重启进程后恢复捕获。
2. 日志区读取内存缓冲（每项目最多 2000 行）；更早的历史输出请用 MCP `read_logs`（按游标扫描落盘文件）或「打开日志文件」在编辑器中查看全文。关闭「日志设置」里的落盘开关后不再写文件，进程退出 / 重开面板后只能看到当前内存窗口，接管进程无历史日志。
3. 数据目录：macOS `~/Library/Application Support/winc-javamgr`，Windows `%APPDATA%\winc-javamgr`，
   Linux `~/.local/share/winc-javamgr`（`projects.json` + `databases.json` + `config.json`（含
   `logDir` / `persistLogs`）+ 日志目录（默认 `logs/`）+ `runs/` + `tests/` + MCP 审计
   `mcp-audit.jsonl`）。
4. 接管判活在 Windows 上保守视为存活（不误删记录、不重复启动），停止走面板显式操作。
5. 面板节点数受 Winc 页面上限约束；项目数很大时建议分批管理。
6. 页面加宽（`winc/render` 的 `width: "wide"`）在原版 Winc 0.4.0 受 `MAX_WIDTH` 限制，需运行
   打了 `wide` 去上限补丁的本地 Winc 构建才完全生效（未打补丁时宽度上限由宿主控制）。

## 目录

```
javamgr/          Rust 主进程 crate
  src/proto.rs      Content-Length 分帧 + JSON-RPC 收发
  src/store.rs      projects.json 持久化（原子写）
  src/jdk.rs        JDK 扫描（release 文件解析版本）
  src/procman.rs    子进程启动 / 进程组 / 杀树 / 宽限与强杀
  src/logbuf.rs     日志缓冲：级别解析、GBK 回退解码、落盘轮转
  src/logpipe.rs    日志拦截管线：stdout/stderr 字节流 + 有界队列背压 + 逐行解码（参考 openidea）
  src/jvmdiag.rs    JVM 诊断：jstat/jcmd 采集（超时强杀、有界捕获）与解析
  src/redis.rs      Redis RESP2 客户端（握手/命令/版本探测）
  src/es.rs         Elasticsearch HTTP/1.1 客户端（Basic 认证/chunked/检索与版本探测）
  src/testreport.rs Surefire XML 解析与测试报告汇总
  src/audit.rs      MCP 调用审计（JSONL、脱敏、轮转）
  src/page.rs       面板节点树构造
  src/main.rs       事件循环与全部操作
plugins/javamgr/  可发布的插件目录（plugin.json、LICENSE、README、locales；.winc-bin 为本地构建产物）
build.sh          一键构建 + 测试 + 装配
```
