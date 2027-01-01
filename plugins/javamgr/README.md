# Java Manager (`hlr-hoop.javamgr`)

English · [简体中文](README.zh-CN.md)

A code plugin for the [Winc](https://winc.si) editor written in **Rust**: manage runnable Java jars from an interactive panel, inspect live logs, build/test with Maven, query databases, run JVM diagnostics, and expose all capabilities to AI agents over a built-in **MCP server (34 tools)**. Ships as a single native executable per platform with zero runtime dependencies.

## Features

- **Java process management**: register executable jars (file dialog or directory scan), start / stop / restart with process-tree termination (Unix process groups, Windows `taskkill /T /F`), batch selection, status indicators, listening-port display, and cross-session process re-identification.
- **Maven integration**: per-project `mvn` builds and unit tests with live test logs, Surefire XML report summary, and automatic log view switching.
- **Live logs**: stdout/stderr streaming capture (bounded queue backpressure, GBK fallback decoding), level & keyword filtering, match navigation, full-screen modal view with adaptive line wrapping, log-to-disk rotation (configurable directory, 10 MiB rotation), and open-in-editor.
- **Database client**: MySQL, PostgreSQL, Doris, Redis, and Elasticsearch. Supports SSH tunnels and HTTP/SOCKS proxies. Per-run database/schema picker with live refresh. **MyBatis log parser**: paste `==> Preparing:` / `==> Parameters:` logs to reconstruct executable SQL (multi-line values and common Java/JDBC types supported) and copy to clipboard with one click.
- **JVM diagnostics**: external, short-lived `jstat` / `jcmd` sampling (bounded output, timeout kill, zero agent injection) — JVM info, GC trend deltas, thread dump analysis & hot stack detection, `jstack`/`jmap`/JFR recording via built-in JVM tools.
- **MCP integration (34 tools)**: runs as `javamgr --mcp` over stdio. AI clients can list/start/stop/restart/test projects, read logs, run unit tests, manage JDKs, query databases (MySQL/PG/Redis/ES/Doris) with `useDatabase`/`useSchema`, run JVM diagnostics and JFR, and manage SSH tunnels/proxies. Every tool call is recorded in a local audit log (`mcp-audit.jsonl`, sensitive fields masked, rotated).

## Requirements

- Winc editor (`>=0.3.1000`; community code plugins appear in the Marketplace on Winc versions after 0.4.0).
- A JDK for running Java applications, plus Maven (`mvn`) for build/test features. `jcmd` / `jstat` / `jfr` for JVM diagnostics ship with standard JDK distributions.
- Prebuilt binaries are provided for: `macos-arm64`, `macos-x64`, `linux-arm64`, `linux-x64`, `windows-arm64`, `windows-x64`. Winc downloads the matching archive from this repository's GitHub Release and verifies its size and SHA-256.

## Permissions

- Declares `"permissions": ["process"]`. The plugin launches its own native main process, and itself spawns `java`, `mvn`, `ssh`, `jcmd`, `jstat` and `jfr` child processes on your machine. It does not request editor document-editing or keystroke permissions.

## Data Access, Storage and Network Disclosure

**Data read locally**
- Files you explicitly register or scan (`.jar` metadata, Maven `pom.xml`, Surefire XML reports under `target/surefire-reports/`).
- JDK discovery: `JAVA_HOME`, standard system JDK directories (`release` files to read versions).
- JVM diagnostics: reads target JVM process info via local JDK tools (`jcmd`, `jstat`, `jfr`); JFR recordings are written only inside the plugin's data directory (`jfr/`).

**Data stored locally**
- Stored **outside the plugin directory**, in Winc's per-user application data directory `winc-javamgr` (macOS `~/Library/Application Support/winc-javamgr/`, Windows `%APPDATA%\winc-javamgr\`, Linux `~/.local/share/winc-javamgr/`):
  - `projects.json` (registered jar paths, start args, bound JDK, Maven args)
  - `databases.json` (database host, port, user, database, password, SSH tunnel & proxy settings — stored in **plaintext local JSON**, readable by your OS account; use OS disk encryption / user account protection)
  - `config.json` (log directory, log persistence toggle, etc.)
  - `runs/<id>.json`, `tests/`, `logs/` (optional rotating runtime/test logs)
  - `mcp-audit.jsonl` (MCP tool call audit records, passwords/secrets masked)
- Setting files are never written into your project repositories or committed to Git by the plugin.

**Data sent to other services**
- Network connections are made **only to the database hosts, SSH jump hosts, Redis servers, or Elasticsearch endpoints you configure**, using the credentials you provide (plus SSH tunnel forwarding if enabled). The plugin itself does not upload your logs, source code, SQL, or configs to any third-party analytics or cloud service.
- Note on MCP: if you connect an external AI client to `javamgr --mcp`, whatever that AI client does with tool results is governed by that AI client's own data policy.

## Using with MCP clients

After installation, the executable lives inside Winc's plugin directory under `hlr-hoop.javamgr/.winc-bin/` (`javamgr` on macOS/Linux, `javamgr.exe` on Windows). Pass `--mcp` to run as a stdio MCP server:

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

## Source and Build

Full source code is in this repository (`javamgr/`). Prebuilt release archives are built automatically from tagged source by GitHub Actions (see `.github/workflows/release.yml`). Updates follow the version pinned in Winc Registry; please upgrade your SemVer version for each release.

## License

Apache License 2.0. See [LICENSE](LICENSE).
