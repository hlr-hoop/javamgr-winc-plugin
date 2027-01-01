#!/usr/bin/env python3
"""MCP 全工具端到端测试（33 个工具逐项真实调用）。

用法：python3 scripts/mcp_tools_e2e.py [winc-javamgr 可执行文件路径]
缺省用 ../javamgr/target/release/winc-javamgr（先 `cargo build --release`）。

依赖：java / javac / jar（编译一个监听端口、可被 HTTP 探活并持续打日志的 Demo jar），
不需要真实 Redis / ES / MySQL：脚本自带假 RESP2 Redis、假 HTTP Elasticsearch 与假 mvn，
全部数据写临时目录（XDG_DATA_HOME 指向临时目录，不碰真实数据）。

覆盖：
- 协议层：initialize / tools/list（33 个工具、schema 校验）/ 未知工具 / 缺参数；
- 项目与进程：create/update/list/delete/start/stop/restart/start_all/stop_all/build/test/scan_jars；
- 日志与观测：read_logs（source、level、keyword、sinceSeq 增量）、wait_project（logPattern/port/untilExit/超时）、
  health_check（端口 + httpPath）、get_test_report（surefire XML 汇总与失败用例）、list_projects 端口/测试字段；
- JVM 诊断：jvm_info / thread_dump / heap_histo（confirm 拦截）/ diagnose / list_java_processes；
- 数据库与中间件：db_add/db_list/db_test/db_query/db_remove/db_version（5 引擎校验）、
  redis_command / redis_eval（RESP2 握手 AUTH+SELECT、破坏性命令 confirm 拦截）、
  es_search / es_request（Basic 认证、默认索引、body/query/queryString、路径与方法校验）；
- 审计：get_audit_log（覆盖全部 33 工具、client、失败条目、密码脱敏、tool 过滤）。
"""
import json, os, queue, shutil, socket, subprocess, sys, tempfile, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

BIN = sys.argv[1] if len(sys.argv) > 1 else os.path.abspath(
    os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "javamgr", "target", "release", "winc-javamgr")
)

EXPECTED_TOOLS = sorted([
    # 项目与进程 12
    "list_projects", "create_project", "update_project", "delete_project",
    "start_project", "stop_project", "restart_project",
    "start_all_projects", "stop_all_projects", "build_project", "run_tests", "scan_jars",
    # 日志与观测 5
    "read_logs", "wait_project", "health_check", "get_test_report", "get_audit_log",
    # JVM 诊断 6
    "jvm_info", "thread_dump", "heap_histo", "diagnose", "jfr", "list_java_processes",
    # 数据库与中间件 10
    "db_list", "db_test", "db_query", "db_add", "db_remove", "db_version",
    "redis_command", "redis_eval", "es_search", "es_request",
    # 环境 1
    "list_jdks",
])
assert len(EXPECTED_TOOLS) == 34

results = []


def check(name, cond, detail=""):
    ok = bool(cond)
    results.append((name, ok, detail))
    if ok:
        print(f"PASS  {name}")
    else:
        print(f"FAIL  {name} | {str(detail)[:600]}")


def section(title):
    print(f"\n== {title} ==")


def wait_projects(pred, timeout=10):
    deadline = time.time() + timeout
    last = None
    while time.time() < deadline:
        ok, r, _ = mcp.call("list_projects")
        last = r if ok else last
        if ok and pred(r.get("projects") or []):
            return r
        time.sleep(0.2)
    return None


# ---------------------------------------------------------------- fake redis
class FakeRedis(threading.Thread):
    def __init__(self):
        super().__init__(daemon=True)
        self.sock = socket.socket()
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind(("127.0.0.1", 0))
        self.sock.listen(8)
        self.port = self.sock.getsockname()[1]
        self.commands = []

    def run(self):
        while True:
            try:
                conn, _ = self.sock.accept()
            except OSError:
                break
            threading.Thread(target=self.handle, args=(conn,), daemon=True).start()

    @staticmethod
    def read_resp(f):
        line = f.readline()
        if not line or not line.startswith(b"*"):
            return None
        n = int(line[1:].strip())
        args = []
        for _ in range(n):
            head = f.readline()
            ln = int(head[1:].strip())
            data = f.read(ln)
            f.read(2)
            args.append(data.decode("utf-8", "replace"))
        return args

    @staticmethod
    def bulk(s):
        b = s.encode()
        return b"$%d\r\n%s\r\n" % (len(b), b)

    def handle(self, conn):
        f = conn.makefile("rb")
        while True:
            args = self.read_resp(f)
            if args is None:
                break
            self.commands.append(args)
            cmd = args[0].upper()
            if cmd in ("AUTH", "SELECT", "SET", "FLUSHALL", "FLUSHDB", "CLIENT"):
                conn.sendall(b"+OK\r\n")
            elif cmd == "PING":
                conn.sendall(b"+PONG\r\n")
            elif cmd == "DBSIZE":
                conn.sendall(b":3\r\n")
            elif cmd == "INFO":
                info = (
                    "redis_version:7.2.4\r\nredis_mode:standalone\r\nos:Linux 6.1 x86_64\r\n"
                    "arch_bits:64\r\ntcp_port:%d\r\nuptime_in_seconds:123\r\nrole:master\r\n"
                    "connected_slaves:0\r\n" % self.port
                )
                conn.sendall(self.bulk(info))
            elif cmd == "GET":
                if len(args) > 1 and args[1] == "GETERR":
                    conn.sendall(b"-ERR unknown command\r\n")
                else:
                    conn.sendall(self.bulk("hello"))
            elif cmd in ("EVAL", "EVALSHA"):
                conn.sendall(b":42\r\n")
            elif cmd == "HGETALL":
                conn.sendall(b"*4\r\n" + self.bulk("f1") + self.bulk("v1") + self.bulk("f2") + self.bulk("v2"))
            elif cmd == "GETERR":
                conn.sendall(b"-ERR unknown command\r\n")
            else:
                conn.sendall(b"+OK\r\n")
        conn.close()


# ---------------------------------------------------------------- fake ES
class FakeES(threading.Thread):
    def __init__(self):
        super().__init__(daemon=True)
        self.port = None
        self.requests = []
        outer = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def _send(self, code, obj):
                body = json.dumps(obj).encode()
                self.send_response(code)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def _auth(self):
                if self.headers.get("Authorization") != "Basic ZWxhc3RpYzpwdw==":
                    self._send(401, {"error": "unauthorized"})
                    return False
                return True

            def _handle(self, method, body=None):
                if not self._auth():
                    return
                outer.requests.append({"method": method, "path": self.path, "body": body})
                if method == "HEAD":
                    self.send_response(200)
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                if method == "GET":
                    if self.path.startswith("/_cat/indices"):
                        return self._send(200, [{"health": "green", "index": "logs-2026"}])
                    return self._send(200, {
                        "name": "node-1", "cluster_name": "demo-cluster", "cluster_uuid": "u1",
                        "version": {"number": "8.12.0", "lucene_version": "9.9.0", "build_flavor": "default"},
                        "tagline": "You Know, for Search",
                    })
                if self.path.split("?")[0].endswith("/_search"):
                    return self._send(200, {"took": 1, "hits": {"total": {"value": 1}, "hits": [
                        {"_index": "logs-2026", "_id": "1", "_source": {"msg": "boom"}}]}})
                return self._send(200, {"acknowledged": True})

            def do_GET(self):
                self._handle("GET")

            def do_HEAD(self):
                self._handle("HEAD")

            def do_POST(self):
                n = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(n).decode("utf-8", "replace")
                try:
                    parsed = json.loads(raw) if raw else None
                except Exception:
                    parsed = raw
                self._handle("POST", parsed)

            def do_PUT(self):
                n = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(n).decode("utf-8", "replace")
                try:
                    parsed = json.loads(raw) if raw else None
                except Exception:
                    parsed = raw
                self._handle("PUT", parsed)

            def do_DELETE(self):
                self._handle("DELETE")

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.server.server_address[1]

    def run(self):
        self.server.serve_forever()


# ---------------------------------------------------------------- MCP client
class Mcp:
    def __init__(self, bin_path, env, stderr_file):
        self.p = subprocess.Popen(
            [bin_path, "--mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=stderr_file, env=env,
        )
        self.q = queue.Queue()
        self.next_id = 0
        threading.Thread(target=self._reader, daemon=True).start()

    def _reader(self):
        for raw in iter(self.p.stdout.readline, b""):
            raw = raw.strip()
            if not raw:
                continue
            try:
                msg = json.loads(raw.decode("utf-8"))
            except Exception:
                continue
            if isinstance(msg, dict) and "id" in msg:
                self.q.put(msg)

    def rpc(self, method, params=None, timeout=180):
        self.next_id += 1
        mid = self.next_id
        msg = {"jsonrpc": "2.0", "id": mid, "method": method, "params": params or {}}
        self.p.stdin.write((json.dumps(msg) + "\n").encode("utf-8"))
        self.p.stdin.flush()
        deadline = time.time() + timeout
        while True:
            remain = deadline - time.time()
            if remain <= 0:
                raise TimeoutError(f"no response for {method} (id={mid})")
            try:
                m = self.q.get(timeout=min(remain, 0.5))
            except queue.Empty:
                continue
            if m.get("id") == mid:
                return m

    def call(self, name, args=None, timeout=180):
        m = self.rpc("tools/call", {"name": name, "arguments": args or {}}, timeout)
        if "error" in m:
            return False, f"jsonrpc error: {m['error']}", m
        res = m.get("result", {})
        content = res.get("content") or [{}]
        text = content[0].get("text", "")
        if res.get("isError"):
            return False, text, m
        try:
            return True, json.loads(text), m
        except Exception:
            return True, text, m


# ---------------------------------------------------------------- fixtures
base = tempfile.mkdtemp(prefix="javamgr-tools-")
xdg = os.path.join(base, "xdg")
data_dir = os.path.join(xdg, "winc-javamgr")
fixture = os.path.join(base, "fixture")
bin_dir = os.path.join(base, "bin")
os.makedirs(fixture)
os.makedirs(bin_dir)

java_bin = os.path.realpath(shutil.which("java"))
java_home = os.path.dirname(os.path.dirname(java_bin))

demo_src = os.path.join(fixture, "Demo.java")
with open(demo_src, "w", encoding="utf-8") as f:
    f.write('''
import java.io.*;
import java.net.*;
public class Demo {
    public static void main(String[] args) throws Exception {
        int port = Integer.parseInt(System.getProperty("server.port", "18080"));
        System.out.println("Starting DemoApplication");
        ServerSocket ss = new ServerSocket(port, 50, InetAddress.getByName("127.0.0.1"));
        System.out.println("Tomcat started on port(s): " + port);
        System.out.println("Started DemoApplication in 0.5 seconds");
        System.err.println("[ERROR] simulated startup error line");
        Thread t = new Thread(() -> {
            while (true) {
                try {
                    Socket s = ss.accept();
                    BufferedReader r = new BufferedReader(new InputStreamReader(s.getInputStream()));
                    String line;
                    String path = "/";
                    while ((line = r.readLine()) != null && !line.isEmpty()) {
                        if (line.startsWith("GET ")) path = line.split(" ")[1];
                    }
                    String body = path.startsWith("/actuator/health") ? "{\\"status\\":\\"UP\\"}" : "{\\"ok\\":true}";
                    byte[] bytes = body.getBytes("UTF-8");
                    String head = "HTTP/1.1 200 OK\\r\\nContent-Type: application/json\\r\\nContent-Length: " + bytes.length + "\\r\\nConnection: close\\r\\n\\r\\n";
                    s.getOutputStream().write(head.getBytes("UTF-8"));
                    s.getOutputStream().write(bytes);
                    s.getOutputStream().flush();
                    s.close();
                } catch (Exception e) {}
            }
        });
        t.setDaemon(true);
        t.start();
        int i = 0;
        while (true) { Thread.sleep(300); System.out.println("heartbeat " + (i++)); }
    }
}
''')
subprocess.run(["javac", "-d", fixture, demo_src], check=True)
demo_jar = os.path.join(fixture, "Demo.jar")
subprocess.run(["jar", "cfe", demo_jar, "Demo", "-C", fixture, "Demo.class"], check=True)
demo2_jar = os.path.join(fixture, "Demo2.jar")
shutil.copy(demo_jar, demo2_jar)

# surefire 报告（给 get_test_report 解析）
surefire_dir = os.path.join(fixture, "target", "surefire-reports")
os.makedirs(surefire_dir)
with open(os.path.join(surefire_dir, "TEST-demo.AppTest.xml"), "w", encoding="utf-8") as f:
    f.write('''<?xml version="1.0" encoding="UTF-8"?>
<testsuite name="demo.AppTest" tests="3" failures="1" errors="1" skipped="0" time="0.123">
  <testcase classname="demo.AppTest" name="testOk" time="0.01"/>
  <testcase classname="demo.AppTest" name="testFail" time="0.02">
    <failure message="expected:&lt;1&gt; but was:&lt;2&gt;" type="org.opentest4j.AssertionFailedError">boom</failure>
  </testcase>
  <testcase classname="demo.AppTest" name="testErr" time="0.03">
    <error message="boom null" type="java.lang.NullPointerException">stack</error>
  </testcase>
</testsuite>
''')

# 假 mvn
fake_mvn = os.path.join(bin_dir, "mvn")
with open(fake_mvn, "w", encoding="utf-8") as f:
    f.write('#!/bin/sh\necho "fake-mvn $*"\nif [ -n "$FAKE_MVN_SLEEP" ]; then sleep "$FAKE_MVN_SLEEP"; fi\necho "fake-mvn-done"\nexit 0\n')
os.chmod(fake_mvn, 0o755)

redis = FakeRedis()
redis.start()
es = FakeES()
es.start()

env = dict(os.environ)
env["HOME"] = base
env["XDG_DATA_HOME"] = xdg
env["JAVA_HOME"] = java_home
env["PATH"] = os.pathsep.join([
    bin_dir, os.path.join(java_home, "bin"), env.get("PATH", ""),
])
env.pop("STABILITY_MVN_ARGS", None)

stderr_path = os.path.join(base, "javamgr-stderr.log")
stderr_file = open(stderr_path, "wb")
mcp = Mcp(BIN, env, stderr_file)

PORT1 = 18091
PORT2 = 18092

# ================================================================ 协议层
section("协议层 initialize / tools/list")
m = mcp.rpc("initialize", {
    "protocolVersion": "2024-11-05",
    "clientInfo": {"name": "tools-test", "version": "1.0"},
    "capabilities": {},
})
info = (m.get("result") or {}).get("serverInfo") or {}
check("initialize 返回 serverInfo.name = javamgr", info.get("name") == "javamgr", m)
check("initialize serverInfo.version = 0.3.0", info.get("version") == "0.3.0", info)
check("initialize 协议版本回显 2024-11-05", (m.get("result") or {}).get("protocolVersion") == "2024-11-05", m)

mcp.p.stdin.write((json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n").encode())
mcp.p.stdin.flush()

tl = mcp.rpc("tools/list", {})
tools = (tl.get("result") or {}).get("tools") or []
names = sorted(t["name"] for t in tools)
check("tools/list 共 34 个工具", len(tools) == 34 and names == EXPECTED_TOOLS,
      f"count={len(tools)} diff={set(names) ^ set(EXPECTED_TOOLS)}")
schema_ok = True
schema_detail = ""
for t in tools:
    sc = t.get("inputSchema") or {}
    req = sc.get("required") or []
    props = sc.get("properties") or {}
    if sc.get("type") != "object" or not t.get("description") or any(r not in props for r in req):
        schema_ok = False
        schema_detail = t.get("name")
        break
check("每个工具含 description / inputSchema(object) / required ⊆ properties", schema_ok, schema_detail)

ok, txt, _ = mcp.call("no_such_tool")
check("未知工具报错「未知工具」", not ok and "未知工具" in txt, txt)
ok, txt, _ = mcp.call("start_project", {})
check("缺少必填参数报错", not ok and "缺少参数" in txt, txt)

# ================================================================ 环境与项目
section("环境 / 项目注册")
ok, r, _ = mcp.call("list_jdks")
check("list_jdks 返回 JDK 列表", ok and isinstance(r.get("jdks"), list) and len(r["jdks"]) >= 1, r)

ok, r, _ = mcp.call("scan_jars", {"directory": fixture})
jars = {os.path.basename(j.get("path", "")): j for j in (r.get("jars") or [])} if ok else {}
check("scan_jars 扫到 Demo.jar 且未注册", ok and "Demo.jar" in jars and not jars["Demo.jar"].get("registered"), r)

ok, r, _ = mcp.call("create_project", {
    "jar": demo_jar, "name": "demo-app",
    "jvmArgs": f"-Xms64m -Xmx256m -Dserver.port={PORT1}",
})
p1 = r.get("id") if ok else None
check("create_project 注册成功", ok and r.get("registered") is True and p1, r)

ok, r, _ = mcp.call("create_project", {"jar": demo_jar, "name": "demo-app"})
check("create_project 重名报错", not ok and "已存在" in r if isinstance(r, str) else (not ok), r)

ok, r, _ = mcp.call("list_projects")
item = (r.get("projects") or [{}])[0] if ok else {}
check("list_projects 含端口/测试字段", ok and item.get("name") == "demo-app"
      and item.get("configuredPort") == PORT1 and "testStatus" in item and "port" in item, item)

ok, r, _ = mcp.call("update_project", {"project": p1, "name": "demo-app2", "programArgs": "--foo bar"})
check("update_project 改名成功", ok and r.get("updated") is True and r.get("name") == "demo-app2", r)
ok, r, _ = mcp.call("list_projects")
item = (r.get("projects") or [{}])[0] if ok else {}
check("update_project 改名持久化且 programArgs 生效",
      item.get("name") == "demo-app2" and item.get("programArgs") == "--foo bar", item)

ok, r, _ = mcp.call("scan_jars", {"directory": fixture})
jars = {os.path.basename(j.get("path", "")): j for j in (r.get("jars") or [])} if ok else {}
check("scan_jars 已注册标记为 true", ok and jars.get("Demo.jar", {}).get("registered") is True, r)

# 未运行时诊断与健康检查
ok, txt, _ = mcp.call("jvm_info", {"project": p1})
check("未运行项目 jvm_info 报「项目未运行」", not ok and "未运行" in txt, txt)
ok, r, _ = mcp.call("health_check", {"project": p1})
check("未运行项目 health_check healthy=false", ok and r.get("healthy") is False, r)

# ================================================================ 启动与观测
section("启动 / 等待 / 日志 / 健康检查")
ok, r, _ = mcp.call("start_project", {"project": p1})
pid1 = r.get("pid") if ok else None
check("start_project 启动成功", ok and r.get("started") is True and pid1, r)

ok, r, _ = mcp.call("wait_project", {"project": p1, "logPattern": "Started DemoApplication", "timeoutSeconds": 25})
check("wait_project 等日志子串命中", ok and r.get("ok") is True and r.get("matched") == "logPattern", r)

ok, r, _ = mcp.call("wait_project", {"project": p1, "port": PORT1, "timeoutSeconds": 10})
check("wait_project 等端口可连", ok and r.get("ok") is True, r)

ok, r, _ = mcp.call("wait_project", {"project": p1, "logPattern": "NEVER_MATCH_XYZ", "timeoutSeconds": 1})
check("wait_project 超时返回 ok=false/timedOut=true（非报错）",
      ok and r.get("ok") is False and r.get("timedOut") is True, r)

ok, r, _ = mcp.call("health_check", {"project": p1, "httpPath": "/actuator/health", "expectStatus": 200})
checks_http = (r.get("checks") or [{}])[0].get("http") if ok else None
check("health_check + httpPath 200 → healthy", ok and r.get("healthy") is True
      and checks_http and checks_http.get("status") == 200, r)

ok, r, _ = mcp.call("health_check", {"project": p1})
check("health_check 仅进程+端口 → healthy", ok and r.get("healthy") is True
      and PORT1 in (r.get("ports") or []), r)

ok, r, _ = mcp.call("read_logs", {"project": p1, "lines": 1000})
lines = r.get("lines") or [] if ok else []
check("read_logs 读到启动日志", ok and any("Started DemoApplication" in l for l in lines)
      and isinstance(r.get("totalLines"), int) and isinstance(r.get("nextSeq"), int), r)
seq = r.get("nextSeq", 0) if ok else 0
time.sleep(0.9)
ok, r2, _ = mcp.call("read_logs", {"project": p1, "sinceSeq": seq, "lines": 100})
new_lines = r2.get("lines") or [] if ok else []
check("read_logs sinceSeq 增量拉取新增行", ok and len(new_lines) > 0
      and r2.get("nextSeq", 0) > seq and any("heartbeat" in l for l in new_lines), (seq, r2))
ok, r, _ = mcp.call("read_logs", {"project": p1, "level": "ERROR", "lines": 50})
err_lines = r.get("lines") or [] if ok else []
check("read_logs level=ERROR 读到 stderr 错误行",
      ok and any("simulated startup error line" in l for l in err_lines), err_lines)
ok, r, _ = mcp.call("read_logs", {"project": p1, "keyword": "heartbeat", "lines": 5})
kw_lines = r.get("lines") or [] if ok else []
check("read_logs keyword 过滤", ok and kw_lines and all("heartbeat" in l for l in kw_lines), kw_lines)
ok, r, _ = mcp.call("read_logs", {"project": p1, "source": "test"})
check("read_logs source=test 无测试文件时 missing=true", ok and r.get("missing") is True, r)
ok, txt, _ = mcp.call("read_logs", {"project": p1, "source": "bogus"})
check("read_logs 非法 source 报错", not ok, txt)

# ================================================================ JVM 诊断
section("JVM 诊断")
ok, r, _ = mcp.call("jvm_info", {"project": p1})
check("jvm_info 返回版本/VM flags/GC 数据", ok and r.get("pid") == pid1
      and bool(r.get("javaVersion")) and isinstance(r.get("gc"), dict) and len(r["gc"]) > 0
      and (r.get("maxHeapBytes") or 0) > 0, r)

ok, r, _ = mcp.call("thread_dump", {"project": p1, "filter": "main", "maxFrames": 10})
threads = r.get("threads") or [] if ok else []
check("thread_dump filter=main 命中 main 线程",
      ok and r.get("total", 0) > 0 and r.get("deadlocked") is False
      and any(t.get("name") == "main" for t in threads) and bool(r.get("byState")), r)

ok, r, _ = mcp.call("thread_dump", {"project": p1, "all": True, "maxThreads": 5, "maxFrames": 5})
check("thread_dump all=true/maxThreads=5 限制生效",
      ok and len(r.get("threads") or []) <= 5 and r.get("total", 0) >= len(r.get("threads") or []), r)

ok, txt, _ = mcp.call("heap_histo", {"project": p1, "top": 5})
check("heap_histo 不带 confirm 被拦截（说明 Full GC）", not ok and "Full GC" in txt, txt)
ok, r, _ = mcp.call("heap_histo", {"project": p1, "top": 10, "confirm": True})
top = r.get("top") or [] if ok else []
check("heap_histo confirm=true 返回类直方图 Top",
      ok and r.get("classCount", 0) > 0 and r.get("totalBytes", 0) > 0
      and 0 < len(top) <= 10 and "className" in top[0] and "bytes" in top[0], r)

ok, r, _ = mcp.call("diagnose", {"project": p1})
check("diagnose 汇总 info/threads/recentErrors/ports",
      ok and r.get("pid") == pid1 and isinstance(r.get("info"), dict)
      and isinstance(r.get("threads"), dict) and "recentErrors" in r
      and PORT1 in (r.get("ports") or []) and r.get("errorLineCount", 0) >= 1, r)

ok, r, _ = mcp.call("jvm_info", {"project": p1, "samples": 3, "intervalMs": 200})
check("jvm_info samples=3 返回 gcSamples/gcDelta",
      ok and isinstance(r.get("gcSamples"), list) and len(r["gcSamples"]) == 3
      and isinstance(r.get("gcDelta"), dict) and "oldGrowthPercent" in r["gcDelta"]
      and r["gcDelta"]["sampleCount"] == 3 and r.get("samples") == 3, r)

ok, r, _ = mcp.call("thread_dump", {"project": p1, "samples": 2, "intervalMs": 300})
check("thread_dump samples=2 返回 recurring 热点统计",
      ok and r.get("samples") == 2 and isinstance(r.get("recurring"), dict)
      and isinstance(r["recurring"].get("threads"), list) and r.get("total", 0) > 0, r)

ok, r, _ = mcp.call("jfr", {"project": p1, "action": "start", "settings": "default", "durationMs": 2000})
jfr_file = r.get("file") if ok else None
check("jfr start 返回录制文件路径", ok and r.get("started") is True
      and isinstance(jfr_file, str) and jfr_file.endswith(".jfr") and os.path.sep in jfr_file, r)
deadline = time.time() + 15
while time.time() < deadline and not (jfr_file and os.path.exists(jfr_file) and os.path.getsize(jfr_file) > 0):
    time.sleep(0.3)
check("jfr 录制文件在 duration 到期后落盘且非空",
      bool(jfr_file) and os.path.exists(jfr_file) and os.path.getsize(jfr_file) > 0,
      f"file={jfr_file}")

ok, r, _ = mcp.call("jfr", {"project": p1, "action": "summary"})
check("jfr summary 输出事件摘要（jfr 工具，JDK 11+）",
      ok and isinstance(r.get("summary"), str) and len(r["summary"]) > 0
      and r.get("file") == jfr_file, r)

ok, r, _ = mcp.call("jfr", {"project": p1, "action": "stop"})
check("jfr stop 在无进行中录制时报错", not ok, r)

ok, r, _ = mcp.call("jfr", {"project": p1, "action": "status"})
check("jfr status 返回 jcmd 输出", ok and isinstance(r.get("output"), str), r)

ok, r, _ = mcp.call("list_java_processes")
procs = r.get("processes") or [] if ok else []
mine = next((p for p in procs if p.get("pid") == pid1), None)
check("list_java_processes 含本项目且 managed/project/ports 正确",
      ok and mine is not None and mine.get("managed") is True
      and mine.get("project") == "demo-app2" and PORT1 in (mine.get("ports") or []), (mine, r))

# ================================================================ 生命周期
section("停止 / 重启 / 构建 / 测试")
ok, r, _ = mcp.call("stop_project", {"project": p1})
check("stop_project 停止成功", ok and r.get("stopped") is True and r.get("stoppedJava") is True, r)
r = wait_projects(lambda ps: ps and ps[0].get("state") == "stopped" and ps[0].get("pid") is None, 8)
item = (r.get("projects") or [{}])[0] if r else {}
check("停止后 state=stopped 且 pid 为空", r is not None, item)

ok, r, _ = mcp.call("start_project", {"project": p1})
time.sleep(0.3)
ok, r, _ = mcp.call("start_project", {"project": p1})
check("重复 start_project 返回 alreadyRunning", ok and r.get("started") is False and r.get("alreadyRunning") is True, r)

ok, r, _ = mcp.call("restart_project", {"project": p1})
check("restart_project 接受重启", ok and r.get("restarting") is True, r)
ok, r, _ = mcp.call("wait_project", {"project": p1, "port": PORT1, "timeoutSeconds": 25})
check("重启后 wait_project 端口再次就绪", ok and r.get("ok") is True, r)
r = wait_projects(lambda ps: ps and ps[0].get("state") == "running" and ps[0].get("pid") not in (None, pid1), 8)
item = (r.get("projects") or [{}])[0] if r else {}
pid2 = item.get("pid")
check("重启后 pid 变化且 state=running", r is not None and pid2 and pid2 != pid1, item)

ok, r, _ = mcp.call("stop_project", {"project": p1})
r = wait_projects(lambda ps: ps and ps[0].get("state") == "stopped", 8)
check("构建前停止 p1 完成", r is not None, r)

ok, r, _ = mcp.call("build_project", {"project": p1, "buildArgs": "clean package -DskipTests"})
check("build_project 启动构建", ok and r.get("started") is True and r.get("buildArgs") == "clean package -DskipTests", r)
ok, r, _ = mcp.call("wait_project", {"project": p1, "untilExit": True, "timeoutSeconds": 20})
check("wait_project untilExit 等构建结束", ok and r.get("ok") is True, r)
ok, r, _ = mcp.call("read_logs", {"project": p1, "keyword": "fake-mvn", "lines": 50})
build_lines = r.get("lines") or [] if ok else []
check("构建日志含 fake-mvn 输出", ok and any("fake-mvn clean package -DskipTests" in l for l in build_lines)
      and any("fake-mvn-done" in l for l in build_lines), build_lines)

ok, r, _ = mcp.call("run_tests", {"project": p1, "testArgs": "test"})
check("run_tests 启动测试并返回 runId", ok and r.get("started") is True and r.get("runId"), r)
ok, r, _ = mcp.call("wait_project", {"project": p1, "untilExit": True, "timeoutSeconds": 20})
check("wait_project untilExit 等测试结束", ok and r.get("ok") is True, r)
ok, r, _ = mcp.call("get_test_report", {"project": p1})
summary = r.get("summary") or {} if ok else {}
check("get_test_report 汇总 surefire 数据", ok and summary.get("tests") == 3
      and summary.get("failures") == 1 and summary.get("errors") == 1 and summary.get("skipped") == 0
      and r.get("reportsFound") == 1, r)
cases = r.get("failedCases") or [] if ok else []
names_c = {c.get("name") for c in cases}
check("get_test_report 失败用例含 testFail/testErr 及消息",
      {"testFail", "testErr"} <= names_c
      and any("expected:<1> but was:<2>" in (c.get("message") or "") for c in cases)
      and any(c.get("kind") == "error" for c in cases), cases)
rec = r.get("record") or {} if ok else {}
check("get_test_report record 状态 passed 且 exitCode=0",
      ok and rec.get("status") == "passed" and rec.get("exitCode") == 0 and rec.get("runId"), rec)
ok, r, _ = mcp.call("read_logs", {"project": p1, "source": "test", "lines": 100})
test_lines = r.get("lines") or [] if ok else []
check("read_logs source=test 读到测试日志",
      ok and r.get("missing") is False
      and any("单元测试开始" in l for l in test_lines)
      and any("单元测试结束：退出码 0" in l for l in test_lines), test_lines)

# 第二项目 + start_all / stop_all / delete
ok, r, _ = mcp.call("create_project", {
    "jar": demo2_jar, "name": "demo-second",
    "jvmArgs": f"-Xms64m -Xmx256m -Dserver.port={PORT2}",
})
p2 = r.get("id") if ok else None
check("create_project 第二项目成功", ok and r.get("registered") is True and p2, r)
ok, r, _ = mcp.call("start_all_projects")
check("start_all_projects 启动 2 个项目", ok and r.get("started") == 2, r)
ok, r, _ = mcp.call("wait_project", {"project": p2, "port": PORT2, "timeoutSeconds": 20})
check("第二项目端口就绪", ok and r.get("ok") is True, r)
ok, r, _ = mcp.call("stop_all_projects")
check("stop_all_projects 返回 stopping=2", ok and r.get("stopping") == 2, r)
r = wait_projects(lambda ps: ps and all(p.get("state") == "stopped" for p in ps), 8)
states = {p.get("name"): p.get("state") for p in (r.get("projects") or [])} if r else {}
check("stop_all 后两个项目均 stopped", r is not None and states == {"demo-app2": "stopped", "demo-second": "stopped"}, states)

ok, r, _ = mcp.call("delete_project", {"project": p2})
check("delete_project 删除第二项目", ok, r)
ok, txt, _ = mcp.call("start_project", {"project": p1})  # 重新启动 p1 后测 delete 需 confirm
check("启动 p1 为删除确认测试", ok, txt)
ok, txt, _ = mcp.call("delete_project", {"project": p1})
check("delete_project 运行中不带 confirm 被拦截", not ok and "confirm" in txt, txt)
ok, r, _ = mcp.call("stop_project", {"project": p1})
r = wait_projects(lambda ps: ps and ps[0].get("state") == "stopped", 8)
check("删除前停止 p1 完成", r is not None, r)
ok, r, _ = mcp.call("delete_project", {"project": p1})
check("delete_project 停止后删除成功", ok, r)
ok, r, _ = mcp.call("list_projects")
check("删除后项目列表为空", ok and (r.get("projects") or []) == [], r)

# ================================================================ 数据库与中间件
section("数据库配置 / Redis / ES / Doris")
ok, r, _ = mcp.call("db_add", {
    "kind": "mysql", "name": "mysql-bad", "host": "127.0.0.1", "port": 1,
    "user": "root", "password": "secret-mysql", "database": "test",
})
mysql_id = r.get("id") if ok else None
check("db_add mysql 成功", ok and r.get("added") is True and mysql_id, r)
ok, r, _ = mcp.call("db_add", {"kind": "mysql", "name": "mysql-nouser", "host": "127.0.0.1"})
check("db_add mysql 缺 user 报错", not ok and "缺少参数 user" in r if isinstance(r, str) else not ok, r)
ok, txt, _ = mcp.call("db_add", {"kind": "oracle", "name": "ora", "host": "127.0.0.1", "user": "x"})
check("db_add 非法引擎报错并列 5 引擎", not ok and "不支持的引擎" in txt
      and "doris" in txt and "redis" in txt and "es" in txt, txt)

ok, r, _ = mcp.call("db_add", {
    "kind": "doris", "name": "doris-cfg", "host": "127.0.0.1",
    "user": "root", "password": "doris-pw",
})
doris_id = r.get("id") if ok else None
check("db_add doris 成功（默认端口 9030）", ok and doris_id, r)

ok, r, _ = mcp.call("db_add", {
    "kind": "redis", "name": "redis-local", "host": "127.0.0.1", "port": redis.port,
    "password": "redis-pw", "database": "2",
})
redis_id = r.get("id") if ok else None
check("db_add redis 成功（用户名可空、库号 2）", ok and redis_id, r)

ok, txt, _ = mcp.call("db_add", {
    "kind": "redis", "name": "redis-both", "host": "127.0.0.1", "port": 6379,
    "jump": "u@127.0.0.1", "proxy": "socks5://127.0.0.1:1080",
})
check("db_add jump 与 proxy 互斥报错", not ok and "只能启用一种" in txt, txt)
ok, r, _ = mcp.call("db_add", {
    "kind": "redis", "name": "redis-tunnel", "host": "127.0.0.1", "port": 6379,
    "jump": "user@127.0.0.1", "jumpPort": 2222, "jumpPassword": "jump-pw",
})
tunnel_id = r.get("id") if ok else None
check("db_add redis 带 SSH 隧道配置成功（不连）", ok and tunnel_id, r)

ok, r, _ = mcp.call("db_add", {
    "kind": "es", "name": "es-local", "host": "127.0.0.1", "port": es.port,
    "user": "elastic", "password": "pw", "database": "logs-2026",
})
es_id = r.get("id") if ok else None
check("db_add es 成功（默认索引 logs-2026）", ok and es_id, r)

ok, r, _ = mcp.call("db_list")
dbs = r.get("databases") or [] if ok else []
by_name = {d.get("name"): d for d in dbs}
check("db_list 返回 5 条配置且含 kind/kindLabel/hasPassword",
      ok and len(dbs) == 5
      and by_name["doris-cfg"].get("port") == 9030 and by_name["doris-cfg"].get("kindLabel") == "Doris"
      and by_name["redis-local"].get("kindLabel") == "Redis" and by_name["redis-local"].get("hasPassword") is True
      and by_name["es-local"].get("kindLabel") == "Elasticsearch"
      and by_name["redis-tunnel"].get("tunnel", {}).get("port") == 2222, dbs)
check("db_list 不回显密码", ok and "redis-pw" not in json.dumps(r) and "doris-pw" not in json.dumps(r), dbs)

ok, r, _ = mcp.call("db_test", {"database": "redis-local"})
check("db_test redis → ok=true route=direct", ok and r.get("ok") is True and r.get("route") == "direct"
      and len(r.get("steps") or []) >= 1, r)
ok, r, _ = mcp.call("db_test", {"database": "es-local"})
check("db_test es → ok=true", ok and r.get("ok") is True, r)
ok, r, _ = mcp.call("db_test", {"database": "mysql-bad"})
check("db_test mysql-bad → ok=false（连接失败但结构化返回）", ok and r.get("ok") is False
      and r.get("elapsedMs") is not None, r)

ok, txt, _ = mcp.call("db_query", {"database": "mysql-bad", "sql": "SELECT 1"})
check("db_query mysql-bad 返回连接错误", not ok and len(txt) > 0, txt)
ok, r, _ = mcp.call("db_query", {"database": "redis-local", "command": "DBSIZE"})
check("db_query redis 按命令执行 → DBSIZE=3", ok and r.get("engine") == "Redis" and r.get("reply") == 3, r)
ok, txt, _ = mcp.call("db_query", {"database": "redis-local", "sql": "FLUSHALL"})
check("db_query redis 破坏性命令不带 confirm 拦截", not ok and "confirm" in txt, txt)
ok, r, _ = mcp.call("db_query", {"database": "redis-local", "sql": "FLUSHALL", "confirm": True})
check("db_query redis 破坏性命令带 confirm 执行", ok and r.get("reply") == "OK", r)
ok, txt, _ = mcp.call("db_query", {"database": "es-local", "sql": "SELECT 1"})
check("db_query es 指引改用 es_search/es_request", not ok and "es_search" in txt, txt)
ok, r, _ = mcp.call("db_query", {"database": "doris-cfg", "sql": "SELECT 1"})
check("db_query doris 连接失败返回错误（结构化引擎路径）", not ok and len(r) > 0 if isinstance(r, str) else not ok, r)

# Redis 工具
ok, r, _ = mcp.call("redis_command", {"database": "redis-local", "command": "GET user:1"})
check("redis_command GET → hello", ok and r.get("reply") == "hello", r)
cmds = [c[0].upper() for c in redis.commands]
check("redis 握手含 AUTH/密码与 SELECT 2",
      ["AUTH", "redis-pw"] in redis.commands and ["SELECT", "2"] in redis.commands, redis.commands[:8])
ok, r, _ = mcp.call("redis_command", {"database": "redis-local", "args": ["HGETALL", "cfg"]})
reply = r.get("reply") if ok else None
check("redis_command args 数组 HGETALL 返回键值",
      ok and (reply == {"f1": "v1", "f2": "v2"} or reply == ["f1", "v1", "f2", "v2"]), r)
ok, txt, _ = mcp.call("redis_command", {"database": "redis-local", "command": "GETERR"})
check("redis_command 服务端错误透出", not ok and "ERR unknown command" in txt, txt)
ok, txt, _ = mcp.call("redis_command", {"database": "redis-local", "command": "FLUSHALL"})
check("redis_command FLUSHALL 不带 confirm 拦截", not ok and "confirm" in txt, txt)
ok, r, _ = mcp.call("redis_command", {"database": "redis-local", "command": "FLUSHALL", "confirm": True})
check("redis_command FLUSHALL 带 confirm 执行", ok and r.get("reply") == "OK", r)
ok, txt, _ = mcp.call("redis_command", {"database": "es-local", "command": "GET x"})
check("redis_command 对非 Redis 配置报错", not ok and "不是 Redis 配置" in txt, txt)

ok, r, _ = mcp.call("redis_eval", {"database": "redis-local", "script": "return 42",
                                   "keys": ["k1"], "args": ["a1"]})
check("redis_eval EVAL 返回 42", ok and r.get("reply") == 42, r)
check("redis EVAL 命令拼装 numkeys/KEYS/ARGV",
      ["EVAL", "return 42", "1", "k1", "a1"] in redis.commands, redis.commands[-3:])
ok, r, _ = mcp.call("redis_eval", {"database": "redis-local", "sha": "abc123"})
check("redis_eval EVALSHA 返回 42",
      ok and r.get("reply") == 42 and ["EVALSHA", "abc123", "0"] in redis.commands, r)
ok, txt, _ = mcp.call("redis_eval", {"database": "redis-local"})
check("redis_eval 缺少 script/sha 报错", not ok and "缺少脚本" in txt, txt)

ok, r, _ = mcp.call("db_version", {"database": "redis-local"})
info_r = r.get("info") or {} if ok else {}
check("db_version redis → version 7.2.4 / engine redis",
      ok and info_r.get("version") == "7.2.4" and info_r.get("engine") == "redis", r)
ok, r, _ = mcp.call("db_version", {"database": "es-local"})
check("db_version es → version 8.12.0 / cluster_name",
      ok and "8.12.0" in json.dumps(r) and "demo-cluster" in json.dumps(r), r)
ok, txt, _ = mcp.call("db_version", {"database": "mysql-bad"})
check("db_version mysql-bad 连接失败报错", not ok, txt)

# ES 工具
ok, r, _ = mcp.call("es_search", {"database": "es-local", "queryString": "level:ERROR", "size": 5})
check("es_search queryString 返回命中", ok and r.get("ok") is True and r.get("status") == 200
      and (r.get("body") or {}).get("hits", {}).get("total", {}).get("value") == 1, r)
req = next((q for q in es.requests if q["method"] == "POST" and q["path"] == "/logs-2026/_search"), None)
check("es_search 使用配置默认索引 /logs-2026/_search 且 body 正确",
      req is not None and req["body"] == {"size": 5, "from": 0, "query": {"query_string": {"query": "level:ERROR"}}},
      req)
ok, r, _ = mcp.call("es_search", {"database": "es-local", "index": "logs-*",
                                  "query": "{\"term\":{\"level\":\"ERROR\"}}", "size": 2})
req2 = next((q for q in es.requests if q["method"] == "POST" and q["path"] == "/logs-*/_search"), None)
check("es_search index 表达式与 query 对象",
      ok and req2 is not None and req2["body"] == {"size": 2, "from": 0, "query": {"term": {"level": "ERROR"}}}, req2)
ok, r, _ = mcp.call("es_search", {"database": "es-local",
                                  "body": "{\"query\":{\"match_all\":{}},\"size\":1}"})
req3 = next((q for q in es.requests if q["method"] == "POST" and q["path"] == "/logs-2026/_search"
             and q["body"] == {"query": {"match_all": {}}, "size": 1}), None)
check("es_search 完整 body 原样发送", ok and req3 is not None, (r, es.requests[-2:]))
ok, txt, _ = mcp.call("es_search", {"database": "es-local", "query": "{bad json"})
check("es_search 非法 query JSON 报错", not ok and "不是合法 JSON" in txt, txt)
ok, txt, _ = mcp.call("es_search", {"database": "redis-local"})
check("es_search 对非 ES 配置报错", not ok and "不是 Elasticsearch 配置" in txt, txt)
ok, r, _ = mcp.call("es_search", {"database": "es-local", "index": "bad index"})
check("es_search 非法索引名报错", not ok and "索引" in r if isinstance(r, str) else not ok, r)

ok, r, _ = mcp.call("es_request", {"database": "es-local", "method": "GET", "path": "/_cat/indices?format=json"})
body = r.get("body") if ok else None
check("es_request GET /_cat/indices 返回 JSON 数组",
      ok and r.get("status") == 200 and isinstance(body, list) and body[0].get("index") == "logs-2026", r)
ok, txt, _ = mcp.call("es_request", {"database": "es-local", "path": "no-slash"})
check("es_request 非法路径报错", not ok, txt)
ok, txt, _ = mcp.call("es_request", {"database": "es-local", "method": "BOGUS", "path": "/"})
check("es_request 非法方法报错", not ok, txt)
ok, r, _ = mcp.call("es_request", {"database": "es-local", "method": "HEAD", "path": "/logs-2026"})
check("es_request HEAD 请求成功", ok and r.get("status") == 200, r)

ok, r, _ = mcp.call("db_remove", {"database": "doris-cfg"})
check("db_remove 删除配置", ok and r.get("removed") == "doris-cfg", r)
ok, txt, _ = mcp.call("db_remove", {"database": "no-such-db"})
check("db_remove 不存在配置报错", not ok, txt)

# ================================================================ 审计
section("MCP 审计")
ok, r, _ = mcp.call("get_audit_log", {"limit": 500})
entries = r.get("entries") or [] if ok else []
check("get_audit_log 返回记录与计数", ok and r.get("count") == len(entries) and len(entries) > 50
      and r.get("file", "").endswith("mcp-audit.jsonl"), (r.get("count"), r.get("file")))
# 第一次 get_audit_log 自身在调用结束后才写审计，再读一次即可看到它
ok, r, _ = mcp.call("get_audit_log", {"limit": 500})
entries = r.get("entries") or [] if ok else []
seen_tools = {e.get("tool") for e in entries}
check("审计覆盖全部 33 个工具", ok and set(EXPECTED_TOOLS) <= seen_tools,
      sorted(set(EXPECTED_TOOLS) - seen_tools))
clients = {e.get("client") for e in entries}
check("审计 client = tools-test/1.0", ok and clients == {"tools-test/1.0"}, clients)
check("审计含失败条目（ok=false 且有 error）",
      any(e.get("ok") is False and e.get("error") for e in entries), "")
raw_audit = json.dumps(entries, ensure_ascii=False)
check("审计参数已脱敏（密码替换为 ***，无明文密码）",
      "***" in raw_audit and "redis-pw" not in raw_audit and "secret-mysql" not in raw_audit
      and "jump-pw" not in raw_audit and "doris-pw" not in raw_audit, "")
pw_entries = [e for e in entries if isinstance(e.get("args"), dict) and "password" in e["args"]]
check("审计中 password 字段值均为 ***", pw_entries and all(e["args"]["password"] == "***" for e in pw_entries),
      pw_entries[:2])
check("审计每条含 ts/tool/ok/durationMs/args",
      all(isinstance(e.get("ts"), int) and e.get("tool") and isinstance(e.get("ok"), bool)
          and isinstance(e.get("durationMs"), int) and "args" in e for e in entries), "")

ok, r, _ = mcp.call("get_audit_log", {"limit": 50, "tool": "redis_command"})
filtered = r.get("entries") or [] if ok else []
check("get_audit_log tool 过滤生效（redis_command >= 5 条）",
      ok and len(filtered) >= 5 and all(e.get("tool") == "redis_command" for e in filtered), len(filtered))

# ================================================================ 收尾
section("收尾")
try:
    mcp.p.stdin.close()
except Exception:
    pass
try:
    code = mcp.p.wait(timeout=10)
    check("stdin 关闭后 MCP 进程干净退出（code=0）", code == 0, code)
except subprocess.TimeoutExpired:
    mcp.p.kill()
    check("stdin 关闭后 MCP 进程干净退出（code=0）", False, "timeout")

passed = sum(1 for _, ok, _ in results if ok)
failed = [r for r in results if not r[1]]
print(f"\n==== 合计 {passed}/{len(results)} PASS，{len(failed)} FAIL ====")
for name, _, detail in failed:
    print(f"  FAIL: {name} | {str(detail)[:300]}")
print(f"临时目录: {base}")
if failed:
    print(f"stderr 日志: {stderr_path}")
    sys.exit(1)
