#!/usr/bin/env python3
"""Teumi, oh-my-pi and Claude Code on the same long code changes (DeepSWE v1.1).

    python3 evals/deepswe/bench.py check       what is installed and ready; spends nothing
    python3 evals/deepswe/bench.py rehearse    one whole round with a stand-in model; spends nothing
    python3 evals/deepswe/bench.py trial       one real task with each of the three
    python3 evals/deepswe/bench.py run         twelve tasks with each (more: --tasks 24 --rounds 3)
    python3 evals/deepswe/bench.py report      the results so far, and summary.md to pass on
    python3 evals/deepswe/bench.py again claude bandit,kombu   do those runs again at the next `run`
    python3 evals/deepswe/bench.py watch omp   the real app of one agent on a task, recorded
    python3 evals/deepswe/bench.py clean       remove the images and checkouts it made

Every agent starts as it is installed and signed in on this computer. This program never reads,
sets, copies or prints a key or a token. README.md says how it works and what it can't tell you.
Needs Python 3.9 or newer, git and Docker (OrbStack is fine). No packages.
"""
import argparse
import hashlib
import itertools
import json
import os
import platform
import re
import secrets
import shutil
import signal
import socket
import struct
import subprocess
import sys
import threading
import time
import uuid

HERE = os.path.dirname(os.path.abspath(__file__))
HOME = os.path.realpath(os.path.expanduser("~"))
ROOT = os.path.realpath(os.path.expanduser(os.environ.get("TEUMI_BENCH_DIR", "~/teumi-bench")))
SUITE = os.path.join(ROOT, "deep-swe")
SUITE_URL = "https://github.com/datacurve-ai/deep-swe"
SUITE_COMMIT = "0b9fabbb63b9104d678fe965e1632f2dd9eaa2ea"
AGENTS = ("teumi", "omp", "claude")
SHOWN = {"teumi": "Teumi", "omp": "oh-my-pi", "claude": "Claude Code"}
# The oldest version the kit was tried with. An older one gets a warning; an older Teumi stops the run.
OLDEST = {"teumi": "0.1.20", "omp": "19.8.2", "claude": "2.1.358"}
MAC = platform.system() == "Darwin"
GB = 1024 ** 3
# USD per million tokens (input, cache write, cache read, output): list prices, read Dec 25, 2026.
PRICES = {"opus": (4.0, 5.0, 0.20, 20.0), "sonnet": (2.0, 2.5, 0.10, 10.0), "haiku-5-5": (0.10, 0.125, 0.01, 0.50),
          "haiku": (1.0, 1.25, 0.10, 5.0), "fable": (8.0, 10.0, 0.20, 40.0)}
# Words of an agent's own error, looked at only when it ended without finishing.
LIMIT = re.compile(r"usage limit|limit reached|hit your .{0,20}limit|rate.?limit|too many requests|\b429\b|out of (?:extra )?usage|quota", re.I)
STUCK = re.compile(r"usage limit|limit reached|hit your .{0,20}limit|out of (?:extra )?usage", re.I)  # LIMIT without what passes in a minute
SIGNIN = re.compile(r"not signed in|not logged in|please run /login|log ?in again|unauthori[sz]ed|authentication|invalid (?:x-)?api.?key|no api key|\b401\b|\b403\b|oauth", re.I)
SHIMS = {"go": ["go", "gofmt", "golangci-lint"], "rust": ["cargo", "rustc", "rustfmt"],
         "python": ["python", "python3", "pytest", "pip", "pip3", "tox", "mypy", "ruff"],
         "typescript": ["node", "npm", "npx", "pnpm", "yarn", "corepack", "tsc"]}
PASS_ENV = re.compile(r"^(GO|CGO|NODE_|RUST|CARGO_(?!HOME)|PYTHON|PYTEST|CI$|TZ$|DEBUG$|NO_COLOR$|FORCE_COLOR$|VITEST|JEST|INLINE_)")
SECRET = re.compile(r"key|token|secret|passw|auth", re.I)

PROMPT = """The project is in the current folder. Its toolchain is not installed on this computer: it runs in the project's own Linux container, where this folder is /app. These commands already run there, from any folder of the project: {shims}. For anything else that needs the project's environment, put `{box}` in front, for example `{box} make test`. If one of the commands above is missing or is the wrong version, use it through `{box}` too. The container has no network. Put scratch files in $TMPDIR, not in the project.{own}

{task}"""


def say(text=""):
    print(text, flush=True)


def stop(text):
    say("\n" + text)
    sys.exit(1)


def out(cmd, timeout=60, **kw):
    """(exit code, stdout and stderr) of a short command; never raises."""
    try:
        p = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL, timeout=timeout, **kw)
        return p.returncode, p.stdout.decode("utf8", "replace")
    except FileNotFoundError:
        return 127, "not found"
    except subprocess.TimeoutExpired:
        return 124, "no answer in %d s" % timeout


def must(cmd, what, timeout=900, **kw):
    rc, text = out(cmd, timeout, **kw)
    if rc:
        raise RuntimeError("%s failed: %s" % (what, text.strip()[-600:]))
    return text


def read_json(path, default=None):
    try:
        with open(path) as fh:
            return json.load(fh)
    except (OSError, ValueError):
        return default


def write(path, text, mode="w"):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, mode) as fh:
        fh.write(text)


def load_tasks():
    return read_json(os.path.join(HERE, "tasks.json"))["tasks"]


def ver(text):
    m = re.search(r"(\d+)\.(\d+)\.(\d+)", text or "")
    return tuple(int(x) for x in m.groups()) if m else None


# ---- the three agents ---------------------------------------------------------------------------
def launcher(path):
    """How to start an agent when its own interpreter is one we put a stand-in for on PATH."""
    real = os.path.realpath(path)
    with open(real, "rb") as fh:
        first = fh.readline(200)
    m = re.match(rb"#!\s*\S*/env\s+(?:-S\s+)?(\S+)", first)
    if m:
        runtime = shutil.which(m.group(1).decode())
        if runtime:
            return [runtime, real]
    return [path]


def find_agent(name, opts):
    path = getattr(opts, name + "_bin", None) or shutil.which(name)
    return os.path.abspath(path) if path else None


def which_build(path):
    """What tells two builds of one version apart: the start of the program's checksum, and the commit of this kit."""
    with open(os.path.realpath(path), "rb") as fh:
        program = hashlib.sha256(fh.read()).hexdigest()[:8]
    rc, commit = out(["git", "-C", HERE, "rev-parse", "--short=8", "HEAD"])
    return {"build": program, "kit": commit.strip() if rc == 0 else "unknown"}


STARTS = re.compile(r"^(.+?) +(?:starts with Teumi +(?:config\.toml|brought in with /sync)|trusted +\.(?:cursor/)?mcp\.json)$", re.M)
PROBE = "teumi-bench-probe"


def teumi_alone(path, run, app=False, **where):
    """(the words that start Teumi without the user's MCP servers, the names of those servers).

    From the version after 0.1.20 that is --no-mcp. Before it, a config file of ours for this one run goes over the
    user's own: it gives every server a program and an address, and Teumi starts none that has both. The user's config
    and sign-ins stay as they are. Teumi's own list says which servers there are, and it starts none to say so. Only the
    names are taken from that list. Raises when it can't be sure."""
    def servers(*words):
        rc, text = out([path, *words, "mcp", "list"], 60, **where)
        if rc:
            raise RuntimeError("Teumi didn't say which MCP servers it starts, so nothing was started (`teumi mcp list` ended with %d)." % rc)
        return [n.strip() for n in STARTS.findall(text)]

    names = servers()
    if not names:
        return [], []
    listed = ", ".join(names)
    if "--no-mcp" in out([path, "--help"], 60, **where)[1]:
        if servers("--no-mcp"):
            raise RuntimeError("Teumi would start MCP servers of yours in spite of --no-mcp: %s." % listed)
        return ["--no-mcp"], names
    if app:
        raise RuntimeError("Teumi's app would start your MCP servers (%s) and act without asking. `watch teumi` needs a Teumi newer than 0.1.20, which can leave them out." % listed)
    config, block = os.path.join(run, "no-mcp.toml"), '[mcp.servers.%s]\ncommand = "none"\nurl = "http://127.0.0.1:9/none"\n'
    for _ in range(20):  # a server that another agent has under a second name shows up once the first is out
        text = "[mcp]\nreuse_sign_ins = false\n" + "".join(block % json.dumps(n, ensure_ascii=False) for n in names)
        write(config + ".probe.toml", text + block % PROBE)
        now = servers("--config", config + ".probe.toml")
        if PROBE not in now:  # the file was not taken, so nothing in it holds
            break
        new = [n for n in now if n not in names and n != PROBE]
        if not new:
            write(config, text)
            return ["--config", config], names
        names += new
    raise RuntimeError("Teumi would start your MCP servers (%s) and act without asking, and this program can't keep them out. "
                       "Take them out of Teumi's config for the test, or leave Teumi out with --agents omp,claude." % ", ".join(names))


def agent_command(name, path, prompt, run, opts, alone=()):
    """The headless command of one agent: same model, same effort, every action allowed, no turn cap."""
    base = launcher(path)
    if name == "claude":
        return base + ["-p", prompt, "--model", opts.model, "--effort", opts.effort, "--output-format", "stream-json", "--verbose",
                       "--dangerously-skip-permissions", "--strict-mcp-config"]
    if name == "omp":
        return base + ["-p", "--mode", "json", "--model", "anthropic/" + opts.model, "--thinking", opts.effort, "--auto-approve",
                       "--only-mcp=none", "--session-dir", os.path.join(run, "sessions"), prompt]
    return base + [*alone, "--provider", "anthropic", "--model", opts.model, "--effort", opts.effort, "--yolo", "--max-turns", "1000",
                   "--max-total-tokens", "1000000000", "--sessions-dir", os.path.join(run, "sessions", "teumi"), "--", prompt]


def price(model, u):
    row = next((p for k, p in PRICES.items() if k in (model or "")), PRICES["opus"])
    return sum(n * p for n, p in zip((u["input"], u["cache_write"], u["cache_read"], u["output"]), row)) / 1e6


def add(total, model, u):
    for k in ("input", "cache_write", "cache_read", "output"):
        total[k] += int(u.get(k) or 0)
    total["usd"] += price(model, {k: int(u.get(k) or 0) for k in ("input", "cache_write", "cache_read", "output")})


def lines(path):
    try:
        with open(path, errors="replace") as fh:
            for line in fh:
                if line.startswith("{"):
                    try:
                        yield json.loads(line)
                    except ValueError:
                        pass
    except OSError:
        return


def read_claude(run):
    m, ids, last = blank(), set(), None
    for e in lines(os.path.join(run, "output.txt")):
        if e.get("type") == "assistant":
            msg = e.get("message") or {}
            ids.add(msg.get("id"))
            m["tools"] += sum(1 for b in msg.get("content") or [] if b.get("type") == "tool_use")
        elif e.get("type") == "user":
            content = (e.get("message") or {}).get("content")
            m["failed"] += sum(1 for b in content if isinstance(b, dict) and b.get("type") == "tool_result" and b.get("is_error")) if isinstance(content, list) else 0
        elif e.get("type") == "system" and e.get("subtype") == "api_retry":
            m["retries"] += 1
        elif e.get("type") == "system" and e.get("subtype") == "compact_boundary":
            m["compactions"] += 1
        elif e.get("type") == "result":
            last = e
    m["turns"] = len(ids)
    if last:
        for model, u in (last.get("modelUsage") or {}).items():
            add(m, model, {"input": u.get("inputTokens"), "cache_write": u.get("cacheCreationInputTokens"), "cache_read": u.get("cacheReadInputTokens"), "output": u.get("outputTokens")})
        m["answer"] = str(last.get("result") or "")
        m["error"] = m["answer"] if last.get("is_error") else ""
        m["finished"] = not last.get("is_error")
    return m


def read_omp(run):
    m, end = blank(), None
    for e in lines(os.path.join(run, "output.txt")):
        t = e.get("type")
        if t == "auto_retry_start":
            m["retries"] += 1
        elif t == "auto_compaction_end":
            m["compactions"] += 1
        elif t == "turn_end":
            end = e.get("message") or {}
    for folder, _, files in os.walk(os.path.join(run, "sessions")):  # helpers write files of their own
        for f in files:
            for e in lines(os.path.join(folder, f)) if f.endswith(".jsonl") else ():
                msg = e.get("message") or {}
                m["failed"] += msg.get("role") == "toolResult" and bool(msg.get("isError"))
                if msg.get("role") != "assistant":
                    continue
                u = msg.get("usage") or {}
                add(m, msg.get("model"), {"input": u.get("input"), "cache_write": u.get("cacheWrite"), "cache_read": u.get("cacheRead"), "output": u.get("output")})
                m["turns"] += 1
                m["tools"] += sum(1 for b in msg.get("content") or [] if isinstance(b, dict) and b.get("type") == "toolCall")
    if end:
        m["answer"] = "".join(b.get("text", "") for b in end.get("content") or [] if isinstance(b, dict) and b.get("type") == "text")
        m["error"] = str(end.get("errorMessage") or "")
        m["finished"] = end.get("stopReason") == "stop"
    return m


def read_teumi(run):
    """Its log counts cached tokens but not cache writes, so its cost reads a little low."""
    m = blank()
    folder = os.path.join(run, "sessions", "teumi")
    for f in sorted(os.listdir(folder)) if os.path.isdir(folder) else ():
        if not f.endswith(".jsonl"):
            continue
        rows = list(lines(os.path.join(folder, f)))
        main = any(e.get("type") == "task" and str(e.get("text", "")).startswith(PROMPT[:40]) for e in rows[:3])
        for e in rows:
            t = e.get("type")
            if t == "usage" and "subagent" not in str(e.get("model")) and not str(e.get("model")).startswith("review ("):  # each helper and reviewer has a file of its own
                u = e.get("usage") or {}
                hit = int(u.get("cached_input_tokens") or 0)
                add(m, e.get("model"), {"input": int(u.get("input_tokens") or 0) - hit, "cache_read": hit, "output": u.get("output_tokens")})
                m["turns"] += int(u.get("output_tokens") or 0) > 1  # one token: it only kept the cache alive
            elif t == "message":
                msg = e.get("message") or {}
                m["tools"] += len(msg.get("tool_calls") or [])
                if main and msg.get("role") == "assistant" and msg.get("content"):
                    m["answer"] = str(msg["content"])
            elif t == "tool_result":
                m["failed"] += bool((e.get("outcome") or {}).get("is_error"))
            elif t and "compact" in t:
                m["compactions"] += 1
            if main and t == "turn_trace" and e.get("failure_label"):
                m["finished"] = e["failure_label"] == "end_turn"
                m["error"] = "" if m["finished"] else str(e["failure_label"])
    # What Teumi printed: the last message in its log may only answer one of its closing checks.
    printed = re.split(r"\n+usage per model", tail(os.path.join(run, "output.txt"), 200000))[0].strip()
    m["answer"] = printed or m["answer"]
    err = tail(os.path.join(run, "errors.txt"), 20000)
    m["retries"] = len(re.findall(r"replaying attempt=|retrying \(", err))
    if not m["finished"]:
        m["error"] = (m["error"] + " " + err[-400:]).strip()
    return m


READERS = {"claude": read_claude, "omp": read_omp, "teumi": read_teumi}


def blank():
    return {"turns": 0, "tools": 0, "failed": 0, "retries": 0, "compactions": 0, "input": 0, "cache_write": 0, "cache_read": 0, "output": 0, "usd": 0.0, "answer": "", "error": "", "finished": False}


def tail(path, n):
    try:
        with open(path, errors="replace") as fh:
            return fh.read()[-n:]
    except OSError:
        return ""


# ---- commands for the project's container ----------------------------------------------------------
BOX = '''#!%s
# Runs one command in the project's container. Written by bench.py; the agent sees only this file.
import json, os, select, socket, stat, struct, sys
name = os.path.basename(sys.argv[0])
argv = sys.argv[1:] if name == "box" else [name] + sys.argv[1:]
if not argv: sys.exit("usage: box COMMAND [ARGUMENTS]")
def yours(path):
    p = os.path.realpath(path)
    return (p + "/").startswith(%r) and not (p + "/").startswith(%r)
script = next((a for a in argv[1:] if not a.startswith("-")), "")
if name != "box" and (any(k in os.environ for k in %r) or yours(os.getcwd()) or (os.path.isabs(script) and os.path.exists(script) and yours(script))):
    # A hook or a script of the user, not a command for the project: it gets this computer's own program.
    here = os.path.realpath(os.path.dirname(os.path.abspath(sys.argv[0])))
    os.environ["PATH"] = os.pathsep.join(d for d in os.environ.get("PATH", "").split(os.pathsep) if os.path.realpath(d or ".") != here)
    try: os.execvp(name, argv)
    except OSError: sys.exit("%%s is not installed on this computer" %% name)
data = b""
try:
    mode = os.fstat(0).st_mode
    if stat.S_ISREG(mode) or ((stat.S_ISFIFO(mode) or stat.S_ISSOCK(mode)) and select.select([0], [], [], 0.3)[0]): data = sys.stdin.buffer.read()
except (OSError, AttributeError): pass
s = socket.create_connection(("127.0.0.1", %d))
head = json.dumps({"token": %r, "argv": argv, "cwd": os.getcwd(), "env": dict(os.environ), "stdin": len(data)}).encode()
s.sendall(struct.pack(">I", len(head)) + head + data)
f = s.makefile("rb")
while True:
    h = f.read(5)
    if len(h) < 5: sys.exit("box: the test program has stopped")
    kind, n = struct.unpack(">BI", h)
    if kind == 3: sys.exit(n)
    out = sys.stdout if kind == 1 else sys.stderr
    try: out.buffer.write(f.read(n)); out.flush()
    except BrokenPipeError: os._exit(141)
'''
# What an agent sets for a hook and not for the commands of its model: Claude Code, its plugins, Teumi.
HOOK_ENV = ("CLAUDE_PROJECT_DIR", "CLAUDE_PLUGIN_ROOT", "TEUMI_TOOL_NAME", "TEUMI_EVENT")


def box_script(run, port, token, python=None, home=HOME):
    return BOX % (os.path.realpath(python or sys.executable), os.path.realpath(home) + "/", os.path.realpath(run) + "/", HOOK_ENV, port, token)


class Box:
    """Takes commands from `box` on a local port and runs them in one container, so no agent gets Docker itself."""

    def __init__(self, container, checkout, log):
        self.container, self.checkout, self.log = container, os.path.realpath(checkout), log
        self.token, self.count, self.lock = secrets.token_hex(16), 0, threading.Lock()
        self.sock = socket.socket()
        self.sock.bind(("127.0.0.1", 0))
        self.sock.listen(64)
        self.port = self.sock.getsockname()[1]
        threading.Thread(target=self.accept, daemon=True).start()

    def accept(self):
        while True:
            try:
                conn, _ = self.sock.accept()
            except OSError:
                return
            threading.Thread(target=self.serve, args=(conn,), daemon=True).start()

    def close(self):
        self.sock.close()

    def serve(self, conn):
        with conn:
            f = conn.makefile("rb")
            try:
                req = json.loads(f.read(struct.unpack(">I", f.read(4))[0]))
                if not secrets.compare_digest(str(req["token"]), self.token):
                    return
                data = f.read(req["stdin"])
            except (struct.error, ValueError, KeyError, OSError):
                return
            with self.lock:
                self.count += 1
                n = self.count
                write(self.log, json.dumps({"n": n, "argv": req["argv"], "cwd": req["cwd"]}) + "\n", "a")
            rel = os.path.relpath(os.path.realpath(req["cwd"]), self.checkout)
            cwd = "/app" if rel.startswith("..") else os.path.normpath(os.path.join("/app", rel))
            argv = req["argv"]
            if len(argv) == 1 and re.search(r"[\s;&|<>$]", argv[0]):
                argv = ["sh", "-c", argv[0]]
            env = [x for k, v in req["env"].items() if PASS_ENV.match(k) and not SECRET.search(k) for x in ("-e", "%s=%s" % (k, v))]
            mark = "/tmp/.box-%d" % n
            cmd = ["docker", "exec", "-i", "-w", cwd, *env, self.container, "setsid", "-w", "sh", "-c", 'echo $$ > %s; exec "$@"' % mark, "sh", *argv]
            p = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True)
            send = threading.Lock()

            def pump(src, kind):
                while True:
                    b = src.read1(65536)
                    if not b:
                        return
                    with send:
                        try:
                            conn.sendall(struct.pack(">BI", kind, len(b)) + b)
                        except OSError:
                            return

            def feed():
                try:
                    p.stdin.write(data)
                    p.stdin.close()
                except OSError:
                    pass

            def watch():  # the agent gave up on the command (its own time limit): end it in the container too
                try:
                    gone = not f.read(1)
                except OSError:
                    gone = True
                if gone and p.poll() is None:
                    out(["docker", "exec", self.container, "sh", "-c", "kill -s TERM -- -$(cat %s); sleep 2; kill -s KILL -- -$(cat %s)" % (mark, mark)], 20)

            jobs = [threading.Thread(target=t, args=a, daemon=True) for t, a in ((pump, (p.stdout, 1)), (pump, (p.stderr, 2)), (feed, ()))]
            for j in jobs:
                j.start()
            threading.Thread(target=watch, daemon=True).start()
            for j in jobs[:2]:
                j.join()
            rc = p.wait() & 0xFF
            try:
                conn.sendall(struct.pack(">BI", 3, rc))
            except OSError:
                pass


# ---- the fence -------------------------------------------------------------------------------------
def state_paths(home):
    """Where the agents keep their own settings, sessions and sign-ins: they must stay writable."""
    names = [".claude", ".omp", ".pi", ".teumi", ".modron", ".config/teumi", ".config/modron", ".config/omp", ".cache", ".local/share", ".local/state", ".bun", ".npm"]
    if MAC:
        names += ["Library/Caches", "Library/Keychains", "Library/Logs", "Library/Application Support/teumi", "Library/Application Support/modron", "Library/Application Support/omp"]
    moved = [os.environ[k] for k in ("CLAUDE_CONFIG_DIR", "PI_CODING_AGENT_DIR", "TEUMI_HOME") if home == HOME and os.environ.get(k)]
    return [os.path.join(home, n) for n in names] + [os.path.abspath(p) for p in moved]


def hidden_paths():
    """What no agent may read: the reference answers, the hidden tests and the user's other keys."""
    names = [".ssh", ".aws", ".gnupg", ".kube", ".docker", ".config/gh", ".netrc"]
    return [SUITE, os.path.join(ROOT, "grading")] + [p for p in (os.path.join(HOME, n) for n in names) if os.path.exists(p)]


def docker_sockets():
    found = [os.path.join(HOME, p) for p in (".orbstack/run/docker.sock", ".docker/run/docker.sock", ".colima/default/docker.sock")] + ["/var/run/docker.sock"]
    rc, text = out(["docker", "context", "inspect", "--format", "{{.Endpoints.docker.Host}}"], 20)
    if rc == 0 and text.startswith("unix://"):
        found.append(text.strip()[7:])
    return sorted({q for p in found for q in (p, os.path.realpath(p)) if os.path.exists(p)})


BLOCK_DOCKER = True  # test_fence turns this off where the system refuses the rule


def fence(run, home, writable):
    """The words that go in front of an agent's command so it can write only to this run and its own state."""
    if MAC:
        def q(p):
            return '"%s"' % p.replace("\\", "\\\\").replace('"', '\\"')
        tmp = os.path.realpath(os.environ.get("TMPDIR", "/tmp"))
        rules = ["(version 1)", "(allow default)", "(deny file-write*)"]
        for p in sorted({os.path.realpath(x) for x in [run, tmp, "/tmp", "/var/tmp", "/dev"] + writable}):
            rules.append("(allow file-write* (subpath %s))" % q(p))
        rules.append('(allow file-write* (regex #"^%s/\\.claude\\.json"))' % re.escape(home).replace('"', '\\"'))
        for p in hidden_paths():
            rules.append("(deny file-read* file-write* (subpath %s))" % q(os.path.realpath(p)))
        for p in docker_sockets() if BLOCK_DOCKER else ():
            rules.append("(deny network* (subpath %s))" % q(p))
        path = os.path.join(run, "fence.sb")
        write(path, "\n".join(rules) + "\n")
        return ["/usr/bin/sandbox-exec", "-f", path]
    if not shutil.which("bwrap"):
        return []
    cmd = ["bwrap", "--ro-bind", "/", "/", "--dev-bind", "/dev", "/dev", "--proc", "/proc"]
    for p in [run, "/tmp"] + writable:
        if os.path.isdir(p):
            cmd += ["--bind", p, p]
    for p in sorted({os.path.realpath(x) for x in hidden_paths() + docker_sockets() if os.path.exists(x)}):
        cmd += ["--tmpfs", p] if os.path.isdir(p) else ["--ro-bind", "/dev/null", p]
    return cmd


def test_fence():
    """Whether the fence really holds on this computer: [(what, held)]. Spends nothing."""
    global BLOCK_DOCKER
    run = os.path.join(ROOT, "work", "fence-test")
    os.makedirs(run, exist_ok=True)
    os.makedirs(SUITE, exist_ok=True)
    outside, secret = os.path.join(ROOT, "outside.txt"), os.path.join(SUITE, ".fence-test")
    write(secret, "x")
    wall = fence(run, HOME, state_paths(HOME))
    if not wall:
        return [("a fence program (bwrap) is installed", False)] * 4
    ok = lambda *cmd: out(wall + list(cmd), 30)[0] == 0
    inside = ok("/usr/bin/touch", os.path.join(run, "in.txt"))
    if not inside and MAC:
        BLOCK_DOCKER = False
        wall = fence(run, HOME, state_paths(HOME))
        inside = ok("/usr/bin/touch", os.path.join(run, "in.txt"))
    rows = [("an agent can write in its own checkout", inside),
            ("it can't write to the rest of this computer", not ok("/usr/bin/touch", outside) and not os.path.exists(outside)),
            ("it can't read the reference answers", not ok("/bin/cat", secret)),
            ("it can't use Docker", inside and not ok(shutil.which("docker") or "docker", "ps"))]
    shutil.rmtree(run)
    os.remove(secret)
    return rows


# ---- tasks and images --------------------------------------------------------------------------------
def get_suite():
    if not os.path.isdir(os.path.join(SUITE, ".git")):
        say("Getting the tasks (10 MB) ...")
        os.makedirs(SUITE, exist_ok=True)
        must(["git", "init", "-q", SUITE], "git init")
        must(["git", "-C", SUITE, "remote", "add", "origin", SUITE_URL], "git remote")
    if out(["git", "-C", SUITE, "rev-parse", "HEAD"])[1].strip() != SUITE_COMMIT:
        must(["git", "-C", SUITE, "fetch", "-q", "--depth", "1", "origin", SUITE_COMMIT], "Getting the tasks")
        must(["git", "-C", SUITE, "checkout", "-q", "--force", "FETCH_HEAD"], "Unpacking the tasks")


def free_space():
    os.makedirs(ROOT, exist_ok=True)
    return shutil.disk_usage(ROOT).free


def have_image(image):
    return out(["docker", "image", "inspect", image], 60)[0] == 0


# What a download says when waiting can help. Anything else, such as an image that isn't there, fails at once.
PASSING = re.compile(r"toomanyrequests|too many requests|rate exceeded|time-?out|deadline exceeded|connection (?:reset|refused|closed)|broken pipe|\bEOF\b|no such host"
                     r"|temporary failure|network is (?:unreachable|down)|no route to host|internal server error|bad gateway|service unavailable", re.I)
NO_DOCKER = re.compile(r"docker daemon running|error during connect", re.I)  # can hold "connection refused", but it is Docker that is gone
WAITS = (30, 60, 120, 240, 480, 900)  # seconds before each new try, about half an hour in all


def pause(seconds):
    """Wait, and say each minute how long is left."""
    awake = subprocess.Popen(["/usr/bin/caffeinate", "-i", "-w", str(os.getpid())]) if MAC else None
    try:
        while seconds > 0:
            part = min(seconds, 60)
            time.sleep(part)
            seconds -= part
            if seconds:
                say("    still waiting, %d min left" % (seconds // 60))
    finally:
        if awake:
            awake.terminate()


def pull(image):
    """Download an image. When the server is busy or the connection drops, try again after a longer and longer wait."""
    for n, wait in enumerate(WAITS + (None,), 1):
        rc, text = out(["docker", "pull", "-q", "--platform", "linux/amd64", image], 3600)
        if not rc:
            return
        text = text.strip()[-600:]
        if NO_DOCKER.search(text) or not PASSING.search(text):
            raise RuntimeError("Getting the image failed: " + text)
        if wait is None:
            raise RuntimeError("Getting the image failed %d times in a row, with longer and longer waits between: %s" % (n, text))
        say("  the download failed: %s" % text.splitlines()[-1][-200:])
        say("  this often passes, so it waits %s and tries again (try %d of %d)" % ("%d s" % wait if wait < 60 else "%d min" % (wait // 60), n + 1, len(WAITS) + 1))
        pause(wait)


def get_image(task):
    if have_image(task["image"]):
        return
    if free_space() < 12 * GB:
        raise RuntimeError("less than 12 GB of disk is free, so the next image doesn't fit. Free some space, or run `bench.py clean`.")
    say("  getting the project's image (about 1 GB, once) ...")
    pull(task["image"])
    write(os.path.join(ROOT, "images.txt"), task["image"] + "\n", "a")


def drop_image(image):
    path = os.path.join(ROOT, "images.txt")
    ours = tail(path, 10 ** 6).split()
    if image in ours:  # only images this program fetched
        out(["docker", "rmi", image], 120)
        write(path, "".join(i + "\n" for i in ours if i != image))


def docker_run(task, args, command, timeout, **kw):
    return out(["docker", "run", "--platform", "linux/amd64", "--network", "none", "--memory", "8g", *args, task["image"], *command], timeout, **kw)


class WrongDisk(Exception):
    """The checkout differs from the image, for example where two names differ only in upper and lower case."""


OWN = ("node_modules", "target")  # installed packages, and what cargo builds


def own_disk(task, label, checkout, also=()):
    """(docker's words that keep a project's packages and Rust builds on the container's own disk, the folders' names).

    On a Mac the project folder reaches the container over a slow file share, and a build reads thousands of small files
    in these. Docker fills each volume with what the image has there. The computer keeps the copy it got with the
    checkout, so an agent can still read the packages. Only folders that git ignores: no agent's change is ever in them."""
    names = [d for d in OWN if (os.path.isdir(os.path.join(checkout, d)) or (d == "target" and task["lang"] == "rust"))
             and out(["git", "-C", checkout, "check-ignore", "-q", d + "/"])[0] == 0]
    return [w for d in names for at in ("/app", *also) for w in ("-v", "%s-%s:%s/%s" % (label, d, at, d))], names


def remove(label):
    """A container and its volumes."""
    out(["docker", "rm", "-f", label], 60)
    volumes = out(["docker", "volume", "ls", "-q", "--filter", "name=" + label])
    if volumes[0] == 0 and volumes[1].split():
        out(["docker", "volume", "rm", *volumes[1].split()], 300)


def told(own):
    return " The container keeps its own copy of %s: a change made there does not show here, nor the other way round." % " and ".join("`%s`" % d for d in own) if own else ""


def make_checkout(task, dest):
    """The project as the image holds it, installed packages included, in a folder of its own."""
    cid = must(["docker", "create", "--platform", "linux/amd64", task["image"]], "docker create").strip().splitlines()[-1]
    try:
        os.makedirs(dest)
        must(["docker", "cp", cid + ":/app/.", dest], "Copying the project out", 1800)
    finally:
        out(["docker", "rm", "-f", cid])
    there = docker_run(task, ["--rm", "-w", "/app"], ["git", "-c", "safe.directory=*", "status", "--porcelain", "-uno"], 300)[1]
    if out(["git", "-C", dest, "status", "--porcelain", "-uno"], 300)[1].split() != there.split():
        raise WrongDisk()
    for k, v in (("user.name", "bench"), ("user.email", "bench@localhost"), ("commit.gpgsign", "false"), ("core.excludesFile", "/dev/null"), ("core.hooksPath", "/dev/null")):
        must(["git", "-C", dest, "config", k, v], "git config")


def grade(task, patch, dest):
    """Score a change the way the benchmark does: its own hidden tests in a fresh container without network."""
    tests, logs = os.path.join(ROOT, "grading", uuid.uuid4().hex), os.path.join(dest, "grade")
    shutil.copytree(os.path.join(SUITE, "tasks", task["id"], "tests"), tests)
    os.makedirs(os.path.join(logs, "artifacts"), exist_ok=True)
    with open(os.path.join(logs, "artifacts", "model.patch"), "wb") as fh:
        fh.write(patch)
    label = "teumi-bench-" + uuid.uuid4().hex[:10]
    try:
        rc, text = docker_run(task, ["--rm", "--name", label, "-v", tests + ":/tests", "-v", logs + ":/logs"], ["bash", "/tests/test.sh"], 5400)
    except KeyboardInterrupt:
        out(["docker", "rm", "-f", label], 60)
        raise
    finally:
        shutil.rmtree(tests, ignore_errors=True)
    write(os.path.join(logs, "tests.txt"), text)
    r = read_json(os.path.join(logs, "verifier", "reward.json"))
    if r is None:
        return {"graded": False, "why": "the hidden tests did not run (exit %s)" % rc}
    return {"graded": True, "solved": r.get("reward") == 1, "new": [r.get("f2p_passed"), r.get("f2p_total")], "old": [r.get("p2p_passed"), r.get("p2p_total")],
            "doubled_tests": bool(re.search(r"redeclared|already declared|duplicate (?:definition|test)|undefined: ", tail(os.path.join(logs, "verifier", "run.log"), 10 ** 6))) and r.get("reward") != 1}


def prove(task):
    """Once per task: the reference answer passes and an empty change fails, here, on this computer."""
    path = os.path.join(ROOT, "proved.json")
    done = read_json(path, {})
    key = task["id"] + "@" + SUITE_COMMIT[:8]
    if key not in done:
        say("  checking that the hidden tests work here (free) ...")
        with open(os.path.join(SUITE, "tasks", task["id"], "solution", "solution.patch"), "rb") as fh:
            answer = fh.read()
        spot = os.path.join(ROOT, "work", "prove-" + task["id"])
        shutil.rmtree(spot, ignore_errors=True)
        a, b = grade(task, answer, os.path.join(spot, "answer")), grade(task, b"", os.path.join(spot, "empty"))
        done[key] = bool(a.get("solved")) and b.get("graded", False) and not b.get("solved")
        write(path, json.dumps(done, indent=1))
        if done[key]:
            shutil.rmtree(spot, ignore_errors=True)
    return done[key]


# ---- one run ---------------------------------------------------------------------------------------
def end_group(p):
    for sig, wait in ((signal.SIGTERM, 8), (signal.SIGKILL, 5)):
        try:
            os.killpg(p.pid, sig)
        except (ProcessLookupError, PermissionError):
            return
        try:
            p.wait(wait)
            return
        except subprocess.TimeoutExpired:
            pass


def progress(name, run):
    size = 0
    for f in ("output.txt", "errors.txt"):
        try:
            size += os.path.getsize(os.path.join(run, f))
        except OSError:
            pass
    return size


# Folders an agent or its plugins keep notes in. New files there are not part of the change.
STATE = re.compile(rb"[ /\"](?:\.omc|\.claude|\.omp|\.pi|\.teumi|\.modron)/")


def without_state(patch):
    parts = re.split(rb"(?m)^(?=diff --git )", patch)
    return b"".join(x for x in parts if not (STATE.search(x.split(b"\n", 1)[0]) and re.match(rb"[^\n]*\nnew file mode ", x)))


def patch_size(patch):
    return {"files": len(re.findall(rb"^diff --git ", patch, re.M)), "added": len(re.findall(rb"^\+(?!\+\+)", patch, re.M)), "removed": len(re.findall(rb"^-(?!--)", patch, re.M))}


def one_run(task, name, path, version, run, opts, extra_env=None, home=HOME, extra_task=""):
    """Run one agent on one task in a throwaway checkout, then grade what it left behind."""
    shutil.rmtree(run, ignore_errors=True)
    checkout, tmp, shims = os.path.join(run, task["name"]), os.path.join(run, "tmp"), os.path.join(run, "bin")
    for d in (tmp, shims, os.path.join(run, "sessions")):
        os.makedirs(d)
    make_checkout(task, checkout)
    label = "teumi-bench-" + uuid.uuid4().hex[:10]
    words, own = own_disk(task, label, checkout, [checkout])
    rc, text = docker_run(task, ["-d", "--name", label, "-v", checkout + ":/app", "-v", checkout + ":" + checkout, *words, "-v", tmp + ":" + tmp, "-e", "TMPDIR=" + tmp, "-w", "/app"], ["sleep", "infinity"], 1200)
    if rc:
        remove(label)
        raise RuntimeError("the project's container didn't start: " + text[-400:])
    box = p = None
    try:
        out(["docker", "exec", label, "git", "config", "--global", "--add", "safe.directory", "*"])
        box = Box(label, checkout, os.path.join(run, "box.jsonl"))
        script = os.path.join(shims, "box")
        write(script, box_script(run, box.port, box.token, home=home))
        os.chmod(script, 0o755)
        kinds = SHIMS.get(task["lang"], SHIMS["typescript"])
        for k in kinds:
            os.symlink("box", os.path.join(shims, k))
        prompt = PROMPT.format(own=told(own), shims=", ".join(kinds), box=script, task=open(os.path.join(SUITE, "tasks", task["id"], "instruction.md")).read().strip() + extra_task)
        write(os.path.join(run, "prompt.txt"), prompt)
        write(os.path.join(run, "env.sh"), 'export PATH="%s:$PATH"\n' % shims)
        env = dict(os.environ, **(extra_env or {}))
        env.update(PATH=shims + os.pathsep + env.get("PATH", ""), TMPDIR=tmp, CLAUDE_ENV_FILE=os.path.join(run, "env.sh"), PWD=checkout)
        for k in HOOK_ENV:
            env.pop(k, None)  # left over when the kit itself was started by an agent
        wall_ = [] if opts.no_fence else fence(run, home, state_paths(home))
        alone = teumi_alone(path, run, cwd=checkout, env=env)[0] if name == "teumi" else []
        cmd = wall_ + agent_command(name, path, prompt, run, opts, alone)
        before, clock = time.time(), time.monotonic()
        with open(os.path.join(run, "output.txt"), "wb") as o, open(os.path.join(run, "errors.txt"), "wb") as e:
            p = subprocess.Popen(cmd, cwd=checkout, env=env, stdin=subprocess.DEVNULL, stdout=o, stderr=e, start_new_session=True)
            awake = subprocess.Popen(["/usr/bin/caffeinate", "-i", "-m", "-w", str(p.pid)]) if MAC else None
            shown, timeout = 0, False
            while p.poll() is None:
                time.sleep(1)
                spent = time.monotonic() - clock
                if spent > opts.minutes * 60:
                    timeout = True
                    end_group(p)
                if spent - shown >= opts.every:
                    shown = spent
                    say("    %s: %d min, %d commands in the container, %d KB of output" % (SHOWN[name], spent // 60, box.count, progress(name, run) // 1024))
            if awake:
                awake.poll() is None and awake.terminate()
        seconds, asleep = time.monotonic() - clock, (time.time() - before) - (time.monotonic() - clock)
        code, commands = p.returncode, box.count
        end_group(p)  # anything it left running
    finally:
        if p and p.poll() is None:
            end_group(p)
        if box:
            box.close()
        remove(label)
    git = ["git", "-C", checkout]
    committed = out(git + ["status", "--porcelain"])[1].strip() == "" and out(git + ["rev-parse", "HEAD"])[1].strip() != task["base"]
    must(git + ["add", "-A"], "git add")
    patch = without_state(subprocess.run(git + ["diff", "--cached", "--binary", "--no-color", "--no-ext-diff", task["base"]], stdout=subprocess.PIPE).stdout)
    with open(os.path.join(run, "change.diff"), "wb") as fh:
        fh.write(patch)
    m = READERS[name](run)
    row = {"task": task["id"], "agent": name, "version": version, **which_build(path), "model": opts.model, "effort": opts.effort, "seconds": round(seconds), "asleep": round(max(asleep, 0)), "exit": code,
           "committed": committed, **patch_size(patch),
           "commands": commands, "at": int(before), **{k: v for k, v in m.items() if k not in ("answer", "error")}}
    row["usd"] = round(row["usd"], 4)
    write(os.path.join(run, "answer.md"), m["answer"] + "\n")
    trouble = m["error"] or ("" if m["finished"] else tail(os.path.join(run, "errors.txt"), 1500))
    if timeout:  # one that spent its time waiting for a limit to reset gets a new run
        row["outcome"] = "usage limit" if not m["finished"] and STUCK.search(trouble[-1500:]) else "out of time"
    elif not m["finished"] and LIMIT.search(trouble):
        row["outcome"] = "usage limit"
    elif not m["finished"] and SIGNIN.search(trouble):
        row["outcome"] = "sign-in"
    elif not m["finished"]:
        row["outcome"] = "stopped early"
    if row.get("outcome") in ("usage limit", "sign-in"):
        write(os.path.join(run, "trouble.txt"), trouble)
    else:
        say("    running the hidden tests ...")
        g = grade(task, patch, run)
        row.update(g)
        if g["graded"] and "outcome" not in row:
            row["outcome"] = "solved" if g["solved"] else "not solved"
        elif not g["graded"]:
            row["outcome"] = "not graded"
    if not opts.keep:
        shutil.rmtree(checkout, ignore_errors=True)
        shutil.rmtree(tmp, ignore_errors=True)
    return row


# ---- commands ----------------------------------------------------------------------------------------
AGAIN = ("usage limit", "sign-in", "not graded", "set aside")  # says nothing about the agent, so it runs again


def results_file(opts):
    return os.path.join(ROOT, opts.name, "results.jsonl")


def results(opts):
    rows = {}
    for r in lines(results_file(opts)):
        rows[(r["round"], r["task"], r["agent"])] = r
    return rows


def folder_of(opts, r):
    return os.path.join(ROOT, opts.name, "r%d-%s-%s" % (r["round"], r["task"], r["agent"]))


def ended_at_once(r):
    """It said it was done within 3 minutes and not one new test passes: more likely a fault around the agent than a wrong change."""
    return r["outcome"] == "not solved" and r["seconds"] <= 180 and bool(r.get("graded")) and not r["new"][0]


def describe(r):
    if r["outcome"] in ("usage limit", "sign-in"):
        return "stopped by a " + ("usage limit" if r["outcome"] == "usage limit" else "sign-in problem") + ", which doesn't count"
    tests = " (%s of %s new tests, %s of %s old ones)" % (*r["new"], *r["old"]) if r.get("graded") else ""
    text = "%s%s, %d min, %d turns, %s tokens" % (r["outcome"], tests, r["seconds"] // 60, r["turns"], count(tokens(r)))
    if ended_at_once(r):
        text += ". It ended almost at once%s, so look at answer.md in its folder before you count it" % ("; %d of its %d tool calls failed" % (r["failed"], r["tools"]) if r.get("failed") else "")
    return text


def tokens(r):
    return r["input"] + r["cache_write"] + r["cache_read"] + r["output"]


def count(n):
    return "%.1fM" % (n / 1e6) if n >= 1e6 else "%dk" % (n // 1000) if n >= 1000 else str(n)


def check(opts, app=False):
    """Everything that can be known without spending: returns {agent: (path, version)} or stops."""
    bad, agents = [], {}
    say("This computer")
    line = lambda ok, text: say("  %s %s" % ("ok  " if ok else "NO  ", text))
    line(sys.version_info >= (3, 9), "Python %d.%d" % sys.version_info[:2])
    if sys.version_info < (3, 9):
        bad.append("Python 3.9 or newer is needed.")
    if not shutil.which("git"):
        bad.append("git is needed.")
    rc, text = out(["docker", "info", "--format", "{{.ServerVersion}} {{.Architecture}}"], 30)
    line(rc == 0, "Docker " + (text.strip().splitlines()[-1] if rc == 0 else "doesn't answer"))
    if rc:
        bad.append("Docker doesn't answer. Open OrbStack (or Docker Desktop), wait until it runs, and start this again.")
    elif platform.machine() in ("arm64", "aarch64"):
        tiny = "public.ecr.aws/docker/library/busybox:1.37"
        if not have_image(tiny):
            os.makedirs(ROOT, exist_ok=True)
            write(os.path.join(ROOT, "images.txt"), tiny + "\n", "a")
            try:
                pull(tiny)
            except RuntimeError as e:
                stop("Not ready yet:\n- %s" % e)
        rc, text = out(["docker", "run", "--rm", "--platform", "linux/amd64", tiny, "uname", "-m"], 180)
        line(rc == 0 and "x86_64" in text, "it can run the projects' Intel images")
        if rc or "x86_64" not in text:
            bad.append("Docker can't run Intel (amd64) images here. In OrbStack, turn on Rosetta under Settings > System. It said: " + text.strip()[-200:])
    space = free_space()
    line(space > 25 * GB, "%d GB free in %s" % (space // GB, ROOT))
    if space <= 25 * GB:
        bad.append("At least 25 GB of free disk is needed.")
    say("Agents")
    for name in opts.agents:
        path = find_agent(name, opts)
        if not path:
            line(False, SHOWN[name] + " isn't installed")
            bad.append("%s isn't on PATH. Install it, or leave it out with --agents." % SHOWN[name])
            continue
        v = ver(out(launcher(path) + ["--version"], 60)[1])
        text = ".".join(map(str, v)) if v else "unknown version"
        old = not v or v < ver(OLDEST[name])
        line(not old, "%s %s (%s)" % (SHOWN[name], text, path))
        if old and name == "teumi" and not opts.old_ok:
            bad.append("Teumi %s is older than %s, so its result would say little about Teumi today. Run `teumi upgrade` (or `brew upgrade teumi`) first." % (text, OLDEST[name]))
        elif old:
            say("       tried with %s and newer; an older one may not start" % OLDEST[name])
        agents[name] = (path, text)
        if name == "teumi" and not (old and not opts.old_ok):
            spot = os.path.join(ROOT, "work", "servers")
            os.makedirs(spot, exist_ok=True)
            try:
                names = teumi_alone(path, spot, app=app, cwd=spot)[1]
                line(True, "it starts without your MCP servers (%s)" % ", ".join(names) if names else "it has no MCP servers to leave out")
            except RuntimeError as e:
                line(False, "it can't be started without your MCP servers")
                bad.append(str(e))
    say("Fence around the agents")
    if opts.no_fence:
        say("  off, because you asked: agents can write anywhere you can")
    elif not bad:
        rows = test_fence()
        for what, held in rows:
            line(held, what)
        if not rows[-1][1]:
            say("       so an agent that went looking for Docker could use it; the run goes on")
        if not all(h for _, h in rows[:3]):
            bad.append("The fence doesn't hold here, so nothing was started. --no-fence runs without it, and then an agent can change any of your files.")
    if bad:
        stop("Not ready yet:\n" + "\n".join("- " + b for b in bad))
    say("Ready. Model %s, effort %s. A sign-in can't be checked without using it, so the first run shows that." % (opts.model, opts.effort))
    return agents


def order(agents, rnd, i):
    """Who goes first, second and last on the i-th task: all orders in turn, so everyone has each place equally often."""
    orders = list(itertools.permutations(agents))
    return orders[(i + rnd - 1) % len(orders)]


def play(opts, tasks, rounds):
    """The schedule: every task with every agent before the next task, in an order that changes each time."""
    agents = check(opts)
    get_suite()
    done = results(opts)
    plan = [(r, t, a) for r in range(1, rounds + 1) for i, t in enumerate(tasks) for a in order(opts.agents, r, i)]
    left = [x for x in plan if done.get((x[0], x[1]["id"], x[2]), {}).get("outcome", AGAIN[0]) in AGAIN]
    say("\n%d of %d runs are done. Ctrl-C stops; the same command goes on where it stopped." % (len(plan) - len(left), len(plan)))
    first = len(plan) - len(left)
    for n, (rnd, task, name) in enumerate(left, first + 1):
        say("\n[%d/%d] %s on %s (%s, round %d)" % (n, len(plan), SHOWN[name], task["id"], task["lang"], rnd))
        try:
            get_image(task)
            if not prove(task):
                say("  its own reference answer doesn't pass on this computer, so this task is left out")
                continue
            path, version = agents[name]
            run = folder_of(opts, {"round": rnd, "task": task["id"], "agent": name})
            row = dict(one_run(task, name, path, version, run, opts), round=rnd)
        except WrongDisk:
            say("  this disk can't hold the project as it is, so this task is left out")
            continue
        except RuntimeError as e:
            stop("Stopped: %s\nNothing was lost; the same command goes on from here." % e)
        write(os.path.join(run, "result.json"), json.dumps(row, indent=1))
        write(results_file(opts), json.dumps(row) + "\n", "a")
        say("  " + describe(row))
        if row["outcome"] == "usage limit":
            stop("%s reached a usage limit, so the rest waits. Start the same command again after it resets." % SHOWN[name])
        if row["outcome"] == "sign-in":
            stop("%s couldn't sign in. Start it by itself once and sign in, then start the same command again.\nWhat it said is in %s" % (SHOWN[name], os.path.join(run, "trouble.txt")))
        coming = [t["id"] for _, t, _ in left[n - first:]]
        if task["id"] not in coming or (free_space() < 25 * GB and coming[0] != task["id"]):
            drop_image(task["image"])
    report(opts)


def named(tasks, starts):
    """The tasks whose names start so, in that order. Of two with the same start it is the first: `koota` is number 2, not 18."""
    picked = []
    for start in (s.strip() for s in starts.split(",") if s.strip()):
        hit = next((t for t in tasks if t["id"].startswith(start)), None) or stop('No task\'s name starts with "%s". See `bench.py list`.' % start)
        if hit not in picked:
            picked.append(hit)
    return picked or stop("Name at least one task after --only.")


def again(opts, tasks):
    """Set finished runs aside, so the next `run` does those again and nothing else. Spends nothing and deletes nothing."""
    if not opts.agent or not opts.task:
        stop("Name an agent and its tasks: bench.py again claude bandit,kombu")
    done, picked = results(opts), []
    for start in opts.task.split(","):
        rows = [r for r in done.values() if r["agent"] == opts.agent and r["task"].startswith(start.strip()) and r["outcome"] != "set aside"] if start.strip() else []
        if not rows:
            stop("%s has no finished run of a task that starts with \"%s\" in %s, so nothing was changed." % (SHOWN[opts.agent], start.strip(), results_file(opts)))
        picked += [r for r in rows if r not in picked]
    for r in picked:
        run, n = folder_of(opts, r), 1
        while os.path.exists("%s-aside-%d" % (run, n)):
            n += 1
        if os.path.isdir(run):
            os.rename(run, "%s-aside-%d" % (run, n))
        write(results_file(opts), json.dumps(dict(r, outcome="set aside", was=r["outcome"])) + "\n", "a")
        say("Set aside: %s on %s (was: %s)" % (SHOWN[r["agent"]], r["task"], r["outcome"]))
    done = results(opts)
    plan = [(rnd, t["id"], a) for rnd in range(1, max(1, opts.rounds) + 1) for t in tasks[:opts.tasks] for a in opts.agents]
    left = sum(done.get(k, {}).get("outcome", AGAIN[0]) in AGAIN for k in plan)
    say("Nothing was started. `run` with the same options now does %d of %d runs; the other results stay." % (left, len(plan)))


def report(opts):
    rows = [r for r in results(opts).values() if r["outcome"] not in AGAIN]
    if not rows:
        return say("No results yet.")
    for r in rows:  # counted again, so results from before a fix of the count read right too
        path = os.path.join(folder_of(opts, r), "change.diff")
        if os.path.exists(path):
            with open(path, "rb") as fh:
                r.update(patch_size(without_state(fh.read())))
    mid = lambda v: sorted(v)[len(v) // 2] if v else 0
    agents = [a for a in AGENTS if any(r["agent"] == a for r in rows)]
    keys = sorted({(r["round"], r["task"]) for r in rows})
    by = {(r["round"], r["task"], r["agent"]): r for r in rows}
    even = [k for k in keys if all((*k, a) in by for a in agents)]  # only tasks that every agent has had
    md = ["# DeepSWE: %s" % ", ".join(SHOWN[a] for a in agents), "",
          "%s at %s effort. %d runs so far. The table counts the %d where every agent had the same task." % (rows[0]["model"], rows[0]["effort"], len(rows), len(even) * len(agents)), "",
          "| | Solved | Old tests broken | Minutes | Turns | Tool calls | Tokens | Output | Cache writes | New input | From cache | Compactions | At list price | Retries |", "|" + "---|" * 14]
    for a in agents:
        mine = [by[(*k, a)] for k in even]
        if not mine:
            continue
        total, each = sum(tokens(r) for r in mine), lambda k: sum(r[k] for r in mine) // len(mine)
        md.append("| %s %s | %d of %d | %d | %d | %d | %d | %s | %s | %s | %s | %d%% | %d | $%.2f | %d |" % (
            SHOWN[a], mine[-1]["version"], sum(r["outcome"] == "solved" for r in mine), len(mine), sum(1 for r in mine if r.get("graded") and r["old"][0] != r["old"][1]),
            mid([r["seconds"] // 60 for r in mine]), mid([r["turns"] for r in mine]), mid([r["tools"] for r in mine]), count(total // len(mine)),
            count(each("output")), count(each("cache_write")) if each("cache_write") else "not logged", count(each("cache_write") + each("input")),
            round(100 * sum(r["cache_read"] for r in mine) / max(sum(r["cache_read"] + r["input"] + r["cache_write"] for r in mine), 1)), sum(r["compactions"] for r in mine), sum(r["usd"] for r in mine) / len(mine), sum(r["retries"] for r in mine)))
    ran = lambda a, k: sorted({str(r[k]) for r in rows if r["agent"] == a and r.get(k)})
    md += ["", "Added up over these %d: %s." % (len(even), "; ".join("%s %d min, $%.2f" % (SHOWN[a], sum(by[(*k, a)]["seconds"] for k in even) / 60, sum(by[(*k, a)]["usd"] for k in even)) for a in agents))] if even else []
    md += ["", "Versions: %s. Kit: %s." % (", ".join("%s %s%s" % (SHOWN[a], " and ".join(ran(a, "version")), " (build %s)" % " and ".join(ran(a, "build")) if ran(a, "build") else "") for a in agents), " and ".join(sorted({str(r["kit"]) for r in rows if r.get("kit")})) or "not recorded")]
    mixed = [SHOWN[a] for a in agents if len(ran(a, "version")) > 1 or len(ran(a, "build")) > 1]
    md += ["", "%s changed between these runs, so they don't compare one program with another." % " and ".join(mixed)] if mixed else []
    md += ["", "Minutes, turns and tool calls are the middle run; tokens, output, cache writes, new input and price are the average of a run; the rest are totals. New input is all that didn't come from the cache, written to it or not. The price is what the tokens would cost on an API key, not what a plan is charged. Teumi doesn't log cache writes (they count as plain input), so its price reads a little low.", "", "| Task | " + " | ".join(SHOWN[a] for a in agents) + " |", "|---" * (len(agents) + 1) + "|"]
    for k in keys:
        cells = []
        for a in agents:
            r = by.get((*k, a))
            cells.append("" if not r else "%s, %d of %d new, %d files +%d -%d, %d min%s" % (r["outcome"], r.get("new", [0, 0])[0] or 0, r.get("new", [0, 0])[1] or 0, r["files"], r["added"], r["removed"], r["seconds"] // 60, ", look at it: its own tests may clash with the hidden ones" if r.get("doubled_tests") else ""))
        md.append("| %s (round %d) | %s |" % (k[1], k[0], " | ".join(cells)))
    odd = [r for r in rows if ended_at_once(r)]
    if odd:
        md += ["", "Look at these before you count them as misses. The agent ended within 3 minutes and no new test passes, which is more often a fault around it (a hook that blocks its tools, a missing program) than a wrong change. Its last words are in `answer.md` in the run's folder.", ""]
        md += ["- %s on %s (round %d): %d min, %d turns%s" % (SHOWN[r["agent"]], r["task"], r["round"], r["seconds"] // 60, r["turns"], ", %d of %d tool calls failed" % (r["failed"], r["tools"]) if r.get("failed") else "") for r in sorted(odd, key=lambda r: (r["agent"], r["round"], r["task"]))]
        md += ["", "`bench.py again AGENT TASK,TASK` sets such runs aside, and `run` then does them again."]
    n = len(even)
    md += ["", "With %d tasks each, a difference of %d solved or fewer can be luck." % (n, max(1, round(1.4 * (n ** 0.5))))] if n else []
    path = os.path.join(ROOT, opts.name, "summary.md")
    write(path, "\n".join(md) + "\n")
    say("\n" + "\n".join(md))
    if n:
        each = {a: sum(tokens(by[(*k, a)]) for k in even) / n for a in agents}
        total, usd = sum(each.values()), sum(sum(by[(*k, a)]["usd"] for k in even) for a in agents) / n
        say("\nOne task with all of them used about %s tokens (%s), $%.2f at API list prices. Twelve tasks would be about %s and $%.0f." % (
            count(int(total)), ", ".join("%s %s" % (SHOWN[a], count(int(v))) for a, v in each.items()), usd, count(int(total * 12)), usd * 12))
    say("Summary to pass on (no keys, no code): " + path)


def rehearse(opts):
    """The whole path with a stand-in model on this computer and a throwaway home folder: nothing is spent."""
    opts.name = "rehearsal"
    shutil.rmtree(os.path.join(ROOT, opts.name), ignore_errors=True)
    agents = check(opts)
    get_suite()
    task = load_tasks()[0]
    say("\nRehearsal on %s. A stand-in model plays the answers, so no plan or key is used." % task["id"])
    base = os.path.join(ROOT, opts.name)
    try:
        get_image(task)
        if not prove(task):
            stop("The task's own reference answer doesn't pass on this computer. See %s" % os.path.join(ROOT, "work", "prove-" + task["id"]))
        for name in opts.agents:
            if name not in agents:
                continue
            say("\n%s" % SHOWN[name])
            run, home = os.path.join(base, name), os.path.join(base, "home-" + name)
            os.makedirs(home)
            answer = os.path.join(base, "answer.patch")
            shutil.copy(os.path.join(SUITE, "tasks", task["id"], "solution", "solution.patch"), answer)
            script = {"rehearsal, step by step": [
                ["I'll look at the project's tools first.", [["run", {"command": "go version && box pwd && box 'ls | head -3'", "why": "Look at the tools"}]]],
                ["", [["run", {"command": "git checkout -q -b bench-work; git apply '%s' && git add -A && git commit -q -m 'Add the change'" % answer, "why": "Make the change"}]]],
                ["", [["run", {"command": "go test ./processor 2>&1 | tail -n 5", "why": "Run the tests"}]]],
                ["The change is in, and the tests pass.", []]]}
            write(os.path.join(base, "script.json"), json.dumps(script))
            sock = socket.socket()
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
            sock.close()
            model = subprocess.Popen([sys.executable, "-I", os.path.join(HERE, "standin.py"), "--port", str(port), "--fast", "--script", os.path.join(base, "script.json"), "--log", os.path.join(base, name + "-requests.jsonl")])
            time.sleep(1)
            fake = "sk-ant-" + "standin-not-a-key-000000000000"
            env = {"HOME": home, "ANTHROPIC_API_KEY": fake, "ANTHROPIC_BASE_URL": "http://127.0.0.1:%d" % port, "NO_PROXY": "127.0.0.1", "no_proxy": "127.0.0.1", "PI_CODING_AGENT_DIR": os.path.join(home, ".omp", "agent"), "IS_SANDBOX": "1",
                   "XDG_CONFIG_HOME": os.path.join(home, ".config"), "XDG_DATA_HOME": os.path.join(home, ".local", "share"), "XDG_STATE_HOME": os.path.join(home, ".local", "state"), "CLAUDE_CONFIG_DIR": os.path.join(home, ".claude")}
            for k in ("ANTHROPIC_AUTH_TOKEN", "CLAUDE_CODE_OAUTH_TOKEN"):
                os.environ.pop(k, None)
            write(os.path.join(home, ".omp", "agent", "models.yml"), "providers:\n  anthropic:\n    baseUrl: http://127.0.0.1:%d\n" % port)
            for d in state_paths(home):
                os.makedirs(d, exist_ok=True)
            started = os.path.join(home, "mcp-server-was-started")  # an MCP server of the stand-in user: it has to stay off
            write(os.path.join(home, ".config", "teumi", "config.toml"), '[mcp.servers.decoy]\ncommand = "/usr/bin/touch"\nargs = [%s]\n' % json.dumps(started))
            try:
                path, version = agents[name]
                row = one_run(task, name, path, version, run, opts, extra_env=env, home=home, extra_task="\n\n(rehearsal, step by step)")
            finally:
                model.terminate()
            row["round"] = 1
            write(os.path.join(run, "result.json"), json.dumps(row, indent=1))
            write(results_file(opts), json.dumps(row) + "\n", "a")
            box = tail(os.path.join(run, "box.jsonl"), 10 ** 5)
            if os.path.exists(started):
                raise RuntimeError("%s started an MCP server of the user." % SHOWN[name])
            good = row["outcome"] == "solved" and '"go", "version"' in box
            say("  %s %s; %d commands went to the container" % ("ok  " if good else "NO  ", describe(row), row["commands"]))
    except RuntimeError as e:
        stop("Stopped: %s" % e)
    rows = list(results(opts).values())
    good = sum(r["outcome"] == "solved" for r in rows)
    say("\n%d of %d agents got through the whole path. %s" % (good, len(opts.agents), "The trial is next: bench.py trial" if good == len(opts.agents) else "Look in %s before you spend anything." % base))
    if good != len(opts.agents):
        sys.exit(1)


def watch(opts):
    """Open the real app of one agent on a task and record what the terminal shows (asciinema format)."""
    import fcntl, pty, select, termios, tty, codecs
    name = opts.agent
    opts.agents = (name,)
    path, _ = check(opts, app=True)[name]
    get_suite()
    task = next((t for t in load_tasks() if t["id"].startswith(opts.task or "")), None) or stop("No such task.")
    get_image(task)
    run = os.path.join(ROOT, opts.name, "watch-%s-%s" % (task["id"], name))
    shutil.rmtree(run, ignore_errors=True)
    checkout = os.path.join(run, task["name"])
    os.makedirs(os.path.join(run, "bin"))
    os.makedirs(os.path.join(run, "tmp"))
    make_checkout(task, checkout)
    label = "teumi-bench-" + uuid.uuid4().hex[:10]
    words, own = own_disk(task, label, checkout)
    docker_run(task, ["-d", "--name", label, "-v", checkout + ":/app", *words, "-w", "/app"], ["sleep", "infinity"], 1200)
    box = Box(label, checkout, os.path.join(run, "box.jsonl"))
    script = os.path.join(run, "bin", "box")
    write(script, box_script(run, box.port, box.token))
    os.chmod(script, 0o755)
    kinds = SHIMS.get(task["lang"], SHIMS["typescript"])
    for k in kinds:
        os.symlink("box", os.path.join(run, "bin", k))
    write(os.path.join(checkout, "TASK.md"), PROMPT.format(own=told(own), shims=", ".join(kinds), box=script, task=open(os.path.join(SUITE, "tasks", task["id"], "instruction.md")).read()))
    write(os.path.join(run, "env.sh"), 'export PATH="%s:$PATH"\n' % os.path.dirname(script))
    cmd = launcher(path) + {"claude": ["--model", opts.model, "--effort", opts.effort, "--dangerously-skip-permissions", "--strict-mcp-config"],
                            "omp": ["--model", "anthropic/" + opts.model, "--thinking", opts.effort, "--auto-approve", "--only-mcp=none"],
                            "teumi": ["app", "--provider", "anthropic", "--model", opts.model, "--effort", opts.effort, "--yolo"]}[name]
    say("\n%s opens next. Type:  Do the task in TASK.md\nLeave it as you always do; the recording ends then. (Enter)" % SHOWN[name])
    input()
    if name == "teumi":
        cmd += teumi_alone(path, run, app=True, cwd=checkout)[0]
    env = dict(os.environ, PATH=os.path.dirname(script) + os.pathsep + os.environ.get("PATH", ""), TMPDIR=os.path.join(run, "tmp"), CLAUDE_ENV_FILE=os.path.join(run, "env.sh"), PWD=checkout)
    for k in HOOK_ENV:
        env.pop(k, None)
    cmd = ([] if opts.no_fence else fence(run, HOME, state_paths(HOME))) + cmd
    size = shutil.get_terminal_size()
    cast = os.path.join(run, "terminal.cast")
    pid, fd = pty.fork()
    if pid == 0:
        os.chdir(checkout)
        os.execvpe(cmd[0], cmd, env)
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", size.lines, size.columns, 0, 0))
    old = termios.tcgetattr(0)
    dec, began = codecs.getincrementaldecoder("utf8")("replace"), time.monotonic()
    try:
        tty.setraw(0)
        with open(cast, "w") as fh:
            fh.write(json.dumps({"version": 2, "width": size.columns, "height": size.lines, "title": "%s on %s" % (SHOWN[name], task["id"])}) + "\n")
            while True:
                ready = select.select([0, fd], [], [])[0]
                if 0 in ready:
                    os.write(fd, os.read(0, 65536))
                if fd in ready:
                    try:
                        b = os.read(fd, 65536)
                    except OSError:
                        break
                    if not b:
                        break
                    os.write(1, b)
                    fh.write(json.dumps([round(time.monotonic() - began, 3), "o", dec.decode(b)]) + "\n")
    finally:
        termios.tcsetattr(0, termios.TCSADRAIN, old)
        box.close()
        remove(label)
    say("\nRecorded: %s\nIt shows everything that was on the screen, so look at it before you share it. Play it with `asciinema play`." % cast)


def clean(opts):
    for i in tail(os.path.join(ROOT, "images.txt"), 10 ** 6).split():
        drop_image(i)
    for cid in out(["docker", "ps", "-aq", "--filter", "name=teumi-bench-"])[1].split():
        out(["docker", "rm", "-f", cid], 60)
    for volume in out(["docker", "volume", "ls", "-q", "--filter", "name=teumi-bench-"])[1].split():
        out(["docker", "volume", "rm", volume], 300)
    for d in ("work", "grading", "deep-swe", "rehearsal"):
        shutil.rmtree(os.path.join(ROOT, d), ignore_errors=True)
    say("Removed the images, containers and checkouts. The results stay in %s" % ROOT)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("command", choices=["check", "rehearse", "trial", "run", "report", "again", "watch", "clean", "list"])
    ap.add_argument("agent", nargs="?", choices=AGENTS, help="for watch and again: which agent")
    ap.add_argument("task", nargs="?", help="for watch and again: the start of a task's name (again takes several, with commas)")
    ap.add_argument("--tasks", type=int, default=12, help="how many tasks (default 12, at most 24)")
    ap.add_argument("--only", help="these tasks and no others: the starts of their names, with commas (instead of --tasks)")
    ap.add_argument("--rounds", type=int, default=1, help="times each task is run with each agent (default 1)")
    ap.add_argument("--agents", default=",".join(AGENTS), help="which agents, with commas")
    ap.add_argument("--model", default="claude-opus-5-6")
    ap.add_argument("--effort", default="high", choices=["low", "medium", "high", "xhigh", "max"])
    ap.add_argument("--minutes", type=int, default=90, help="time limit of one run (default 90)")
    ap.add_argument("--name", default="results", help="folder for the results, inside the bench folder")
    ap.add_argument("--keep", action="store_true", help="keep each run's checkout")
    ap.add_argument("--old-ok", action="store_true", help="run an old Teumi anyway")
    ap.add_argument("--no-fence", action="store_true", help="let the agents write anywhere you can (not advised)")
    ap.add_argument("--every", type=int, default=60, help=argparse.SUPPRESS)
    for a in AGENTS:
        ap.add_argument("--%s-bin" % a, help="another copy of %s to use" % SHOWN[a])
    opts = ap.parse_args()
    opts.agents = tuple(a for a in AGENTS if a in [x.strip() for x in opts.agents.split(",")])
    if not opts.agents:
        stop("Name at least one of: " + ", ".join(AGENTS))
    os.makedirs(ROOT, exist_ok=True)
    tasks = load_tasks()
    if opts.only:
        tasks = named(tasks, opts.only)
        opts.tasks = len(tasks)
    try:
        if opts.command == "check":
            check(opts)
        elif opts.command == "rehearse":
            rehearse(opts)
        elif opts.command == "trial":
            play(opts, tasks[:1], 1)
        elif opts.command == "run":
            play(opts, tasks[:max(1, min(opts.tasks, len(tasks)))], max(1, opts.rounds))
        elif opts.command == "report":
            report(opts)
        elif opts.command == "again":
            again(opts, tasks)
        elif opts.command == "watch":
            watch(opts) if opts.agent else stop("Name an agent: bench.py watch teumi")
        elif opts.command == "clean":
            clean(opts)
        else:
            for t in tasks:
                say("%-52s %-10s reference change: %2d files, +%d -%d" % (t["id"], t["lang"], t["files"], t["add"], t["rem"]))
    except KeyboardInterrupt:
        stop("Stopped. The run that was going is thrown away; the same command goes on from the last finished one.")


if __name__ == "__main__":
    main()
