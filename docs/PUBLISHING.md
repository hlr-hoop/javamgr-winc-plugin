# 发布到 Winc Registry 指南（hlr-hoop.javamgr）

本插件目标上架官方市场 [Winc Registry](https://github.com/DEEIX-AI/winc-registry)（Apache-2.0，插件 ID `hlr-hoop.javamgr`，目录 `plugins/javamgr`）。

## 目录与文件说明

- `plugins/javamgr/plugin.json`：清单。`main.command` 指向 `${plugin:dir}/.winc-bin/javamgr`（Windows `.exe`），`main.binaries` 声明 6 个平台 ZIP（发布于本仓库 GitHub Release）。
- `plugins/javamgr/.winc-bin/`：本地开发二进制目录（已 gitignore）。本地「加载开发插件」选 `plugins/javamgr/` 即可，和线上解压目录结构完全一致。
- `scripts/binaries.py`：把 Release 的 6 个 ZIP 的真实 `sha256`/`size`/`url` 回填到 `plugin.json`。强制要求 `tag == v<plugin.json version>`。
- `.github/workflows/release.yml`：
  - PR 触发 `check`（跑 `cargo test` + schema 校验）。
  - 打 tag（`v*`）或手动 `workflow_dispatch`（填 tag）触发 `build`（6 平台矩阵编译打包 ZIP，校验 Unix 可执行权限位）→ `release`（回填 `plugin.json` → bot 提交回 `main` → 发布/更新 GitHub Release 资产）。

## 首次上架步骤

> **关键原则**：Registry PR 的 `commit` 必须指向 **bot 回填完真实二进制哈希之后**的 `main` 提交，且 `plugin.json` 里 6 个 `binaries` 的 sha256/size 必须与该 Release 资产一致（全 0 占位哈希绝不能直接拿去提 Registry PR）。

1. 把本仓库代码推送到 GitHub `main`（推送包含 `.github/workflows/` 的提交要求 GitHub 凭据带 `repo` + `workflow` 权限）。
2. 确认 `plugins/javamgr/plugin.json` 的 `version` 是准备发布的版本（当前 `0.3.0`），在 `main` 最新提交上打并推送 tag：
   ```sh
   git checkout main && git pull --ff-only
   git tag v0.3.0
   git push origin v0.3.0
   ```
3. 到 GitHub **Actions → Build and release Winc plugin** 等 6 个平台编译完成，确认 `release` job 成功，并自动产生一个提交 `chore(javamgr): record v0.3.0 binaries` 推到 `main`。
4. 本地 `git pull` 后记录最新提交 SHA（这就是 `RECORDED_SHA`）：
   ```sh
   git rev-parse HEAD
   ```
5. 校验线上 Release 的 6 个 zip 已存在且哈希与 `plugin.json` 一致（可用 `gh release download v0.3.0 --dir /tmp/check` 后核对 sha256）。
6. Fork `DEEIX-AI/winc-registry`，新建文件 `plugins/hlr-hoop.javamgr.toml`（字段见下），提 PR，正文附：
   - 上游提交固定链接：`https://github.com/hlr-hoop/javamgr-winc-plugin/tree/<RECORDED_SHA>/plugins/javamgr`
   - GitHub Actions 构建成功记录链接（对应 tag `v0.3.0` 那次 workflow run）
   - 运行的命令与权限说明（申请 `process` 权限启动主进程；插件自身 fork `java`/`mvn`/`ssh`/`jcmd`/`jstat`/`jfr`；不申请文档修改/按键权限）
   - 外部依赖（JDK 必需；Maven 构建/测试功能需 `mvn`；数据库/JVM 诊断功能需对应服务或 JDK 工具）
   - 数据读写说明（配置/密码存本地 `~/.local/share/winc-javamgr` 等系统目录的明文 JSON，日志落盘可关，不往第三方服务器上传数据）

`plugins/hlr-hoop.javamgr.toml` 模板：

```toml
repository = "hlr-hoop/javamgr-winc-plugin"
owner_id = 55656882
repository_id = 1519385640
path = "plugins/javamgr"
version = "0.3.0"
commit = "<RECORDED_SHA>"

[[authors]]
name = "hlr-hoop"
github = "hlr-hoop"
```

## 后续版本更新（社区插件必须手动提 PR 升版）

1. 修改代码后提升 `plugins/javamgr/plugin.json` 的 `version`（SemVer，例如 `0.3.1`），同步 `javamgr/Cargo.toml` 的 version 和 `plugin.json` 中占位的 `url` tag（回填脚本运行后会自动改成正确 tag，首次占位 url 也建议保持与版本一致）。
2. 更新 `plugins/javamgr/CHANGELOG.md`，commit 并 push 到 `main`。
3. 打新 tag `v0.3.1` 并 push，等 Actions 回填 `plugin.json` 并发布 Release。
4. 向 `DEEIX-AI/winc-registry` 再提 PR，只修改 `plugins/hlr-hoop.javamgr.toml` 的 `version` 和 `commit`。
5. 同一版本发布到 Registry 后，**不要改动该版本已固定的目录文件**（Registry 会拒绝同版本内容变更）。

## 本地开发校验

- `python3 -c 'import json; json.load(open("plugins/javamgr/plugin.json"))'`（确保标准 JSON 无重复键）
- `./build.sh`：跑单测并把当前平台二进制放到 `plugins/javamgr/.winc-bin/javamgr`
- 若有本机 `winc` CLI：`winc plugin check plugins/javamgr`
