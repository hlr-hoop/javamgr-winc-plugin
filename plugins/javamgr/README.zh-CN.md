# Java 管理器（`hlr-hoop.javamgr`）

[English](README.md) · 简体中文

运行在 [Winc](https://winc.si) 编辑器里的 **Rust** 代码插件：在交互面板中管理可执行 jar、查看实时日志、用 Maven 构建和跑单元测试、查询数据库、做 JVM 诊断，并通过内置 **MCP 服务器（34 个工具）** 把全部能力开放给 AI 客户端。每个平台提供单一原生可执行文件，无额外运行时依赖。

## 功能概览

- **Java 进程管理**：注册可执行 jar（文件对话框多选或目录扫描）、启动 / 停止 / 重启（杀整个进程树：Unix 进程组、Windows `taskkill /T /F`）、批量勾选、运行状态灯、监听端口显示、跨会话按 PID 重识别接管。
- **Maven 构建与测试**：按项目执行 `mvn` 构建与单测，自动进入测试日志视图并解析 Surefire XML 测试报告。
- **实时日志**：stdout/stderr 实时捕获（有界队列背压、GBK 回退解码）、级别与关键字过滤、匹配跳转、放大全屏模态（随面板宽度自适应折行）、日志落盘轮转（可开关、可改目录，10 MiB 轮转）以及在编辑器中打开日志文件。
- **数据库查询**：支持 MySQL、PostgreSQL、Doris、Redis、Elasticsearch；支持 SSH 隧道与 HTTP/SOCKS 代理；支持按次选择库 / schema 并实时刷新。**MyBatis 日志还原 SQL**：粘贴 `==> Preparing:` / `==> Parameters:` 日志（含参数跨行、常见 Java/JDBC 类型）一键还原成完整 SQL，可一键复制或直接执行。
- **JVM 诊断**：外部短命 `jstat` / `jcmd` 采样（超时强杀、有界输出、零注入不引入额外 Java 进程驻留）——JVM 信息、GC 变化量时序、多采样线程栈热点分析，以及基于 JDK 内建工具的 `jstack`/`jmap`/JFR 录制。
- **MCP 集成（34 个工具）**：通过 `javamgr --mcp` 以 stdio 模式运行，AI 可管理项目启停/测试/构建、读日志、查库（支持 `useDatabase`/`useSchema`）、JVM 诊断等。每次调用写入本地审计文件 `mcp-audit.jsonl`（敏感字段脱敏、自动轮转）。

## 运行环境要求

- Winc 编辑器（清单要求 `>=0.3.1000`；社区代码插件在 0.4.0 之后的 Winc 市场列表中展示）。
- 运行 Java 程序需本机有 JDK；构建/单测需 Maven（`mvn`）；JVM 诊断使用标准 JDK 自带的 `jcmd` / `jstat` / `jfr`。
- 提供六个平台的预编译包：`macos-arm64`、`macos-x64`、`linux-arm64`、`linux-x64`、`windows-arm64`、`windows-x64`。安装时 Winc 从本仓库的 GitHub Release 下载对应包并校验大小与 SHA-256。

## 权限说明

- 声明 `"permissions": ["process"]`。Winc 用该权限启动插件的原生主进程；插件自身会在本机创建 `java`、`mvn`、`ssh`、`jcmd`、`jstat`、`jfr` 子进程。不申请修改文档、读取编辑器按键等权限。

## 数据读取、存储与外发说明

**在本地读取的数据**
- 你主动注册或扫描的 `.jar` 路径信息、Maven 项目的 `pom.xml` 及 `target/surefire-reports/` 下的测试报告 XML。
- JDK 扫描：`JAVA_HOME` 与系统标准 JDK 安装目录（读取 `release` 文件获取版本号）。
- JVM 诊断：通过本机 JDK 工具读取目标 Java 进程的运行状态；JFR 录制文件只保存在插件数据目录的 `jfr/` 子目录中。

**在本地保存的数据（全部保存在插件目录之外）**
- 保存在系统用户应用数据目录 `winc-javamgr` 下（macOS `~/Library/Application Support/winc-javamgr/`，Windows `%APPDATA%\winc-javamgr\`，Linux `~/.local/share/winc-javamgr/`）：
  - `projects.json`：jar 路径、启动参数、绑定 JDK、Maven 参数等。
  - `databases.json`：数据库地址、端口、用户名、库名、密码以及 SSH 隧道/代理配置——**以本地明文 JSON 保存**（本机当前系统账户可读），请做好操作系统账户与磁盘安全保护。
  - `config.json`：日志目录、落盘开关等设置。
  - `runs/<id>.json`、`tests/`、`logs/`：进程运行记录、测试记录与可轮转的日志文件。
  - `mcp-audit.jsonl`：MCP 调用审计日志（密码等敏感参数已脱敏）。
- 插件不会向你的业务项目目录写配置文件，也不会自动执行 `git commit` 或 `git push`。

**发送给其他服务的数据**
- 只向你**自己配置**的数据库服务器、SSH 跳板机、Redis 或 Elasticsearch 地址发起网络连接（使用你填写的账号密码和隧道配置）。
- 插件本身**不会**把你的日志、源码、SQL 或配置上传到任何第三方统计或云端服务器。
- 提示：如果你把 `javamgr --mcp` 接入第三方 AI 客户端，MCP 返回结果后续如何被使用由该 AI 客户端自身的隐私策略决定。

## 接入 MCP 客户端

安装完成后，可执行文件位于 Winc 插件目录的 `hlr-hoop.javamgr/.winc-bin/` 下（macOS/Linux 名为 `javamgr`，Windows 名为 `javamgr.exe`）。加上 `--mcp` 参数即可作为 stdio MCP 服务器运行：

```json
{
  "mcpServers": {
    "javamgr": {
      "command": "/path/to/winc/plugins/hlr-hoop.javamgr/.winc-bin/javamgr",
      "args": ["--mcp"]
    }
  }
}
```

## 源码与构建

完整源码在本仓库 `javamgr/` 目录。Release 预编译包由 GitHub Actions 从对应 tag 源码自动构建（见 `.github/workflows/release.yml`）。

## 许可证

Apache License 2.0，见 [LICENSE](LICENSE)。
