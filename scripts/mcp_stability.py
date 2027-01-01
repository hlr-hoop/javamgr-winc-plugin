#!/usr/bin/env python3
"""javamgr MCP 全工具稳定性测试（只读测试：不改实现；全部在隔离 HOME 夹具中运行）。

用法: python3 -I scripts/mcp_stability.py <二进制路径> <tool|protocol> [tool ...]
结果: 每个工具的记录写入 /tmp/javamgr-stability/records/<tool>.json 并打印到 stdout。
"""
import json
import os
import shutil
import signal
import subprocess
import sys
import threading
import time

ROOT = "/tmp/javamgr-stability"
ASSETS = os.path.join(ROOT, "assets")
BIN_DIR = os.path.join(ASSETS, "bin")
JAR_APP = os.path.join(ASSETS, "app.jar")
JAR_APP2 = os.path.join(ASSETS, "app2.jar")
REC_DIR = os.path.join(ROOT, "records")


def ensure_assets():
    os.makedirs(BIN_DIR, exist_ok=True)
    os.makedirs(REC_DIR, exist_ok=True)
    if not os.path.exists(JAR_APP):
        src_dir = os.path.join(ASSETS, "src")
        os.makedirs(src_dir, exist_ok=True)
        src = os.path.join(src_dir, "Main.java")
        with open(src, "w") as f:
            f.write(
                "public class Main {\n"
                "    public static void main(String[] args) throws Exception {\n"
                "        for (int i = 0; ; i++) {\n"
                "            System.out.println(\"mcp-hello \" + i);\n"
                "            if (i == 0) {\n"
                "                System.out.println(\"[WARN] simulated warn line\");\n"
                "                System.err.println(\"[ERROR] simulated error line\");\n"
                "            }\n"
                "            Thread.sleep(120);\n"
                "        }\n"
                "    }\n"
                "}\n"
            )
        subprocess.run(["javac", src], check=True, cwd=src_dir)
        subprocess.run(["jar", "cfe", JAR_APP, "Main", "Main.class"], check=True, cwd=src_dir)
    if not os.path.exists(JAR_APP2):
        shutil.copy(JAR_APP, JAR_APP2)
    mvn = os.path.join(BIN_DIR, "mvn")
    with open(mvn, "w") as f:
        f.write(
            "#!/bin/sh\n"
            "printf '%s\\n' \"$*\" >> \"$STABILITY_MVN_ARGS\"\n"
            "echo \"$$\" > \"$STABILITY_MVN_PID\"\n"
            "echo \"fake-mvn $*\"\n"
            "if [ -f \"$STABILITY_MVN_SLEEP\" ]; then sleep \"$(cat \"$STABILITY_MVN_SLEEP\")\"; fi\n"
            "if [ -f \"$STABILITY_MVN_FAIL\" ]; then echo \"ERROR simulated test failure\" >&2; exit 1; fi\n"
            "echo \"fake-mvn-done\"\n"
            "exit 0\n"
        )
    os.chmod(mvn, 0o755)


class Res:
    def __init__(self, reply, elapsed, timed_out=False):
        self.reply = reply
        self.elapsed = round(elapsed, 3)
        self.timed_out = timed_out
        self.error = reply.get("error") if isinstance(reply, dict) else None
        self.result = reply.get("result") if isinstance(reply, dict) else None
        self.is_error = bool(self.result.get("isError")) if isinstance(self.result, dict) else False
        self.text = ""
        if isinstance(self.result, dict):
            content = self.result.get("content") or []
            self.text = "\n".join(c.get("text", "") for c in content if isinstance(c, dict))
        self.data = None
        if not self.is_error and self.text:
            try:
                self.data = json.loads(self.text)
            except Exception:
                self.data = None

    @property
    def ok(self):
        return self.reply is not None and self.error is None and not self.is_error

    def brief(self):
        if self.reply is None:
            return "超时未返回" if self.timed_out else "无应答"
        if self.error is not None:
            return f"JSON-RPC错误 {self.error}"
        text = self.text.replace("\n", " ")
        prefix = "isError: " if self.is_error else "ok: "
        return prefix + (text[:170] + ("…" if len(text) > 170 else ""))

    def desc(self):
        return f"{self.brief()} [{self.elapsed}s]"


class H:
    def __init__(self, tool, projects=None, dbs=None, cwd=None, env_extra=None):
        ensure_assets()
        self.tool = tool
        self.records = []
        self.extra_pids = []
        self.dir = os.path.join(ROOT, "runs", tool)
        shutil.rmtree(self.dir, ignore_errors=True)
        self.home = os.path.join(self.dir, "home")
        self.data = os.path.join(self.home, "Library", "Application Support", "winc-javamgr")
        os.makedirs(self.data, exist_ok=True)
        self.work = os.path.join(self.dir, "work")
        os.makedirs(self.work, exist_ok=True)
        self.mvn_args = os.path.join(self.dir, "mvn_args.txt")
        self.mvn_pid = os.path.join(self.dir, "mvn_pid.txt")
        self.mvn_sleep = os.path.join(self.dir, "mvn_sleep")
        self.mvn_fail = os.path.join(self.dir, "mvn_fail")
        if projects is not None:
            self.write_projects(projects)
        if dbs is not None:
            self.write_dbs(dbs)
        env = dict(os.environ)
        env["HOME"] = self.home
        # Linux 上二进制按 XDG_DATA_HOME（缺省 ~/.local/share）解析数据目录；统一指到夹具的
        # `Library/Application Support`，使 macOS 写法的夹具目录在各平台都生效。
        if not sys.platform.startswith("darwin") and not sys.platform.startswith("win"):
            env["XDG_DATA_HOME"] = os.path.join(self.home, "Library", "Application Support")
        env["PATH"] = BIN_DIR + os.pathsep + env.get("PATH", "")
        env["STABILITY_MVN_ARGS"] = self.mvn_args
        env["STABILITY_MVN_PID"] = self.mvn_pid
        env["STABILITY_MVN_SLEEP"] = self.mvn_sleep
        env["STABILITY_MVN_FAIL"] = self.mvn_fail
        if env_extra:
            env.update(env_extra)
        self.proc = subprocess.Popen(
            [BINARY, "--mcp"],
            cwd=cwd or self.work,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
            text=True,
            bufsize=1,
        )
        self.messages = []
        self.stderr_lines = []
        self.lock = threading.Lock()
        self.msg_seq = 0
        self.rpc_seq = 100
        threading.Thread(target=self._read_stdout, daemon=True).start()
        threading.Thread(target=self._read_stderr, daemon=True).start()
        # 握手
        self.rpc("initialize", {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "stability", "version": "0.1"},
        })
        self.send({"jsonrpc": "2.0", "method": "notifications/initialized"})

    # ---- 基础 I/O ----
    def _read_stdout(self):
        for line in self.proc.stdout:
            line = line.strip()
            if not line:
                continue
            try:
                data = json.loads(line)
            except json.JSONDecodeError:
                continue
            with self.lock:
                self.msg_seq += 1
                self.messages.append((self.msg_seq, time.time(), data))

    def _read_stderr(self):
        for line in self.proc.stderr:
            with self.lock:
                self.stderr_lines.append(line.rstrip("\n"))

    def send(self, payload):
        self.proc.stdin.write(json.dumps(payload) + "\n")
        self.proc.stdin.flush()

    def send_raw(self, text):
        self.proc.stdin.write(text + "\n")
        self.proc.stdin.flush()

    def wait_id(self, ident, timeout):
        deadline = time.time() + timeout
        while time.time() < deadline:
            with self.lock:
                for _, _, data in self.messages:
                    if data.get("id") == ident and ("result" in data or "error" in data):
                        return data
            time.sleep(0.02)
        return None

    def rpc(self, method, params=None, timeout=10):
        self.rpc_seq += 1
        ident = self.rpc_seq
        payload = {"jsonrpc": "2.0", "id": ident, "method": method}
        if params is not None:
            payload["params"] = params
        t0 = time.time()
        self.send(payload)
        reply = self.wait_id(ident, timeout)
        return reply, time.time() - t0

    def call(self, tool, args="OMIT", timeout=15):
        params = {"name": tool}
        if args != "OMIT":
            params["arguments"] = args
        reply, elapsed = self.rpc("tools/call", params, timeout)
        return Res(reply, elapsed, timed_out=reply is None)

    # ---- 夹具 ----
    def write_projects(self, projects):
        with open(os.path.join(self.data, "projects.json"), "w", encoding="utf-8") as f:
            json.dump(projects, f, ensure_ascii=False)

    def write_dbs(self, dbs):
        with open(os.path.join(self.data, "databases.json"), "w", encoding="utf-8") as f:
            json.dump(dbs, f, ensure_ascii=False)

    def make_jar(self, name):
        d = os.path.join(self.dir, "files")
        os.makedirs(d, exist_ok=True)
        path = os.path.join(d, name)
        shutil.copy(JAR_APP, path)
        return path

    def make_copy_of_jar(self, name):
        """复制 app2.jar（内容不同路径），便于重复注册类测试使用。"""
        d = os.path.join(self.dir, "files")
        os.makedirs(d, exist_ok=True)
        path = os.path.join(d, name)
        shutil.copy(JAR_APP, path)
        return path

    def track(self, pid):
        if isinstance(pid, int) and pid > 0:
            self.extra_pids.append(pid)

    def kill_pid(self, pid):
        try:
            os.killpg(pid, signal.SIGKILL)
            return
        except Exception:
            pass
        try:
            os.kill(pid, signal.SIGKILL)
        except Exception:
            pass

    def mvn_calls(self):
        if not os.path.exists(self.mvn_args):
            return []
        with open(self.mvn_args, encoding="utf-8", errors="replace") as f:
            return [line.rstrip("\n") for line in f if line.strip()]

    def set_sleep(self, seconds):
        with open(self.mvn_sleep, "w") as f:
            f.write(str(seconds))

    def clear_sleep(self):
        try:
            os.remove(self.mvn_sleep)
        except FileNotFoundError:
            pass

    def set_fail(self, on=True):
        if on:
            with open(self.mvn_fail, "w") as f:
                f.write("1")
        else:
            try:
                os.remove(self.mvn_fail)
            except FileNotFoundError:
                pass

    def mvn_pid_value(self):
        try:
            return int(open(self.mvn_pid).read().strip())
        except Exception:
            return None

    # ---- 记录 ----
    def record(self, scenario, params, expected, actual, ok, note=""):
        rec = {
            "tool": self.tool,
            "scenario": scenario,
            "params": params,
            "expected": expected,
            "actual": actual,
            "status": "PASS" if ok else "FAIL",
            "note": note,
        }
        self.records.append(rec)
        mark = "PASS" if ok else "FAIL"
        print(f"[{mark}] {scenario}")
        print(f"  输入: {params}")
        print(f"  预期: {expected}")
        print(f"  实际: {actual}")
        if note:
            print(f"  备注: {note}")

    def finish(self):
        # 收集仍存活的子进程并清理（MCP 退出不杀子进程 is by design）
        try:
            if self.proc.poll() is None:
                r = self.call("list_projects", {}, timeout=3)
                if r.ok and isinstance(r.data, dict):
                    for p in r.data.get("projects", []):
                        if p.get("pid"):
                            self.track(int(p["pid"]))
        except Exception:
            pass
        mp = self.mvn_pid_value()
        if mp:
            self.track(mp)
        for pid in set(self.extra_pids):
            self.kill_pid(pid)
        try:
            self.proc.stdin.close()
        except Exception:
            pass
        try:
            self.proc.wait(timeout=2)
        except Exception:
            self.proc.kill()
        os.makedirs(REC_DIR, exist_ok=True)
        with open(os.path.join(REC_DIR, self.tool + ".json"), "w", encoding="utf-8") as f:
            json.dump(self.records, f, ensure_ascii=False, indent=2)
        passed = sum(1 for r in self.records if r["status"] == "PASS")
        print(f"\n== {self.tool}: {passed}/{len(self.records)} PASS, {len(self.records) - passed} FAIL ==\n")


# ---- 通用工具函数 ----
def proj(pid, name, jar=None, jdk="", jvm_args="", build_args="", program_args=""):
    return {
        "id": pid,
        "name": name,
        "jar": jar or JAR_APP,
        "jdk": jdk,
        "jvm_args": jvm_args,
        "build_args": build_args,
        "program_args": program_args,
    }


def db_rec(did, name, kind="mysql", host="127.0.0.1", port=3306, user="u", password="",
           database="", tunnel=None, proxy=None):
    return {
        "id": did,
        "name": name,
        "kind": kind,
        "host": host,
        "port": port,
        "user": user,
        "password": password,
        "database": database,
        "tunnel": tunnel,
        "proxy": proxy,
    }


def tunnel(jump="u@127.0.0.1", port=22, key="", password="", to_host="", to_port=0):
    return {
        "jump": jump,
        "port": port,
        "key": key,
        "password": password,
        "to_host": to_host,
        "to_port": to_port,
    }


def proxy(kind="socks5", host="127.0.0.1", port=1080, user="", password=""):
    return {"kind": kind, "host": host, "port": port, "user": user, "password": password}


def poll_projects(h):
    r = h.call("list_projects", {})
    if r.ok and isinstance(r.data, dict):
        return {p["id"]: p for p in r.data.get("projects", [])}
    return {}


def wait_state(h, pid, states, timeout=6):
    deadline = time.time() + timeout
    while time.time() < deadline:
        items = poll_projects(h)
        item = items.get(pid)
        if item and item.get("state") in states:
            return item
        time.sleep(0.08)
    return None


def wait_not_testing(h, pid, timeout=8):
    deadline = time.time() + timeout
    while time.time() < deadline:
        item = poll_projects(h).get(pid)
        if item is not None and item.get("state") != "testing":
            return item
        time.sleep(0.08)
    return None


def alive(pid):
    try:
        os.kill(pid, 0)
        return True
    except OSError:
        return False


def wait_mvn_pid(h, timeout=3):
    deadline = time.time() + timeout
    while time.time() < deadline:
        p = h.mvn_pid_value()
        if p:
            return p
        time.sleep(0.05)
    return None


def wait_dead(pid, timeout=4):
    deadline = time.time() + timeout
    while time.time() < deadline:
        if not alive(pid):
            return True
        time.sleep(0.05)
    return not alive(pid)


# ================= 各工具测试套件 =================

def suite_list_projects():
    h = H("list_projects")
    r = h.call("list_projects", {})
    h.record("空项目列表", {}, "ok，projects=[]", r.desc(), r.ok and r.data == {"projects": []})

    h.write_projects([proj("lp1", "lp-one", JAR_APP), proj("lp2", "lp-two", JAR_APP2)])
    r = h.call("list_projects", {})
    items = r.data.get("projects", []) if r.ok and r.data else []
    keys = ["id", "name", "jar", "jdk", "jvmArgs", "programArgs", "state", "pid", "uptime"]
    ok = (r.ok and len(items) == 2 and all(k in items[0] for k in keys)
          and all(p["state"] == "stopped" and p["pid"] is None for p in items))
    note = ""
    if r.ok and r.data and "buildArgs" not in items[0]:
        note = "返回字段不含 buildArgs（项目有 build_args 字段）；属字段完整性观察项"
    h.record("预置项目列表与字段", {}, "2 个项目，含 id/name/jar/jdk/jvmArgs/programArgs/state/pid/uptime，初始 stopped",
             f"count={len(items)} fields={sorted(items[0].keys()) if items else []}",
             ok, note)

    r = h.call("list_projects", {"unexpected": 123})
    h.record("忽略多余参数", "{'unexpected':123}", "与无参调用一致", r.desc(),
             r.ok and isinstance(r.data.get("projects"), list) and len(r.data["projects"]) == 2)

    h.write_projects([proj("lp1", "lp-one", JAR_APP), proj("lp2", "lp-two", JAR_APP2),
                      proj("lp3", "lp-three", JAR_APP)])
    r = h.call("list_projects", {})
    ids = [p["id"] for p in r.data.get("projects", [])] if r.ok and r.data else []
    h.record("外部修改 projects.json 后立即重读", "另一侧追加 lp3", "列表出现 lp3（共 3 个）",
             f"ids={ids}", r.ok and "lp3" in ids and len(ids) == 3)

    st = h.call("start_project", {"project": "lp1"})
    pid = st.data.get("pid") if st.ok and st.data else None
    if pid:
        h.track(pid)
    item = wait_state(h, "lp1", {"running", "starting"}, 5)
    r = h.call("list_projects", {})
    lp1 = next((p for p in r.data.get("projects", []) if p["id"] == "lp1"), None) if r.ok and r.data else None
    h.record("运行状态与 PID/uptime", "先 start_project lp1 再 list_projects",
             "lp1 state=running/starting，pid 为整数，uptime 非空",
             f"lp1={lp1}", bool(lp1) and lp1["state"] in ("running", "starting")
             and isinstance(lp1["pid"], int) and bool(lp1["uptime"]))

    with open(os.path.join(h.data, "projects.json"), "w") as f:
        f.write("{corrupted-json")
    r = h.call("list_projects", {})
    h.record("projects.json 损坏时的容错", "写入非法 JSON 后调用",
             "返回可读错误或保留上一次数据（不应静默变为空列表）",
             r.desc(),
             not (r.ok and r.data == {"projects": []}),
             "实际被静默当作空项目列表（store::load 对解析失败返回默认空值）；后续任何写操作会覆盖损坏文件，存在数据丢失风险")
    h.finish()


def suite_create_project():
    h = H("create_project")
    jar1 = h.make_copy_of_jar("c1.jar")
    r = h.call("create_project", {
        "jar": jar1, "name": "created-one", "jdk": "",
        "jvmArgs": "-Xmx128m -Dfoo=bar", "buildArgs": "clean package", "programArgs": "--x 1",
    })
    saved = json.load(open(os.path.join(h.data, "projects.json")))
    ok = (r.ok and r.data.get("registered") is True and r.data.get("id")
          and len(saved) == 1 and saved[0]["name"] == "created-one"
          and saved[0]["jvm_args"] == "-Xmx128m -Dfoo=bar"
          and saved[0]["build_args"] == "clean package"
          and saved[0]["program_args"] == "--x 1")
    h.record("正常注册（含全部可选参数）", {"jar": jar1, "name": "created-one", "jvmArgs": "...", "buildArgs": "...", "programArgs": "..."},
             "registered=true，返回 id，字段落盘 projects.json",
             f"{r.desc()} saved={saved}", ok)

    r = h.call("create_project", {"jar": jar1})
    h.record("重复注册同一 jar", {"jar": jar1}, "isError（已注册）", r.desc(), not r.ok and "注册失败" in r.text)

    r = h.call("create_project", {})
    h.record("缺少 jar 参数", {}, "isError: 缺少参数 jar", r.desc(), not r.ok and "缺少参数 jar" in r.text)

    r = h.call("create_project", {"jar": "   "})
    h.record("jar 为空白字符串", {"jar": "   "}, "isError: 缺少参数 jar", r.desc(), not r.ok and "缺少参数 jar" in r.text)

    r = h.call("create_project", {"jar": os.path.join(h.dir, "no-such.jar")})
    h.record("jar 路径不存在", {"jar": ".../no-such.jar"}, "isError（不可读）", r.desc(),
             not r.ok and "注册失败" in r.text)

    r = h.call("create_project", {"jar": 123})
    h.record("jar 非字符串（数字）", {"jar": 123}, "isError: 缺少参数 jar", r.desc(),
             not r.ok and "缺少参数 jar" in r.text)

    is_dir = os.path.join(h.dir, "looks-like.jar")
    os.makedirs(is_dir, exist_ok=True)
    r = h.call("create_project", {"jar": is_dir})
    saved = json.load(open(os.path.join(h.data, "projects.json")))
    accepted_dir = r.ok and r.data.get("registered") is True and any(p["jar"] == os.path.realpath(is_dir) for p in saved)
    h.record("jar 参数指向目录", {"jar": is_dir}, "isError（jar 应为文件，不应注册目录）",
             r.desc(), not accepted_dir,
             "实际把目录注册成了项目（register_jar 仅 canonicalize 不校验是否文件）；启动时才失败")

    rel = os.path.join(h.work, "rel.jar")
    shutil.copy(JAR_APP, rel)
    r = h.call("create_project", {"jar": "rel.jar", "name": "relative-one"})
    saved = json.load(open(os.path.join(h.data, "projects.json")))
    stored = next((p for p in saved if p["name"] == "relative-one"), None)
    h.record("相对路径 jar", {"jar": "rel.jar"}, "按服务进程 cwd 解析为绝对路径并注册成功",
             f"{r.desc()} stored={stored['jar'] if stored else None}",
             r.ok and stored is not None and stored["jar"] == os.path.realpath(rel))

    jar2 = h.make_copy_of_jar("c-default-name.jar")
    r = h.call("create_project", {"jar": jar2, "name": "", "jvmArgs": "", "programArgs": ""})
    saved = json.load(open(os.path.join(h.data, "projects.json")))
    item = next((p for p in saved if p["jar"] == os.path.realpath(jar2)), None)
    h.record("name / 参数为空串", {"jar": jar2, "name": "", "jvmArgs": ""}, "name 缺省取文件名 c-default-name，参数为空",
             f"{r.desc()} item={item}", r.ok and item is not None
             and item["name"] == "c-default-name" and item["jvm_args"] == "")

    jar3 = h.make_copy_of_jar("c-badtype.jar")
    r = h.call("create_project", {"jar": jar3, "name": "badtype", "jvmArgs": 123})
    saved = json.load(open(os.path.join(h.data, "projects.json")))
    item = next((p for p in saved if p["jar"] == os.path.realpath(jar3)), None)
    h.record("可选参数类型错误（jvmArgs 为数字）", {"jar": jar3, "jvmArgs": 123},
             "isError: 参数 jvmArgs 必须是字符串",
             f"{r.desc()} item={item}",
             not r.ok,
             "实际忽略非字符串参数并注册成功（静默丢弃）；类型校验缺失（系统性问题）")

    jar4 = h.make_copy_of_jar("c-jdk.jar")
    r = h.call("create_project", {"jar": jar4, "name": "with-bad-jdk", "jdk": "/no/such/jdk"})
    saved = json.load(open(os.path.join(h.data, "projects.json")))
    registered_bad_jdk = any(p["jar"] == os.path.realpath(jar4) for p in saved)
    h.record("jdk 指向不存在路径（注册时校验）", {"jar": jar4, "jdk": "/no/such/jdk"},
             "isError: jdk 路径无效，不注册项目", r.desc(),
             not r.ok and "jdk" in r.text and not registered_bad_jdk,
             "已修复：注册/更新时校验 jdk/bin/java 存在，避免延迟到启动阶段才失败")

    r = h.call("create_project", {"jar": "  "})
    h.record("错误后恢复", {"jar": "  "}, "仍能正常返回参数错误、服务存活",
             r.desc(), not r.ok and poll_projects(h).get("lp1") is None)
    h.finish()


def suite_update_project():
    seeds = [
        proj("up1", "up-one", JAR_APP, jvm_args="-Xmx64m", build_args="clean package", program_args="--old"),
        proj("up2", "up-two", JAR_APP2),
        proj("upp1", "upp-one", JAR_APP),
        proj("upp2", "upp-two", JAR_APP),
        proj("upd1", "same-name", JAR_APP),
        proj("upd2", "same-name", JAR_APP),
    ]
    h = H("update_project", projects=seeds)

    r = h.call("update_project", {"project": "up1", "name": "up-one-new", "programArgs": "--new"})
    saved = json.load(open(os.path.join(h.data, "projects.json")))
    item = next(p for p in saved if p["id"] == "up1")
    h.record("按 id 更新名称与 programArgs", {"project": "up1", "name": "up-one-new", "programArgs": "--new"},
             "updated=true，projects.json 中 name/program_args 更新且其它字段保留",
             f"{r.desc()} item={item}",
             r.ok and r.data.get("updated") is True and item["name"] == "up-one-new"
             and item["program_args"] == "--new" and item["jvm_args"] == "-Xmx64m"
             and item["build_args"] == "clean package")

    r = h.call("update_project", {"project": "up1", "jvmArgs": "-Xmx256m"})
    saved = json.load(open(os.path.join(h.data, "projects.json")))
    item = next(p for p in saved if p["id"] == "up1")
    h.record("部分更新仅改 jvmArgs（缺省字段沿用）", {"project": "up1", "jvmArgs": "-Xmx256m"},
             "jvm_args 更新，name/build_args/program_args 不变",
             f"{r.desc()} item={item}",
             r.ok and item["jvm_args"] == "-Xmx256m" and item["name"] == "up-one-new"
             and item["build_args"] == "clean package" and item["program_args"] == "--new")

    r = h.call("update_project", {"project": "up1"})
    h.record("仅传 project 无字段变更", {"project": "up1"}, "ok updated=true，无字段变化",
             r.desc(), r.ok and r.data.get("updated") is True)

    r = h.call("update_project", {})
    h.record("缺少 project", {}, "isError: 缺少参数 project", r.desc(), not r.ok and "缺少参数 project" in r.text)

    r = h.call("update_project", {"project": "   "})
    h.record("project 为空白", {"project": "   "}, "isError: 缺少参数 project", r.desc(),
             not r.ok and "缺少参数 project" in r.text)

    r = h.call("update_project", {"project": "no-such"})
    h.record("project 不存在", {"project": "no-such"}, "isError: 没有匹配", r.desc(),
             not r.ok and "没有匹配" in r.text)

    r = h.call("update_project", {"project": "upp", "name": "x"})
    h.record("前缀歧义", {"project": "upp"}, "isError: 匹配到多个项目并列出候选", r.desc(),
             not r.ok and "匹配到多个项目" in r.text and "upp1" in r.text and "upp2" in r.text)

    r = h.call("update_project", {"project": "same-name", "name": "x"})
    h.record("重名项目按名称解析", {"project": "same-name"}, "isError: 匹配到多个项目（与唯一前缀一致地报歧义）",
             r.desc(), not r.ok and "匹配到多个项目" in r.text,
             "实际问题：resolve 先做「精确名称」查找并直接取第一个，未检查重名，静默修改了 upd1")

    r = h.call("update_project", {"project": "up2", "name": "  "})
    saved = json.load(open(os.path.join(h.data, "projects.json")))
    item = next(p for p in saved if p["id"] == "up2")
    h.record("空白 name（视为未传）", {"project": "up2", "name": "  "}, "name 保持 up-two",
             f"{r.desc()} name={item['name']}", r.ok and item["name"] == "up-two")

    h.call("update_project", {
        "project": "up2", "jvmArgs": "-Xmx32m", "buildArgs": "package", "programArgs": "--tmp",
    })
    r = h.call("update_project", {
        "project": "up2", "jvmArgs": "", "buildArgs": "", "programArgs": "", "jdk": "",
    })
    saved = json.load(open(os.path.join(h.data, "projects.json")))
    item = next(p for p in saved if p["id"] == "up2")
    h.record("用空字符串清除字段", {"project": "up2", "jvmArgs": "", "buildArgs": "", "programArgs": ""},
             "允许把已设置的参数清空为空串（optional_str 不应过滤空串）",
             f"{r.desc()} 落盘值 jvm={item['jvm_args']!r} build={item['build_args']!r} prog={item['program_args']!r}",
             item["jvm_args"] == "" and item["build_args"] == "" and item["program_args"] == "",
             "实际空字符串被 optional_str 过滤视为未传，已有值保持 -Xmx32m/package/--tmp，无法通过 MCP 清空参数")

    r = h.call("update_project", {"project": "up2", "jvmArgs": 123})
    h.record("参数类型错误（jvmArgs 为数字）", {"project": "up2", "jvmArgs": 123},
             "isError: 参数 jvmArgs 必须是字符串", r.desc(), not r.ok,
             "实际忽略非字符串字段并返回 updated=true")

    r = h.call("update_project", {"project": "up1", "unknownField": "zzz"})
    h.record("多余未知字段", {"project": "up1", "unknownField": "zzz"}, "忽略未知字段，正常成功", r.desc(), r.ok)

    st = h.call("start_project", {"project": "up1"})
    pid = st.data.get("pid") if st.ok and st.data else None
    if pid:
        h.track(pid)
    wait_state(h, "up1", {"running", "starting"}, 5)
    r = h.call("update_project", {"project": "up1", "jvmArgs": "-Xmx512m"})
    item = poll_projects(h).get("up1")
    h.record("运行中更新参数", {"project": "up1", "jvmArgs": "-Xmx512m"},
             "更新落盘成功；当前运行进程 PID 不变（重启后生效）",
             f"{r.desc()} state={item.get('state') if item else None} pid={item.get('pid') if item else None}",
             r.ok and item is not None and item.get("pid") == pid)
    h.finish()


def suite_build_project():
    seeds = [
        proj("bp1", "build-one", JAR_APP, build_args="package -DskipTests"),
        proj("bp2", "build-two", JAR_APP2),
        proj("bp3", "build-three", JAR_APP),
        proj("bpp1", "build-prefix-a", JAR_APP),
        proj("bpp2", "build-prefix-b", JAR_APP),
        proj("bd1", "build-dup-name", JAR_APP),
        proj("bd2", "build-dup-name", JAR_APP2),
    ]
    h = H("build_project", projects=seeds)

    def read_signal():
        path = os.path.join(h.data, "mcp-signal.json")
        if not os.path.exists(path):
            return None
        try:
            return json.load(open(path, encoding="utf-8"))
        except Exception:
            return None

    def wait_idle(pid, timeout=6):
        deadline = time.time() + timeout
        while time.time() < deadline:
            item = poll_projects(h).get(pid)
            if item is not None and item.get("state") not in ("building", "testing"):
                return item
            time.sleep(0.05)
        return None

    def last_mvn_args():
        calls = h.mvn_calls()
        return calls[-1] if calls else None

    # 1) 用项目 build_args 构建（不传参数）。
    r = h.call("build_project", {"project": "bp1"})
    mpid = wait_mvn_pid(h)
    if mpid:
        h.track(mpid)
    wait_idle("bp1")
    calls = h.mvn_calls()
    sig = read_signal()
    h.record("按项目 build_args 构建（不传参数）", {"project": "bp1"},
             "ok started=true buildArgs=package -DskipTests state=building，mvn 收到项目构建参数，写 build 信号",
             f"{r.desc()} mvn_calls={calls} signal={sig}",
             r.ok and r.data.get("started") is True and r.data.get("buildArgs") == "package -DskipTests"
             and r.data.get("state") == "building" and calls and calls[-1] == "package -DskipTests"
             and isinstance(sig, dict) and sig.get("kind") == "build" and sig.get("project") == "bp1")

    # 2) 项目 build_args 为空时回落全局默认构建参数。
    r = h.call("build_project", {"project": "bp2"})
    wait_mvn_pid(h)
    wait_idle("bp2")
    calls = h.mvn_calls()
    h.record("项目 build_args 为空回落全局默认", {"project": "bp2"},
             "使用默认构建参数 clean package -DskipTests",
             f"{r.desc()} mvn_calls={calls}",
             r.ok and r.data.get("buildArgs") == "clean package -DskipTests"
             and calls and calls[-1] == "clean package -DskipTests")

    # 3) 显式 buildArgs 覆盖项目配置（带首尾空白应 trim）。
    r = h.call("build_project", {"project": "bp1", "buildArgs": "  verify -Dfoo=bar  "})
    wait_mvn_pid(h)
    wait_idle("bp1")
    calls = h.mvn_calls()
    h.record("显式 buildArgs 覆盖（trim）", {"project": "bp1", "buildArgs": "  verify -Dfoo=bar  "},
             "buildArgs=verify -Dfoo=bar，mvn 收到该参数",
             f"{r.desc()} mvn_calls={calls}",
             r.ok and r.data.get("buildArgs") == "verify -Dfoo=bar"
             and calls and calls[-1] == "verify -Dfoo=bar")

    # 4) args 别名传入。
    r = h.call("build_project", {"project": "bp2", "args": "compile"})
    wait_mvn_pid(h)
    wait_idle("bp2")
    calls = h.mvn_calls()
    h.record("args 别名传入", {"project": "bp2", "args": "compile"},
             "buildArgs=compile，mvn 收到 compile",
             f"{r.desc()} mvn_calls={calls}",
             r.ok and r.data.get("buildArgs") == "compile" and calls and calls[-1] == "compile")

    # 5) buildArgs 与 args 同时存在：buildArgs 优先。
    r = h.call("build_project", {"project": "bp2", "buildArgs": "package", "args": "compile"})
    wait_mvn_pid(h)
    wait_idle("bp2")
    h.record("buildArgs 与 args 同时传入", {"project": "bp2", "buildArgs": "package", "args": "compile"},
             "buildArgs 优先，使用 package", r.desc(), r.ok and r.data.get("buildArgs") == "package")

    # 6) buildArgs 为 null 时回退 args。
    r = h.call("build_project", {"project": "bp2", "buildArgs": None, "args": "verify"})
    wait_mvn_pid(h)
    wait_idle("bp2")
    h.record("buildArgs=null 时回退 args", {"project": "bp2", "buildArgs": None, "args": "verify"},
             "使用 args=verify", r.desc(), r.ok and r.data.get("buildArgs") == "verify")

    # 7) 空 / 空白 buildArgs 报错（不回退默认）。
    r = h.call("build_project", {"project": "bp1", "buildArgs": ""})
    h.record("buildArgs 为空串", {"project": "bp1", "buildArgs": ""},
             "isError: 构建参数 buildArgs 不能为空", r.desc(),
             not r.ok and "构建参数 buildArgs 不能为空" in r.text)

    r = h.call("build_project", {"project": "bp1", "buildArgs": "   "})
    h.record("buildArgs 为空白", {"project": "bp1", "buildArgs": "   "},
             "isError: 构建参数 buildArgs 不能为空", r.desc(),
             not r.ok and "构建参数 buildArgs 不能为空" in r.text)

    # 8) 类型错误。
    r = h.call("build_project", {"project": "bp1", "buildArgs": 123})
    h.record("buildArgs 类型错误（数字）", {"project": "bp1", "buildArgs": 123},
             "isError: 参数 buildArgs 必须是字符串", r.desc(),
             not r.ok and "参数 buildArgs 必须是字符串" in r.text)

    r = h.call("build_project", {"project": "bp1", "args": 123})
    h.record("args 类型错误（数字）", {"project": "bp1", "args": 123},
             "isError: 参数 args 必须是字符串", r.desc(),
             not r.ok and "参数 args 必须是字符串" in r.text)

    # 9) project 解析：缺失 / 空白 / 不存在 / 前缀歧义 / 重名歧义 / 带空格 trim。
    r = h.call("build_project", {})
    h.record("缺少 project", {}, "isError: 缺少参数 project", r.desc(),
             not r.ok and "缺少参数 project" in r.text)

    r = h.call("build_project", {"project": "   "})
    h.record("project 为空白", {"project": "   "}, "isError: 缺少参数 project", r.desc(),
             not r.ok and "缺少参数 project" in r.text)

    r = h.call("build_project", {"project": "no-such"})
    h.record("project 不存在", {"project": "no-such"}, "isError: 没有匹配", r.desc(),
             not r.ok and "没有匹配" in r.text)

    r = h.call("build_project", {"project": "bpp"})
    h.record("前缀歧义", {"project": "bpp"}, "isError: 匹配到多个项目并列出候选", r.desc(),
             not r.ok and "匹配到多个项目" in r.text and "bpp1" in r.text and "bpp2" in r.text)

    r = h.call("build_project", {"project": "build-dup-name"})
    h.record("重名项目按名称解析", {"project": "build-dup-name"}, "isError: 匹配到多个项目", r.desc(),
             not r.ok and "匹配到多个项目" in r.text and "bd1" in r.text and "bd2" in r.text)

    r = h.call("build_project", {"project": "  bp3  ", "buildArgs": "package"})
    wait_mvn_pid(h)
    wait_idle("bp3")
    h.record("project 带首尾空格", {"project": "  bp3  ", "buildArgs": "package"},
             "trim 后解析成功并启动构建", r.desc(), r.ok and r.data.get("started") is True)

    # 10) 构建进行中重复触发：拒绝并保持原进程。
    h.set_sleep(6)
    r1 = h.call("build_project", {"project": "bp1", "buildArgs": "package"})
    pid = wait_mvn_pid(h)
    if pid:
        h.track(pid)
    r2 = h.call("build_project", {"project": "bp1"})
    h.record("构建中重复触发", {"project": "bp1"},
             "第二次 isError: 构建已在进行中；第一次 started=true",
             f"first={r1.desc()} second={r2.desc()}",
             r1.ok and r1.data.get("started") is True and not r2.ok
             and "「构建」已在进行中" in r2.text)

    # 11) 构建中触发 run_tests：互斥拒绝。
    r = h.call("run_tests", {"project": "bp1"})
    h.record("构建中触发 run_tests（互斥）", {"project": "bp1"},
             "isError: 测试已在进行中（同一项目同时只跑一个 Maven 进程）",
             r.desc(), not r.ok and "已在进行中" in r.text and "Maven" in r.text)

    # 12) stop_project 终止构建进程。
    r = h.call("stop_project", {"project": "bp1"})
    dead = wait_dead(pid) if pid else True
    item = wait_idle("bp1")
    h.record("stop_project 终止构建", {"project": "bp1"},
             "stopped=true stoppedBuild=true，mvn 进程退出，state 回到 stopped",
             f"{r.desc()} dead={dead} state={item.get('state') if item else None}",
             r.ok and r.data.get("stoppedBuild") is True and dead
             and item is not None and item.get("state") == "stopped")

    # 13) 测试进行中触发 build_project：互斥拒绝。
    h.set_sleep(6)
    t = h.call("run_tests", {"project": "bp2"})
    tpid = wait_mvn_pid(h)
    if tpid:
        h.track(tpid)
    r = h.call("build_project", {"project": "bp2"})
    h.record("测试中触发 build_project（互斥）", {"project": "bp2"},
             "isError: 「构建」已在进行中（同一项目同时只跑一个 Maven 进程）",
             r.desc(), t.ok and not r.ok and r.ok is False and "「构建」已在进行中" in r.text)
    h.call("stop_project", {"project": "bp2"})
    if tpid:
        wait_dead(tpid)
    wait_idle("bp2")
    h.clear_sleep()

    # 14) 构建进行中带空 buildArgs 重复触发：参数校验先于互斥检查。
    h.set_sleep(6)
    r1 = h.call("build_project", {"project": "bp3"})
    p2 = wait_mvn_pid(h)
    if p2:
        h.track(p2)
    r2 = h.call("build_project", {"project": "bp3", "buildArgs": ""})
    h.record("构建中重复触发且 buildArgs 为空", {"project": "bp3", "buildArgs": ""},
             "isError: 构建参数 buildArgs 不能为空（先校验参数再判互斥）",
             r2.desc(), r1.ok and not r2.ok and "构建参数 buildArgs 不能为空" in r2.text)
    h.call("stop_project", {"project": "bp3"})
    if p2:
        wait_dead(p2)
    wait_idle("bp3")
    h.clear_sleep()

    # 15) 构建输出写入项目日志（read_logs 可见）且失败退出后 state 回到 stopped。
    h.set_fail(True)
    r = h.call("build_project", {"project": "bp2", "buildArgs": "verify"})
    wait_mvn_pid(h)
    item = wait_idle("bp2", 8)
    time.sleep(0.3)
    logs = h.call("read_logs", {"project": "bp2", "lines": 50})
    text = "\n".join(logs.data.get("lines", [])) if logs.ok and logs.data else ""
    h.record("构建输出写入项目日志（失败退出）", {"project": "bp2", "buildArgs": "verify"},
             "启动成功；mvn 退出码 1 后 state=stopped；日志含构建开始与 simulated test failure 输出",
             f"{r.desc()} state={item.get('state') if item else None} log_tail={text[-160:]!r}",
             r.ok and item is not None and item.get("state") == "stopped"
             and "── 构建开始：mvn" in text and "simulated test failure" in text)
    h.set_fail(False)

    h.finish()


def suite_start_project():
    seeds = [
        proj("sp1", "alpha", JAR_APP, program_args="--server.port=18081"),
        proj("sp2", "beta", JAR_APP2),
        proj("spp1", "gamma", JAR_APP),
        proj("spp2", "delta", JAR_APP),
        proj("sprun", "run-target", JAR_APP),
        proj("spbroken", "broken", os.path.join("/tmp", "definitely-missing-javamgr.jar")),
        proj("spbadjava", "bad-java", JAR_APP, jdk="/no/such/jdk-dir"),
        proj("sp6", "recover-target", JAR_APP2),
        proj("spd1", "dup-same", JAR_APP),
        proj("spd2", "dup-same", JAR_APP2),
    ]
    h = H("start_project", projects=seeds)

    r = h.call("start_project", {"project": "sp1"})
    pid1 = r.data.get("pid") if r.ok and r.data else None
    if pid1:
        h.track(pid1)
    ok = (r.ok and r.data.get("started") is True and r.data.get("alreadyRunning") is False
          and isinstance(pid1, int) and r.data.get("state") in ("starting", "running"))
    h.record("按 id 启动", {"project": "sp1"}, "started=true, alreadyRunning=false, pid 整数, state=starting/running",
             r.desc(), ok)
    item = wait_state(h, "sp1", {"running"}, 5)
    h.record("启动后进入 running", "轮询 list_projects", "state=running 且 pid 不变",
             f"state={item.get('state') if item else None} pid={item.get('pid') if item else None}",
             item is not None and item.get("pid") == pid1)

    r = h.call("start_project", {"project": "sp1"})
    h.record("重复启动（幂等）", {"project": "sp1"}, "started=false, alreadyRunning=true, 同一 pid",
             r.desc(), r.ok and r.data.get("started") is False and r.data.get("alreadyRunning") is True
             and r.data.get("pid") == pid1)

    r = h.call("start_project", {"project": "beta"})
    pid2 = r.data.get("pid") if r.ok and r.data else None
    if pid2:
        h.track(pid2)
    h.record("按项目名称启动", {"project": "beta"}, "started=true 并返回 pid", r.desc(),
             r.ok and r.data.get("started") is True and isinstance(pid2, int))

    r = h.call("start_project", {"project": "run"})
    pid3 = r.data.get("pid") if r.ok and r.data else None
    if pid3:
        h.track(pid3)
    h.record("按唯一前缀启动", {"project": "run"}, "解析到 sprun/run-target 并启动",
             r.desc(), r.ok and r.data.get("started") is True and r.data.get("name") == "run-target")

    r = h.call("start_project", {"project": "gamma"})
    pid4 = r.data.get("pid") if r.ok and r.data else None
    if pid4:
        h.track(pid4)
    h.record("按名称精确匹配（spp1）", {"project": "gamma"}, "started=true", r.desc(),
             r.ok and r.data.get("started") is True)

    r = h.call("start_project", {})
    h.record("缺少 project", {}, "isError: 缺少参数 project", r.desc(), not r.ok and "缺少参数 project" in r.text)

    r = h.call("start_project", {"project": "  "})
    h.record("空白 project", {"project": "  "}, "isError: 缺少参数 project", r.desc(),
             not r.ok and "缺少参数 project" in r.text)

    r = h.call("start_project", {"project": "no-such-project"})
    h.record("不存在的项目", {"project": "no-such-project"}, "isError: 没有匹配「...」的项目",
             r.desc(), not r.ok and "没有匹配" in r.text)

    r = h.call("start_project", {"project": "spp"})
    h.record("前缀歧义", {"project": "spp"}, "isError: 匹配到多个项目（列出 spp1/spp2）", r.desc(),
             not r.ok and "匹配到多个项目" in r.text and "spp1" in r.text and "spp2" in r.text)

    r = h.call("start_project", {"project": "dup-same"})
    h.record("重名项目歧义", {"project": "dup-same"}, "isError: 匹配到多个项目",
             r.desc(), not r.ok and "匹配到多个项目" in r.text,
             "实际问题：resolve 精确名称分支直接取第一个重名项目（spd1），未检测重名")
    pid_dup = r.data.get("pid") if r.ok and r.data else None
    if pid_dup:
        h.track(pid_dup)

    r = h.call("start_project", {"project": "spbadjava"})
    runs_bad = os.path.join(h.data, "runs", "spbadjava.json")
    h.record("java 可执行文件不存在（spawn 失败）", {"project": "spbadjava"},
             "isError 包含「启动失败」，不写 runs 记录",
             r.desc(), not r.ok and "启动失败" in r.text and not os.path.exists(runs_bad))
    item = poll_projects(h).get("spbadjava")
    h.record("spawn 失败后状态未被污染", "list_projects spbadjava", "state=stopped 且无 pid",
             f"{item}", item is not None and item.get("state") == "stopped" and item.get("pid") is None)

    r = h.call("start_project", {"project": "spbroken"})
    time.sleep(0.6)
    item = poll_projects(h).get("spbroken")
    h.record("jar 文件缺失（启动前校验）", {"project": "spbroken"},
             "isError 包含「启动失败」，状态保持 stopped、不产生 pid",
             f"{r.desc()} 0.6s后 state={item.get('state') if item else None}",
             not r.ok and "启动失败" in r.text and item is not None and item.get("state") == "stopped"
             and item.get("pid") is None,
             "已修复：启动前校验 jar 存在，不再先返回 started=true 后异步退出")

    r = h.call("start_project", {"project": " sp1 "})
    h.record("project 带首尾空格", {"project": " sp1 "}, "建议 trim 后解析到 sp1 或明确报参数错误",
             r.desc(), r.ok and r.data.get("id") == "sp1",
             "实际未 trim：arg_str 只校验非空，resolve 按原串匹配 → 报「没有匹配」")

    # 错误恢复：失败后其它项目仍可正常启动
    r = h.call("start_project", {"project": "sp6"})
    pid5 = r.data.get("pid") if r.ok and r.data else None
    if pid5:
        h.track(pid5)
    h.record("错误后恢复启动其它项目", {"project": "sp6"}, "started=true",
             r.desc(), r.ok and r.data.get("started") is True)

    r = h.call("start_project", {"pid": "sp1"})
    h.record("参数名错误（pid 而非 project）", {"pid": "sp1"}, "isError: 缺少参数 project", r.desc(),
             not r.ok and "缺少参数 project" in r.text)
    h.finish()


def suite_stop_project():
    seeds = [
        proj("stp1", "stop-one", JAR_APP),
        proj("stp2", "stop-two", JAR_APP2),
        proj("zstop3", "zstop-target", JAR_APP),
        proj("stp4", "stop-test", JAR_APP),
        proj("spp1", "stop-x", JAR_APP),
        proj("spp2", "stop-y", JAR_APP),
    ]
    h = H("stop_project", projects=seeds)
    pids = {}
    for pid in ("stp1", "stp2", "zstop3"):
        r = h.call("start_project", {"project": pid})
        p = r.data.get("pid") if r.ok and r.data else None
        if p:
            pids[pid] = p
            h.track(p)
        wait_state(h, pid, {"running"}, 5)

    r = h.call("stop_project", {"project": "stp1"})
    dead = wait_dead(pids["stp1"], 4)
    item = wait_state(h, "stp1", {"stopped"}, 4)
    h.record("按 id 停止运行中的项目", {"project": "stp1"}, "stopped=true，轮询变 stopped，进程退出",
             f"{r.desc()} state={item.get('state') if item else None} alive={alive(pids['stp1'])}",
             r.ok and r.data.get("stopped") is True and item is not None and dead)

    r = h.call("stop_project", {"project": "stp1"})
    h.record("重复停止（已停止项目）", {"project": "stp1"}, "幂等：返回 stopped=true 或明确说明未运行",
             r.desc(), r.ok and r.data.get("stopped") is True,
             "始终返回 stopped=true；对已停止项目无区分（可接受但语义弱）")

    r = h.call("stop_project", {"project": "stop-two"})
    dead2 = wait_dead(pids["stp2"], 4)
    h.record("按项目名称停止", {"project": "stop-two"}, "stopped=true 且进程退出",
             r.desc(), r.ok and dead2)

    r = h.call("stop_project", {"project": "zst"})
    dead3 = wait_dead(pids["zstop3"], 4)
    h.record("按唯一前缀停止", {"project": "zst"}, "解析到 zstop3（id 与名称前缀均唯一）并停止",
             r.desc(), r.ok and r.data.get("stopped") is True and dead3)

    r = h.call("stop_project", {})
    h.record("缺少 project", {}, "isError: 缺少参数 project", r.desc(), not r.ok and "缺少参数 project" in r.text)

    r = h.call("stop_project", {"project": "   "})
    h.record("空白 project", {"project": "   "}, "isError: 缺少参数 project", r.desc(),
             not r.ok and "缺少参数 project" in r.text)

    r = h.call("stop_project", {"project": "no-such"})
    h.record("不存在的项目", {"project": "no-such"}, "isError: 没有匹配", r.desc(),
             not r.ok and "没有匹配" in r.text)

    r = h.call("stop_project", {"project": "spp"})
    h.record("前缀歧义", {"project": "spp"}, "isError: 匹配到多个项目", r.desc(),
             not r.ok and "匹配到多个项目" in r.text)

    r = h.call("stop_project", {"project": "stp2"})
    h.record("错误恢复：已停止项目可重复调用", {"project": "stp2"}, "仍返回成功且服务存活",
             r.desc(), r.ok)

    # 测试进行中调用 stop_project
    h.set_sleep(3)
    rt = h.call("run_tests", {"project": "stp4", "testArgs": "test -Dtest=StopDuring"})
    wait_state(h, "stp4", {"testing"}, 3)
    mvn_pid = wait_mvn_pid(h, 3)
    rs = h.call("stop_project", {"project": "stp4"})
    time.sleep(0.5)
    item = poll_projects(h).get("stp4")
    still_testing = item is not None and item.get("state") == "testing"
    h.record("测试进行中调用 stop_project", {"project": "stp4"}, "应停止项目全部子进程（含测试 mvn）并返回真实停止状态",
             f"{rs.desc()} state={item.get('state') if item else None} mvn_alive={alive(mvn_pid) if mvn_pid else None}",
             not still_testing,
             "实际 stop_java 只终止 java 槽位：返回 stopped=true 但 mvn 测试进程继续运行（state 仍 testing），语义误导")
    if mvn_pid:
        h.track(mvn_pid)
    h.clear_sleep()
    wait_not_testing(h, "stp4", 8)
    h.finish()


def suite_restart_project():
    seeds = [
        proj("rp1", "restart-one", JAR_APP, program_args="--server.port=18082"),
        proj("rp2", "restart-two", JAR_APP2),
        proj("rpp1", "rpp-one", JAR_APP),
        proj("rpp2", "rpp-two", JAR_APP),
        proj("rpbroken", "restart-broken", os.path.join("/tmp", "definitely-missing-javamgr-restart.jar")),
        proj("rpbadjava", "restart-bad-java", JAR_APP, jdk="/no/such/jdk-dir"),
    ]
    h = H("restart_project", projects=seeds)

    st = h.call("start_project", {"project": "rp1"})
    pid1 = st.data.get("pid") if st.ok and st.data else None
    if pid1:
        h.track(pid1)
    wait_state(h, "rp1", {"running"}, 5)
    r = h.call("restart_project", {"project": "restart-one"})
    new_item = None
    deadline = time.time() + 8
    while time.time() < deadline:
        item = poll_projects(h).get("rp1")
        if item and item.get("state") == "running" and isinstance(item.get("pid"), int) and item["pid"] != pid1:
            new_item = item
            break
        time.sleep(0.1)
    new_pid = new_item["pid"] if new_item else None
    if new_pid:
        h.track(new_pid)
    old_dead = wait_dead(pid1, 4) if pid1 else False
    h.record("运行中重启（按名称）", {"project": "restart-one"},
             "restarting=true，旧进程退出，出现新 PID 且进入 running",
             f"{r.desc()} old_pid={pid1} old_dead={old_dead} new_pid={new_pid}",
             r.ok and r.data.get("restarting") is True and new_item is not None and old_dead)

    r = h.call("restart_project", {"project": "rp2"})
    item2 = wait_state(h, "rp2", {"running"}, 6)
    pid2 = item2.get("pid") if item2 else None
    if pid2:
        h.track(pid2)
    h.record("已停止项目执行重启", {"project": "rp2"}, "restarting=true 并启动进程进入 running",
             f"{r.desc()} state={item2.get('state') if item2 else None} pid={pid2}",
             r.ok and r.data.get("restarting") is True and item2 is not None)

    r = h.call("restart_project", {"project": "rpbroken"})
    time.sleep(0.6)
    item = poll_projects(h).get("rpbroken")
    h.record("jar 缺失项目重启（启动前校验）", {"project": "rpbroken"},
             "isError 包含「启动失败」，状态保持 stopped（不再假成功）",
             f"{r.desc()} state={item.get('state') if item else None}",
             not r.ok and "启动失败" in r.text and item is not None and item.get("state") == "stopped")

    r = h.call("restart_project", {"project": "rpbadjava"})
    time.sleep(0.5)
    item = poll_projects(h).get("rpbadjava")
    h.record("java 可执行文件不存在时重启（spawn 失败）", {"project": "rpbadjava"},
             "isError（与 start_project 一致：启动失败应返回错误，不能返回成功）",
             f"{r.desc()} state={item.get('state') if item else None}",
             not r.ok,
             "实际 restart_java 忽略 start_java 的 Err，工具仍返回 restarting=true 成功；"
             "同条件下 start_project 返回 isError「启动失败」（假成功/错误被吞）")

    r = h.call("restart_project", {})
    h.record("缺少 project", {}, "isError: 缺少参数 project", r.desc(), not r.ok and "缺少参数 project" in r.text)

    r = h.call("restart_project", {"project": "no-such"})
    h.record("不存在的项目", {"project": "no-such"}, "isError: 没有匹配", r.desc(),
             not r.ok and "没有匹配" in r.text)

    r = h.call("restart_project", {"project": "rpp"})
    h.record("前缀歧义", {"project": "rpp"}, "isError: 匹配到多个项目", r.desc(),
             not r.ok and "匹配到多个项目" in r.text)

    r = h.call("restart_project", {"project": "   "})
    h.record("空白 project", {"project": "   "}, "isError: 缺少参数 project", r.desc(),
             not r.ok and "缺少参数 project" in r.text)

    items = poll_projects(h)
    h.record("错误后服务状态与其它项目不受影响", "list_projects", "rp1/rp2 running，rpbroken stopped",
             f"rp1={items.get('rp1', {}).get('state')} rp2={items.get('rp2', {}).get('state')} broken={items.get('rpbroken', {}).get('state')}",
             items.get("rp1", {}).get("state") == "running"
             and items.get("rp2", {}).get("state") == "running"
             and items.get("rpbroken", {}).get("state") == "stopped")
    h.finish()


def suite_start_all_projects():
    seeds = [
        proj("sa1", "all-one", JAR_APP),
        proj("sa2", "all-two", JAR_APP2),
        proj("sabadjava", "all-bad-java", JAR_APP, jdk="/no/such/jdk-dir"),
    ]
    h = H("start_all_projects", projects=seeds)
    r = h.call("start_all_projects", {})
    items = poll_projects(h)
    ok = (r.ok and r.data.get("started") == 2
          and wait_state(h, "sa1", {"running"}, 5) is not None
          and wait_state(h, "sa2", {"running"}, 5) is not None)
    h.record("启动全部（含 1 个 spawn 失败项目）", {}, "started=2（两个有效项目启动，sabadjava 启动失败跳过）",
             r.desc(), ok,
             "注：spawn 失败项目（jdk 路径无效）未被计入；但返回体没有失败信息，见下一条")
    h.record("部分失败的可见性（同一调用）", "start_all_projects 返回体",
             "返回中应能看出失败项目（如 failed 列表/错误原因），而不是仅成功计数",
             f"返回体={r.text}",
             isinstance(r.data, dict) and ("failed" in r.data or "errors" in r.data),
             "实际仅返回 {\"started\":2}；sabadjava 启动失败（jdk 路径无效）原因完全不可见")

    r = h.call("start_all_projects", {})
    h.record("重复调用（全部已运行）", {}, "started=0，跳过已运行项目", r.desc(),
             r.ok and r.data.get("started") == 0)

    h.call("stop_project", {"project": "sa1"})
    wait_state(h, "sa1", {"stopped"}, 4)
    r = h.call("start_all_projects", {})
    h.record("部分停止后再次调用", "sa1 已停止", "仅启动 sa1：started=1",
             r.desc(), r.ok and r.data.get("started") == 1)

    h.write_projects([])
    r = h.call("start_all_projects", {})
    h.record("无项目时调用", {}, "started=0", r.desc(), r.ok and r.data == {"started": 0})

    h.write_projects(seeds)
    r = h.call("start_all_projects", {"unexpected": True})
    h.record("忽略多余参数", "{'unexpected':true}", "正常返回 started 计数", r.desc(),
             r.ok and isinstance(r.data.get("started"), int))
    h.finish()


def suite_stop_all_projects():
    seeds = [
        proj("sall1", "sall-one", JAR_APP),
        proj("sall2", "sall-two", JAR_APP2),
        proj("sall3", "sall-three", JAR_APP),
    ]
    h = H("stop_all_projects", projects=seeds)
    r = h.call("stop_all_projects", {})
    h.record("无运行项目时调用", {}, "stopping=0", r.desc(), r.ok and r.data == {"stopping": 0})

    pids = []
    for pid in ("sall1", "sall2"):
        st = h.call("start_project", {"project": pid})
        p = st.data.get("pid") if st.ok and st.data else None
        if p:
            pids.append(p)
            h.track(p)
        wait_state(h, pid, {"running"}, 5)
    r = h.call("stop_all_projects", {})
    items = poll_projects(h)
    dead = all(wait_dead(p, 4) for p in pids)
    ok = (r.ok and r.data.get("stopping") == 2
          and all(items.get(x, {}).get("state") == "stopped" for x in ("sall1", "sall2", "sall3")) and dead)
    h.record("停止全部运行中项目", "sall1/sall2 运行，sall3 停止", "stopping=2，全部变 stopped，进程退出",
             f"{r.desc()} states={ {k: v.get('state') for k, v in items.items()} } dead={dead}", ok)

    r = h.call("stop_all_projects", {})
    h.record("重复调用", {}, "stopping=0", r.desc(), r.ok and r.data == {"stopping": 0})

    st = h.call("start_project", {"project": "sall3"})
    p3 = st.data.get("pid") if st.ok and st.data else None
    if p3:
        h.track(p3)
    wait_state(h, "sall3", {"running"}, 5)
    r = h.call("stop_all_projects", {})
    dead3 = wait_dead(p3, 4) if p3 else False
    h.record("仅 1 个运行中项目", "sall3 运行", "stopping=1 并停止", r.desc(),
             r.ok and r.data.get("stopping") == 1 and dead3)

    r = h.call("stop_all_projects", {"x": 1})
    h.record("忽略多余参数", "{'x':1}", "stopping=0", r.desc(), r.ok and r.data == {"stopping": 0})
    h.finish()


def suite_list_jdks():
    h = H("list_jdks")
    r = h.call("list_jdks", {})
    jdks = r.data.get("jdks") if r.ok and r.data else None
    ok = (r.ok and isinstance(jdks, list) and len(jdks) >= 1
          and all(isinstance(j.get("home"), str) and isinstance(j.get("version"), str) for j in jdks))
    h.record("列出 JDK（默认环境）", {}, "返回 jdks 数组，每项含 home/version 字符串；至少 1 个",
             r.desc(), ok)
    r2 = h.call("list_jdks", {"unexpected": True})
    h.record("忽略多余参数", "{'unexpected':true}", "结果与无参一致",
             r2.desc(), r2.ok and r2.data.get("jdks") == jdks)
    r3 = h.call("list_jdks", {})
    h.record("重复调用一致性", {}, "结果稳定一致", r3.desc(),
             r3.ok and [j["home"] for j in r3.data.get("jdks", [])] == [j["home"] for j in jdks],
             "注：list_jdks 无失败路径（扫描失败时只返回已发现项）")
    h.finish()


def suite_run_tests():
    seeds = [
        proj("rt1", "rt-one", JAR_APP),
        proj("rt2", "rt-two", JAR_APP2),
        proj("rtp1", "rtp-one", JAR_APP),
        proj("rtp2", "rtp-two", JAR_APP),
    ]
    h = H("run_tests", projects=seeds)

    r = h.call("run_tests", {"project": "rt1"})
    calls = h.mvn_calls()
    h.record("默认参数（不传 testArgs）", {"project": "rt1"}, "started=true, testArgs='test', runId 非空，mvn 收到 test",
             f"{r.desc()} calls={calls}",
             r.ok and r.data.get("started") is True and r.data.get("testArgs") == "test"
             and r.data.get("runId") and calls[-1:] == ["test"])
    wait_not_testing(h, "rt1", 6)

    r = h.call("run_tests", {"project": "rt1", "testArgs": "test -Dtest=Foo"})
    calls = h.mvn_calls()
    h.record("显式 testArgs", {"project": "rt1", "testArgs": "test -Dtest=Foo"},
             "testArgs 回显一致，mvn 收到完全相同的参数",
             f"{r.desc()} calls={calls[-1:]}",
             r.ok and r.data.get("testArgs") == "test -Dtest=Foo" and calls[-1] == "test -Dtest=Foo"
             and r.data.get("started") is True)
    wait_not_testing(h, "rt1", 6)

    r = h.call("run_tests", {"project": "rt1", "args": "test -Dtest=Bar"})
    calls = h.mvn_calls()
    h.record("args 别名字段", {"project": "rt1", "args": "test -Dtest=Bar"},
             "使用 args 参数，testArgs 回显 test -Dtest=Bar", f"{r.desc()} calls={calls[-1:]}",
             r.ok and r.data.get("testArgs") == "test -Dtest=Bar" and calls[-1] == "test -Dtest=Bar")
    wait_not_testing(h, "rt1", 6)

    r = h.call("run_tests", {"project": "rt1", "testArgs": "test -Dtest=Win", "args": "test -Dtest=Lose"})
    calls = h.mvn_calls()
    h.record("testArgs 与 args 同时提供", "testArgs=Win, args=Lose", "testArgs 优先（Win）",
             f"{r.desc()} calls={calls[-1:]}",
             r.ok and r.data.get("testArgs") == "test -Dtest=Win" and calls[-1] == "test -Dtest=Win")
    wait_not_testing(h, "rt1", 6)

    r = h.call("run_tests", {"project": "rt1", "testArgs": None, "args": "test -Dtest=NullCase"})
    calls = h.mvn_calls()
    h.record("testArgs=null 时回退 args", "testArgs=null, args=NullCase", "使用 args",
             f"{r.desc()} calls={calls[-1:]}",
             r.ok and r.data.get("testArgs") == "test -Dtest=NullCase" and calls[-1] == "test -Dtest=NullCase")
    wait_not_testing(h, "rt1", 6)

    r = h.call("run_tests", {"project": "rt1", "testArgs": None, "args": None})
    calls = h.mvn_calls()
    h.record("testArgs/args 均为 null", "两者 null", "视为未传，默认 test",
             f"{r.desc()} calls={calls[-1:]}",
             r.ok and r.data.get("testArgs") == "test" and calls[-1] == "test")
    wait_not_testing(h, "rt1", 6)

    before = len(h.mvn_calls())
    r = h.call("run_tests", {"project": "rt1", "testArgs": ""})
    after = len(h.mvn_calls())
    h.record("testArgs 为空字符串", {"testArgs": ""}, "isError: testArgs 不能为空，不调用 mvn",
             f"{r.desc()} mvn增量={after - before}",
             not r.ok and "不能为空" in r.text and after == before)

    r = h.call("run_tests", {"project": "rt1", "testArgs": "   "})
    h.record("testArgs 为空白串", {"testArgs": "   "}, "isError: testArgs 不能为空",
             r.desc(), not r.ok and "不能为空" in r.text)

    r = h.call("run_tests", {"project": "rt1", "args": "   "})
    h.record("args 为空白串", {"args": "   "}, "isError: testArgs 不能为空", r.desc(),
             not r.ok and "不能为空" in r.text)

    r = h.call("run_tests", {"project": "rt1", "testArgs": 123})
    h.record("testArgs 类型错误（数字）", {"testArgs": 123}, "isError: 参数 testArgs 必须是字符串",
             r.desc(), not r.ok and "必须是字符串" in r.text)

    r = h.call("run_tests", {"project": "rt1", "args": 123})
    h.record("args 类型错误（数字）", {"args": 123}, "isError: 参数 args 必须是字符串",
             r.desc(), not r.ok and "必须是字符串" in r.text)

    r = h.call("run_tests", {})
    h.record("缺少 project", {}, "isError: 缺少参数 project", r.desc(), not r.ok and "缺少参数 project" in r.text)

    r = h.call("run_tests", {"project": "   "})
    h.record("空白 project", {"project": "   "}, "isError: 缺少参数 project", r.desc(),
             not r.ok and "缺少参数 project" in r.text)

    r = h.call("run_tests", {"project": "no-such"})
    h.record("不存在的项目", {"project": "no-such"}, "isError: 没有匹配", r.desc(),
             not r.ok and "没有匹配" in r.text)

    r = h.call("run_tests", {"project": "rtp"})
    h.record("前缀歧义", {"project": "rtp"}, "isError: 匹配到多个项目", r.desc(),
             not r.ok and "匹配到多个项目" in r.text)

    # 重复触发：sleep 3 保证仍在运行
    h.set_sleep(3)
    before = len(h.mvn_calls())
    r1 = h.call("run_tests", {"project": "rt1", "testArgs": "test -Dtest=Long"})
    r2 = h.call("run_tests", {"project": "rt1", "testArgs": "test -Dtest=Other"})
    after = len(h.mvn_calls())
    run_id1 = r1.data.get("runId") if r1.ok and r1.data else None
    h.record("运行中重复触发", "第一次 Long，第二次 Other（仍在运行）",
             "第二次 alreadyRunning=true、started=false、同一 runId、沿用原 testArgs(Long)、mvn 只调用一次",
             f"第一次={r1.desc()} 第二次={r2.desc()} mvn增量={after - before}",
             r1.ok and r2.ok and r2.data.get("alreadyRunning") is True and r2.data.get("started") is False
             and r2.data.get("runId") == run_id1 and r2.data.get("testArgs") == "test -Dtest=Long"
             and after - before == 1)

    r3 = h.call("run_tests", {"project": "rt1", "testArgs": "   "})
    h.record("运行中重复触发 + 非法空参数", "测试运行中传 testArgs='   '",
             "参数校验应先于幂等复用：isError: testArgs 不能为空",
             r3.desc(), not r3.ok and "不能为空" in r3.text,
             "实际 spawn_mvn 先判断 testing 并直接返回 alreadyRunning 成功，绕过了空参数校验")
    h.clear_sleep()
    wait_not_testing(h, "rt1", 8)

    r = h.call("run_tests", {"project": "rt1", "testArgs": "test -Dtest=After"})
    h.record("结束后再次触发新测试", "上一轮结束后再调用",
             "started=true，runId 与上一轮不同", r.desc(),
             r.ok and r.data.get("started") is True and r.data.get("runId") != run_id1
             and r.data.get("testArgs") == "test -Dtest=After")
    wait_not_testing(h, "rt1", 6)

    # mvn 失败路径（异步失败，记录写入 tests/<id>.json）
    h.set_fail(True)
    r = h.call("run_tests", {"project": "rt1", "testArgs": "test -Dtest=FailCase"})
    rec_path = os.path.join(h.data, "tests", "rt1.json")
    record = {}
    deadline = time.time() + 6
    while time.time() < deadline:
        try:
            record = json.load(open(rec_path))
            if record.get("status") == "failed":
                break
        except Exception:
            pass
        time.sleep(0.08)
    h.set_fail(False)
    h.record("mvn 失败时的记录", "fake mvn 退出码 1", "工具异步返回 started=true；tests/rt1.json 更新为 failed/exit_code=1",
             f"{r.desc()} record={record}",
             r.ok and r.data.get("started") is True and record.get("status") == "failed"
             and record.get("exit_code") == 1)
    wait_not_testing(h, "rt1", 6)

    # 超长 testArgs 边界
    long_args = "test -Dtest=" + ("A" * 300)
    r = h.call("run_tests", {"project": "rt1", "testArgs": long_args})
    calls = h.mvn_calls()
    h.record("超长 testArgs（300+ 字符）", "testArgs 长度约 312", "正常接受并原样传给 mvn",
             f"{r.desc()} 长度={len(calls[-1]) if calls else 0}",
             r.ok and r.data.get("testArgs") == long_args and calls and calls[-1] == long_args)
    wait_not_testing(h, "rt1", 6)

    # 按名称触发
    r = h.call("run_tests", {"project": "rt-two", "args": "test -Dtest=ByName"})
    h.record("按项目名称触发", {"project": "rt-two", "args": "test -Dtest=ByName"}, "解析到 rt2 并启动",
             r.desc(), r.ok and r.data.get("started") is True and r.data.get("project") == "rt-two")
    wait_not_testing(h, "rt2", 6)
    h.finish()


def suite_read_logs():
    seeds = [
        proj("rl1", "log-one", JAR_APP),
        proj("rl2", "log-two", JAR_APP2),
        proj("rlp1", "rlp-one", JAR_APP),
        proj("rlp2", "rlp-two", JAR_APP),
        proj("rlnolog", "log-nofile", JAR_APP),
    ]
    h = H("read_logs", projects=seeds)
    logs_dir = os.path.join(h.data, "logs")
    os.makedirs(logs_dir, exist_ok=True)
    base_lines = [
        "00:00:01 INFO alpha-line-1",
        "00:00:02 INFO alpha-line-2",
        "00:00:03 WARN alpha-warn-1",
        "00:00:04 ERROR alpha-error-1",
        "00:00:05 INFO beta-line-1",
    ]
    with open(os.path.join(logs_dir, "rl1.log"), "w") as f:
        f.write("\n".join(base_lines) + "\n")
    many = [f"00:00:{i % 60:02d} INFO line-{i}" for i in range(1200)]
    with open(os.path.join(logs_dir, "rl2.log"), "w") as f:
        f.write("\n".join(many) + "\n")

    r = h.call("read_logs", {"project": "rl1"})
    lines = r.data.get("lines") if r.ok and r.data else None
    h.record("默认读取（全部级别，100 行）", {"project": "rl1"}, "返回 5 行且含 INFO/WARN/ERROR，project 字段为名称",
             f"{r.desc()} count={len(lines) if lines is not None else None}",
             r.ok and lines == base_lines and r.data.get("project") == "log-one")

    r = h.call("read_logs", {"project": "rl1", "lines": 2})
    h.record("lines=2（尾部截取）", {"project": "rl1", "lines": 2}, "返回最后 2 行",
             r.desc(), r.ok and r.data.get("lines") == base_lines[-2:])

    r = h.call("read_logs", {"project": "rl1", "lines": 1})
    h.record("lines=1 边界", {"project": "rl1", "lines": 1}, "返回最后 1 行",
             r.desc(), r.ok and r.data.get("lines") == base_lines[-1:])

    r = h.call("read_logs", {"project": "rl1", "lines": 0})
    h.record("lines=0 边界", {"project": "rl1", "lines": 0}, "返回空数组", r.desc(),
             r.ok and isinstance(r.data.get("lines"), list) and len(r.data["lines"]) == 0)

    r = h.call("read_logs", {"project": "rl2", "lines": 5000})
    h.record("lines 超上限（5000 → 1000）", {"project": "rl2", "lines": 5000}, "上限 1000 行",
             r.desc(), r.ok and len(r.data.get("lines", [])) == 1000)

    r = h.call("read_logs", {"project": "rl2", "lines": -5})
    h.record("lines 为负整数", {"project": "rl2", "lines": -5}, "isError（参数非法）或至少明确告知修正",
             r.desc(), not r.ok,
             "实际 as_u64 失败被静默当作默认 100 行（返回 100 行）")

    r = h.call("read_logs", {"project": "rl1", "lines": "5"})
    r2 = h.call("read_logs", {"project": "rl1", "lines": 1.5})
    h.record("lines 类型错误（字符串/浮点）", "lines='5' / lines=1.5",
             "isError（应为整数）", f"字符串={r.desc()} 浮点={r2.desc()}", not r.ok or not r2.ok,
             "实际均静默回退默认 100 行并返回成功（类型校验缺失）")

    r = h.call("read_logs", {"project": "rl1", "level": "ERROR"})
    h.record("level=ERROR", {"level": "ERROR"}, "仅返回 ERROR 行（1 行）",
             r.desc(), r.ok and r.data.get("lines") == ["00:00:04 ERROR alpha-error-1"])

    r = h.call("read_logs", {"project": "rl1", "level": "WARN"})
    h.record("level=WARN（含更高级别）", {"level": "WARN"}, "返回 WARN+ERROR 两行",
             r.desc(), r.ok and len(r.data.get("lines", [])) == 2
             and all(("WARN" in x or "ERROR" in x) for x in r.data["lines"]))

    r = h.call("read_logs", {"project": "rl1", "level": "INFO"})
    h.record("level=INFO", {"level": "INFO"}, "返回全部 5 行",
             r.desc(), r.ok and r.data.get("lines") == base_lines)

    r = h.call("read_logs", {"project": "rl1", "level": "error"})
    r2 = h.call("read_logs", {"project": "rl1", "level": "DEBUG"})
    r3 = h.call("read_logs", {"project": "rl1", "level": "BOGUS"})
    h.record("level 非法/小写/未知值", "level='error' / 'DEBUG' / 'BOGUS'",
             "isError（枚举仅 INFO/WARN/ERROR），避免用户误以为已过滤",
             f"error={r.desc()} DEBUG={r2.desc()} BOGUS={r3.desc()}",
             not r.ok and not r2.ok and not r3.ok,
             "实际所有未知 level 都被当作「不过滤」返回全部 5 行，调用方无法察觉过滤失效")

    r = h.call("read_logs", {"project": "rl1", "keyword": "ALPHA"})
    h.record("keyword 大小写不敏感", {"keyword": "ALPHA"}, "返回 4 行 alpha 相关",
             r.desc(), r.ok and len(r.data.get("lines", [])) == 4)

    r = h.call("read_logs", {"project": "rl1", "keyword": "beta"})
    h.record("keyword 精确匹配", {"keyword": "beta"}, "返回 1 行 beta-line-1",
             r.desc(), r.ok and r.data.get("lines") == ["00:00:05 INFO beta-line-1"])

    r = h.call("read_logs", {"project": "rl1", "keyword": "no-such-keyword"})
    h.record("keyword 无匹配", {"keyword": "no-such-keyword"}, "返回空数组",
             r.desc(), r.ok and r.data.get("lines") == [])

    r = h.call("read_logs", {"project": "rl1", "level": "ERROR", "keyword": "alpha"})
    h.record("level + keyword 组合", {"level": "ERROR", "keyword": "alpha"}, "返回 1 行 alpha-error-1",
             r.desc(), r.ok and r.data.get("lines") == ["00:00:04 ERROR alpha-error-1"])

    r = h.call("read_logs", {"project": "rl1", "keyword": "   "})
    h.record("keyword 为空白串", {"keyword": "   "}, "视为未传，返回全部 5 行",
             r.desc(), r.ok and r.data.get("lines") == base_lines)

    r = h.call("read_logs", {"project": "rl1", "lines": 2, "keyword": "alpha"})
    h.record("keyword + lines 尾部截取", {"keyword": "alpha", "lines": 2},
             "过滤后 4 行再取尾部 2 行", r.desc(),
             r.ok and r.data.get("lines") == ["00:00:03 WARN alpha-warn-1", "00:00:04 ERROR alpha-error-1"])

    r = h.call("read_logs", {})
    h.record("缺少 project", {}, "isError: 缺少参数 project", r.desc(), not r.ok and "缺少参数 project" in r.text)

    r = h.call("read_logs", {"project": "   "})
    h.record("空白 project", {"project": "   "}, "isError: 缺少参数 project", r.desc(),
             not r.ok and "缺少参数 project" in r.text)

    r = h.call("read_logs", {"project": "no-such"})
    h.record("不存在的项目", {"project": "no-such"}, "isError: 没有匹配", r.desc(),
             not r.ok and "没有匹配" in r.text)

    r = h.call("read_logs", {"project": "rlp"})
    h.record("前缀歧义", {"project": "rlp"}, "isError: 匹配到多个项目", r.desc(),
             not r.ok and "匹配到多个项目" in r.text)

    r = h.call("read_logs", {"project": "rlnolog"})
    h.record("项目无日志文件且未运行", {"project": "rlnolog"}, "ok，lines=[]", r.desc(),
             r.ok and r.data.get("lines") == [])

    # 非标准行（无时间戳/级别前缀）在按级别过滤时被丢弃
    with open(os.path.join(logs_dir, "rl1.log"), "a") as f:
        f.write("raw-line-without-stamp\n")
    r = h.call("read_logs", {"project": "rl1"})
    r2 = h.call("read_logs", {"project": "rl1", "level": "ERROR"})
    h.record("日志文件含无前缀行", "追加 raw-line-without-stamp",
             "无 level 过滤时保留该行；按 level 过滤时无级别行被过滤（内部格式约定）",
             f"默认={len(r.data.get('lines', [])) if r.ok and r.data else None} ERROR={r2.data.get('lines') if r2.ok and r2.data else None}",
             r.ok and len(r.data.get("lines", [])) == 6 and r2.ok and len(r2.data.get("lines", [])) == 1,
             "行为符合带级别前缀的落盘约定，作为观察记录")

    # 运行中的项目读日志（先截断后写入新行）
    st = h.call("start_project", {"project": "rl2"})
    pid = st.data.get("pid") if st.ok and st.data else None
    if pid:
        h.track(pid)
    wait_state(h, "rl2", {"running"}, 5)
    lines = []
    deadline = time.time() + 4
    while time.time() < deadline:
        r = h.call("read_logs", {"project": "rl2", "lines": 20})
        if r.ok and any("mcp-hello" in x for x in r.data.get("lines", [])):
            lines = r.data["lines"]
            break
        time.sleep(0.15)
    h.record("运行中项目读取实时日志", "start_project rl2 后轮询 read_logs",
             "读到含 mcp-hello 的实时日志行", f"count={len(lines)} last={lines[-1:] }",
             bool(lines))
    h.call("stop_project", {"project": "rl2"})
    wait_dead(pid, 3) if pid else None
    h.finish()


def suite_scan_jars():
    h = H("scan_jars")
    scan_a = os.path.join(h.dir, "scan_a")
    os.makedirs(os.path.join(scan_a, "sub"), exist_ok=True)
    os.makedirs(os.path.join(scan_a, ".hidden"), exist_ok=True)
    jar_a = os.path.join(scan_a, "a.jar")
    jar_b = os.path.join(scan_a, "sub", "b.jar")
    jar_h = os.path.join(scan_a, ".hidden", "h.jar")
    for src, dst in ((JAR_APP, jar_a), (JAR_APP2, jar_b), (JAR_APP, jar_h)):
        shutil.copy(src, dst)
    open(os.path.join(scan_a, "notes.txt"), "w").write("x")
    open(os.path.join(scan_a, "sub", "b.jar.txt"), "w").write("x")
    h.write_projects([proj("sj1", "scan-one", jar_a)])

    r = h.call("scan_jars", {"directory": scan_a})
    jars = r.data.get("jars") if r.ok and r.data else None
    names = sorted(os.path.basename(j["path"]) for j in jars) if jars is not None else []
    registered = {os.path.basename(j["path"]): j["registered"] for j in jars} if jars else {}
    h.record("递归扫描 + 过滤 + 隐藏目录 + registered 标记", {"directory": scan_a},
             "仅返回 a.jar、b.jar（排除 .hidden 与 .txt）；a.jar registered=true，b.jar=false",
             f"{r.desc()} names={names} registered={registered}",
             r.ok and names == ["a.jar", "b.jar"] and registered == {"a.jar": True, "b.jar": False})

    r = h.call("scan_jars", {"directory": os.path.join(h.dir, "missing-dir")})
    h.record("目录不存在", {"directory": ".../missing-dir"}, "isError（路径不可读/不存在）", r.desc(),
             not r.ok,
             "实际静默返回 jars=[]（与「空目录」无法区分，拼写错误会被掩盖）")

    r = h.call("scan_jars", {"directory": os.path.join(scan_a, "notes.txt")})
    h.record("路径为普通文件而非目录", {"directory": ".../notes.txt"}, "isError（不是目录）", r.desc(),
             not r.ok, "实际静默返回 jars=[]")

    r = h.call("scan_jars", {})
    h.record("缺少 directory", {}, "isError: 缺少参数 directory", r.desc(),
             not r.ok and "缺少参数 directory" in r.text)

    r = h.call("scan_jars", {"directory": "   "})
    h.record("directory 为空白", {"directory": "   "}, "isError: 缺少参数 directory", r.desc(),
             not r.ok and "缺少参数 directory" in r.text)

    empty_dir = os.path.join(h.dir, "empty")
    os.makedirs(empty_dir, exist_ok=True)
    r = h.call("scan_jars", {"directory": empty_dir})
    h.record("空目录", {"directory": ".../empty"}, "jars=[]", r.desc(),
             r.ok and r.data.get("jars") == [])

    r = h.call("scan_jars", {"directory": scan_a + os.sep})
    names2 = sorted(os.path.basename(j["path"]) for j in r.data.get("jars", [])) if r.ok and r.data else []
    h.record("目录末尾带路径分隔符", {"directory": scan_a + "/"}, "与不带分隔符一致", f"{r.desc()} names={names2}",
             r.ok and names2 == ["a.jar", "b.jar"])

    rel_dir = os.path.join(h.work, "relscan")
    os.makedirs(os.path.join(rel_dir, "inner"), exist_ok=True)
    shutil.copy(JAR_APP, os.path.join(rel_dir, "inner", "r.jar"))
    r = h.call("scan_jars", {"directory": "relscan"})
    h.record("相对路径目录", {"directory": "relscan"}, "按 cwd 解析并扫描到 inner/r.jar",
             r.desc(), r.ok and any(j["path"].endswith("r.jar") for j in r.data.get("jars", [])))

    many = os.path.join(h.dir, "many")
    os.makedirs(many, exist_ok=True)
    for i in range(505):
        open(os.path.join(many, f"f{i:04d}.jar"), "w").close()
    r = h.call("scan_jars", {"directory": many})
    count = len(r.data.get("jars", [])) if r.ok and r.data else None
    h.record("超过 500 个 jar 的上限边界", "505 个空 .jar 文件", "不超过 500 条，并建议返回 truncated 标记",
             f"{r.desc()} count={count}",
             r.ok and count == 500 and "truncated" in (r.data or {}),
             "实际返回 500 条且无任何截断提示（静默截断 5 个）")

    r = h.call("scan_jars", {"directory": scan_a, "unexpected": 1})
    h.record("忽略多余参数", "{'unexpected':1}", "与正常调用一致", r.desc(),
             r.ok and sorted(os.path.basename(j["path"]) for j in r.data.get("jars", [])) == ["a.jar", "b.jar"])
    h.finish()


def suite_db_list():
    h = H("db_list")
    r = h.call("db_list", {})
    h.record("无数据库配置", {}, "databases=[]", r.desc(), r.ok and r.data == {"databases": []})

    dbs = [
        db_rec("dbl1", "test-mysql", "mysql", "127.0.0.1", 3307, "u1", "secretPW1", "db1"),
        db_rec("dbl2", "test-pg", "postgres", "10.0.0.2", 5432, "u2", "secretPW2", "db2"),
        db_rec("dbl3", "tun-pg", "postgres", "10.0.0.5", 3306, "u3", "JUMPPW3", "", tunnel=tunnel("u@127.0.0.1", 2222, "/tmp/id", "JUMPPW3", "10.0.0.5", 5433)),
        db_rec("dbl4", "proxy-pg", "postgres", "10.0.0.6", 3306, "u4", "PXPW4", "", proxy=proxy("socks5", "127.0.0.1", 1080, "pxu", "PXPW4")),
        db_rec("dbl5", "alias-pg", "pgsql", "10.0.0.7", 5432, "u5", "", ""),
        db_rec("dbl6", "dup-name", "mysql", "127.0.0.1", 3306, "u6", "", ""),
        db_rec("dbl7", "dup-name", "mysql", "127.0.0.1", 3306, "u7", "", ""),
    ]
    h.write_dbs(dbs)
    r = h.call("db_list", {})
    text = r.text
    items = r.data.get("databases", []) if r.ok and r.data else []
    by_id = {d["id"]: d for d in items}
    ok = (r.ok and len(items) == 7
          and by_id["dbl1"]["kind"] == "mysql" and by_id["dbl1"]["port"] == 3307
          and by_id["dbl2"]["kind"] == "postgres"
          and by_id["dbl3"]["tunnel"] == {"jump": "u@127.0.0.1", "port": 2222, "key": "/tmp/id", "toHost": "10.0.0.5", "toPort": 5433}
          and by_id["dbl4"]["proxy"] == {"kind": "socks5", "host": "127.0.0.1", "port": 1080, "user": "pxu", "hasPassword": True}
          and by_id["dbl5"]["kind"] == "postgres"
          and sum(1 for d in items if d["name"] == "dup-name") == 2)
    h.record("字段完整性与引擎别名归一化", "7 条配置（mysql/postgres/pgsql/隧道/代理/重名）",
             "返回 id/name/kind/host/port/user/database/tunnel/proxy；pgsql 归一化为 postgres；重名均列出",
             f"{r.desc()} count={len(items)}",
             ok)
    leaked = [s for s in ("secretPW1", "secretPW2", "JUMPPW3", "PXPW4") if s in text]
    h.record("密码不回显", "结果文本全量搜索密码明文", "不出现任何数据库密码/隧道密码/代理密码",
             f"leaked={leaked}", r.ok and not leaked)
    h.record("顶层数据库密码状态可见性（观察项）", "dbl1 配置了 password",
             "可选：返回 hasPassword 提示是否已设置密码（非密码本身）",
             f"dbl1 keys={sorted(by_id.get('dbl1', {}).keys())}",
             "password" not in by_id.get("dbl1", {}),
             "db_list 对数据库密码完全不暴露任何已设置标记（仅 proxy 有 hasPassword）；不影响稳定性，仅信息缺失")

    r = h.call("db_list", {"unexpected": True})
    h.record("忽略多余参数", "{'unexpected':true}", "与无参调用一致", r.desc(),
             r.ok and len(r.data.get("databases", [])) == 7)

    with open(os.path.join(h.data, "databases.json"), "w") as f:
        f.write("{broken-json")
    r = h.call("db_list", {})
    h.record("databases.json 损坏时的容错", "写入非法 JSON 后调用",
             "返回可读错误或保留上一次数据（不应静默清空）",
             r.desc(), not (r.ok and r.data == {"databases": []}),
             "实际静默返回空列表；随后 db_add/db_remove 保存会覆盖损坏文件，存在配置丢失风险")
    h.finish()


def suite_db_add():
    h = H("db_add", dbs=[])
    r = h.call("db_add", {"name": "m1", "host": "127.0.0.1", "user": "u"})
    listing = h.call("db_list", {}).data.get("databases", []) if h.call("db_list", {}).ok else []
    d = next((x for x in listing if x.get("name") == "m1"), None)
    h.record("最小必填参数（默认 mysql）", {"name": "m1", "host": "127.0.0.1", "user": "u"},
             "added=true；默认 kind=mysql、port=3306、database=''、tunnel=null、proxy=null",
             f"{r.desc()} item={d}",
             r.ok and r.data.get("added") is True and d is not None and d["kind"] == "mysql"
             and d["port"] == 3306 and d["database"] == "" and d["tunnel"] is None and d["proxy"] is None)

    r = h.call("db_add", {"name": "pg1", "host": "127.0.0.1", "user": "u", "kind": "postgres"})
    listing = h.call("db_list", {}).data.get("databases", [])
    d = next((x for x in listing if x.get("name") == "pg1"), None)
    h.record("postgres 默认端口", {"kind": "postgres"}, "port=5432", f"{r.desc()} item={d}",
             r.ok and d is not None and d["kind"] == "postgres" and d["port"] == 5432)

    r = h.call("db_add", {"name": "p3307", "host": "127.0.0.1", "user": "u", "port": 3307})
    d = next((x for x in h.call("db_list", {}).data.get("databases", []) if x.get("name") == "p3307"), None)
    h.record("显式端口 3307", {"port": 3307}, "port=3307", f"{r.desc()} port={d and d['port']}",
             r.ok and d is not None and d["port"] == 3307)

    r = h.call("db_add", {"name": "p65535", "host": "127.0.0.1", "user": "u", "port": 65535})
    d = next((x for x in h.call("db_list", {}).data.get("databases", []) if x.get("name") == "p65535"), None)
    h.record("端口上界 65535", {"port": 65535}, "port=65535", f"{r.desc()} port={d and d['port']}",
             r.ok and d is not None and d["port"] == 65535)

    r = h.call("db_add", {"name": "p65536", "host": "127.0.0.1", "user": "u", "port": 65536})
    listing = h.call("db_list", {}).data.get("databases", [])
    d = next((x for x in listing if x.get("name") == "p65536"), None)
    h.record("端口越界 65536", {"port": 65536}, "isError: 端口非法（1-65535）",
             f"{r.desc()} stored={d}", not r.ok and d is None,
             "实际 `port as u16` 截断回绕：65536 → 0 并保存成功（65536 % 65536 = 0）")

    r = h.call("db_add", {"name": "p70000", "host": "127.0.0.1", "user": "u", "port": 70000})
    d = next((x for x in h.call("db_list", {}).data.get("databases", []) if x.get("name") == "p70000"), None)
    h.record("端口越界 70000", {"port": 70000}, "isError: 端口非法（1-65535）",
             f"{r.desc()} stored_port={d and d['port']}", not r.ok,
             "实际被截断为 4464（70000 % 65536）并保存成功，静默写入错误端口")

    r = h.call("db_add", {"name": "p0", "host": "127.0.0.1", "user": "u", "port": 0})
    d = next((x for x in h.call("db_list", {}).data.get("databases", []) if x.get("name") == "p0"), None)
    h.record("端口 0", {"port": 0}, "isError: 端口非法（1-65535）",
             f"{r.desc()} stored_port={d and d['port']}", not r.ok,
             "实际接受 port=0 并保存（连接阶段才会失败）")

    r1 = h.call("db_add", {"name": "pneg", "host": "127.0.0.1", "user": "u", "port": -1})
    r2 = h.call("db_add", {"name": "pstr", "host": "127.0.0.1", "user": "u", "port": "3307"})
    r3 = h.call("db_add", {"name": "pfloat", "host": "127.0.0.1", "user": "u", "port": 12.5})
    listing = h.call("db_list", {}).data.get("databases", [])
    got = {n: next((x["port"] for x in listing if x.get("name") == n), None) for n in ("pneg", "pstr", "pfloat")}
    h.record("端口非法类型/负值", "port=-1 / '3307' / 12.5",
             "isError: 端口必须是 1-65535 的整数",
             f"{r1.desc()} {r2.desc()} {r3.desc()} stored={got}",
             not r1.ok and not r2.ok and not r3.ok,
             f"实际均成功并静默回退默认端口 3306（stored={got}），调用方无法察觉参数被忽略")

    for label, args in (
        ("缺少 name", {"host": "h", "user": "u"}),
        ("缺少 host", {"name": "n", "user": "u"}),
        ("缺少 user", {"name": "n", "host": "h"}),
        ("name 为空白", {"name": "  ", "host": "h", "user": "u"}),
        ("host 为空白", {"name": "n", "host": "  ", "user": "u"}),
    ):
        r = h.call("db_add", args)
        missing = label.split(" ")[-1]
        h.record(f"必填参数校验：{label}", args, f"isError: 缺少参数 {missing}（或空白）",
                 r.desc(), not r.ok and ("缺少参数" in r.text))

    r = h.call("db_add", {"name": "badkind", "host": "127.0.0.1", "user": "u", "kind": "oracle"})
    h.record("不支持的引擎", {"kind": "oracle"}, "isError: 不支持的引擎「oracle」（可选 mysql / postgres / doris / redis / es）",
             r.desc(), not r.ok and "不支持的引擎" in r.text)

    r = h.call("db_add", {"name": "upper", "host": "127.0.0.1", "user": "u", "kind": "POSTGRES"})
    d = next((x for x in h.call("db_list", {}).data.get("databases", []) if x.get("name") == "upper"), None)
    h.record("kind 大小写/空白归一化", {"kind": "POSTGRES"}, "归一化为 postgres，默认端口 5432",
             f"{r.desc()} item={d}", r.ok and d is not None and d["kind"] == "postgres" and d["port"] == 5432)

    r = h.call("db_add", {"name": "alias", "host": "127.0.0.1", "user": "u", "kind": "pgsql"})
    d = next((x for x in h.call("db_list", {}).data.get("databases", []) if x.get("name") == "alias"), None)
    h.record("kind 别名 pgsql", {"kind": "pgsql"}, "接受并展示为 postgres，默认端口 5432",
             f"{r.desc()} item={d}", r.ok and d is not None and d["kind"] == "postgres" and d["port"] == 5432)

    r = h.call("db_add", {"name": "px1", "host": "10.0.0.1", "user": "u", "proxy": "socks5://127.0.0.1:1080"})
    d = next((x for x in h.call("db_list", {}).data.get("databases", []) if x.get("name") == "px1"), None)
    h.record("普通代理 SOCKS5（无认证）", {"proxy": "socks5://127.0.0.1:1080"},
             "proxy.kind=socks5 host=127.0.0.1 port=1080 user='' hasPassword=false",
             f"{r.desc()} proxy={d and d['proxy']}",
             r.ok and d is not None and d["proxy"] == {"kind": "socks5", "host": "127.0.0.1", "port": 1080, "user": "", "hasPassword": False})

    r = h.call("db_add", {"name": "px2", "host": "10.0.0.1", "user": "u", "proxy": "http://pxu:httpsecret@127.0.0.1:8080"})
    listing = h.call("db_list", {})
    d = next((x for x in (listing.data or {}).get("databases", []) if x.get("name") == "px2"), None)
    h.record("普通代理 HTTP（带认证）", {"proxy": "http://pxu:httpsecret@127.0.0.1:8080"},
             "proxy.kind=http host=127.0.0.1 port=8080 user=pxu hasPassword=true，不回显密码",
             f"{r.desc()} proxy={d and d['proxy']}",
             r.ok and d is not None and d["proxy"] == {"kind": "http", "host": "127.0.0.1", "port": 8080, "user": "pxu", "hasPassword": True}
             and "httpsecret" not in listing.text)

    for label, spec in (("不支持的代理协议", "ftp://127.0.0.1:21"),
                        ("缺少主机", "socks5://"),
                        ("端口越界", "socks5://127.0.0.1:99999"),
                        ("端口为 0", "socks5://127.0.0.1:0")):
        r = h.call("db_add", {"name": "badpx", "host": "127.0.0.1", "user": "u", "proxy": spec})
        h.record(f"代理格式校验：{label}", {"proxy": spec}, "isError（代理描述非法）", r.desc(),
                 not r.ok and bool(r.text))

    r = h.call("db_add", {"name": "both", "host": "127.0.0.1", "user": "u", "jump": "u@127.0.0.1", "proxy": "socks5://127.0.0.1:1080"})
    h.record("jump 与 proxy 同时提供", {"jump": "u@127.0.0.1", "proxy": "socks5://..."},
             "isError: 只能启用一种", r.desc(), not r.ok and "只能启用一种" in r.text)

    r = h.call("db_add", {
        "name": "tun1", "host": "10.0.0.5", "port": 3306, "user": "u", "kind": "postgres",
        "jump": "u@127.0.0.1", "jumpPort": 2222, "key": "/tmp/id", "jumpPassword": "JUMPPW_ADD",
        "toHost": "10.0.0.9", "toPort": 5433,
    })
    listing = h.call("db_list", {})
    d = next((x for x in (listing.data or {}).get("databases", []) if x.get("name") == "tun1"), None)
    h.record("SSH 隧道完整参数", "jump/jumpPort=2222/key/jumpPassword/toHost/toPort",
             "tunnel 字段完整落盘；db_list 不回显 jumpPassword",
             f"{r.desc()} tunnel={d and d['tunnel']} leak={'JUMPPW_ADD' in listing.text}",
             r.ok and d is not None
             and d["tunnel"] == {"jump": "u@127.0.0.1", "port": 2222, "key": "/tmp/id", "toHost": "10.0.0.9", "toPort": 5433}
             and "JUMPPW_ADD" not in listing.text)

    r = h.call("db_add", {"name": "tun-wrap", "host": "10.0.0.5", "user": "u", "jump": "u@127.0.0.1", "jumpPort": 70000, "toPort": 70000})
    d = next((x for x in (h.call("db_list", {}).data or {}).get("databases", []) if x.get("name") == "tun-wrap"), None)
    t = d.get("tunnel") if d else None
    h.record("隧道端口越界（jumpPort/toPort=70000）", {"jumpPort": 70000, "toPort": 70000},
             "isError: 端口非法（1-65535）", f"{r.desc()} tunnel={t}", not r.ok,
             "实际 tunnel.port / toPort 均被截断为 4464 并保存成功")

    r = h.call("db_add", {"name": "extra", "host": "127.0.0.1", "user": "u", "unknownField": "zzz"})
    h.record("多余未知字段", {"unknownField": "zzz"}, "忽略未知字段并成功", r.desc(), r.ok)

    ids = []
    for i in range(3):
        r = h.call("db_add", {"name": f"uniq-{i}", "host": "127.0.0.1", "user": "u"})
        if r.ok and r.data:
            ids.append(r.data.get("id"))
    h.record("连续新增 id 唯一性", "连续 3 次 db_add", "返回 3 个互不相同的 id",
             f"ids={ids}", len(ids) == 3 and len(set(ids)) == 3)

    r = h.call("db_add", {"name": "same-name-add", "host": "127.0.0.1", "user": "u"})
    r2 = h.call("db_add", {"name": "same-name-add", "host": "127.0.0.1", "user": "u"})
    h.record("同名配置重复添加（观察项）", "同一 name 连续添加两次", "允许同名（按 id 区分）或拒绝重名；记录行为",
             f"第一次={r.desc()} 第二次={r2.desc()}", r.ok and r2.ok,
             "实际允许重名；后续按名称解析（db_test/db_query/db_remove）对同名配置行为不一致，见对应工具记录")

    saved = json.load(open(os.path.join(h.data, "databases.json")))
    h.record("落盘一致性", "读取 databases.json", "文件条目数与 db_list 相同且字段完整",
             f"saved={len(saved)} listed={len((h.call('db_list', {}).data or {}).get('databases', []))}",
             len(saved) == len((h.call("db_list", {}).data or {}).get("databases", [])))
    h.finish()


def suite_db_remove():
    dbs = [
        db_rec("dr1", "test-mysql", "mysql", "127.0.0.1", 3306, "u"),
        db_rec("dr2", "test-pg", "postgres", "127.0.0.1", 5432, "u"),
        db_rec("dr3", "unique-db", "mysql", "127.0.0.1", 3306, "u"),
        db_rec("dr4", "dup-name", "mysql", "127.0.0.1", 3306, "u"),
        db_rec("dr5", "dup-name", "mysql", "127.0.0.1", 3306, "u"),
    ]
    h = H("db_remove", dbs=dbs)

    r = h.call("db_remove", {"database": "dr1"})
    ids = [d["id"] for d in (h.call("db_list", {}).data or {}).get("databases", [])]
    h.record("按 id 删除", {"database": "dr1"}, "removed=test-mysql；列表剩余 4 条且不含 dr1",
             f"{r.desc()} ids={ids}", r.ok and r.data.get("removed") == "test-mysql" and "dr1" not in ids and len(ids) == 4)

    r = h.call("db_remove", {"database": "test-pg"})
    ids = [d["id"] for d in (h.call("db_list", {}).data or {}).get("databases", [])]
    h.record("按精确名称删除", {"database": "test-pg"}, "removed=test-pg；dr2 被删除",
             f"{r.desc()} ids={ids}", r.ok and r.data.get("removed") == "test-pg" and "dr2" not in ids)

    r = h.call("db_remove", {"database": "no-such-db"})
    ids_after = [d["id"] for d in (h.call("db_list", {}).data or {}).get("databases", [])]
    h.record("删除不存在的配置", {"database": "no-such-db"}, "isError: 没有匹配；列表不变",
             r.desc(), not r.ok and "没有匹配" in r.text and ids_after == ids)

    r = h.call("db_remove", {})
    h.record("缺少 database", {}, "isError: 缺少参数 database", r.desc(), not r.ok and "缺少参数 database" in r.text)

    r = h.call("db_remove", {"database": "   "})
    h.record("空白 database", {"database": "   "}, "isError: 缺少参数 database", r.desc(),
             not r.ok and "缺少参数 database" in r.text)

    r = h.call("db_remove", {"database": "dr3"})
    r2 = h.call("db_remove", {"database": "dr3"})
    h.record("重复删除同一 id", "连续两次 dr3", "第一次成功，第二次 isError（没有匹配）",
             f"第一次={r.desc()} 第二次={r2.desc()}", r.ok and not r2.ok and "没有匹配" in r2.text)

    # 重新构造以测试名称解析一致性
    h.write_dbs(dbs)
    r = h.call("db_remove", {"database": "uniq"})
    h.record("按唯一前缀删除（与 db_test/db_query 一致性）", {"database": "uniq"},
             "与 resolve_db 一致：唯一前缀应能解析并删除 unique-db",
             r.desc(), r.ok,
             "实际 db_remove 仅按 id 或精确 name 匹配（不 trim/不分大小写/不支持前缀），与 db_test/db_query 解析规则不一致")

    h.write_dbs(dbs)
    r = h.call("db_remove", {"database": "UNIQUE-DB"})
    h.record("按大小写不同名称删除", {"database": "UNIQUE-DB"},
             "与 resolve_db 一致：名称大小写不敏感可解析",
             r.desc(), r.ok,
             "实际返回没有匹配（resolve_db 支持忽略大小写包含匹配）")

    r = h.call("db_remove", {"database": "dup-name"})
    remaining = [d["id"] for d in (h.call("db_list", {}).data or {}).get("databases", []) if d["name"] == "dup-name"]
    h.record("同名配置按名称删除（歧义）", {"database": "dup-name"},
             "同名多配置时应报歧义（匹配到多个）或要求用 id，避免误删",
             f"{r.desc()} 剩余同名={remaining}",
             not r.ok,
             "实际静默删除第一个匹配项（dr4），dr5 保留；与 resolve_db 的歧义报错不一致，存在误删风险")

    r = h.call("db_remove", {"database": "test-mysql"})
    r2 = h.call("db_remove", {"database": "test-mysql"})
    h.record("错误后恢复与幂等性", "test-mysql 删除两次",
             "第一次成功、第二次明确报错", f"第一次={r.desc()} 第二次={r2.desc()}",
             r.ok and not r2.ok)

    h.record("落盘一致性", "db_list 与 databases.json", "两者条目一致",
             f"listed={len((h.call('db_list', {}).data or {}).get('databases', []))} saved={len(json.load(open(os.path.join(h.data, 'databases.json'))))}",
             len((h.call("db_list", {}).data or {}).get("databases", [])) == len(json.load(open(os.path.join(h.data, "databases.json")))))
    h.finish()


def suite_db_test():
    dbs = [
        db_rec("dt1", "test-mysql", "mysql", "127.0.0.1", 1, "u"),
        db_rec("dt2", "test-pg", "postgres", "127.0.0.1", 1, "u"),
        db_rec("dt3", "tun-pg", "postgres", "10.0.0.5", 3306, "u", tunnel=tunnel("u@127.0.0.1", 1)),
        db_rec("dt4", "proxy-pg", "postgres", "10.0.0.6", 3306, "u", proxy=proxy("socks5", "127.0.0.1", 1)),
        db_rec("dt5", "same-db", "mysql", "127.0.0.1", 1, "u"),
        db_rec("dt6", "same-db", "mysql", "127.0.0.1", 1, "u"),
    ]
    h = H("db_test", dbs=dbs)

    r = h.call("db_test", {})
    h.record("缺少 database", {}, "isError: 缺少参数 database", r.desc(), not r.ok and "缺少参数 database" in r.text)

    r = h.call("db_test", {"database": "   "})
    h.record("空白 database", {"database": "   "}, "isError: 缺少参数 database", r.desc(),
             not r.ok and "缺少参数 database" in r.text)

    r = h.call("db_test", {"database": 123})
    h.record("database 类型错误（数字）", {"database": 123}, "isError: 缺少参数 database", r.desc(),
             not r.ok and "缺少参数 database" in r.text)

    r = h.call("db_test", {"database": "no-such-db"})
    h.record("不存在的配置", {"database": "no-such-db"}, "isError: 没有匹配「...」的数据库配置",
             r.desc(), not r.ok and "没有匹配" in r.text)

    r = h.call("db_test", {"database": "same-db"})
    h.record("重名配置歧义", {"database": "same-db"}, "isError: 匹配到多个数据库（列出候选）",
             r.desc(), not r.ok and "匹配到多个数据库" in r.text and "dt5" in r.text and "dt6" in r.text)

    r = h.call("db_test", {"database": "test"})
    h.record("名称包含匹配歧义", {"database": "test"}, "匹配到 test-mysql 与 test-pg 两个 → isError 列候选",
             r.desc(), not r.ok and "匹配到多个数据库" in r.text)

    r = h.call("db_test", {"database": "dt1"}, timeout=15)
    d = r.data if r.ok and isinstance(r.data, dict) else {}
    steps = d.get("steps")
    ok = (r.ok and d.get("ok") is False and d.get("route") == "direct"
          and isinstance(d.get("routeLabel"), str) and isinstance(d.get("elapsedMs"), (int, float))
          and isinstance(steps, list) and len(steps) >= 1
          and any(s.get("ok") is False for s in steps))
    h.record("按 id 测试不可达 MySQL（直连）", {"database": "dt1"},
             "ok=true（工具成功）、data.ok=false、route=direct、steps 非空且含失败步骤",
             r.desc(), ok)

    r = h.call("db_test", {"database": "test-pg"}, timeout=15)
    d = r.data if r.ok and isinstance(r.data, dict) else {}
    h.record("按精确名称测试不可达 PostgreSQL", {"database": "test-pg"},
             "route=direct、data.ok=false、steps 含失败", f"{r.desc()}",
             r.ok and d.get("ok") is False and d.get("route") == "direct"
             and isinstance(d.get("steps"), list) and len(d["steps"]) >= 1)

    r = h.call("db_test", {"database": "tun-p"}, timeout=20)
    d = r.data if r.ok and isinstance(r.data, dict) else {}
    steps = d.get("steps") if isinstance(d.get("steps"), list) else []
    h.record("唯一前缀匹配 + SSH 隧道不可达", {"database": "tun-p"},
             "resolve_db 唯一包含匹配到 tun-pg；route=ssh；data.ok=false；steps 含隧道失败",
             r.desc(),
             r.ok and d.get("ok") is False and d.get("route") == "ssh"
             and any(s.get("ok") is False for s in steps))

    r = h.call("db_test", {"database": "dt4"}, timeout=15)
    d = r.data if r.ok and isinstance(r.data, dict) else {}
    steps = d.get("steps") if isinstance(d.get("steps"), list) else []
    h.record("普通代理不可达", {"database": "dt4"},
             "route=proxy；data.ok=false；steps 含代理失败",
             r.desc(),
             r.ok and d.get("ok") is False and d.get("route") == "proxy"
             and any(s.get("ok") is False for s in steps))

    r1 = h.call("db_test", {"database": "dt1"}, timeout=15)
    r2 = h.call("db_test", {"database": "dt1"}, timeout=15)
    h.record("重复调用一致性（失败路径）", "dt1 连续两次", "两次均正常返回结构化失败报告，无挂起/崩溃",
             f"第一次={r1.desc()} 第二次={r2.desc()}",
             r1.ok and r2.ok and r1.data.get("ok") is False and r2.data.get("ok") is False)

    r = h.call("list_projects", {})
    h.record("失败后服务存活", "连续失败调用后 list_projects", "正常返回",
             r.desc(), r.ok)
    h.finish()


def suite_db_query():
    dbs = [
        db_rec("dq1", "q-mysql", "mysql", "127.0.0.1", 1, "u"),
        db_rec("dq2", "q-pg", "postgres", "127.0.0.1", 1, "u"),
        db_rec("dq3", "dupdb", "mysql", "127.0.0.1", 1, "u"),
        db_rec("dq4", "dupdb", "mysql", "127.0.0.1", 1, "u"),
    ]
    h = H("db_query", dbs=dbs)

    r = h.call("db_query", {})
    h.record("缺少 database", {}, "isError: 缺少参数 database", r.desc(), not r.ok and "缺少参数 database" in r.text)

    r = h.call("db_query", {"database": "dq1"})
    h.record("缺少 SQL/脚本参数", {"database": "dq1"}, "isError: 缺少 SQL 或数据库命令参数",
             r.desc(), not r.ok and "缺少 SQL 或数据库命令参数" in r.text)

    r = h.call("db_query", {"database": "dq1", "sql": "   "})
    h.record("sql 为空白串", {"database": "dq1", "sql": "   "}, "isError: 缺少 SQL...",
             r.desc(), not r.ok and "缺少 SQL" in r.text)

    r = h.call("db_query", {"database": "dq1", "sql": 123})
    h.record("sql 类型错误（数字）", {"database": "dq1", "sql": 123}, "isError（无法解析为 SQL 字符串）",
             r.desc(), not r.ok)

    r = h.call("db_query", {"database": "no-such", "sql": "SELECT 1"})
    h.record("不存在的数据库配置", {"database": "no-such"}, "isError: 没有匹配「...」的数据库配置",
             r.desc(), not r.ok and "没有匹配" in r.text)

    r = h.call("db_query", {"database": "   ", "sql": "SELECT 1"})
    h.record("database 为空白", {"database": "   "}, "isError: 缺少参数 database", r.desc(),
             not r.ok and "缺少参数 database" in r.text)

    r = h.call("db_query", {"database": "dupdb", "sql": "SELECT 1"})
    h.record("重名配置歧义", {"database": "dupdb"}, "isError: 匹配到多个数据库（列出 dq3/dq4）",
             r.desc(), not r.ok and "匹配到多个数据库" in r.text and "dq3" in r.text and "dq4" in r.text)

    r = h.call("db_query", {"database": "dq1", "sql": "SELECT 1"}, timeout=15)
    h.record("不可达数据库执行 sql（失败路径）", {"database": "dq1", "sql": "SELECT 1"},
             "isError 且错误信息为连接失败（非「缺少 SQL」），不挂起",
             r.desc(), not r.ok and "缺少 SQL" not in r.text and bool(r.text.strip()))

    r = h.call("db_query", {"database": "dq1", "command": "SHOW DATABASES"}, timeout=15)
    h.record("command 别名字段", {"database": "dq1", "command": "SHOW DATABASES"},
             "识别为 SQL 并进入连接阶段（错误非「缺少 SQL」）", r.desc(),
             not r.ok and "缺少 SQL" not in r.text)

    r = h.call("db_query", {"database": "dq1", "script": "SELECT 1; SELECT 2"}, timeout=15)
    h.record("script 别名字段（多语句）", {"database": "dq1", "script": "SELECT 1; SELECT 2"},
             "识别为 SQL 并进入连接阶段（错误非「缺少 SQL」）", r.desc(),
             not r.ok and "缺少 SQL" not in r.text)

    r = h.call("db_query", {"database": "dq2", "sql": "SELECT 1"}, timeout=15)
    h.record("PostgreSQL 配置失败路径", {"database": "dq2", "sql": "SELECT 1"},
             "isError 连接失败", r.desc(), not r.ok and bool(r.text.strip()))

    r = h.call("db_query", {"database": "q-pg", "sql": "SELECT 1"}, timeout=15)
    h.record("按精确名称解析", {"database": "q-pg"}, "解析到 dq2 并返回连接错误",
             r.desc(), not r.ok)

    r = h.call("db_query", {"database": "q-my", "sql": "SELECT 1"}, timeout=15)
    h.record("按唯一前缀/包含匹配", {"database": "q-my"}, "解析到 q-mysql 并进入连接阶段",
             r.desc(), not r.ok and "缺少" not in r.text)

    r1 = h.call("db_query", {"database": "dq1", "sql": "SELECT 1"}, timeout=15)
    r2 = h.call("db_query", {"database": "dq1", "script": "SELECT 1; SELECT 2"}, timeout=15)
    h.record("重复调用稳定性", "dq1 连续两次失败调用", "两次均快速返回错误，无崩溃/挂起",
             f"第一次={r1.desc()} 第二次={r2.desc()}", not r1.ok and not r2.ok)

    big = "SELECT 1;" * 2500
    r = h.call("db_query", {"database": "dq1", "sql": big}, timeout=15)
    h.record("超长脚本（约 22KB）", f"sql 长度={len(big)}", "正常接受并快速返回连接错误（不崩溃）",
             r.desc(), not r.ok and r.elapsed < 8)

    r = h.call("list_projects", {})
    h.record("失败后服务存活", "连续错误后 list_projects", "正常返回", r.desc(), r.ok)
    h.finish()


def suite_delete_project():
    seeds = [
        proj("dp1", "alpha", JAR_APP),
        proj("dp2", "beta", JAR_APP2),
        proj("dp3", "gamma", JAR_APP),
        proj("dpp1", "dpp-one", JAR_APP),
        proj("dpp2", "dpp-two", JAR_APP),
    ]
    h = H("delete_project", projects=seeds)
    # 为 dp2 造一些附属记录与日志，验证清理
    os.makedirs(os.path.join(h.data, "runs"), exist_ok=True)
    os.makedirs(os.path.join(h.data, "tests"), exist_ok=True)
    os.makedirs(os.path.join(h.data, "logs"), exist_ok=True)
    with open(os.path.join(h.data, "runs", "dp2.json"), "w") as f:
        json.dump({"pid": 999999, "pgid": 999999, "started_at": 1}, f)
    with open(os.path.join(h.data, "tests", "dp2.json"), "w") as f:
        json.dump({"run_id": "x", "project": "dp2", "status": "failed"}, f)
    with open(os.path.join(h.data, "logs", "dp2.test.log"), "w") as f:
        f.write("old test log\n")

    r = h.call("delete_project", {"project": "dp2"})
    saved = json.load(open(os.path.join(h.data, "projects.json")))
    ids = [p["id"] for p in saved]
    cleaned = (not os.path.exists(os.path.join(h.data, "runs", "dp2.json"))
               and not os.path.exists(os.path.join(h.data, "tests", "dp2.json"))
               and not os.path.exists(os.path.join(h.data, "logs", "dp2.test.log")))
    h.record("删除已停止项目（无 confirm）", {"project": "dp2"},
             "deleted=beta, was_running=false；projects.json 移除；runs/tests/test.log 清理",
             f"{r.desc()} ids={ids} cleaned={cleaned}",
             r.ok and r.data.get("deleted") == "beta" and r.data.get("was_running") is False
             and "dp2" not in ids and cleaned)

    st = h.call("start_project", {"project": "dp1"})
    pid1 = st.data.get("pid") if st.ok and st.data else None
    if pid1:
        h.track(pid1)
    wait_state(h, "dp1", {"running"}, 5)
    r = h.call("delete_project", {"project": "dp1"})
    still = poll_projects(h).get("dp1")
    h.record("运行中项目未带 confirm 删除", {"project": "dp1"}, "isError: 正在运行，需 confirm=true；项目与进程保留",
             r.desc(), not r.ok and "confirm" in r.text and still is not None and still.get("pid") == pid1)

    r = h.call("delete_project", {"project": "dp1", "confirm": "true"})
    still = poll_projects(h).get("dp1")
    h.record("confirm 传字符串 \"true\"", {"project": "dp1", "confirm": "true"},
             "isError（confirm 必须为布尔值，类型错误应提示），项目保留",
             r.desc(), not r.ok and "正在运行" not in r.text and still is not None,
             "实际 as_bool 对字符串返回 false，按未确认处理并报「项目正在运行」；未提示参数类型错误（可用但报错不准确）")

    r = h.call("delete_project", {"project": "dp1", "confirm": True})
    dead = wait_dead(pid1, 4)
    runs_gone = not os.path.exists(os.path.join(h.data, "runs", "dp1.json"))
    h.record("运行中项目 confirm=true 删除", {"project": "dp1", "confirm": True},
             "deleted=alpha, was_running=true；进程被终止；runs 记录清理",
             f"{r.desc()} dead={dead} runs_gone={runs_gone}",
             r.ok and r.data.get("deleted") == "alpha" and r.data.get("was_running") is True
             and dead and runs_gone)

    r = h.call("delete_project", {"project": "no-such"})
    h.record("不存在的项目", {"project": "no-such"}, "isError: 没有匹配", r.desc(),
             not r.ok and "没有匹配" in r.text)

    r = h.call("delete_project", {})
    h.record("缺少 project", {}, "isError: 缺少参数 project", r.desc(), not r.ok and "缺少参数 project" in r.text)

    r = h.call("delete_project", {"project": "   "})
    h.record("空白 project", {"project": "   "}, "isError: 缺少参数 project", r.desc(),
             not r.ok and "缺少参数 project" in r.text)

    r = h.call("delete_project", {"project": "dpp"})
    h.record("前缀歧义", {"project": "dpp"}, "isError: 匹配到多个项目", r.desc(),
             not r.ok and "匹配到多个项目" in r.text and "dpp1" in r.text)

    # 测试进行中删除（无 java 进程，confirm 保护不生效）
    h.set_sleep(4)
    rt = h.call("run_tests", {"project": "dp3", "testArgs": "test -Dtest=DeleteDuring"})
    wait_state(h, "dp3", {"testing"}, 3)
    mvn_pid = wait_mvn_pid(h, 3)
    r = h.call("delete_project", {"project": "dp3"})
    time.sleep(0.5)
    mvn_alive = alive(mvn_pid) if mvn_pid else None
    ids = [p["id"] for p in json.load(open(os.path.join(h.data, "projects.json")))]
    h.record("测试进行中删除项目（无 confirm）", {"project": "dp3"},
             "应识别 testing 状态：要求 confirm 或先停止测试，不能遗留孤儿 mvn 进程",
             f"{r.desc()} mvn_alive={mvn_alive} projects={ids}",
             not r.ok,
             "实际仅在 java 进程存在时要求 confirm；测试中（state=testing, java=None）被直接删除，"
             "mvn 进程继续运行成为孤儿（slot 被移除后不再受管理）")
    if mvn_pid:
        h.track(mvn_pid)
    h.clear_sleep()
    r = h.call("delete_project", {"project": "dpp1", "confirm": False})
    h.record("confirm=false 删除已停止项目", {"project": "dpp1", "confirm": False},
             "deleted=dpp-one, was_running=false", r.desc(),
             r.ok and r.data.get("was_running") is False)
    h.finish()


def suite_protocol():
    h = H("protocol")
    # initialize 回显
    reply, elapsed = h.rpc("initialize", {"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}})
    res = reply.get("result", {}) if isinstance(reply, dict) else {}
    h.record("initialize 回显协议版本", "protocolVersion=2025-03-26",
             "result.protocolVersion=2025-03-26, capabilities.tools 存在, serverInfo.name=javamgr",
             json.dumps(res, ensure_ascii=False),
             res.get("protocolVersion") == "2025-03-26" and "tools" in (res.get("capabilities") or {})
             and (res.get("serverInfo") or {}).get("name") == "javamgr",
             f"serverInfo.version={res.get('serverInfo', {}).get('version')}（已同步 plugin.json 0.3.0）")

    # initialize 不带 params
    h.rpc_seq += 1
    ident = h.rpc_seq
    h.send({"jsonrpc": "2.0", "id": ident, "method": "initialize"})
    reply = h.wait_id(ident, 5)
    res = reply.get("result", {}) if isinstance(reply, dict) else {}
    h.record("initialize 缺省 params", "无 params", "回退默认协议版本 2024-11-05，不崩溃",
             json.dumps(res, ensure_ascii=False), res.get("protocolVersion") == "2024-11-05")

    # tools/list
    reply, _ = h.rpc("tools/list", {})
    tools = (reply.get("result") or {}).get("tools", []) if isinstance(reply, dict) else []
    names = sorted(t["name"] for t in tools)
    expected = sorted([
        "list_projects", "start_project", "stop_project", "restart_project", "start_all_projects",
        "stop_all_projects", "list_jdks", "create_project", "run_tests", "update_project",
        "build_project", "delete_project", "read_logs", "db_list", "db_query", "db_test",
        "db_add", "db_remove", "scan_jars",
        "wait_project", "health_check", "get_test_report", "get_audit_log",
        "jvm_info", "thread_dump", "heap_histo", "diagnose", "jfr", "list_java_processes",
        "db_version", "redis_command", "redis_eval", "es_search", "es_request",
    ])
    schemas_ok = all(
        t.get("description") and isinstance(t.get("inputSchema"), dict)
        and t["inputSchema"].get("type") == "object"
        and isinstance(t["inputSchema"].get("properties"), dict)
        and all(r in t["inputSchema"]["properties"] for r in (t["inputSchema"].get("required") or []))
        for t in tools
    )
    h.record("tools/list 工具清单与 schema", "tools/list",
             "34 个工具与预期名称完全一致，每个含 description/inputSchema(type=object)/required 均在 properties 内",
             f"count={len(tools)} names={names} schemas_ok={schemas_ok}",
             names == expected and schemas_ok)

    # ping
    reply, _ = h.rpc("ping", {})
    h.record("ping", {}, "result={}", json.dumps(reply, ensure_ascii=False),
             isinstance(reply, dict) and reply.get("result") == {})

    # 未知方法
    reply, _ = h.rpc("tools/unknown_method", {})
    h.record("未知方法", "method=tools/unknown_method", "JSON-RPC error -32601 Method not found",
             json.dumps(reply, ensure_ascii=False),
             isinstance(reply, dict) and (reply.get("error") or {}).get("code") == -32601)

    # 通知无应答
    with h.lock:
        before = len(h.messages)
    h.send({"jsonrpc": "2.0", "method": "notifications/initialized"})
    time.sleep(0.2)
    with h.lock:
        after = len(h.messages)
    h.record("notification 无应答", "notifications/initialized", "不产生带 id 的响应，服务继续可用",
             f"新增消息数={after - before}", after == before)

    # 非法 JSON 行
    h.send_raw("{this is not json}")
    time.sleep(0.2)
    reply, _ = h.rpc("ping", {})
    err_text = "\n".join(h.stderr_lines)
    h.record("非法 JSON 行容错", "写入 '{this is not json' 后 ping", "忽略坏行并继续服务（stderr 记录 bad mcp line）",
             f"ping={json.dumps(reply, ensure_ascii=False)} stderr含bad={'bad mcp line' in err_text}",
             isinstance(reply, dict) and reply.get("result") == {} and "bad mcp line" in err_text)

    # 未知工具 / 缺 name / name 非字符串
    r = h.call("no_such_tool", {})
    h.record("tools/call 未知工具", {"name": "no_such_tool"}, "isError: 未知工具：no_such_tool",
             r.desc(), not r.ok and "未知工具" in r.text)
    r = h.call("", {})
    h.record("tools/call 空工具名", {"name": ""}, "isError（未知工具），服务不崩溃", r.desc(), not r.ok)
    reply, _ = h.rpc("tools/call", {})
    h.record("tools/call 缺 params", "params 省略", "返回 JSON-RPC result.isError 或 error，不崩溃",
             json.dumps(reply, ensure_ascii=False)[:200],
             isinstance(reply, dict) and ("error" in reply or "result" in reply))

    # 缺 arguments / arguments 类型错误
    r = h.call("start_project", "OMIT")
    h.record("必需参数工具省略 arguments", "tools/call start_project 无 arguments",
             "isError: 缺少参数 project", r.desc(), not r.ok and "缺少参数 project" in r.text)
    r = h.call("start_project", [])
    h.record("arguments 为数组", "arguments=[]", "isError: 缺少参数 project",
             r.desc(), not r.ok and "缺少参数 project" in r.text)
    r = h.call("start_project", "abc")
    h.record("arguments 为字符串", "arguments='abc'", "isError: 缺少参数 project",
             r.desc(), not r.ok and "缺少参数 project" in r.text)
    r = h.call("list_projects", "OMIT")
    h.record("无参工具省略 arguments", "list_projects 无 arguments", "正常返回 projects",
             r.desc(), r.ok and isinstance(r.data, dict) and "projects" in r.data)

    # 流水线（连续发送两个请求不等待）
    with h.lock:
        start_len = len(h.messages)
    h.rpc_seq += 2
    a_id, b_id = h.rpc_seq - 1, h.rpc_seq
    h.send({"jsonrpc": "2.0", "id": a_id, "method": "tools/call", "params": {"name": "list_projects", "arguments": {}}})
    h.send({"jsonrpc": "2.0", "id": b_id, "method": "ping", "params": {}})
    ra = h.wait_id(a_id, 5)
    rb = h.wait_id(b_id, 5)
    h.record("流水线请求按 id 应答", "连续发送 list_projects 与 ping",
             "两条均按各自 id 正确响应，无串包",
             f"a_ok={bool(ra) and 'result' in ra} b={json.dumps(rb, ensure_ascii=False) if rb else None}",
             bool(ra) and "result" in ra and isinstance(rb, dict) and rb.get("result") == {})

    # 错误后继续可用
    r = h.call("list_projects", {})
    h.record("多次错误调用后服务仍存活", "list_projects", "正常响应", r.desc(), r.ok)

    # stdin 关闭干净退出
    t0 = time.time()
    h.proc.stdin.close()
    try:
        code = h.proc.wait(timeout=3)
    except Exception:
        code = None
    elapsed = time.time() - t0
    h.record("stdin 关闭后干净退出", "关闭 MCP 输入流", "进程在 2 秒内以退出码 0 退出",
             f"exit_code={code} elapsed={elapsed:.2f}s", code == 0 and elapsed < 2)
    # 不调用 finish 的进程清理前先保存记录
    os.makedirs(REC_DIR, exist_ok=True)
    with open(os.path.join(REC_DIR, "protocol.json"), "w", encoding="utf-8") as f:
        json.dump(h.records, f, ensure_ascii=False, indent=2)
    passed = sum(1 for r in h.records if r["status"] == "PASS")
    print(f"\n== protocol: {passed}/{len(h.records)} PASS, {len(h.records) - passed} FAIL ==\n")


SUITES = {
    "protocol": suite_protocol,
    "list_projects": suite_list_projects,
    "start_project": suite_start_project,
    "stop_project": suite_stop_project,
    "restart_project": suite_restart_project,
    "start_all_projects": suite_start_all_projects,
    "stop_all_projects": suite_stop_all_projects,
    "list_jdks": suite_list_jdks,
    "create_project": suite_create_project,
    "run_tests": suite_run_tests,
    "update_project": suite_update_project,
    "build_project": suite_build_project,
    "delete_project": suite_delete_project,
    "read_logs": suite_read_logs,
    "db_list": suite_db_list,
    "db_query": suite_db_query,
    "db_test": suite_db_test,
    "db_add": suite_db_add,
    "db_remove": suite_db_remove,
    "scan_jars": suite_scan_jars,
}

if __name__ == "__main__":
    if len(sys.argv) < 3:
        print("用法: python3 -I scripts/mcp_stability.py <binary> <tool|protocol> [tool ...]")
        sys.exit(2)
    BINARY = os.path.abspath(sys.argv[1])
    for name in sys.argv[2:]:
        if name not in SUITES:
            print(f"未知套件: {name}; 可用: {', '.join(SUITES)}")
            sys.exit(2)
        ensure_assets()
        SUITES[name]()
