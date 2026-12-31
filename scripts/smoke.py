#!/usr/bin/env python3
"""javamgr 插件主进程的协议冒烟测试：模拟 Winc 与主进程走完整启停流程。

用法: python3 -I smoke.py <主进程二进制路径>
前置: 本机有 javac / jar（构建测试夹具）。

步骤:
  1. 造一个每 200ms 打印一行的 jar
  2. 伪造 HOME 与 projects.json（预注册项目）
  3. initialize → pageOpened → 断言渲染出项目卡片
  4. start → 断言状态变为运行中（PID 出现）
  5. stop → 断言回到已停止
  6. exit → 进程退出；断言日志文件有内容
"""
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time


def frame(body: bytes) -> bytes:
    return b"Content-Length: %d\r\n\r\n" % len(body) + body


def msg(method, params):
    return frame(json.dumps({"jsonrpc": "2.0", "method": method, "params": params}).encode())


class Reader(threading.Thread):
    def __init__(self, stream):
        super().__init__(daemon=True)
        self.stream = stream
        self.messages = []
        self.lock = threading.Lock()

    def run(self):
        # Content-Length 分帧：帧间无换行，必须按头解析再精确读正文，
        # 否则背靠背的帧会被拼成一行导致消息丢失。
        while True:
            length = None
            while True:
                line = self.stream.readline()
                if not line:
                    return
                line = line.strip()
                if not line:
                    break
                if line.lower().startswith(b"content-length:"):
                    length = int(line.split(b":")[1])
            if length is None:
                return
            body = self.stream.read(length)
            try:
                data = json.loads(body)
            except json.JSONDecodeError:
                continue
            with self.lock:
                self.messages.append((time.time(), data))

    def find(self, method, since=0.0):
        with self.lock:
            return [data for ts, data in self.messages if ts >= since and data.get("method") == method]


def unfold(text):
    """把自动折行的续行拼接还原（去掉 "\n  ↩ "），用于校验内容完整性而不受折行位置影响。"""
    return (text or "").replace("\n  ↩ ", "")


def flat(node):
    """把节点树压成一份可检索的文本。"""
    out = []
    if isinstance(node, list):
        return " ".join(flat(item) for item in node)
    if isinstance(node, dict):
        for key in ("text", "value", "title", "label"):
            if isinstance(node.get(key), str):
                out.append(node[key])
        for key in ("options", "titles"):
            for option in node.get(key) or []:
                if isinstance(option, str):
                    out.append(option)
        for span in node.get("spans") or []:
            if isinstance(span, dict) and isinstance(span.get("text"), str):
                out.append(span["text"])
        for child in node.get("children") or []:
            out.append(flat(child))
    return " ".join(out)


def find_node(node, node_id):
    if isinstance(node, dict):
        if node.get("id") == node_id:
            return node
        for child in node.get("children") or []:
            found = find_node(child, node_id)
            if found is not None:
                return found
    return None


def db_tab_root(render_data):
    for node in render_data["params"]["nodes"]:
        if isinstance(node, dict) and node.get("id") == "main-tabs":
            return node["children"][1]
    return None


def latest_render(reader, page=None, since=0.0):
    items = [d for d in reader.find("winc/render", since) if page is None or d["params"].get("page") == page]
    return items[-1] if items else None


def send_json(proc, payload):
    body = json.dumps(payload).encode()
    proc.stdin.write(frame(body))
    proc.stdin.flush()


def send_reply(proc, ident, result=None, error=None):
    payload = {"jsonrpc": "2.0", "id": ident}
    if error is not None:
        payload["error"] = error
    else:
        payload["result"] = result
    send_json(proc, payload)


def renders_with(reader, needle, timeout, since=0.0):
    """在 timeout 秒内等待一条 winc/render，其节点文本包含 needle。"""
    deadline = time.time() + timeout
    while time.time() < deadline:
        for data in reader.find("winc/render", since):
            text = " ".join(flat(node) for node in data["params"]["nodes"])
            if needle in text:
                return data
        time.sleep(0.05)
    return None


def renders_stopped(reader, timeout, since=0.0):
    """等待渲染中所有项目都回到已停止（无运行中/停止中字样，避免只匹配其它已停止项目）。"""
    deadline = time.time() + timeout
    while time.time() < deadline:
        for data in reader.find("winc/render", since):
            text = " ".join(flat(node) for node in data["params"]["nodes"])
            if "已停止" in text and "运行中" not in text and "停止中" not in text:
                return data
        time.sleep(0.05)
    return None


def main():
    binary = sys.argv[1]
    fixture = tempfile.mkdtemp(prefix="javamgr-smoke-")
    home = os.path.join(fixture, "home")
    data_dir = os.path.join(home, "Library", "Application Support", "winc-javamgr")
    os.makedirs(data_dir)
    os.makedirs(os.path.join(fixture, "work"))

    # 1. 测试夹具 jar：每 200ms 打印一行，永不退出。
    src = os.path.join(fixture, "work", "Main.java")
    with open(src, "w") as f:
        f.write(
            "public class Main {\n"
            "    public static void main(String[] args) throws Exception {\n"
            "        for (int i = 0; ; i++) {\n"
            "            System.out.println(\"hello \" + i);\n"
            "            if (i == 0) System.err.println(\"[WARN] simulated warning\");\n"
            "            Thread.sleep(200);\n"
            "        }\n"
            "    }\n"
            "}\n"
        )
    subprocess.run(["javac", src], check=True, cwd=os.path.join(fixture, "work"))
    jar = os.path.join(fixture, "work", "app.jar")
    subprocess.run(
        ["jar", "cfe", jar, "Main", "Main.class"], check=True, cwd=os.path.join(fixture, "work")
    )

    # 1.5 假 mvn：记录收到的参数、输出长 ERROR 行、按控制文件延迟/失败（不依赖本机 Maven / 网络）。
    bin_dir = os.path.join(fixture, "bin")
    os.makedirs(bin_dir)
    mvn_args = os.path.join(fixture, "mvn_args.txt")
    mvn_script = os.path.join(bin_dir, "mvn")
    with open(mvn_script, "w") as f:
        f.write(
            "#!/bin/sh\n"
            f"printf '%s\\n' \"$*\" >> '{mvn_args}'\n"
            "echo \"fake-mvn $*\"\n"
            "echo \"ERROR 2026-01-01 simulated-long-line-"
            + "a" * 84
            + "\"\n"
            f"if [ -f '{fixture}/mvn_sleep' ]; then sleep \"$(cat '{fixture}/mvn_sleep')\"; fi\n"
            f"if [ -f '{fixture}/mvn_fail' ]; then echo \"[ERROR] simulated test failure\" >&2; exit 1; fi\n"
            "echo \"fake-mvn-done\"\n"
            "exit 0\n"
        )
    os.chmod(mvn_script, 0o755)
    open(os.path.join(fixture, "mvn_fail"), "w").close()

    # 2. 预注册项目。
    projects = [
        {
            "id": "smoke01",
            "name": "smoke",
            "jar": jar,
            "jdk": "",
            "build_args": "",
            "program_args": "--server.port=18080",
        }
    ]
    with open(os.path.join(data_dir, "projects.json"), "w") as f:
        json.dump(projects, f)

    env = dict(os.environ)
    env["HOME"] = home
    # 面板与 MCP 子进程共用假 mvn（PATH 前置 fixture/bin）。
    env["PATH"] = bin_dir + os.pathsep + env.get("PATH", "")
    proc = subprocess.Popen(
        [binary],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=env,
    )
    reader = Reader(proc.stdout)
    reader.start()
    failures = []

    def expect(cond, label):
        if cond:
            print(f"PASS {label}")
        else:
            failures.append(label)
            print(f"FAIL {label}")

    try:
        # 预写一个数据库配置（本地无 MySQL，走连接失败路径验证 UI 链路）。
        databases = [
            {
                "id": "dbtest01",
                "name": "本地测试库",
                "host": "127.0.0.1",
                "port": 33999,
                "user": "smoke",
                "password": "",
                "database": "smoke",
                "tunnel": None,
            }
        ]
        os.makedirs(data_dir, exist_ok=True)
        with open(os.path.join(data_dir, "databases.json"), "w") as f:
            json.dump(databases, f)

        # 3. 握手 + 打开页面（initialize 带上 Winc 打开的目录，供「扫描目录」用）。
        scan_dir = os.path.join(fixture, "scandir")
        os.makedirs(scan_dir)
        extra_jar = os.path.join(scan_dir, "from-winc-folder.jar")
        shutil.copy(jar, extra_jar)
        proc.stdin.write(
            msg(
                "winc/initialize",
                {
                    "settings": {"testArgs": "test -Dtest=PanelCase"},
                    "plugin": "javamgr",
                    "workspace": {"path": os.path.join(fixture, "work"), "remote": None},
                    "folders": [{"path": scan_dir, "remote": None}],
                },
            )
        )
        proc.stdin.write(msg("winc/pageOpened", {"page": "panel"}))
        proc.stdin.flush()
        expect(renders_with(reader, "smoke", 3) is not None, "页面渲染出项目卡片")

        # 3.5 状态栏已去掉「Java」文字项（不再发 winc/setStatus），工具栏去掉「放大到编辑区」按钮；
        #     顶部新增「日志路径」配置（默认 logs），日志框加高到 420。
        time.sleep(0.3)
        expect(not reader.find("winc/setStatus"), "不再设置状态栏文字项 Java")
        latest = latest_render(reader, "panel")
        root0 = {"children": latest["params"]["nodes"]} if latest else {"children": []}
        expect(find_node(root0, "log-dir") is not None, "顶部有日志路径输入框")
        expect("日志路径" in flat(root0), "页面展示日志路径标签")
        expect(find_node(root0, "open-editor") is None and "放大到编辑区" not in flat(root0),
               "工具栏已去掉放大到编辑区按钮")
        expect("端口 18080" in flat(root0), "jar 卡片显示启动参数配置的端口")

        # 3.6 编辑区页面仍可用（快捷键 / 命令面板打开）：pageOpened(editor) → 独立渲染 → 按 tab 关闭。
        t_ed = time.time()
        proc.stdin.write(msg("winc/pageOpened", {"page": "editor", "tab": 99}))
        proc.stdin.flush()
        ed_render = None
        deadline = time.time() + 3
        while time.time() < deadline and ed_render is None:
            for data in reader.find("winc/render", t_ed):
                if data["params"].get("page") == "editor" and "关闭编辑区面板" in flat(data["params"]["nodes"]):
                    ed_render = data
            time.sleep(0.05)
        expect(ed_render is not None, "编辑区标签页收到 page=editor 的独立渲染")
        t_ec = time.time()
        proc.stdin.write(msg("winc/click", {"page": "editor", "id": "close-editor"}))
        proc.stdin.flush()
        close_req = None
        deadline = time.time() + 2
        while time.time() < deadline and close_req is None:
            for data in reader.find("winc/openPage", t_ec):
                if data["params"].get("close"):
                    close_req = data
            time.sleep(0.05)
        expect(close_req is not None and close_req["params"].get("tab") == 99,
               "关闭编辑区面板按 tab 请求关闭对应标签")
        if close_req is not None:
            send_reply(proc, close_req["id"], result={"closed": True})
        proc.stdin.write(msg("winc/pageClosed", {"page": "editor", "tab": 99}))
        proc.stdin.flush()
        t_ec_after = time.time()
        time.sleep(0.6)
        extra_ed = [d for d in reader.find("winc/render", t_ec_after)
                    if d["params"].get("page") == "editor"]
        expect(not extra_ed, "关闭编辑区标签后不再向 editor 页面推送渲染")

        # 4. 启动。（首行输出来得快、渲染有 250ms 节流，瞬时的「启动中」不一定可见，
        #    只断言最终进入运行中并显示 PID。）
        t0 = time.time()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "start:smoke01"}))
        proc.stdin.flush()
        expect(renders_with(reader, "运行中", 5, t0) is not None, "启动后判定为运行中")
        expect(renders_with(reader, "PID", 5, t0) is not None, "运行中显示 PID")

        # 5. 停止。（SIGTERM 即刻生效，瞬时「停止中」同理不一定可见。）
        t1 = time.time()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "stop:smoke01"}))
        proc.stdin.flush()
        expect(renders_with(reader, "已停止", 6, t1) is not None, "停止后回到已停止")

        # 6. 日志文件有内容。
        log_path = os.path.join(data_dir, "logs", "smoke01.log")
        content = ""
        for _ in range(20):
            if os.path.exists(log_path):
                content = open(log_path, encoding="utf-8", errors="replace").read()
                if "hello" in content:
                    break
            time.sleep(0.2)
        expect("hello" in content, "日志捕获到子进程输出并落盘")
        expect("[WARN]" in content or "WARN" in content, "日志行带级别前缀")

        # 6.5 扫描 Winc 目录注册：扫描目录已在 initialize 的 folders 里（含未注册的 jar）。
        t2 = time.time()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "scan-winc"}))
        proc.stdin.flush()
        # 等待 winc/showPick 请求（首项 = 全部注册）。
        pick = None
        deadline = time.time() + 3
        while time.time() < deadline and pick is None:
            for data in reader.find("winc/showPick", t2):
                pick = data
            time.sleep(0.05)
        expect(pick is not None, "点击扫描目录后弹出 showPick")
        if pick is not None:
            items = pick["params"]["items"]
            expect("全部注册" in items[0]["label"], "首项为全部注册")
            expect(
                any("from-winc-folder" in item["label"] for item in items),
                "扫描到 Winc 目录下的 jar",
            )
            # 应答 showPick：选「全部注册」（index 0）。
            reply = {
                "jsonrpc": "2.0",
                "id": pick["id"],
                "result": {"index": 0},
            }
            proc.stdin.write(
                b"Content-Length: %d\r\n\r\n" % len(json.dumps(reply).encode())
                + json.dumps(reply).encode()
            )
            proc.stdin.flush()
            expect(renders_with(reader, "from-winc-folder", 3, t2) is not None, "全部注册后面板出现新项目")

        # 7. 内联参数编辑器：打开 → 输入 → 保存 → 落盘。
        t3 = time.time()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "edit:smoke01"}))
        proc.stdin.flush()
        expect(renders_with(reader, "JVM 参数", 3, t3) is not None, "参数按钮展开内联编辑器")
        proc.stdin.write(msg("winc/input", {"page": "panel", "id": "jvm-edit:smoke01", "value": "-Xmx999m"}))
        proc.stdin.write(msg("winc/input", {"page": "panel", "id": "prog-edit:smoke01", "value": "--smoke-flag"}))
        proc.stdin.flush()
        t4 = time.time()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "edit-save:smoke01"}))
        proc.stdin.flush()
        expect(renders_with(reader, "-Xmx999m", 3, t4) is not None, "保存后卡片信息行显示 JVM 参数")
        saved = json.load(open(os.path.join(data_dir, "projects.json")))
        expect(
            any(p["jvm_args"] == "-Xmx999m" and p["program_args"] == "--smoke-flag" for p in saved),
            "参数已落盘到 projects.json",
        )

        # 8. 测试按钮：夹具目录无 pom，mvn 快速失败并通知（验证整条链路）。
        t5 = time.time()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "test:smoke01"}))
        proc.stdin.flush()

        def notify_with(reader, needle, timeout, since):
            deadline = time.time() + timeout
            while time.time() < deadline:
                for data in reader.find("winc/notify", since):
                    if needle in data["params"]["message"]:
                        return data
                time.sleep(0.05)
            return None

        expect(
            notify_with(reader, "测试", 10, t5) is not None,
            "测试按钮触发 mvn 并在结束时通知（无 pom 快速失败）",
        )
        # 面板手动测试使用设置 testArgs（而非 MCP 参数），假 mvn 实际收到该参数。
        panel_args = open(mvn_args).read().strip().splitlines() if os.path.exists(mvn_args) else []
        expect(
            bool(panel_args) and panel_args[-1] == "test -Dtest=PanelCase",
            f"面板测试使用手动设置 testArgs（实际参数 {panel_args[-1:] }）",
        )

        # 8.1 测试日志视图：点「测试」后自动展开并切到测试日志视图（无需再点按钮），
        #     显示状态/来源/参数/输出；测试记录落盘 tests/<id>.json 与 <id>.test.log。
        test_record_path = os.path.join(data_dir, "tests", "smoke01.json")
        test_log_path = os.path.join(data_dir, "logs", "smoke01.test.log")
        record = {}
        for _ in range(20):
            if os.path.exists(test_record_path):
                try:
                    record = json.load(open(test_record_path))
                except (OSError, json.JSONDecodeError):
                    record = {}
                if record.get("status") == "failed":
                    break
            time.sleep(0.1)
        expect(
            record.get("source") == "panel"
            and record.get("args") == "test -Dtest=PanelCase"
            and record.get("status") == "failed"
            and record.get("exit_code") == 1
            and bool(record.get("run_id")),
            f"面板测试落盘运行记录 tests/<id>.json（{record}）",
        )
        test_view_ok = False
        deadline = time.time() + 4
        while time.time() < deadline and not test_view_ok:
            data = latest_render(reader, "panel", t5)
            if data:
                root = {"children": data["params"]["nodes"]}
                head = find_node(root, "log-head:smoke01") or {}
                view = find_node(root, "logview:smoke01") or {}
                tree = flat(root)
                head_text = head.get("text") or ""
                if (
                    "测试日志视图" in head_text
                    and "✗ 失败（退出码 1）" in head_text
                    and "面板" in head_text
                    and "mvn test -Dtest=PanelCase" in head_text
                    and record.get("run_id", "") in head_text
                    and "当前：测试日志视图（最近一次单元测试输出）" in tree
                    and "单元测试开始：mvn test -Dtest=PanelCase（smoke · panel）" in unfold(view.get("text"))
                    and "fake-mvn test -Dtest=PanelCase" in unfold(view.get("text"))
                    and "单元测试结束：退出码 1（failed）" in unfold(view.get("text"))
                ):
                    test_view_ok = True
                    break
            time.sleep(0.05)
        expect(test_view_ok, "点「测试」后自动展开并切到测试日志视图（头部状态/来源/参数/runId + 测试输出）")

        # 控件行「启动日志」切回启动视图；之后再点卡片「日志」收起日志区，给 8.5 重新展开留状态。
        t_mode = time.time()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "log-mode-run:smoke01"}))
        proc.stdin.flush()
        mode_ok = False
        deadline = time.time() + 3
        while time.time() < deadline and not mode_ok:
            data = latest_render(reader, "panel", t_mode)
            if data:
                root = {"children": data["params"]["nodes"]}
                head = find_node(root, "log-head:smoke01") or {}
                tree = flat(root)
                if (
                    find_node(root, "logview:smoke01") is not None
                    and "测试日志视图" not in (head.get("text") or "")
                    and "当前：启动日志视图（java 运行输出）" in tree
                    and "收起日志" in tree
                ):
                    mode_ok = True
                    break
            time.sleep(0.05)
        expect(mode_ok, "控件行「启动日志」切回启动日志视图")
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "log:smoke01"}))
        proc.stdin.flush()
        closed_ok = False
        deadline = time.time() + 3
        while time.time() < deadline and not closed_ok:
            data = latest_render(reader, "panel", t_mode)
            if data and find_node({"children": data["params"]["nodes"]}, "logview:smoke01") is None:
                closed_ok = True
                break
            time.sleep(0.05)
        expect(closed_ok, "启动视图下点「收起日志」收起日志区")

        # 8.5 折行与匹配导航：先点开日志区，mvn 输出里有长行与 ERROR。
        t_log = time.time()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "log:smoke01"}))
        proc.stdin.flush()
        expect(renders_with(reader, "↩", 4, t_log) is not None, "长行折行显示续行符")
        # 宽布局与放大按钮
        wide_ok = any(
            d["params"].get("width") == "wide" for d in reader.find("winc/render", t_log)
        )
        expect(wide_ok, "整页渲染使用宽布局（width=wide）")
        expect(renders_with(reader, "放大", 4, t_log) is not None, "日志区有放大按钮")
        expect(renders_with(reader, "查询", 4, t_log) is not None, "日志搜索区有查询按钮")

        # 8.5.0 展开状态互不干扰：另一个 jar 打开日志/参数时，第一个 jar 已展开的日志不被收起。
        all_projects = json.load(open(os.path.join(data_dir, "projects.json")))
        other = next((x for x in all_projects if x["id"] != "smoke01"), None)
        if other is not None:
            oid = other["id"]
            t_multi = time.time()
            proc.stdin.write(msg("winc/click", {"page": "panel", "id": f"log:{oid}"}))
            proc.stdin.flush()
            both_ok = False
            deadline = time.time() + 3
            while time.time() < deadline and not both_ok:
                for d in reader.find("winc/render", t_multi):
                    root = {"children": d["params"]["nodes"]}
                    if find_node(root, "logview:smoke01") and find_node(root, f"logview:{oid}"):
                        both_ok = True
                        break
                time.sleep(0.05)
            expect(both_ok, "第二个 jar 展开日志时，第一个 jar 的日志仍保持展开")
            t_multi2 = time.time()
            proc.stdin.write(msg("winc/click", {"page": "panel", "id": f"edit:{oid}"}))
            proc.stdin.flush()
            both_edit = False
            deadline = time.time() + 3
            while time.time() < deadline and not both_edit:
                for d in reader.find("winc/render", t_multi2):
                    root = {"children": d["params"]["nodes"]}
                    if find_node(root, "logview:smoke01") and find_node(root, f"jvm-edit:{oid}"):
                        both_edit = True
                        break
                time.sleep(0.05)
            expect(both_edit, "第二个 jar 打开参数时，第一个 jar 的日志仍不收起")
            # 收起第二个 jar 的日志，第一个 jar 的日志依旧保留。
            t_multi3 = time.time()
            proc.stdin.write(msg("winc/click", {"page": "panel", "id": f"edit-cancel:{oid}"}))
            proc.stdin.write(msg("winc/click", {"page": "panel", "id": f"log:{oid}"}))
            proc.stdin.flush()
            only_first = False
            deadline = time.time() + 3
            while time.time() < deadline and not only_first:
                for d in reader.find("winc/render", t_multi3):
                    root = {"children": d["params"]["nodes"]}
                    if find_node(root, "logview:smoke01") and not find_node(root, f"logview:{oid}"):
                        only_first = True
                        break
                time.sleep(0.05)
            expect(only_first, "收起第二个 jar 的日志不影响第一个 jar 的日志")

        # 固定尺寸校验：普通日志外框 maxHeight=420 / anchor=end，内容至少 26 行
        # （不足 26 行前补空行贴底；超出 26 行保留全部行，由框内滚动条查看）。
        fixed_ok = False
        deadline = time.time() + 3
        while time.time() < deadline and not fixed_ok:
            for data in reader.find("winc/render", t_log):
                root = {"children": data["params"]["nodes"]}
                box = find_node(root, "log-box-smoke01")
                code = find_node(root, "logview:smoke01")
                if box and code:
                    text = code.get("text", "") or ""
                    if (box.get("maxHeight") == 420 and box.get("anchor") == "end"
                            and text.count("\n") + 1 >= 26):
                        fixed_ok = True
                        break
            time.sleep(0.05)
        expect(fixed_ok, "日志展示框固定 maxHeight=420、anchor=end，内容至少 26 行（不足补空行、超出全部保留）")

        # 放大为模态视图：整页切换为日志模态卡片，未知尺寸时 maxHeight=540、anchor=end，
        # 显示全部日志行且不前补空行（顶部无多余空白），背景 tabs 隐藏。
        t_big = time.time()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "log-big:smoke01"}))
        proc.stdin.flush()
        modal_ok = False
        modal_lines = 0
        deadline = time.time() + 3
        while time.time() < deadline and not modal_ok:
            for data in reader.find("winc/render", t_big):
                root = {"children": data["params"]["nodes"]}
                modal = find_node(root, "log-modal")
                box = find_node(root, "log-modal-box")
                code = find_node(root, "logview:smoke01")
                tabs = find_node(root, "main-tabs")
                head = find_node(root, "log-head:smoke01") or {}
                if modal and box and code and not tabs:
                    text = code.get("text", "") or ""
                    head_text = head.get("text") or ""
                    count = re.search(r"共 (\d+) 行", head_text)
                    lines = text.split("\n") if text else []
                    if (box.get("maxHeight") == 540 and box.get("anchor") == "end"
                            and text and not text.startswith("\n")
                            and count and int(count.group(1)) == len(lines)
                            and "可在日志框内滚动查看全部" in head_text):
                        modal_lines = len(lines)
                        modal_ok = True
                        break
            time.sleep(0.05)
        expect(modal_ok, "放大进入模态视图（maxHeight=540、anchor=end、全部行无前导空行、隐藏背景）")
        # 模态关键字框声明 escape 键；放大后插件发 winc/focus 请求把焦点放到该输入框。
        keys_ok = False
        deadline = time.time() + 3
        while time.time() < deadline and not keys_ok:
            for data in reader.find("winc/render", t_big):
                node = find_node({"children": data["params"]["nodes"]}, "filter:smoke01")
                if node and node.get("keys") == ["escape"]:
                    keys_ok = True
                    break
            time.sleep(0.05)
        expect(keys_ok, "模态日志关键字框声明 escape 键")
        focus_ok = False
        deadline = time.time() + 3
        while time.time() < deadline and not focus_ok:
            for req in reader.find("winc/focus", t_big):
                p = req.get("params") or {}
                if p.get("page") == "panel" and p.get("id") == "filter:smoke01":
                    focus_ok = True
                    break
            time.sleep(0.05)
        expect(focus_ok, "放大日志后请求宿主聚焦模态关键字框（用于接收 Esc）")

        # 按 Esc（宿主发出 winc/key escape）还原回普通视图。
        t_restore = time.time()
        proc.stdin.write(msg("winc/key", {"page": "panel", "tab": 1, "id": "filter:smoke01", "key": "escape"}))
        proc.stdin.flush()
        back_ok = False
        deadline = time.time() + 3
        while time.time() < deadline and not back_ok:
            for data in reader.find("winc/render", t_restore):
                if find_node({"children": data["params"]["nodes"]}, "log-box-smoke01") and not find_node({"children": data["params"]["nodes"]}, "log-modal"):
                    back_ok = True
                    break
            time.sleep(0.05)
        expect(back_ok, "还原后回到原位置固定尺寸日志框")

        # 8.5.0.1 宿主告知页面高度后：放大视图用 grow 撑满屏幕，显示全部行（不再按高度截断）。
        proc.stdin.write(msg("winc/pageResized", {"page": "panel", "tab": 1, "width": 1142, "height": 758}))
        t_fill = time.time()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "log-big:smoke01"}))
        proc.stdin.flush()
        fill_ok = False
        deadline = time.time() + 3
        while time.time() < deadline and not fill_ok:
            for data in reader.find("winc/render", t_fill):
                root = {"children": data["params"]["nodes"]}
                modal = find_node(root, "log-modal")
                box = find_node(root, "log-modal-box")
                code = find_node(root, "logview:smoke01")
                head = find_node(root, "log-head:smoke01") or {}
                count = re.search(r"共 (\d+) 行", head.get("text") or "")
                if (
                    modal
                    and box
                    and code
                    and count
                    and modal.get("grow") is True
                    and box.get("grow") is True
                    and "maxHeight" not in box
                    and box.get("anchor") == "end"
                    # 放大视图按窗口宽度折行后显示全部行（行数 = 头部「共 N 行」），不再按高度截断。
                    and len((code.get("text") or "").split("\n")) == int(count.group(1))
                    and len((code.get("text") or "").split("\n")) > 0
                ):
                    fill_ok = True
                    break
            time.sleep(0.05)
        expect(fill_ok, "放大日志撑满屏幕（grow 占满页面高度、仍显示全部日志行，框内滚动查看）")
        # 8.5.0.2 放大视图自动折行：不再按列切片、无左右平移按钮，长行折行完整展示。
        wrap_ok = False
        deadline = time.time() + 3
        while time.time() < deadline and not wrap_ok:
            for data in reader.find("winc/render", t_fill):
                root = {"children": data["params"]["nodes"]}
                code = find_node(root, "logview:smoke01")
                if (
                    code
                    and not find_node(root, "log-left:smoke01")
                    and not find_node(root, "log-right:smoke01")
                ):
                    body = code.get("text") or ""
                    if "自动折行" in flat(root) and all(len(line) <= 157 for line in body.split("\n")):
                        wrap_ok = True
                        break
            time.sleep(0.05)
        expect(wrap_ok, "放大日志自动折行（无左右平移按钮，行宽受控不截断）")
        t_restore2 = time.time()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "log-big:smoke01"}))
        proc.stdin.flush()
        back2 = False
        deadline = time.time() + 3
        while time.time() < deadline and not back2:
            for data in reader.find("winc/render", t_restore2):
                root = {"children": data["params"]["nodes"]}
                if find_node(root, "log-box-smoke01") and not find_node(root, "log-modal"):
                    back2 = True
                    break
            time.sleep(0.05)
        expect(back2, "撑满屏幕的放大视图可还原")

        # 8.5.1 停止/恢复日志实时刷新：启动应用制造持续输出，暂停时不再推送 logview 更新。
        # 同时验证：启动 / 重启前会清空上一次的启动日志（文件保留、内容截断为空，不追加旧日志）。
        runtime_log = os.path.join(data_dir, "logs", "smoke01.log")
        assert os.path.exists(runtime_log), "日志文件应存在于日志目录"
        with open(runtime_log, "a", encoding="utf-8") as f:
            f.write("00:00:00 INFO OLD_SENTINEL_BEFORE_START\n")
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "start:smoke01"}))
        proc.stdin.flush()
        expect(renders_with(reader, "运行中", 5, time.time() - 0.2) is not None, "日志测试前重新启动应用")
        cleared_on_start = False
        deadline = time.time() + 3
        while time.time() < deadline and not cleared_on_start:
            if os.path.exists(runtime_log):
                content = open(runtime_log, encoding="utf-8", errors="replace").read()
                if (
                    "OLD_SENTINEL_BEFORE_START" not in content
                    and "ERROR 2026-01-01" not in content
                    and "hello 0" in content
                ):
                    cleared_on_start = True
                    break
            time.sleep(0.05)
        expect(cleared_on_start, "启动前清空上一次启动日志（保留文件，不追加旧内容）")
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "log-pause:smoke01"}))
        proc.stdin.flush()
        expect(renders_with(reader, "已停止日志实时刷新", 3) is not None, "点击停止日志刷新后显示暂停状态")
        time.sleep(0.4)
        t_p0 = time.time()

        def logview_pushes(since):
            return [d for d in reader.find("winc/update", since) if d["params"].get("id") == "logview:smoke01"]

        p0_count = len(logview_pushes(t_p0))
        time.sleep(1.2)
        expect(len(logview_pushes(t_p0)) - p0_count == 0, "暂停期间没有自动 logview 推送")
        t_res = time.time()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "log-resume:smoke01"}))
        proc.stdin.flush()
        deadline = time.time() + 3
        resumed = False
        while time.time() < deadline and not resumed:
            if logview_pushes(t_res):
                resumed = True
            time.sleep(0.05)
        expect(resumed, "恢复实时刷新后重新收到 logview 更新")
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "stop:smoke01"}))
        proc.stdin.flush()
        expect(renders_stopped(reader, 6, t_res) is not None, "日志测试结束后停止应用")

        # 重启前同样清空上一次启动日志：先启动，写入标记，再点「重启」。
        t_rs = time.time()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "start:smoke01"}))
        proc.stdin.flush()
        expect(renders_with(reader, "运行中", 5, t_rs) is not None, "重启验证前启动应用")
        with open(runtime_log, "a", encoding="utf-8") as f:
            f.write("00:00:00 INFO OLD_SENTINEL_BEFORE_RESTART\n")
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "restart:smoke01"}))
        proc.stdin.flush()
        cleared_on_restart = False
        deadline = time.time() + 6
        while time.time() < deadline and not cleared_on_restart:
            if os.path.exists(runtime_log):
                content = open(runtime_log, encoding="utf-8", errors="replace").read()
                if (
                    "OLD_SENTINEL_BEFORE_RESTART" not in content
                    and "OLD_SENTINEL_BEFORE_START" not in content
                    and "hello 0" in content
                ):
                    cleared_on_restart = True
                    break
            time.sleep(0.05)
        expect(cleared_on_restart, "重启前清空上一次启动日志（保留文件，不追加旧内容）")
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "stop:smoke01"}))
        proc.stdin.flush()
        expect(renders_stopped(reader, 6, time.time() - 0.2) is not None, "重启验证后停止应用")

        # 重启清空了旧日志：重新运行测试生成 ERROR 输出，供下面的关键字搜索使用。
        t_regen = time.time()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "test:smoke01"}))
        proc.stdin.flush()
        regen_ok = False
        deadline = time.time() + 10
        while time.time() < deadline and not regen_ok:
            data = latest_render(reader, "panel", t_regen)
            if data:
                node = find_node({"children": data["params"]["nodes"]}, "logview:smoke01")
                if node and "ERROR 2026-01-01" in (node.get("text") or ""):
                    regen_ok = True
                    break
            time.sleep(0.05)
        expect(regen_ok, "重启清空旧日志后重新运行测试，新输出进入启动日志")

        t_nav = time.time()
        proc.stdin.write(msg("winc/input", {"page": "panel", "id": "filter:smoke01", "value": "ERROR"}))
        proc.stdin.flush()
        expect(renders_with(reader, "个匹配", 4, t_nav) is not None, "关键字过滤后出现匹配导航")
        # 关键字高亮：日志视图为等宽富文本，命中处是黄底加粗 span。
        hl = False
        deadline = time.time() + 3
        while time.time() < deadline and not hl:
            latest = latest_render(reader, "panel", t_nav)
            node = find_node({"children": latest["params"]["nodes"]}, "logview:smoke01") if latest else None
            spans = (node or {}).get("spans") or []
            if (
                node
                and node.get("mono") is True
                and any(s.get("bg") == "ansi:yellow" and s.get("text", "").upper() == "ERROR" for s in spans)
            ):
                hl = True
                break
            time.sleep(0.05)
        expect(hl, "日志搜索命中的关键字高亮显示（黄底 span）")
        expect(renders_with(reader, "下一个", 4, t_nav) is not None, "导航行有上一个/下一个按钮")
        t_next = time.time()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "next-match:smoke01"}))
        proc.stdin.flush()
        expect(renders_with(reader, "第 2 /", 4, t_next) is not None, "下一个匹配跳转")
        t_search = time.time()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "log-search:smoke01"}))
        proc.stdin.flush()
        expect(
            renders_with(reader, "第 1 /", 4, t_search) is not None,
            "点击查询按钮按关键字重新检索并回到第 1 个匹配",
        )
        proc.stdin.write(msg("winc/input", {"page": "panel", "id": "filter:smoke01", "value": ""}))
        proc.stdin.flush()

        # 8.6 数据库独立 Tab：只含数据库配置；查询入口仅点击选中后显示；表单可录入/修改。
        t_db = time.time()
        proc.stdin.write(msg("winc/change", {"page": "panel", "id": "main-tabs", "property": "selected", "value": 1}))
        proc.stdin.flush()
        db_root = None
        deadline = time.time() + 3
        while time.time() < deadline and db_root is None:
            data = latest_render(reader, "panel", t_db)
            if data:
                tabs = find_node({"children": data["params"]["nodes"]}, "main-tabs")
                if tabs and tabs.get("selected") == 1 and "本地测试库" in flat(tabs["children"][1]):
                    db_root = tabs["children"][1]
            time.sleep(0.05)
        expect(db_root is not None, "切换到数据库独立 Tab 并选中下标 1")
        if db_root is not None:
            expect(find_node(db_root, "sql-input") is None, "未点击数据库配置前查询入口隐藏")
            expect("尚未选择数据库配置" in flat(db_root), "显示未选择配置的提示")
            expect("JVM" not in flat(db_root) and find_node(db_root, "new") is None,
                   "数据库 Tab 内不含 Java 项目与配置项")

        t_sel = time.time()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "db-select:dbtest01"}))
        proc.stdin.flush()
        sel_ok = False
        deadline = time.time() + 3
        while time.time() < deadline and not sel_ok:
            data = latest_render(reader, "panel", t_sel)
            if data:
                root = db_tab_root(data)
                if root and find_node(root, "sql-input") is not None and "数据库查询 · 本地测试库" in flat(root):
                    sel_ok = True
                    break
            time.sleep(0.05)
        expect(sel_ok, "点击数据库配置后才显示查询入口")

        proc.stdin.write(msg("winc/input", {"page": "panel", "id": "sql-input", "value": "SELECT 1; SELECT 2"}))
        t_run = time.time()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "db-run"}))
        proc.stdin.flush()
        expect(renders_with(reader, "✗ 连接失败", 6, t_run) is not None, "无服务时连接失败反馈")

        # 手动新增 + 修改 + 删除表单。
        t_form = time.time()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "db-add"}))
        proc.stdin.flush()
        expect(renders_with(reader, "新增数据库配置", 3, t_form) is not None, "打开手动新增数据库配置表单")
        proc.stdin.write(msg("winc/change", {"page": "panel", "id": "dbf-kind", "property": "value", "value": "postgres"}))
        proc.stdin.flush()
        kind_port_ok = False
        deadline = time.time() + 3
        while time.time() < deadline and not kind_port_ok:
            data = latest_render(reader, "panel", t_form)
            if data:
                port_node = find_node({"children": data["params"]["nodes"]}, "dbf-port")
                if port_node and port_node.get("value") == "5432":
                    kind_port_ok = True
                    break
            time.sleep(0.05)
        expect(kind_port_ok, "引擎切换为 postgres 时默认端口联动为 5432")
        proc.stdin.write(msg("winc/input", {"page": "panel", "id": "dbf-name", "value": "表单库"}))
        proc.stdin.write(msg("winc/input", {"page": "panel", "id": "dbf-host", "value": "127.0.0.1"}))
        proc.stdin.write(msg("winc/input", {"page": "panel", "id": "dbf-user", "value": "u1"}))
        proc.stdin.write(msg("winc/input", {"page": "panel", "id": "dbf-password", "value": "pw1"}))
        proc.stdin.write(msg("winc/input", {"page": "panel", "id": "dbf-database", "value": "mydb"}))
        proc.stdin.flush()
        # 密码框旁「显示」/「隐藏」切换明文查看（节点 id 随之切换，值保留）。
        t_pw = time.time()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "dbf-password-toggle"}))
        proc.stdin.flush()
        pw_ok = False
        deadline = time.time() + 3
        while time.time() < deadline and not pw_ok:
            data = latest_render(reader, "panel", t_pw)
            if data:
                root = {"children": data["params"]["nodes"]}
                shown = find_node(root, "dbf-password-visible")
                toggle = find_node(root, "dbf-password-toggle")
                if (shown and shown.get("kind") == "text" and shown.get("value") == "pw1"
                        and toggle and toggle.get("text") == "隐藏"):
                    pw_ok = True
                    break
            time.sleep(0.05)
        expect(pw_ok, "点击密码旁「显示」切换为明文并保留已填密码")
        t_pw2 = time.time()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "dbf-password-toggle"}))
        proc.stdin.flush()
        pw_hide = False
        deadline = time.time() + 3
        while time.time() < deadline and not pw_hide:
            data = latest_render(reader, "panel", t_pw2)
            if data:
                root = {"children": data["params"]["nodes"]}
                hidden = find_node(root, "dbf-password")
                toggle = find_node(root, "dbf-password-toggle")
                if (hidden and hidden.get("kind") == "password" and hidden.get("value") == "pw1"
                        and toggle and toggle.get("text") == "显示"):
                    pw_hide = True
                    break
            time.sleep(0.05)
        expect(pw_hide, "点击「隐藏」切回密码框并保留密码")
        t_save = time.time()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "db-form-save"}))
        proc.stdin.flush()
        expect(renders_with(reader, "表单库", 3, t_save) is not None, "保存后回到列表并显示新配置")
        saved_dbs = json.load(open(os.path.join(data_dir, "databases.json")))
        expect(len(saved_dbs) == 2 and any(d.get("kind") == "postgres" and d.get("database") == "mydb" for d in saved_dbs),
               "新配置已落盘 databases.json（含引擎与库名）")
        new_db = next(d for d in saved_dbs if d["name"] == "表单库")
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": f"db-edit:{new_db['id']}"}))
        proc.stdin.flush()
        expect(renders_with(reader, "编辑数据库配置", 3) is not None, "打开编辑配置表单")
        proc.stdin.write(msg("winc/input", {"page": "panel", "id": "dbf-name", "value": "表单库改名"}))
        proc.stdin.flush()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "db-form-save"}))
        proc.stdin.flush()
        expect(renders_with(reader, "表单库改名", 3) is not None, "修改配置名称后保存成功")
        saved_dbs = json.load(open(os.path.join(data_dir, "databases.json")))
        expect(len(saved_dbs) == 2 and saved_dbs[1]["name"] == "表单库改名" and saved_dbs[1]["password"] == "pw1",
               "修改保留原 id 与密码并落盘")

        # 8.7 数据库配置模糊搜索（配置名称 / 主机 IP / 端口 / 用户名）+ 类型筛选。
        #     仅输入草稿不改列表；点「查询」或回车才生效；类型下拉即时筛选；清空筛选恢复全部。
        def wait_db(since, pred, timeout=3):
            """等待数据库 Tab 的新渲染满足 pred(tab_root)：返回 tab_root 或 None。"""
            deadline = time.time() + timeout
            while time.time() < deadline:
                data = latest_render(reader, "panel", since)
                if data:
                    root = db_tab_root(data)
                    if root is not None and pred(root):
                        return root
                time.sleep(0.05)
            return None

        def db_type_draft(value):
            """输入搜索草稿并等待草稿回显（避免把草稿渲染误当查询结果）。"""
            ts = time.time()
            proc.stdin.write(msg("winc/input", {"page": "panel", "id": "db-search", "value": value}))
            proc.stdin.flush()
            return wait_db(ts, lambda r: (find_node(r, "db-search") or {}).get("value") == value)

        # 仅输入不过滤：两个配置仍都在。
        draft_root = db_type_draft("表单")
        expect(
            draft_root is not None
            and "本地测试库" in flat(draft_root)
            and "表单库改名" in flat(draft_root),
            "仅输入数据库搜索词不改列表（需点查询或回车生效）",
        )
        # 回车按配置名称过滤。
        t_db_submit = time.time()
        proc.stdin.write(msg("winc/submit", {"page": "panel", "id": "db-search", "value": "表单"}))
        proc.stdin.flush()
        root = wait_db(t_db_submit, lambda r: "筛选：显示 1 / 2 个数据库配置" in flat(r))
        expect(
            root is not None
            and "表单库改名" in flat(root)
            and "本地测试库" not in flat(root),
            "数据库搜索框回车按配置名称过滤（显示 1 / 2）",
        )
        # 主机 IP：点「查询」按钮生效（两个配置主机都是 127.0.0.1）。
        db_type_draft("127.0.0.1")
        t_db_btn = time.time()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "db-search-btn"}))
        proc.stdin.flush()
        root = wait_db(
            t_db_btn,
            lambda r: (find_node(r, "db-search") or {}).get("value") == "127.0.0.1"
            and "筛选：显示 2 / 2 个数据库配置" in flat(r),
        )
        expect(
            root is not None,
            "按主机 IP 127.0.0.1 点「查询」命中 2 个配置",
        )
        # 端口：33999 只命中 本地测试库。
        db_type_draft("33999")
        t_db_port = time.time()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "db-search-btn"}))
        proc.stdin.flush()
        root = wait_db(t_db_port, lambda r: "筛选：显示 1 / 2 个数据库配置" in flat(r))
        expect(
            root is not None
            and "本地测试库" in flat(root)
            and "表单库改名" not in flat(root),
            "按端口 33999 点「查询」命中 本地测试库",
        )
        # 用户名：u1 只命中 表单库改名（回车触发）。
        db_type_draft("u1")
        t_db_user = time.time()
        proc.stdin.write(msg("winc/submit", {"page": "panel", "id": "db-search", "value": "u1"}))
        proc.stdin.flush()
        root = wait_db(
            t_db_user,
            lambda r: (find_node(r, "db-search") or {}).get("value") == "u1"
            and "表单库改名" in flat(r)
            and "本地测试库" not in flat(r),
        )
        expect(root is not None, "按用户名 u1 回车搜索命中 表单库改名")
        # 无匹配：空状态提示且不渲染配置卡片。
        db_type_draft("zzz-no-db")
        t_db_none = time.time()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "db-search-btn"}))
        proc.stdin.flush()
        root = wait_db(t_db_none, lambda r: "没有匹配的数据库配置（共 2 个）" in flat(r))
        expect(
            root is not None
            and "本地测试库" not in flat(root)
            and "表单库改名" not in flat(root),
            "数据库搜索无匹配时显示空状态提示",
        )
        # 清空筛选：恢复全部配置。
        t_db_clear = time.time()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "db-search-clear"}))
        proc.stdin.flush()
        root = wait_db(
            t_db_clear,
            lambda r: (find_node(r, "db-search") or {}).get("value") == ""
            and "本地测试库" in flat(r)
            and "表单库改名" in flat(r),
        )
        expect(root is not None, "点「清空筛选」恢复全部数据库配置")
        # 类型筛选：宿主下拉框发送选项下标（全部=0 / mysql=1 / postgres=2）。
        t_db_kind = time.time()
        proc.stdin.write(msg(
            "winc/change",
            {"page": "panel", "id": "db-kind-filter", "property": "value", "value": 2},
        ))
        proc.stdin.flush()
        root = wait_db(t_db_kind, lambda r: "筛选：显示 1 / 2 个数据库配置（类型：postgres）" in flat(r))
        expect(
            root is not None
            and "表单库改名" in flat(root)
            and "本地测试库" not in flat(root),
            "类型筛选选择 postgres 仅显示 PostgreSQL 配置",
        )
        # 类型 + 关键字组合：postgres 下搜 mysql 专属端口 33999 → 无匹配。
        db_type_draft("33999")
        t_db_combo = time.time()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "db-search-btn"}))
        proc.stdin.flush()
        root = wait_db(t_db_combo, lambda r: "没有匹配的数据库配置（共 2 个）" in flat(r))
        expect(root is not None, "类型 postgres + 搜索词 33999 组合无匹配")
        # 清空筛选同时重置关键字、生效词与类型筛选。
        t_db_clear2 = time.time()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "db-search-clear"}))
        proc.stdin.flush()
        root = wait_db(
            t_db_clear2,
            lambda r: (find_node(r, "db-search") or {}).get("value") == ""
            and "本地测试库" in flat(r)
            and "表单库改名" in flat(r)
            and "筛选：" not in flat(r),
        )
        expect(root is not None, "清空筛选同时重置关键字与类型筛选")

        # 切回 Java Tab 供后续项目同步断言。
        proc.stdin.write(msg("winc/change", {"page": "panel", "id": "main-tabs", "property": "selected", "value": 0}))
        proc.stdin.flush()

        # 9. 双侧实时同步 + MCP 触发的视图自动切换（启动 / 单元测试）。
        t6 = time.time()
        mcp = subprocess.Popen(
            [binary, "--mcp"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            env=env,
        )
        mcp_lines = []
        mcp_lock = threading.Lock()

        def mcp_reader():
            for raw in mcp.stdout:
                line_text = raw.decode(errors="replace").strip()
                if not line_text:
                    continue
                try:
                    parsed = json.loads(line_text)
                except json.JSONDecodeError:
                    continue
                with mcp_lock:
                    mcp_lines.append(parsed)

        threading.Thread(target=mcp_reader, daemon=True).start()
        mcp_ident = [0]

        def mcp_send(payload):
            mcp.stdin.write((json.dumps(payload) + "\n").encode())
            mcp.stdin.flush()

        def mcp_wait(ident, timeout=8):
            deadline = time.time() + timeout
            while time.time() < deadline:
                with mcp_lock:
                    for item in mcp_lines:
                        if item.get("id") == ident and ("result" in item or "error" in item):
                            return item
                time.sleep(0.03)
            return None

        def mcp_tool(tool, args=None):
            mcp_ident[0] += 1
            ident = mcp_ident[0]
            mcp_send({"jsonrpc": "2.0", "id": ident, "method": "tools/call",
                      "params": {"name": tool, "arguments": args or {}}})
            reply = mcp_wait(ident, timeout=15)
            if reply is None:
                return None, ""
            result = reply.get("result") or {}
            text = result["content"][0].get("text", "") if result.get("content") else ""
            if result.get("isError") or "error" in reply:
                return None, text or str(reply.get("error"))
            try:
                return (json.loads(text) if text else None), text
            except json.JSONDecodeError:
                return None, text

        # 握手（回显客户端协议版本）。
        mcp_ident[0] += 1
        mcp_send({"jsonrpc": "2.0", "id": mcp_ident[0], "method": "initialize",
                  "params": {"protocolVersion": "2025-03-26"}})
        init_reply = mcp_wait(mcp_ident[0], timeout=5)
        expect(
            init_reply is not None
            and init_reply["result"]["protocolVersion"] == "2025-03-26",
            "面板侧另起的 MCP 进程握手成功并回显协议版本",
        )
        mcp_send({"jsonrpc": "2.0", "method": "notifications/initialized"})

        sync_jar = os.path.join(fixture, "sync-proj.jar")
        shutil.copy(jar, sync_jar)  # 未注册过的新 jar，create_project 才会写盘
        created, _ = mcp_tool("create_project", {"jar": sync_jar, "name": "sync-proj"})
        expect(created is not None and created.get("registered"), "MCP 侧 create_project 成功")
        expect(renders_with(reader, "sync-proj", 4, t6) is not None,
               "MCP 侧注册的项目实时出现在面板（文件监视重载）")
        sync_id = (created or {}).get("id")
        if not sync_id:
            sync_id = next(
                (x["id"] for x in json.load(open(os.path.join(data_dir, "projects.json")))
                 if x["name"] == "sync-proj"), None
            )

        # 9.1 MCP 触发启动 → 面板自动切换到该项目的启动日志视图。
        t_ms = time.time()
        started, _ = mcp_tool("start_project", {"project": "sync-proj"})
        expect(
            started is not None
            and started.get("started") is True
            and started.get("alreadyRunning") is False,
            f"MCP start_project 启动进程（{started}）",
        )
        run_view_ok = False
        deadline = time.time() + 6
        while time.time() < deadline and not run_view_ok:
            data = latest_render(reader, "panel", t_ms)
            if data:
                root = {"children": data["params"]["nodes"]}
                view = find_node(root, f"logview:{sync_id}")
                tree = flat(root)
                if (
                    view is not None
                    and "当前：启动日志视图（java 运行输出）" in tree
                    and "hello" in (view.get("text") or "")
                ):
                    run_view_ok = True
                    break
            time.sleep(0.05)
        expect(run_view_ok, "MCP 启动后页面自动切到启动日志视图并显示进程输出")
        expect(notify_with(reader, "MCP 已启动", 3, t_ms) is not None,
               "MCP 启动触发页面切换通知")

        # 9.2 MCP 触发单元测试 → 面板自动切到该次测试日志视图，参数来自 MCP 传入。
        with open(os.path.join(fixture, "mvn_sleep"), "w") as f:
            f.write("3")

        def args_lines():
            if not os.path.exists(mvn_args):
                return []
            return open(mvn_args).read().strip().splitlines()

        args_before = len(args_lines())
        t_mt = time.time()
        tested, _ = mcp_tool("run_tests", {"project": "sync-proj",
                                           "testArgs": "test -Dtest=McpPanelCase"})
        expect(
            tested is not None
            and tested.get("started") is True
            and tested.get("alreadyRunning") is False
            and tested.get("testArgs") == "test -Dtest=McpPanelCase"
            and bool(tested.get("runId"))
            and tested.get("state") in ("testing", "running"),
            f"MCP run_tests 使用传入 testArgs 启动测试（{tested}）",
        )
        mcp_run_id = (tested or {}).get("runId", "")
        mcp_args_ok = False
        deadline = time.time() + 3
        while time.time() < deadline and not mcp_args_ok:
            now_lines = args_lines()
            if len(now_lines) > args_before and now_lines[-1] == "test -Dtest=McpPanelCase":
                mcp_args_ok = True
            time.sleep(0.05)
        expect(mcp_args_ok, "假 mvn 实际收到 MCP 传入的 testArgs")
        test_view_ok = False
        deadline = time.time() + 4
        while time.time() < deadline and not test_view_ok:
            data = latest_render(reader, "panel", t_mt)
            if data:
                root = {"children": data["params"]["nodes"]}
                head = find_node(root, f"log-head:{sync_id}") or {}
                view = find_node(root, f"logview:{sync_id}") or {}
                head_text = head.get("text") or ""
                view_text = unfold(view.get("text"))
                if (
                    "测试日志视图" in head_text
                    and "MCP" in head_text
                    and "mvn test -Dtest=McpPanelCase" in head_text
                    and mcp_run_id in head_text
                    and "当前：测试日志视图（最近一次单元测试输出）" in flat(root)
                    and "单元测试开始：mvn test -Dtest=McpPanelCase（sync-proj · mcp）" in view_text
                    and "fake-mvn test -Dtest=McpPanelCase" in view_text
                ):
                    test_view_ok = True
                    break
            time.sleep(0.05)
        expect(test_view_ok, "MCP 触发单元测试后页面自动切到该次测试日志视图（头部含 MCP/参数/runId）")

        # 9.2.1 重复触发：复用运行中实例，不重新调用 mvn，页面保持同一 test run 视图。
        dup, _ = mcp_tool("run_tests", {"project": "sync-proj", "args": "verify -Pother"})
        expect(
            dup is not None
            and dup.get("started") is False
            and dup.get("alreadyRunning") is True
            and dup.get("runId") == mcp_run_id
            and dup.get("testArgs") == "test -Dtest=McpPanelCase",
            f"重复触发单元测试复用运行中实例（{dup}）",
        )
        after_dup = args_lines()
        expect(
            len(after_dup) == args_before + 1 and after_dup[-1] == "test -Dtest=McpPanelCase",
            "重复触发不重新调用 mvn（参数文件仅追加一次）",
        )

        # 9.2.2 测试结束（假 mvn 退出码 1）：面板自动刷新状态与测试输出。
        record_done = {}
        deadline = time.time() + 8
        while time.time() < deadline:
            record_path = os.path.join(data_dir, "tests", f"{sync_id}.json")
            if os.path.exists(record_path):
                try:
                    record_done = json.load(open(record_path))
                except (OSError, json.JSONDecodeError):
                    record_done = {}
                if record_done.get("status") == "failed" and record_done.get("exit_code") == 1:
                    break
            time.sleep(0.1)
        expect(
            record_done.get("status") == "failed"
            and record_done.get("exit_code") == 1
            and record_done.get("source") == "mcp"
            and record_done.get("args") == "test -Dtest=McpPanelCase"
            and record_done.get("run_id") == mcp_run_id,
            f"MCP 测试结束记录落盘为失败（{record_done}）",
        )
        finished_view_ok = False
        deadline = time.time() + 4
        while time.time() < deadline and not finished_view_ok:
            data = latest_render(reader, "panel", t_mt)
            if data:
                root = {"children": data["params"]["nodes"]}
                head = find_node(root, f"log-head:{sync_id}") or {}
                view = find_node(root, f"logview:{sync_id}") or {}
                head_text = head.get("text") or ""
                view_text = unfold(view.get("text"))
                if (
                    "测试日志视图" in head_text
                    and "✗ 失败（退出码 1）" in head_text
                    and "MCP" in head_text
                    and mcp_run_id in head_text
                    and "单元测试结束：退出码 1（failed）" in view_text
                    and "当前：测试日志视图（最近一次单元测试输出）" in flat(root)
                ):
                    finished_view_ok = True
                    break
            time.sleep(0.05)
        expect(finished_view_ok, "另一侧测试结束后面板测试日志视图状态/输出自动刷新")

        # 9.3 失败场景：空参数 / 不存在项目报错，且不写 UI 信号（页面保持当前视图）。
        signal_path = os.path.join(data_dir, "mcp-signal.json")
        seq_before = json.load(open(signal_path)).get("seq")
        bad, err_text = mcp_tool("run_tests", {"project": "sync-proj", "testArgs": "   "})
        expect(bad is None and "不能为空" in (err_text or ""), f"MCP 空 testArgs 被拒绝（{err_text}）")
        bad, err_text = mcp_tool("run_tests", {"project": "no-such-project", "testArgs": "test"})
        expect(bad is None and bool(err_text), f"MCP 对不存在项目触发测试报错（{err_text}）")
        expect(
            json.load(open(signal_path)).get("seq") == seq_before,
            "MCP 失败调用不写 UI 信号（页面保持原视图）",
        )

        # 9.4 收尾：停止由 MCP 启动的 java 进程，避免遗留孤儿进程。
        stopped, _ = mcp_tool("stop_project", {"project": "sync-proj"})
        expect(stopped is not None, "MCP stop_project 停止 sync-proj")
        stopped_ok = False
        deadline = time.time() + 8
        while time.time() < deadline and not stopped_ok:
            listed, _ = mcp_tool("list_projects")
            item = next(
                (p for p in (listed or {}).get("projects", []) if p.get("id") == sync_id), None
            )
            if item and item.get("state") == "stopped":
                stopped_ok = True
                break
            time.sleep(0.2)
        expect(stopped_ok, "MCP 启动的 java 进程已停止")

        # 9.5 两列卡片布局 + 卡片模糊搜索（项目名 / PID / 端口）。
        #     先通过 MCP 给 sync-proj 配置启动端口 18099（按配置端口搜索用）。
        t_s = time.time()
        updated, _ = mcp_tool(
            "update_project", {"project": "sync-proj", "programArgs": "--server.port=18099"}
        )
        expect(updated is not None and updated.get("updated"),
               "MCP update_project 设置 sync-proj 端口")
        expect(renders_with(reader, "端口 18099", 4, t_s) is not None,
               "面板卡片显示 MCP 更新的配置端口 18099")

        def wait_search_render(text, since, timeout=3):
            """等待新渲染且搜索框回显 text，返回节点树根。"""
            deadline = time.time() + timeout
            while time.time() < deadline:
                data = latest_render(reader, "panel", since)
                if data:
                    root = {"children": data["params"]["nodes"]}
                    box = find_node(root, "proj-search")
                    if box is not None and box.get("value") == text:
                        return root
                time.sleep(0.05)
            return None

        def type_card_search(text):
            """只输入草稿（不触发过滤），等草稿回显后返回渲染树。"""
            ts = time.time()
            proc.stdin.write(msg("winc/input", {"page": "panel", "id": "proj-search", "value": text}))
            proc.stdin.flush()
            return wait_search_render(text, ts)

        def search_cards(text, submit=False, pred=None):
            """输入搜索词后点「查询」（或回车提交）触发过滤，等生效（pred 为真）后返回节点树根。"""
            type_card_search(text)
            ts = time.time()
            if submit:
                proc.stdin.write(msg("winc/submit", {"page": "panel", "id": "proj-search", "value": text}))
            else:
                proc.stdin.write(msg("winc/click", {"page": "panel", "id": "proj-search-btn"}))
            proc.stdin.flush()
            if pred is None:
                return wait_search_render(text, ts)
            deadline = time.time() + 3
            while time.time() < deadline:
                data = latest_render(reader, "panel", ts)
                if data:
                    root = {"children": data["params"]["nodes"]}
                    box = find_node(root, "proj-search")
                    if box is not None and box.get("value") == text and pred(root):
                        return root
                time.sleep(0.05)
            return None

        def card_rows(root):
            """树里的「项目卡片行」：children 为 1–2 张无 id 的 card box。"""
            rows = []

            def walk(node):
                if isinstance(node, list):
                    for item in node:
                        walk(item)
                    return
                if isinstance(node, dict):
                    children = node.get("children") or []
                    if (1 <= len(children) <= 2
                            and all(isinstance(c, dict) and c.get("type") == "box"
                                    and c.get("style") == "card" and "id" not in c
                                    for c in children)):
                        rows.append(children)
                    for child in children:
                        walk(child)

            walk(root)
            return rows

        # 9.5.1 清空搜索后：卡片行每行最多 2 张，且存在恰好 2 张的行（当前 ≥3 个项目）。
        t_layout = time.time()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "proj-search-clear"}))
        proc.stdin.flush()
        layout_root = None
        deadline = time.time() + 3
        while time.time() < deadline and layout_root is None:
            data = latest_render(reader, "panel", t_layout)
            if data:
                root = {"children": data["params"]["nodes"]}
                box = find_node(root, "proj-search")
                if box is not None and box.get("value") == "":
                    layout_root = root
            time.sleep(0.05)
        rows = card_rows(layout_root) if layout_root else []
        expect(
            bool(rows) and all(len(r) <= 2 for r in rows) and any(len(r) == 2 for r in rows),
            f"项目卡片每行最多 2 张（各行列数 {[len(r) for r in rows]}）",
        )
        expect(
            layout_root is not None
            and find_node(layout_root, "log:smoke01") is not None
            and find_node(layout_root, f"log:{sync_id}") is not None,
            "清空搜索后显示全部项目卡片",
        )

        # 9.5.2 按名称模糊搜索（大小写不敏感的子序列）：仅输入不过滤，点「查询」后过滤。
        draft_root = type_card_search("SYNC")
        expect(
            draft_root is not None
            and find_node(draft_root, f"log:{sync_id}") is not None
            and find_node(draft_root, "log:smoke01") is not None,
            "仅输入卡片搜索词不改列表（点「查询」或回车才生效）",
        )
        only_sync = lambda r: find_node(r, f"log:{sync_id}") is not None and find_node(r, "log:smoke01") is None
        root = search_cards("SYNC", pred=only_sync)
        text = flat(root) if root else ""
        expect(
            root is not None
            and find_node(root, f"log:{sync_id}") is not None
            and find_node(root, "log:smoke01") is None
            and "显示 1 /" in text and "个项目" in text,
            "点「查询」后按项目名称模糊过滤卡片（其余卡片隐藏）",
        )

        # 9.5.3 按端口搜索：回车提交触发，配置端口命中。
        root = search_cards("18099", submit=True, pred=only_sync)
        expect(
            root is not None
            and find_node(root, f"log:{sync_id}") is not None
            and find_node(root, "log:smoke01") is None,
            "按回车按端口 18099 搜索命中 sync-proj",
        )

        # 9.5.4 无匹配：空状态提示；无「全选」。
        root = search_cards(
            "zzz-no-such",
            pred=lambda r: "没有匹配「zzz-no-such」的项目" in flat(r)
            and find_node(r, f"log:{sync_id}") is None,
        )
        text = flat(root) if root else ""
        expect(
            root is not None
            and "没有匹配「zzz-no-such」的项目" in text
            and find_node(root, "selall") is None
            and find_node(root, f"log:{sync_id}") is None,
            "无匹配时显示空状态提示且无全选",
        )

        # 9.5.5 MCP 触发启动 → 自动清空搜索并切到启动日志视图；再按 PID 搜索命中。
        t_pid = time.time()
        started2, _ = mcp_tool("start_project", {"project": "sync-proj"})
        pid = (started2 or {}).get("pid")
        expect(
            started2 is not None and started2.get("started") and pid,
            f"再次启动 sync-proj 取得 PID（{started2}）",
        )
        cleared = False
        deadline = time.time() + 6
        while time.time() < deadline and not cleared:
            data = latest_render(reader, "panel", t_pid)
            if data:
                root = {"children": data["params"]["nodes"]}
                box = find_node(root, "proj-search")
                if (box is not None and box.get("value") == ""
                        and "当前：启动日志视图（java 运行输出）" in flat(root)):
                    cleared = True
                    break
            time.sleep(0.05)
        expect(cleared, "MCP 触发启动后自动清空卡片搜索并切到启动日志视图")
        root = search_cards(str(pid), pred=only_sync)
        expect(
            root is not None
            and find_node(root, f"log:{sync_id}") is not None
            and find_node(root, "log:smoke01") is None,
            f"按 PID {pid} 搜索命中 sync-proj",
        )

        # 9.5.6 清空搜索恢复全部卡片；停掉 9.5.5 再次启动的 sync-proj。
        t_clr = time.time()
        proc.stdin.write(msg("winc/click", {"page": "panel", "id": "proj-search-clear"}))
        proc.stdin.flush()
        restored = False
        deadline = time.time() + 4
        while time.time() < deadline and not restored:
            data = latest_render(reader, "panel", t_clr)
            if data:
                root = {"children": data["params"]["nodes"]}
                box = find_node(root, "proj-search")
                if (box is not None and box.get("value") == ""
                        and find_node(root, f"log:{sync_id}") is not None
                        and find_node(root, "log:smoke01") is not None):
                    restored = True
                    break
            time.sleep(0.05)
        expect(restored, "点「清空搜索」恢复全部项目卡片")
        mcp_tool("stop_project", {"project": "sync-proj"})
        stopped_again = False
        deadline = time.time() + 8
        while time.time() < deadline and not stopped_again:
            listed, _ = mcp_tool("list_projects")
            item = next(
                (p for p in (listed or {}).get("projects", []) if p.get("id") == sync_id), None
            )
            if item and item.get("state") == "stopped":
                stopped_again = True
                break
            time.sleep(0.2)
        expect(stopped_again, "9.5 再次启动的 sync-proj 已停止")

        mcp.kill()

        # 10. 退出。
        proc.stdin.write(msg("winc/exit", {}))
        proc.stdin.flush()
        code = proc.wait(timeout=5)
        expect(code == 0, f"主进程干净退出（exit={code}）")
    finally:
        if proc.poll() is None:
            proc.kill()
        err = proc.stderr.read().decode(errors="replace")
        if err.strip():
            print("--- 主进程 stderr ---")
            print(err[:2000])
        shutil.rmtree(fixture, ignore_errors=True)

    print(f"\n{'全部通过' if not failures else f'失败 {len(failures)} 项: {failures}'}")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
