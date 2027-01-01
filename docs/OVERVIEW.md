# Java Manager (javamgr for Winc)

A code plugin for the [Winc](https://winc.si) editor: register runnable jars and manage them —
start / stop / restart with process-tree control, Maven builds, live logs — from a panel page.
The main process is written in **Rust** and ships as a single binary with no runtime dependency
(no Python, no Node).

## Usage

1. Winc → **Settings › Plugins › Add Plugin** → select the `plugins/javamgr/` folder (run `./build.sh` first to populate `.winc-bin/javamgr`).
2. Approve the code-plugin activation and the "run any program" permission
   (the plugin launches `java` and `mvn`).
3. Open the page from the "Java Manager" tab-bar button.
4. Click **Register jar**, pick one or more executable jars, then **Start**.

Starting a project runs `java -jar <file>` with the working directory set to the jar's folder —
the same as `cd`-ing there first. The first line of output marks the process RUNNING; with no
output, a 5-second grace period does. Starting an already-running project is a no-op.

## Buttons

| Button | Action |
| --- | --- |
| 注册 jar / Register jar | File dialog (multi-select) → register deduplicated projects |
| 启动 / 停止 / 重启 | Start (idempotent), stop (kills the tree), restart (atomic stop-then-start). Before every start/restart the previous runtime log (`logs/<id>.log`) is truncated to empty in place — the file is kept, and the new run writes from scratch without appending old output |
| 构建 / Build | `mvn <args>` in the jar's folder; output joins the project log |
| 测试 / Test | Runs `mvn <testArgs>` and automatically opens the project's log area in the **test-log view** (no extra click needed) |
| 日志 / Log | Expand the log box (fixed `maxHeight` 420px, `anchor: "end"`): fewer than 26 physical lines are top-padded to keep the height, more than 26 lines are all kept and scrolled inside the box (the host consumes wheel events in inner scroll containers first, so scrolling the log never moves the outer editor). Level filter, keyword search with highlighted matches, match navigation. Each card also shows its port: live listening port(s) while running, otherwise the port from start args (`-Dserver.port=`, `--server.port=`, `--port`), or `端口 —` |
| 测试日志 / Test log | Switch the log area to the latest unit-test view (header shows status, source MCP/panel, mvn args and run id; body reads `logs/<id>.test.log`). The log toolbar has 启动日志 / 测试日志 view buttons; clear / open-file act on the active view |
| 放大 / 还原 | Switch the log into a full-page modal card (grows to the page height, 540px fallback). The modal shows **all** filtered log lines with **no leading blank padding** (so no empty area above the content) and scrolls inside its own box. Long lines **wrap automatically** (continuation lines start with `  ↩ `; the usable column count is derived from the panel width reported by Winc, calibrated at 6.93 logical px per monospace cell — about 157 columns in the full-page modal and 72 columns in the two-column project card at a 1142px panel, with CJK/wide characters counted as 2 columns; continuation content reserves the 4 columns of the prefix), so lines wrap only when they exceed the actual boundary, nothing is clipped and no horizontal scrollbar appears. With a keyword, the view becomes a one-screen window centred on the current match; **上一个 / 下一个** buttons step through matches (wrapping around) with a `▶ ` marker and a `第 i / n 个匹配 · 窗口 a–b 行` header. Press **Esc** to restore. Project cards reflow with the page width: 1–3 columns (`grow` splits each row evenly; 2 columns at the 1142px panel, 1 column below ~956px, 3 columns above ~1650px) |
| 搜索卡片 / Search | The search box under the Java toolbar has a **查询** button (or press **Enter** in the box): typing only edits the draft; clicking 查询 / pressing Enter applies it. Filters cards by project name (case-insensitive subsequence), PID, and port (live listening port or configured port; numbers match as substrings); space-separated terms combine. **清空搜索** clears the filter; an empty state is shown when nothing matches; select-all and batch start/stop only act on visible cards; MCP-triggered view switches clear the search |
| 停止日志刷新 / 实时刷新日志 | Freeze the on-screen log view (buffer & disk keep recording) and resume live refresh |
| 日志设置（工具栏按钮，默认收起） | Collapsible card: checkbox 保存日志文件到磁盘 (`persistLogs`, default on), 日志目录 input, 保存路径 / 恢复默认 logs (default `logs` under the data directory, persisted to `config.json`) |
| 关闭编辑区面板 | Close the `editor` page tab (open it with `ctrl+alt+shift+j` or the command palette) |
| JDK | Pick a JDK for the project from a scanned list |
| 删除 / Remove | Type the project name to confirm |

## Database Tab & MCP

- The page has two tabs: **Java 管理** and **数据库配置**. The database tab shows only DB connection
  profiles (passwords masked, no Java fields) with manual add/edit forms persisted to `databases.json`.
- Database tab search & type filter: a search box (profile name / host IP / port / username, fuzzy
  match), a type dropdown (全部 / mysql / postgres / doris / redis / es), **查询** and **清空筛选** buttons. Typing only
  edits the draft; **Enter** or 查询 applies it; the type dropdown filters immediately and combines
  with the keyword. A summary line shows `显示 X / N 个数据库配置（类型：…）` when filtering, an empty
  state appears when nothing matches, and 清空筛选 resets keyword, applied term and type.
- Password fields (database and proxy) have a **显示 / 隐藏** button to reveal the entered password as
  plain text and mask it again.
- Each profile and the edit form offer **测试连接 (Test connection)**, which probes the SSH tunnel or
  plain proxy (SOCKS5 / HTTP CONNECT) and the database itself, reporting per-step results and timing.
  A plain proxy (SOCKS5 or HTTP CONNECT, optional username/password) can be used instead of an SSH tunnel.
- SSH tunnel supports an optional jump-host password (`Tunnel.password`, editable in the form with a
  显示 / 隐藏 toggle, or `jumpPassword` in `db_add`). When no usable key is present, the password is
  handed to `ssh` through a temporary `SSH_ASKPASS` script (mode 0700, never contains the plaintext,
  removed as soon as the tunnel is up or times out); the jump port is passed with `ssh -p`.
- The query box appears **only after clicking “选择并查询”** on a profile, and supports multi-statement
  scripts with per-statement results.
- Database engines: `mysql` / `postgres` / `doris` / `redis` / `es` (Elasticsearch), default ports
  3306 / 5432 / 9030 / 6379 / 9200. Redis and ES allow an empty username; both support SSH tunnels
  and SOCKS5 / HTTP proxies like the SQL engines.
- MCP (`--mcp`, 34 tools):
  - project & process (12): `list_projects`, `create_project`, `update_project`, `delete_project`,
    `start_project`, `stop_project`, `restart_project`, `start_all_projects`, `stop_all_projects`,
    `build_project`, `run_tests`, `scan_jars`
  - logs & observability (5): `read_logs` (streamed line scan, `source: runtime|test`, `sinceSeq`
    cursor returning `nextSeq` / `totalLines`), `wait_project` (log pattern / port / exit, up to
    120 s), `health_check` (process + port + optional HTTP probe), `get_test_report` (`tests/<id>.json`
    + Surefire XML failed cases), `get_audit_log` (`mcp-audit.jsonl`, redacted args)
  - JVM diagnostics (6): `jvm_info` (jstat -gcutil + `jcmd VM.flags`; optional sampled
    `gcSamples`/`gcDelta`), `thread_dump` (optional multi-sample `recurring` hot threads), `jfr`
    (`Thread.print -l`, deadlock detection, BLOCKED/filter), `heap_histo` (`GC.class_histogram`,
    requires `confirm=true` — triggers a Full GC), `diagnose` (one-shot snapshot), `list_java_processes`
    (`jcmd -l`)
  - databases & middleware (10): `db_list`, `db_test`, `db_query` (SQL script; on Redis runs one
    command; on ES points to `es_search` / `es_request`; optional `useDatabase` / `useSchema`
    override the database / PostgreSQL search_path for one call without changing config — the
    panel SQL query section has database/schema dropdowns plus a "刷新库 / schema" button that
    pulls live lists from the server on a background thread), `db_add` (5 engines; SSH tunnel or
    `proxy`), `db_remove`, `db_version`, `redis_command` (RESP2; destructive commands need
    `confirm=true`), `redis_eval` (EVAL / EVALSHA), `es_search` (query / queryString / body),
    `es_request` (any HTTP path/method)
  - environment (1): `list_jdks`
- Every MCP call appends a redacted JSONL record (time, client, tool, args with passwords replaced
  by `***`, ok, duration, error) to `<data dir>/mcp-audit.jsonl` (rotates at 5 MiB).
- Live logs are captured from the child process stdout/stderr pipes (byte stream → bounded queue
  back-pressure → line pump, 64 KiB per-line cap, 500 ms drain on exit) while `logs/<id>.log` is
  still persisted for post-exit / cross-session reads, adopted processes (pipes cannot be
  reattached), the separate test log and `read_logs` / open-file views.
- Log settings are collapsed by default behind a **日志设置** toolbar button: a card with the
  **保存日志文件到磁盘** checkbox (`config.json` `persistLogs`, default `true`; disabling keeps
  logs in the 2000-line in-memory buffer only and greys out open-file / log-dir buttons) plus the
  log directory input, save and reset buttons.
- Third tab **MCP 审计**: table of the latest 100 `tools/call` records (UTC time, client, tool,
  ok/fail, duration, redacted args or error summary) with refresh and open-file buttons; loaded
  when switching to the tab.
- MCP-triggered actions switch the panel automatically: `start_project` opens that project's runtime
  log view, `build_project` runs `mvn <buildArgs>` (default project `build_args` or the global build
  setting) and opens the runtime log view, and `run_tests` opens the test-log view for that run
  (via `mcp-signal.json`). `build_project` shares the single-Maven-per-project lock with `run_tests`
  and the panel build button. MCP
  `run_tests` uses its own `testArgs` / `args` argument (default `test`) instead of the panel's
  `testArgs` setting; repeated triggers reuse the running test (`alreadyRunning=true`); failures
  write no UI signal and leave no run record.

## MCP configuration

The MCP server is the same plugin binary started with `--mcp`; there is nothing to configure inside
Winc. Register it as a stdio server in any MCP client, using an **absolute** binary path (for the
installed plugin: `~/Library/Application Support/winc/plugins/hlr-hoop.javamgr/.winc-bin/javamgr`, or
`<Winc data dir>\plugins\javamgr\bin\windows\javamgr.exe` on Windows):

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

- Claude Code: `claude mcp add javamgr -- "$HOME/Library/Application Support/winc/plugins/javamgr/bin/macos/javamgr" --mcp` (add `-e KEY=value` for env vars).
- The MCP process does not go through Winc's `initialize`, so it does not receive the panel's
  `defaultJdk` / `maven` / `buildArgs` settings: `java` and `mvn` come from the MCP process
  environment (`JAVA_HOME`, `PATH`), or from a project's `jdk` field passed to `create_project`.
  Pass `env` in the client config if the desktop client does not inherit your shell `PATH`.
- Self-check: pipe `initialize`, `notifications/initialized` and `tools/list` JSON-RPC lines into
  `<binary> --mcp`; expect `serverInfo.name = "javamgr"` and 34 tools, then the process exits when
  stdin closes.

## Requirements

- Winc ≥ 0.3.1000
- A JDK on `JAVA_HOME`, the default-JDK setting, or `PATH` (to start jars)
- `mvn` on `PATH` or configured (only for builds)

## Packaging

The manifest declares per-platform binaries under `bin/<platform>/`; build the crate in
`javamgr/` with `cargo build --release` for each platform you need.

## Platforms

macOS, Linux, Windows
