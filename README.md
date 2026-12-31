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
| 日志落盘与轮转 | 默认 `logs/<项目id>.log`（时间戳 + 级别前缀），可在顶部「日志路径」改目录（写 `config.json` 持久化），10 MiB 轮转，保留 2 份（暂停刷新只冻结界面，后台照常记录落盘） |
| JDK 扫描与绑定 | 「JDK」按钮：扫描 JAVA_HOME / 系统目录，快速面板选择绑定 |
| Maven 管理 + 构建 | 「构建」按钮：`mvn <构建参数>`，输出并入项目日志，完成 / 失败通知 |
| 扫描导入 jar | 「注册 jar」：系统文件对话框多选 jar，去重注册；MCP 侧另有 `scan_jars`（递归目录） |
| **内嵌 MCP（19 工具，Agent 全管控）** | **同一二进制的 `--mcp` 模式**：stdio 版 MCP 服务器，19 个工具（见下） |
| 退出策略 keep + runs.json 重识别 | 同语义：退出不杀 java；`runs/<id>.json` 记 PID，重启后**跨进程重识别接管** |

## 界面与交互（双 Tab + 编辑区放大）

页面顶部是原生双 Tab：**「Java 管理」** 与 **「数据库配置」**。

- **日志固定尺寸与模态**：日志外框固定高度 420px（`anchor: "end"` 贴底）：内容不足 26 个物理行时
  顶部补空行维持框高；超过 26 行时**保留全部行**，由日志框自带的纵向滚动条在框内滚动查看（宿主
  优先消费内层滚动容器的滚轮，滚动日志不会带动外层编辑器页面）。点 **「放大」** 整页切换为日志
  模态卡片（背景面板暂时收起）：按宿主告知的页面高度用 `grow` 撑满屏幕（尚未拿到页面尺寸时退回
  固定 540px），**显示全部（过滤后）日志行且不再前补空行**，顶部不会出现多余空白，历史行全部可
  通过日志框滚动条查看；并自动聚焦模态关键字输入框——直接按 **Esc** 即可还原；点 **「还原」**
  回到原项目卡片内固定尺寸的日志框。**放大视图与普通日志框都按容器实际宽度自适应折行**：根据
  Winc 上报的面板宽度换算可用列数（按实测标定：等宽字符 6.93 逻辑像素，面板宽 1142 时放大视图
  约 157 列、两列卡片普通框约 72 列；中文/全角按 2 列计），**内容超出边界才折行**（续行以
  「  ↩ 」开头，续行正文自动扣掉前缀占用的 4 列），不截断也不撑出横向滚动（搜索栏不被左右带动）；
  搜索关键字后用 **「上一个 / 下一个」** 按钮在命中行之间跳转（首尾循环），命中超过一屏时以命中
  行为中心显示一屏窗口（`▶ ` 标记当前命中，头部显示「第 i / n 个匹配 · 窗口 a–b 行（共 N 行）」）。
- **点击「测试」自动进入日志**：点项目卡片的「测试」按钮后，自动展开该项目日志区并切到**测试日志
  视图**（实时显示本次测试输出与状态），无需再手动点「测试日志」。
- **jar 卡片显示端口**：卡片信息行在名称后显示端口——运行中优先显示进程实际监听的端口（多个用
  `/` 分隔），否则回退启动参数里的 `-Dserver.port=` / `--server.port=` / `--port` 等配置，均无时
  显示「端口 —」。
- **两列卡片布局**：项目卡片每行 2 张（`grow` 平分宽度），页面以 `width: "wide"` 自适应页面宽度
  （原版 Winc 宽页上限 1200px，去上限补丁版与编辑区等宽，见「已知限制」）。
- **卡片模糊搜索**：Java 管理 Tab 工具栏下方有搜索框、**「查询」** 按钮与「清空搜索」按钮：输入
  只更新草稿，点 **「查询」** 或在输入框按 **回车** 才生效，按 **项目名称 / PID / 端口**（运行中
  实际监听端口与启动参数配置端口）过滤卡片：名称按忽略大小写的子序列匹配（`boot` 命中
  `spring-boot-app`），PID 与端口按数字子串匹配（`80` 命中 `8080`）；空格分隔多词可组合
  （如 `订单 9092`）；无结果时显示空状态提示；搜索生效时「全选」与批量启动/停止只作用于当前
  可见卡片；MCP 触发启动/测试切视图时自动清空搜索，保证目标项目可见。
- **日志路径配置**：Java 管理 Tab 工具栏下方新增「日志路径」输入框，默认 `logs`（相对数据目录），
  可填绝对路径或 `~/...`；「保存路径」校验可写后写入数据目录 `config.json` 并切换各项目日志落盘
  目录（已有日志文件不迁移），「恢复默认 logs」一键切回。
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
  - **手动配置**：「新增数据库配置」/「编辑配置」打开表单（名称、引擎 mysql/postgres 联动默认
    端口 3306/5432、主机、端口、用户、密码隐藏输入、库名、可选 SSH 隧道参数或普通代理参数），
    密码框与代理密码框旁有 **「显示」/「隐藏」** 按钮可切换明文查看；「保存配置」落盘
    `databases.json`，支持原位修改与删除。
  - **测试连接**：数据库卡片与配置表单均有 **「测试连接」** 按钮，后台逐段探测并返回分步报告
    （SSH 隧道 / 普通代理握手 → 数据库连通与 `SELECT VERSION()`），UI 内显示每步 ✓/✗ 与耗时。
  - **普通代理（SOCKS5 / HTTP CONNECT）**：与 SSH 隧道二选一；支持无认证与用户名/密码认证
    （HTTP 代理走 Basic），代理视角的目标地址即配置的数据库 host:port。
  - **SSH 隧道与跳板机密码**：表单新增「跳板机密码」输入框（隐藏/明文切换，同样有「显示」/「隐藏」
    按钮），保存为 `Tunnel.password`；未配置可用密钥时经临时 `SSH_ASKPASS` 脚本把密码非交互地交给
    `ssh`（不依赖 sshpass，脚本权限 0700、内容不含明文、认证成功/失败后立即删除），密码不出现在
    命令行；跳板机端口改用 `ssh -p` 传递，修复此前 `user@host:port` 写法被 OpenSSH 误当主机名
    导致隧道 4 秒超时的问题。MCP `db_add` 新增 `jumpPassword` 参数。
  - **数据库搜索与类型筛选**：数据库 Tab 顶部有搜索框、类型下拉（全部 / mysql / postgres）、
    **「查询」** 按钮与「清空筛选」按钮。搜索按 **配置名称 / 主机 IP / 端口 / 用户名** 模糊匹配
    （名称与主机忽略大小写子序列、主机与端口按数字/字符子串）；输入只更新草稿，按 **回车** 或点
    **「查询」** 才生效；类型下拉选择后即时筛选，可与关键字组合；有筛选时显示「显示 X / N 个
    数据库配置（类型：…）」，无匹配显示空状态提示；「清空筛选」同时重置关键字、生效词与类型。
  - **查询入口按需显示**：默认不显示查询区；只有点击某个数据库卡片上的 **「选择并查询」** 后，
    才在该卡片内展开 SQL/脚本输入框与结果表（再次点击或「收起查询」即隐藏）。支持多语句脚本并
    按语句展示多个结果集。

## Agent 接入（MCP）

主进程二进制自带 MCP 服务器（stdio 行分帧），与 Winc 面板插件共享同一份数据目录
（`projects.json` / `databases.json` / `runs/` / `tests/` / `logs/`）。**MCP 不需要在 Winc 里配置**：
插件清单不声明 MCP，Winc 设置里也没有对应项；由外部 MCP 客户端直接把同一二进制作为 stdio
服务器拉起即可，面板与 MCP 可以同时运行、数据实时互通。

### 前置条件

- 二进制路径（任选其一，必须是**绝对路径**，MCP 客户端的工作目录不可控）：
  - 已安装插件：`~/Library/Application Support/winc/plugins/javamgr/bin/macos/javamgr`
    （Windows 为 `<Winc 数据目录>\plugins\javamgr\bin\windows\javamgr.exe`，Linux 为
    `.../plugins/javamgr/bin/linux/javamgr`，以实际安装位置为准）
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

输出里应出现 `"name":"javamgr"` 与 `"tools":[...]`（19 个）；stdin 关闭后进程立即干净退出。
端到端回归可跑 `python3 -I scripts/mcp_smoke.py plugin/bin/macos/javamgr`。

19 个工具：`list_projects` / `start_project` / `stop_project` / `restart_project` /
`start_all_projects` / `stop_all_projects` / `list_jdks` / `create_project` / `build_project` /
`run_tests` / `update_project`（部分更新，缺省沿用现值）/ `delete_project`（运行中须 `confirm=true`）/
`read_logs`（级别、关键字、行数）/ `scan_jars`（递归目录），以及 5 个数据库工具：

- `build_project`：编译/构建项目（`mvn <构建参数>`，输出并入项目日志）。参数 `project` 必填；`buildArgs`
  （或别名 `args`）指定本次构建参数，缺省使用项目 `build_args`（项目为空时回落全局构建参数
  `clean package -DskipTests`）；显式空/空白参数报错。与 `run_tests`、面板「构建」按钮共用互斥
  （同一项目同时只运行一个 Maven 进程，构建/测试互斥）；成功返回 `started` / `buildArgs` /
  `state`（`building`），并写 `mcp-signal.json`（`kind: "build"`）让面板自动切换到该项目的
  **启动日志视图**；构建输出用 `read_logs` 轮询。

- `run_tests`：运行单元测试（`mvn <测试参数>`）。测试配置直接由本次调用的 `testArgs`（或 `args`）
  决定（缺省 `test`），**不读取面板手动设置**且不影响面板「测试」按钮；成功启动后返回
  `started` / `alreadyRunning` / `runId` / `testArgs` / `state`；测试已在运行时重复触发复用当前运行
  （`started=false, alreadyRunning=true`，返回原 `runId` 与参数）；显式空白参数报错且不写信号。
  MCP 触发 `start_project` / `build_project` / `run_tests` 后，面板自动切换到对应项目的**启动日志视图** /
  该次**测试日志视图**（失败调用不切换）。
- 面板点「测试」后同样自动展开并切到该次**测试日志视图**。单元测试同时写运行记录
  `tests/<id>.json` 与专用测试日志 `logs/<id>.test.log`；项目卡片「测试日志」按钮与日志区
  「启动日志 / 测试日志」按钮可随时切换双视图（头部显示状态、来源、mvn 参数与 runId；
  清空 / 打开日志文件按当前视图作用于对应文件）。

- `db_list`：列出当前可用数据库配置（id、名称、引擎、host、端口、用户、库名、SSH 隧道或普通代理
  摘要，`hasPassword` 仅表示是否设置密码，不回显密码）。
- `db_test`：测试指定数据库连接（参数 `database` 名称或 id），返回 `ok` / `route`
  （`direct` / `ssh` / `proxy`）/ `routeLabel` / `elapsedMs` 与逐段 `steps`（每步 `name` /
  `ok` / `detail`）。
- `db_query`：执行任意数据库命令及多语句脚本。参数 `database`（名称或 id）必填，命令文本可传
  `sql`、`command` 或 `script` 任一字段（按此顺序取第一个非空值）。PostgreSQL 走 `simple_query`
  支持多语句与 `$$` 函数体；MySQL 开启多语句遍历结果集。单语句兼容原返回字段（`columns` / `rows` /
  `affected` / `truncated`），多结果时额外返回 `statementCount` 与 `results` 数组（每个结果集含
  `index` / `columns` / `rows` / `affected` / `truncated`，每集最多 100 行），并返回 `viaProxy`
  标识是否经普通代理。
- `db_add` / `db_remove`：新增（支持 `kind: mysql|postgres`、`jump` SSH 隧道或 `proxy`
  普通代理 `socks5|http`，两者互斥；`port`/`jumpPort`/`toPort` 须为 1–65535 整数）与删除数据库配置
  （与 `db_test`/`db_query` 共用解析规则：id、精确名、忽略大小写/唯一前缀；同名配置报歧义）。

**MCP 稳定性约定**：
- `projects.json` / `databases.json` 损坏时对应工具返回错误（原文件已备份为 `*.corrupt`），不再静默返回空列表；
- `stop_project` / `stop_all_projects` 会同时终止 java 与测试/构建 mvn；测试或构建进行中删除项目同样需要 `confirm=true`；
- 项目/数据库重名按名称操作会报「匹配到多个」并列出候选，请改用 id；资源参数自动去首尾空白；
- 可选参数类型错误（如 `jvmArgs: 123`、`lines: "5"`、`level: "DEBUG"`）直接报错；`update_project` 传空串可清空对应字段；
- `create_project` 校验 `jar` 为文件、`jdk` 包含 `bin/java`；`start_project` / `restart_project` 启动前校验 jar 存在；
- `list_projects` 含 `buildArgs`；`db_list` 含 `hasPassword`；`start_all_projects` 返回 `failed` / `skipped`（非空时）；`scan_jars` 返回 `count` / `truncated`（上限 500）。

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

1. Winc → **设置 › 插件 › 添加插件** → 选本目录的 `plugin/` 文件夹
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
cp target/release/winc-javamgr ../plugin/bin/macos/javamgr   # macOS arm64
```

或直接跑 `./build.sh`（release 构建 + 测试 + 拷贝二进制 + 校验清单）。

同步到已安装的 Winc 插件目录用 `./scripts/install.sh`（原子替换 + 安装前启动校验）。
**不要**直接往 `bin/macos/javamgr` 原地覆盖写：那会改写正在被 Winc 加载的 inode，内核页校验
code signature 失败（`CODESIGNING / Invalid Page`）会把进程 SIGKILL，面板随之打不开。

## 跨平台

`plugin.json` 的 `main.commands` 已声明三个平台，对应二进制放在：

- `plugin/bin/macos/javamgr`（本机已构建，arm64）
- `plugin/bin/linux/javamgr`（在 Linux 上 `cargo build --release` 后拷入）
- `plugin/bin/windows/javamgr.exe`（在 Windows 上构建后拷入；杀树走 `taskkill`）

没有对应平台的二进制时，该平台安装会在启动阶段报「程序缺失」，其余声明式部分不受影响。

## 插件设置

| 设置 | 说明 |
| --- | --- |
| 默认 JDK | 项目未绑定 JDK 时的 home 路径；留空依次回退 `JAVA_HOME` → `PATH` |
| Maven 程序 | `mvn` 路径；留空用 `PATH` 上的 `mvn` |
| 构建参数 | 项目未自定义构建参数时传给 mvn，默认 `clean package -DskipTests` |
| 测试参数 | 面板「测试」按钮传给 mvn 的参数，默认 `test`（MCP `run_tests` 改用调用传入的 `testArgs`，不读此项） |

## 已知限制（v0.1.0）

1. 接管（重识别）的进程不捕获日志增量：stdout 管道由启动它的会话持有，管道无法重挂
   （javamgr 已知限制同款）；历史日志已落盘可查，重启进程后恢复捕获。
2. 日志区为尾部视图（最近约 1800 字符），全文请用「打开日志文件」在编辑器中查看。
3. 数据目录：macOS `~/Library/Application Support/winc-javamgr`，Windows `%APPDATA%\winc-javamgr`，
   Linux `~/.local/share/winc-javamgr`（`projects.json` + `databases.json` + `config.json` +
   日志目录，默认 `logs/` + `runs/`）。
4. 接管判活在 Windows 上保守视为存活（不误删记录、不重复启动），停止走面板显式操作。
5. 面板节点数受 Winc 页面上限约束；项目数很大时建议分批管理。
6. 页面加宽（`winc/render` 的 `width: "wide"`）在原版 Winc 0.4.0 受 `MAX_WIDTH` 限制，需运行
   打了 `wide` 去上限补丁的本地构建（见 `../winc-backup/` 与 `../install-patched-winc.sh`）才完全生效。

## 目录

```
javamgr/          Rust 主进程 crate
  src/proto.rs      Content-Length 分帧 + JSON-RPC 收发
  src/store.rs      projects.json 持久化（原子写）
  src/jdk.rs        JDK 扫描（release 文件解析版本）
  src/procman.rs    子进程启动 / 进程组 / 杀树 / 宽限与强杀
  src/logbuf.rs     日志缓冲：级别解析、GBK 回退解码、落盘轮转
  src/page.rs       面板节点树构造
  src/main.rs       事件循环与全部操作
plugin/           可安装的插件目录（含编译产物）
build.sh          一键构建 + 测试 + 装配
```
