#!/usr/bin/env python3
"""javamgr MCP 模式冒烟测试：以 MCP 客户端身份走完整流程。

用法: python3 -I mcp_smoke.py <主进程二进制路径>
验证: initialize / tools/list / list_projects / start / read_logs / stop / delete，
      以及 MCP 与 Winc 两侧共享数据（MCP 启动进程 → 运行记录落盘）。
"""
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time


class Client:
    """行分帧的 MCP 客户端。"""

    def __init__(self, reader_stream, writer_stream):
        self.stream = reader_stream
        self.writer = writer_stream
        self.messages = []
        self.lock = threading.Lock()

    def reader(self):
        for line in self.stream:
            line = line.strip()
            if not line:
                continue
            try:
                data = json.loads(line)
            except json.JSONDecodeError:
                continue
            with self.lock:
                self.messages.append((time.time(), data))

    def send(self, payload):
        self.writer.write((json.dumps(payload) + "\n").encode())
        self.writer.flush()

    def call(self, ident, method, params=None):
        self.send({"jsonrpc": "2.0", "id": ident, "method": method, "params": params or {}})

    def wait_reply(self, ident, timeout):
        deadline = time.time() + timeout
        while time.time() < deadline:
            with self.lock:
                for _, data in self.messages:
                    if data.get("id") == ident and ("result" in data or "error" in data):
                        return data
            time.sleep(0.05)
        return None

    def notifications(self):
        with self.lock:
            return [data for _, data in self.messages if "id" not in data and "method" in data]


def tool_text(reply):
    """从 tools/call 应答中取出文本内容。"""
    content = reply["result"]["content"]
    return "\n".join(item.get("text", "") for item in content)


def parse_tool_json(reply):
    return json.loads(tool_text(reply))


def main():
    binary = sys.argv[1]
    fixture = tempfile.mkdtemp(prefix="javamgr-mcp-")
    home = os.path.join(fixture, "home")
    data_dir = os.path.join(home, "Library", "Application Support", "winc-javamgr")
    os.makedirs(data_dir)
    os.makedirs(os.path.join(fixture, "work"))

    # 夹具 jar：第一轮打印 JVM 系统属性（验证 -D 参数真的传到了 java 进程）。
    src = os.path.join(fixture, "work", "Main.java")
    with open(src, "w") as f:
        f.write(
            "public class Main {\n"
            "    public static void main(String[] args) throws Exception {\n"
            "        for (int i = 0; ; i++) {\n"
            "            System.out.println(\"mcp-hello \" + i);\n"
            "            if (i == 0) {\n"
            "                System.out.println(\"flag=\" + System.getProperty(\"smoke.flag\", \"unset\"));\n"
            "                System.err.println(\"[ERROR] simulated failure line\");\n"
            "            }\n"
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
    # 预放一个未注册的 jar 供 scan_jars 找到。
    extra_dir = os.path.join(fixture, "jars")
    os.makedirs(extra_dir)
    extra_jar = os.path.join(extra_dir, "unregistered.jar")
    shutil.copy(jar, extra_jar)

    # 假 mvn：记录每次调用的参数与次数，按控制文件延迟 / 失败（不依赖本机 Maven）。
    bin_dir = os.path.join(fixture, "bin")
    os.makedirs(bin_dir)
    mvn_args_path = os.path.join(fixture, "mvn_args.txt")
    mvn_calls_path = os.path.join(fixture, "mvn_calls.txt")
    mvn_script = os.path.join(bin_dir, "mvn")
    with open(mvn_script, "w") as f:
        f.write(
            "#!/bin/sh\n"
            f"printf '%s\\n' \"$*\" >> '{mvn_args_path}'\n"
            f"printf 'call\\n' >> '{mvn_calls_path}'\n"
            "echo \"fake-mvn $*\"\n"
            f"if [ -f '{fixture}/mvn_sleep' ]; then sleep \"$(cat '{fixture}/mvn_sleep')\"; fi\n"
            f"if [ -f '{fixture}/mvn_fail' ]; then echo \"[ERROR] simulated failure line\" >&2; exit 1; fi\n"
            "echo \"fake-mvn-done\"\n"
            "exit 0\n"
        )
    os.chmod(mvn_script, 0o755)

    env = dict(os.environ)
    env["HOME"] = home
    env["PATH"] = bin_dir + os.pathsep + env.get("PATH", "")
    proc = subprocess.Popen(
        [binary, "--mcp"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=env,
    )
    client = Client(proc.stdout, proc.stdin)
    threading.Thread(target=client.reader, daemon=True).start()
    failures = []

    def expect(cond, label):
        if cond:
            print(f"PASS {label}")
        else:
            failures.append(label)
            print(f"FAIL {label}")

    def call(ident, tool, args=None, timeout=10):
        client.call(ident, "tools/call", {"name": tool, "arguments": args or {}})
        reply = client.wait_reply(ident, timeout)
        if reply is None or reply.get("error"):
            return None, reply
        result = reply["result"]
        if result.get("isError"):
            return None, result
        return parse_tool_json(reply), result

    def wait_state(tool_args, state, timeout):
        deadline = time.time() + timeout
        ident = 900
        while time.time() < deadline:
            ident += 1
            data, _ = call(ident, "list_projects", {}, timeout=5)
            if data:
                projects = data["projects"]
                if projects and projects[0]["state"] == state:
                    return projects[0]
            time.sleep(0.2)
        return None

    try:
        # 握手：回显客户端协议版本。
        client.call(1, "initialize", {"protocolVersion": "2025-03-26"})
        reply = client.wait_reply(1, 5)
        expect(
            reply is not None
            and reply["result"]["protocolVersion"] == "2025-03-26"
            and reply["result"]["serverInfo"]["name"] == "javamgr",
            "initialize 握手返回服务器信息并回显协议版本",
        )
        client.send({"jsonrpc": "2.0", "method": "notifications/initialized"})

        # 工具清单。
        client.call(2, "tools/list")
        reply = client.wait_reply(2, 5)
        names = [t["name"] for t in reply["result"]["tools"]]
        expect(len(names) >= 10, f"tools/list 返回 {len(names)} 个工具")
        expect("start_project" in names and "read_logs" in names, "含启停与日志工具")
        run_tests_tool = next((t for t in reply["result"]["tools"] if t["name"] == "run_tests"), None)
        expect(
            run_tests_tool is not None
            and "testArgs" in run_tests_tool["inputSchema"]["properties"]
            and "args" in run_tests_tool["inputSchema"]["properties"],
            "run_tests 暴露 testArgs / args 参数",
        )

        # 注册（MCP create_project，无 UI），带 JVM 参数。
        data, _ = call(3, "create_project", {"jar": jar, "name": "mcp-proj", "jvmArgs": "-Dsmoke.flag=via-jvm-args"})
        expect(data is not None and data.get("registered"), "create_project 注册成功（含 jvmArgs）")
        project_id = data["id"] if data else None

        # 按名称启动（验证 id → 名称解析）。
        data, _ = call(4, "start_project", {"project": "mcp-proj"})
        expect(data is not None, "start_project（按名称解析）")
        running = wait_state({}, "running", 6)
        expect(running is not None and running["pid"], f"进程判定运行中 PID={running and running['pid']}")

        # 运行记录已落盘（跨进程重识别依据）。
        runs_dir = os.path.join(data_dir, "runs")
        expect(
            project_id and os.path.exists(os.path.join(runs_dir, f"{project_id}.json")),
            "runs/<id>.json 运行记录已写",
        )

        # 日志。
        ident = 100
        text = ""
        for _ in range(15):
            ident += 1
            data, _ = call(ident, "read_logs", {"project": "mcp"})
            if data and any("mcp-hello" in line for line in data["lines"]):
                text = "\n".join(data["lines"])
                break
            time.sleep(0.3)
        expect("mcp-hello" in text, "read_logs 读到子进程输出")
        expect("flag=via-jvm-args" in text, "JVM 参数 -Dsmoke.flag 真实传到 java 进程")
        expect("[ERROR]" in text or "ERROR" in text, "落盘行带级别前缀")
        data, _ = call(200, "read_logs", {"project": "mcp", "level": "ERROR"})
        expect(
            data is not None
            and data["lines"]
            and all("ERROR" in line for line in data["lines"]),
            "read_logs 级别过滤",
        )

        # 停止（按唯一前缀解析）。
        data, _ = call(300, "stop_project", {"project": "mcp-proj"})
        expect(data is not None, "stop_project")
        stopped = wait_state({}, "stopped", 8)
        expect(stopped is not None, "进程树终止回到 stopped")

        # ── 单元测试：MCP 参数直传 / 重复触发 / 失败 / 信号 / 记录落盘 ──
        with open(os.path.join(fixture, "mvn_sleep"), "w") as f:
            f.write("3")
        open(os.path.join(fixture, "mvn_fail"), "w").close()
        test_log = os.path.join(data_dir, "logs", f"{project_id}.test.log")
        record_file = os.path.join(data_dir, "tests", f"{project_id}.json")
        signal_file = os.path.join(data_dir, "mcp-signal.json")

        def args_lines():
            if not os.path.exists(mvn_args_path):
                return []
            return open(mvn_args_path).read().strip().splitlines()

        def calls_count():
            if not os.path.exists(mvn_calls_path):
                return 0
            return len(open(mvn_calls_path).read().strip().splitlines())

        def read_json(path):
            if not os.path.exists(path):
                return {}
            try:
                return json.load(open(path))
            except (OSError, json.JSONDecodeError):
                return {}

        # 1) 带 testArgs 触发：参数传给 mvn、写 test 信号与运行记录、返回运行信息。
        data, _ = call(700, "run_tests", {"project": "mcp-proj", "testArgs": "test -Dtest=McpOnlyTest"})
        expect(
            data is not None
            and data.get("started") is True
            and data.get("alreadyRunning") is False
            and data.get("testArgs") == "test -Dtest=McpOnlyTest"
            and bool(data.get("runId"))
            and data.get("state") == "testing",
            f"run_tests 使用传入 testArgs 启动（{data}）",
        )
        run_id = (data or {}).get("runId")
        args_ok = False
        deadline = time.time() + 3
        while time.time() < deadline and not args_ok:
            lines = args_lines()
            if lines and lines[-1] == "test -Dtest=McpOnlyTest":
                args_ok = True
            time.sleep(0.05)
        expect(args_ok, "mvn 进程实际收到 MCP 传入的 testArgs")
        signal = read_json(signal_file)
        expect(
            signal.get("kind") == "test"
            and signal.get("project") == project_id
            and signal.get("run_id") == run_id,
            f"run_tests 写入 UI 切换信号（{signal}）",
        )
        record = read_json(record_file)
        expect(
            record.get("run_id") == run_id
            and record.get("args") == "test -Dtest=McpOnlyTest"
            and record.get("source") == "mcp"
            and record.get("status") == "running",
            f"tests/<id>.json 记录运行中（{record}）",
        )
        log_text = open(test_log, encoding="utf-8", errors="replace").read() if os.path.exists(test_log) else ""
        expect(
            "单元测试开始：mvn test -Dtest=McpOnlyTest（mcp-proj · mcp）" in log_text,
            "测试日志文件写入开始头",
        )

        # 2) 重复触发（换用 args 字段与不同参数）：复用同一运行，不重新调用 mvn。
        calls_first = calls_count()
        data, _ = call(701, "run_tests", {"project": "mcp-proj", "args": "verify -Pother"})
        expect(
            data is not None
            and data.get("started") is False
            and data.get("alreadyRunning") is True
            and data.get("runId") == run_id
            and data.get("testArgs") == "test -Dtest=McpOnlyTest"
            and calls_count() == calls_first,
            f"重复触发复用运行中实例且不重调 mvn（{data}）",
        )

        # 3) 测试结束（退出码 1）：记录落盘 failed，测试日志含输出与结束行。
        deadline = time.time() + 8
        while time.time() < deadline:
            record = read_json(record_file)
            if record.get("status") == "failed":
                break
            time.sleep(0.1)
        expect(
            record.get("status") == "failed"
            and record.get("exit_code") == 1
            and record.get("run_id") == run_id
            and record.get("finished_at") is not None,
            f"测试失败后记录更新为 failed（{record}）",
        )
        log_text = open(test_log, encoding="utf-8", errors="replace").read() if os.path.exists(test_log) else ""
        expect(
            "fake-mvn test -Dtest=McpOnlyTest" in log_text
            and "单元测试结束：退出码 1（failed）" in log_text,
            "测试日志文件包含 mvn 输出与结束行",
        )

        # 4) 显式空白参数被拒绝，不写新信号、不改动既有测试记录。
        seq_before = read_json(signal_file).get("seq")
        data, err = call(702, "run_tests", {"project": "mcp-proj", "testArgs": "   "})
        err_text = err["content"][0].get("text", "") if isinstance(err, dict) and err.get("content") else ""
        expect(data is None and "不能为空" in err_text, f"空白 testArgs 被拒绝（{err_text}）")
        expect(read_json(signal_file).get("seq") == seq_before, "参数错误不写 UI 信号")
        record = read_json(record_file)
        expect(
            record.get("run_id") == run_id and record.get("status") == "failed",
            "参数错误不改动既有测试记录",
        )

        # 5) 未传 testArgs：默认 test（MCP 不读面板手动设置）。
        os.remove(os.path.join(fixture, "mvn_fail"))
        with open(os.path.join(fixture, "mvn_sleep"), "w") as f:
            f.write("0")
        data, _ = call(703, "run_tests", {"project": "mcp-proj"})
        expect(
            data is not None and data.get("started") is True and data.get("testArgs") == "test",
            f"未传 testArgs 时使用默认 test（{data}）",
        )
        deadline = time.time() + 5
        while time.time() < deadline:
            record = read_json(record_file)
            if record.get("status") == "passed" and record.get("args") == "test":
                break
            time.sleep(0.1)
        expect(
            record.get("status") == "passed"
            and record.get("exit_code") == 0
            and record.get("source") == "mcp"
            and record.get("args") == "test",
            f"默认参数测试通过并落盘 passed（{record}）",
        )

        # 6) 启动失败（JDK 路径不存在）：返回 isError，不写 UI 信号、不留运行记录。
        # create/update_project 已校验 jdk 路径，这里直接改写 projects.json 模拟历史脏配置。
        broken_jar = os.path.join(fixture, "work", "broken.jar")
        shutil.copy(jar, broken_jar)
        data, _ = call(704, "create_project", {
            "jar": broken_jar, "name": "broken-proj"})
        broken_id = (data or {}).get("id")
        expect(data is not None and data.get("registered"), "create_project 注册 broken-proj")
        projects_file = os.path.join(data_dir, "projects.json")
        saved = json.load(open(projects_file))
        for project in saved:
            if project["id"] == broken_id:
                project["jdk"] = "/nonexistent/jdk-for-mcp-smoke"
        with open(projects_file, "w") as f:
            json.dump(saved, f, ensure_ascii=False, indent=2)
        signal_before = open(signal_file).read() if os.path.exists(signal_file) else ""
        data, err = call(705, "start_project", {"project": "broken-proj"})
        err_text = err["content"][0].get("text", "") if isinstance(err, dict) and err.get("content") else ""
        expect(data is None and "启动失败" in err_text, f"启动失败返回错误（{err_text}）")
        signal_after = open(signal_file).read() if os.path.exists(signal_file) else ""
        expect(signal_after == signal_before, "启动失败不写 UI 信号")
        expect(
            bool(broken_id)
            and not os.path.exists(os.path.join(data_dir, "runs", f"{broken_id}.json")),
            "启动失败不写运行记录",
        )
        call(706, "delete_project", {"project": broken_id, "confirm": True})

        # 部分更新（缺省字段沿用现值）。
        data, _ = call(350, "update_project", {"project": "mcp", "jvmArgs": "-Xmx256m"})
        expect(data is not None and data.get("updated"), "update_project 部分更新")
        data, _ = call(351, "list_projects")
        expect(
            data is not None
            and data["projects"][0]["jvmArgs"] == "-Xmx256m"
            and data["projects"][0]["programArgs"] == "",
            "update 后 jvmArgs 变更、未传字段沿用现值",
        )

        # 扫描。
        data, _ = call(400, "scan_jars", {"directory": extra_dir})
        expect(
            data is not None
            and len(data["jars"]) == 1
            and data["jars"][0]["suggestedName"] == "unregistered",
            "scan_jars 收集到未注册 jar",
        )

        # 删除（已停止）。
        data, _ = call(500, "delete_project", {"project": project_id, "confirm": True})
        expect(data is not None and data.get("deleted"), "delete_project 删除成功")
        expect(
            not os.path.exists(record_file) and not os.path.exists(test_log),
            "delete_project 清理测试记录与测试日志",
        )
        data, _ = call(501, "list_projects")
        expect(data is not None and not data["projects"], "项目列表为空")

        # 数据库工具：添加 → 列表 → 查询（无服务，连接失败）→ 删除。
        client.call(600, "tools/call", {"name": "db_add", "arguments": {
            "name": "smoke-db", "host": "127.0.0.1", "port": 33999, "user": "u", "database": "d"}})
        reply = client.wait_reply(600, 5)
        expect(reply is not None and not reply["result"]["isError"], "db_add 添加成功")
        client.call(601, "tools/call", {"name": "db_list", "arguments": {}})
        reply = client.wait_reply(601, 5)
        listed = json.loads(reply["result"]["content"][0]["text"]) if reply else {}
        expect(
            bool(listed.get("databases"))
            and listed["databases"][0]["name"] == "smoke-db",
            "db_list 列出配置",
        )
        client.call(602, "tools/call", {"name": "db_query", "arguments": {
            "database": "smoke-db", "sql": "SELECT 1"}})
        reply = client.wait_reply(602, 10)
        expect(
            reply is not None and reply["result"].get("isError"),
            "db_query 无服务时如实报错",
        )
        # 支持以 script / command 传任意脚本或多语句，且不再强制要求 database 之外的必填项。
        for ident, key, label in ((604, "script", "script 脚本参数"), (605, "command", "command 命令参数")):
            client.call(ident, "tools/call", {"name": "db_query", "arguments": {
                "database": "smoke-db", key: "CREATE TABLE t(a int); INSERT INTO t VALUES (1); SELECT * FROM t;"}})
            reply = client.wait_reply(ident, 10)
            err_text = ""
            if reply and reply["result"].get("isError"):
                err_text = reply["result"]["content"][0]["text"]
            expect(
                bool(err_text) and "缺少 SQL 或数据库命令参数" not in err_text,
                f"db_query 接受 {label}（进入执行阶段而非缺参报错）",
            )
        client.call(603, "tools/call", {"name": "db_remove", "arguments": {"database": "smoke-db"}})
        reply = client.wait_reply(603, 5)
        expect(reply is not None and not reply["result"]["isError"], "db_remove 删除成功")

        # kind:postgres 变体：引擎字段落盘、端口按 kind 记录、未知引擎被拒绝。
        client.call(610, "tools/call", {"name": "db_add", "arguments": {
            "name": "pg-check", "kind": "postgres", "host": "127.0.0.1",
            "port": 54329, "user": "smoke"}})
        reply = client.wait_reply(610, 5)
        expect(reply is not None and not reply["result"]["isError"], "db_add(kind=postgres) 添加成功")
        client.call(611, "tools/call", {"name": "db_list", "arguments": {}})
        reply = client.wait_reply(611, 5)
        listed = json.loads(reply["result"]["content"][0]["text"]) if reply else {}
        pg_entry = next(
            (x for x in listed.get("databases", []) if x["name"] == "pg-check"), None
        )
        expect(
            pg_entry is not None
            and pg_entry["kind"] == "postgres"
            and pg_entry["port"] == 54329,
            "db_list 返回 kind 与端口",
        )
        client.call(612, "tools/call", {"name": "db_add", "arguments": {
            "name": "bad-kind", "kind": "oracle", "host": "127.0.0.1", "user": "u"}})
        reply = client.wait_reply(612, 5)
        expect(
            reply is not None and reply["result"].get("isError"),
            "未知引擎被拒绝",
        )
        client.call(613, "tools/call", {"name": "db_remove", "arguments": {"database": "pg-check"}})
        client.wait_reply(613, 5)

        # 普通代理（SOCKS5 / HTTP）配置与连接测试工具：
        # db_add(proxy=...) → db_list 含 proxy（不含密码）→ db_test 返回逐段报告。
        client.call(620, "tools/call", {"name": "db_add", "arguments": {
            "name": "proxy-db", "host": "127.0.0.1", "port": 33999, "user": "u",
            "proxy": "socks5://pu:secret@127.0.0.1:1"}})
        reply = client.wait_reply(620, 5)
        expect(reply is not None and not reply["result"]["isError"], "db_add 支持普通代理")
        client.call(621, "tools/call", {"name": "db_list", "arguments": {}})
        reply = client.wait_reply(621, 5)
        listed = json.loads(reply["result"]["content"][0]["text"]) if reply else {}
        proxy_entry = next(
            (x for x in listed.get("databases", []) if x["name"] == "proxy-db"), None
        )
        proxy_text = json.dumps(proxy_entry or {})
        expect(
            proxy_entry is not None
            and (proxy_entry.get("proxy") or {}).get("kind") == "socks5"
            and (proxy_entry.get("proxy") or {}).get("port") == 1
            and (proxy_entry.get("proxy") or {}).get("user") == "pu"
            and "secret" not in proxy_text,
            "db_list 返回普通代理配置且不回显密码",
        )
        client.call(622, "tools/call", {"name": "db_test", "arguments": {"database": "proxy-db"}})
        reply = client.wait_reply(622, 15)
        report = {}
        if reply and not reply["result"].get("isError"):
            report = json.loads(reply["result"]["content"][0]["text"])
        steps = report.get("steps") or []
        expect(
            report.get("ok") is False
            and report.get("route") == "proxy"
            and bool(steps)
            and "代理" in json.dumps(steps, ensure_ascii=False),
            "db_test 返回逐段测试报告（代理不可达时指出代理层失败）",
        )
        client.call(623, "tools/call", {"name": "db_remove", "arguments": {"database": "proxy-db"}})
        client.wait_reply(623, 5)

        # 收尾：有测试在跑时关闭 stdin → 仍立即干净退出（keep 语义，不因子进程挂起）。
        long_jar = os.path.join(fixture, "work", "longtest.jar")
        shutil.copy(jar, long_jar)
        data, _ = call(800, "create_project", {"jar": long_jar, "name": "longtest"})
        expect(data is not None and data.get("registered"), "create_project 注册 longtest")
        with open(os.path.join(fixture, "mvn_sleep"), "w") as f:
            f.write("4")
        open(os.path.join(fixture, "mvn_fail"), "w").close()
        data, _ = call(801, "run_tests", {"project": "longtest", "testArgs": "test -Dtest=LongRunning"})
        expect(
            data is not None and data.get("started") is True,
            f"退出前触发运行中的测试（{data}）",
        )
        t_close = time.time()
        proc.stdin.close()
        code = proc.wait(timeout=5)
        elapsed = time.time() - t_close
        expect(
            code == 0 and elapsed < 3,
            f"主进程随 stdin 关闭立即干净退出（exit={code}, {elapsed:.2f}s）",
        )
    finally:
        if proc.poll() is None:
            proc.kill()
        err = proc.stderr.read().decode(errors="replace")
        interesting = [line for line in err.splitlines() if "INFO" in line or "ERROR" in line]
        if interesting:
            print("--- 主进程 stderr（通知） ---")
            print("\n".join(interesting[:10]))
        shutil.rmtree(fixture, ignore_errors=True)

    print(f"\n{'全部通过' if not failures else f'失败 {len(failures)} 项: {failures}'}")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
