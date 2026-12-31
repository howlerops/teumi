#!/usr/bin/env python3
"""A stand-in for the Anthropic Messages API that plays the same scripted turns to any coding agent.

  python3 -I standin.py [--port 18901] [--log FILE]

It spends nothing and calls nobody. One script step is an abstract action (read, run, edit, write,
plan, helpers) and is turned into the tool the calling agent really offers, so Claude Code, oh-my-pi
and Teumi all make the same change in the same order. The step is chosen by the last scripted prompt
in the conversation and the number of assistant turns after it, so the server keeps no state of its
own. Thinking and progress notes follow the request's `thinking.display`, as the real API does from
the 5.5 models on: empty unless the caller asks for them.
"""
import argparse, hashlib, json, re, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

# ---- the scripted turns -----------------------------------------------------------------------
READ = lambda p: ("read", {"path": p})
RUN = lambda c, d: ("run", {"command": c, "why": d})
EDIT = lambda p, a, b: ("edit", {"path": p, "old": a, "new": b})
WRITE = lambda p, t: ("write", {"path": p, "text": t})
PLAN = lambda items, done, active=None: ("plan", {"items": items, "done": done, "active": active})
STEPS = ["Add the money helper", "Use it in the three callers", "Run the tests"]

FIX = [
    ("I'll run the tests first to see the failure.", [RUN("node --test", "Run the test suite"), READ("src/limiter.js")]),
    ("The limit is checked after the push, so I'll compare with >= instead.",
     [EDIT("src/limiter.js", "if (hits.length > limit) return false;", "if (hits.length >= limit) return false;")]),
    ("", [RUN("node --test", "Run the test suite again")]),
    ("That broke the first test too: the new hit is already counted. The real cause is the order, so I'll drop old hits before counting.",
     [EDIT("src/limiter.js", "    hits.push(now);\n    if (hits.length >= limit) return false;\n    hits = hits.filter((t) => now - t < windowMs);",
           "    hits = hits.filter((t) => now - t < windowMs);\n    if (hits.length >= limit) return false;\n    hits.push(now);")]),
    ("", [RUN("node --test", "Run the test suite again")]),
    ("The reset case is fixed, and all three tests pass.\n\nThe limiter counted the new request before it dropped the old ones, so the first request after a reset was refused. It now drops old hits first, in `src/limiter.js`.\n\nMy first try, changing `>` to `>=`, was wrong and is gone.", []),
]
MULTI = [
    ("Three files format money by hand. I'll add one helper and use it in each.", [PLAN(STEPS, 0, 0), RUN("grep -rn 'toFixed' src", "Find the hand-made formatting")]),
    ("", [READ("src/invoice.js"), READ("src/cart.js"), READ("src/export.js")]),
    ("", [WRITE("src/money.js", "// One place that turns cents into text.\nexport function money(cents, currency = \"USD\") {\n  return new Intl.NumberFormat(\"en-US\", { style: \"currency\", currency }).format(cents / 100);\n}\n"), PLAN(STEPS, 1, 1)]),
    ("", [EDIT("src/invoice.js", "import { orders } from \"./orders.js\";", "import { orders } from \"./orders.js\";\nimport { money } from \"./money.js\";"),
          EDIT("src/cart.js", "export function cartTotal(items) {\n  const cents = items.reduce((sum, i) => sum + i.price * i.count, 0);\n  return \"$\" + (cents / 100).toFixed(2);", "import { money } from \"./money.js\";\n\nexport function cartTotal(items) {\n  const cents = items.reduce((sum, i) => sum + i.price * i.count, 0);\n  return money(cents);"),
          EDIT("src/export.js", "  return rows.map((r) => [r.id, \"$\" + (r.total / 100).toFixed(2)].join(\",\")).join(\"\\n\");", "  return rows.map((r) => [r.id, money(r.total)].join(\",\")).join(\"\\n\");")]),
    ("", [EDIT("src/invoice.js", "  return `Order ${id}: $${(order.total / 100).toFixed(2)}`;", "  return `Order ${id}: ${money(order.total)}`;"),
          EDIT("src/export.js", "export function toCsv(rows) {", "import { money } from \"./money.js\";\n\nexport function toCsv(rows) {")]),
    ("", [PLAN(STEPS, 2, 2), RUN("node --test", "Run the test suite")]),
    ("All three callers now use one `money()` helper, and the tests pass.\n\n- `src/money.js` is new and holds the formatting.\n- `src/invoice.js`, `src/cart.js` and `src/export.js` call it.\n\nOne thing changes for readers of the CSV: totals over $999 now have a comma, so `toCsv` puts `$1,250.00` in one unquoted field. Quote that column before you ship this.", [PLAN(STEPS, 3)][:0]),
]
LONG = [
    ("I'll build it and read the log.", [RUN("node scripts/build.mjs", "Build the project")]),
    ("One module fails to resolve. The rest are warnings.", [RUN("grep -rn 'left-pad' src scripts || true", "Find who imports left-pad")]),
    ("The build stops on one import: `src/legacy/pad.js` asks for `left-pad`, which isn't installed.\n\nThe 14 warnings are unused exports and don't stop the build.", []),
]
ASK = [
    ("The shared counter needs a Redis client, so I have to install one.", [RUN("npm install ioredis --save-exact", "Install the Redis client")]),
    ("Now the server can read the limit from the environment.", [EDIT("src/server.js", "const allow = limiter(100, 60_000);", "const LIMIT = Number(process.env.RATE_LIMIT ?? 100);\nconst allow = limiter(LIMIT, 60_000);")]),
    ("Done. `src/server.js` reads the limit from `RATE_LIMIT` and falls back to 100.", []),
]
TOOLERR = [
    ("I'll change the default port in the config.", [READ("src/config.js"), READ("src/server.js")]),
    ("There is no config file, so the port must be set where the server starts.", [EDIT("src/server.js", "server.listen(8080)", "server.listen(9090)")]),
    ("I didn't change anything. This project never sets a port: `src/server.js` exports the server, and whoever starts it picks the port.", []),
]
HELP = [
    ("Two helpers can look at this at once.", [("helpers", {"jobs": [
        ("Find every caller", "Trace every caller of the limiter and say which ones share a key."),
        ("Measure the load", "Measure the limiter under load and report the slowest call.")]})]),
    ("The limiter has one caller, `src/server.js`, and every client shares its one counter. The slowest call under load took 3 ms.\n\nSo the speed is fine, but one busy client can lock out the rest.", []),
]
H1 = [("", [RUN("grep -rn 'limiter(' src test", "Find the callers")]), ("", [READ("src/server.js")]), ("", [RUN("sleep 7; git log --oneline -5 -- src/limiter.js", "Read the history")]),
      ("One caller: `src/server.js` builds a single limiter, so all clients share a key.", [])]
H2 = [("", [READ("src/limiter.js")]), ("", [RUN("sleep 11; echo 'slowest 3 ms'", "Run the load test")]), ("The slowest call took 3 ms.", [])]
ANSWER = """The limiter is safe for one process, but not for two. Each process keeps its own count, so with four workers a client gets four times the limit.

## What happens today

1. A request arrives and `allow()` drops hits older than the window.
2. If the client is at the limit, the server answers `429`.
3. Otherwise the hit is stored in memory:
   - it is lost on a restart
   - it is never shared with another process

## Three ways to share the count

| Option | Extra parts | Added time per request | Keeps the count after a restart |
|---|---|---|---|
| Redis with a sorted set | Redis | about 1 ms | yes |
| Postgres table with an index on the key and the time | none, you already run it | 3 to 8 ms | yes |
| Sticky sessions at the load balancer | a balancer rule | none | no |

I'd take **Redis**. The change stays inside `src/limiter.js`:

```js
export async function allow(key, now = Date.now()) {
  const [, , count] = await redis.multi()
    .zremrangebyscore(key, 0, now - windowMs)
    .zadd(key, now, `${now}-${crypto.randomUUID()}`)
    .zcard(key)
    .exec();
  return count <= limit;
}
```

> If Redis is down, decide first whether requests pass or fail. I'd let them pass and log it.

See the [sorted set docs](https://redis.io/docs/latest/develop/data-types/sorted-sets/) for the commands."""
SCRIPTS = [  # first match wins; helper prompts come before the prompt that starts them
    ("trace every caller", H1), ("measure the limiter under load", H2),
    ("reset test fails", FIX), ("formats money by hand", MULTI), ("build is broken", LONG),
    ("limit from the environment", ASK), ("listen on port 9090", TOOLERR), ("who uses the limiter", HELP),
    ("run it in four processes", [(ANSWER, [])]), ("busy provider", FIX), ("bad key", None), ("plan is used up", None),
]
EXTRA = {}  # prompt marker -> script, filled by --script (used by the benchmark's dry run)


# ---- the same action in each agent's own tools --------------------------------------------------
def kind(names):
    if "Edit" in names or "Bash" in names: return "claude"
    if "delegate" in names or "edit_lines" in names or "read_minified" in names: return "teumi"
    return "omp"


def to_tools(who, names, root, act):
    op, a = act
    full = lambda p: p if p.startswith("/") else f"{root}/{p}"
    if who == "claude":
        if op == "read": return [("Read", {"file_path": full(a["path"])})]
        if op == "run": return [("Bash", {"command": a["command"], "description": a["why"]})]
        if op == "edit": return [("Edit", {"file_path": full(a["path"]), "old_string": a["old"], "new_string": a["new"], "replace_all": False})]
        if op == "write": return [("Write", {"file_path": full(a["path"]), "content": a["text"]})]
        if op == "helpers": return [("Agent", {"description": d, "prompt": t, "subagent_type": "general-purpose"}) for d, t in a["jobs"]]
        if op == "plan" and "TodoWrite" in names:
            return [("TodoWrite", {"todos": [{"content": s, "activeForm": s, "status": "completed" if i < a["done"] else "in_progress" if i == a["active"] else "pending"} for i, s in enumerate(a["items"])]})]
        if op == "plan" and "TaskCreate" in names:
            if a["done"] == 0: return [("TaskCreate", {"subject": s, "description": s, "activeForm": s}) for s in a["items"]] 
            out = [("TaskUpdate", {"taskId": str(a["done"]), "status": "completed"})]
            if a["active"] is not None: out.append(("TaskUpdate", {"taskId": str(a["active"] + 1), "status": "in_progress"}))
            return out
        return []
    if who == "teumi":
        if op == "read": return [("read", {"path": a["path"]})]
        if op == "run": return [("bash", {"command": a["command"]})]
        if op == "edit": return [("edit", {"path": a["path"], "old_string": a["old"], "new_string": a["new"]})]
        if op == "write": return [("write", {"path": a["path"], "content": a["text"], "overwrite": True})]
        if op == "helpers": return [("delegate", {"tasks": [{"agent": "general", "description": d, "task": t} for d, t in a["jobs"]]})]
        if op == "plan" and "plan" in names:
            return [("plan", {"op": "set", "items": [{"text": s, "done_criteria": "tests pass", "status": "done" if i < a["done"] else "active" if i == a["active"] else "pending"} for i, s in enumerate(a["items"])]})]
        return []
    if op == "read": return [("read", {"path": a["path"]})]
    if op == "run": return [("bash", {"command": a["command"]})]
    if op == "edit": return [("edit", {"input": f"@@:open {a['path']}\n@@:find\n{a['old']}\n@@:rep\n{a['new']}"})]
    if op == "write": return [("write", {"path": a["path"], "content": a["text"]})]
    if op == "helpers": return [("task", {"context": "# Goal\nUnderstand how the limiter is used.", "tasks": [{"name": d.replace(" ", ""), "task": t, "solutionSpace": "Report only."} for d, t in a["jobs"]]})]
    if op == "plan" and "todo" in names:
        if a["done"] == 0: return [("todo", {"op": "init", "items": a["items"]})]
        return [("todo", {"op": "done", "task": a["items"][a["done"] - 1]})]
    return []


def words(m):
    c = m.get("content")
    if isinstance(c, str): return c
    return " ".join(p.get("text", "") for p in c or [] if isinstance(p, dict) and p.get("type") == "text")


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    lock, seen, tries, count, room = threading.Lock(), {}, {}, 0, None

    def log_message(self, *a): pass

    def reply_json(self, code, obj, extra=()):
        b = json.dumps(obj).encode()
        self.send_response(code)
        for k, v in (("content-type", "application/json"), ("content-length", str(len(b))), *extra): self.send_header(k, v)
        self.end_headers(); self.wfile.write(b)

    def do_GET(self):
        ids = ["claude-opus-5-6", "claude-sonnet-5-6", "claude-haiku-5-5"]
        self.reply_json(200, {"data": [{"type": "model", "id": i, "display_name": i, "max_input_tokens": 1000000, "max_tokens": 128000} for i in ids], "has_more": False})

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("content-length") or 0))
        body = json.loads(raw or b"{}")
        if self.path.split("?")[0].endswith("count_tokens"): return self.reply_json(200, {"input_tokens": len(raw) // 4})
        msgs, names = body.get("messages", []), [t.get("name") for t in body.get("tools") or []]
        who, script, n, mark = kind(names), None, 0, ""
        for i in range(len(msgs) - 1, -1, -1):
            if msgs[i]["role"] != "user": continue
            t = words(msgs[i]).lower()
            hit = next(((k, s) for k, s in [*EXTRA.items(), *SCRIPTS] if k in t), None)
            if hit:
                mark, script = hit
                n = sum(1 for m in msgs[i + 1:] if m["role"] == "assistant"); break
        if ARGS.log:
            with self.lock, open(ARGS.log, "a") as f:
                f.write(json.dumps({"at": time.time(), "who": who, "mark": mark, "n": n, "model": body.get("model"), "bytes": len(raw), "display": (body.get("thinking") or {}).get("display"), "effort": (body.get("output_config") or {}).get("effort"), "tools": len(names), "thinking_back": sum(1 for m in msgs if isinstance(m.get("content"), list) for p in m["content"] if p.get("type") == "thinking")}) + "\n")
        if ARGS.dump: open(f"{ARGS.dump}/{time.time():.3f}-{who}-{n}.json", "wb").write(raw)
        with self.lock: Handler.count += 1; late = ARGS.limit_after and self.count > ARGS.limit_after
        if late: mark = "plan is used up"
        if ARGS.most:
            if not self.room.acquire(blocking=False):
                return self.reply_json(429, {"type": "error", "error": {"type": "rate_limit_error", "message": "Too many requests at once."}, "request_id": "req_standin"}, [("retry-after", "1")])
            try:
                time.sleep(0.4)
            finally:
                self.room.release()
        if mark == "bad key":
            return self.reply_json(401, {"type": "error", "error": {"type": "authentication_error", "message": "invalid x-api-key"}, "request_id": "req_standin"})
        if mark == "plan is used up":
            return self.reply_json(429, {"type": "error", "error": {"type": "rate_limit_error", "message": "You have reached your usage limit. It resets at 3 AM."}, "request_id": "req_standin"})
        if mark == "busy provider" and n == 1:
            with self.lock: c = self.tries[who] = self.tries.get(who, 0) + 1
            if c <= 3: return self.reply_json(529, {"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}, "request_id": "req_standin"})
        if not names or script is None: text, acts = ("Rate limiter work", []) if not names else ("Ready.", [])
        else: text, acts = script[min(n, len(script) - 1)]
        m = re.search(r"(/[\w./-]*/(?:orders-api|app))\b", raw.decode("utf8", "replace")) if not ARGS.root else None
        root = ARGS.root or (m.group(1) if m else ".")
        tools = [t for a in acts for t in to_tools(who, names, root, a)]
        display = (body.get("thinking") or {}).get("display") or "omitted"
        blocks = []
        if script and n == 0 and len(names) and not ARGS.fast:
            blocks.append({"type": "thinking", "thinking": "The user wants the smallest change that fixes the cause, so I should look before I edit." if display == "summarized" else "", "signature": "c3RhbmRpbg=="})
        # From the 5.5 models on, words before a tool call are a progress note in a thinking block.
        if text and tools: blocks.append({"type": "thinking", "thinking": text if display in ("updates", "summarized") else "", "signature": "c3RhbmRpbjI="})
        elif text: blocks.append({"type": "text", "text": text})
        for i, (name, args) in enumerate(tools):
            blocks.append({"type": "tool_use", "id": "toolu_" + hashlib.sha1(f"{mark}{n}{i}{len(msgs)}".encode()).hexdigest()[:20], "name": name, "input": args})
        if not blocks: blocks.append({"type": "text", "text": "Done."})
        total, prev = len(raw) // 4, 0
        key = (who, mark)
        with self.lock:
            prev = self.seen.get(key, 0) if n else 0
            self.seen[key] = total
        usage = {"input_tokens": max(total - prev, 1), "cache_read_input_tokens": min(prev, total), "cache_creation_input_tokens": 0, "output_tokens": sum(len(json.dumps(b)) for b in blocks) // 4 + 40}
        stop = "tool_use" if tools else "end_turn"
        head = {"id": f"msg_standin{n}", "type": "message", "role": "assistant", "model": body.get("model"), "content": [], "stop_reason": None, "stop_sequence": None}
        if not body.get("stream"):
            return self.reply_json(200, {**head, "content": blocks, "stop_reason": stop, "usage": usage})
        self.send_response(200); self.send_header("content-type", "text/event-stream"); self.send_header("connection", "close"); self.end_headers()
        self.close_connection = True

        def ev(kind_, o):
            self.wfile.write(f"event: {kind_}\ndata: {json.dumps({'type': kind_, **o})}\n\n".encode()); self.wfile.flush()
        nap = (lambda s: None) if ARGS.fast else time.sleep
        try:
            ev("message_start", {"message": {**head, "usage": {**usage, "output_tokens": 1}}})
            nap(1.2)
            for i, b in enumerate(blocks):
                if b["type"] == "text":
                    ev("content_block_start", {"index": i, "content_block": {"type": "text", "text": ""}})
                    for w in re.findall(r"\S+\s*|\s+", b["text"]): ev("content_block_delta", {"index": i, "delta": {"type": "text_delta", "text": w}}); nap(0.012)
                elif b["type"] == "thinking":
                    ev("content_block_start", {"index": i, "content_block": {"type": "thinking", "thinking": "", "signature": ""}})
                    if b["thinking"]: ev("content_block_delta", {"index": i, "delta": {"type": "thinking_delta", "thinking": b["thinking"]}})
                    nap(0.5)
                    ev("content_block_delta", {"index": i, "delta": {"type": "signature_delta", "signature": b["signature"]}})
                else:
                    ev("content_block_start", {"index": i, "content_block": {**b, "input": {}}})
                    ev("content_block_delta", {"index": i, "delta": {"type": "input_json_delta", "partial_json": json.dumps(b["input"])}})
                ev("content_block_stop", {"index": i})
            ev("message_delta", {"delta": {"stop_reason": stop, "stop_sequence": None}, "usage": usage})
            ev("message_stop", {})
        except (BrokenPipeError, ConnectionResetError):
            pass


ap = argparse.ArgumentParser()
ap.add_argument("--port", type=int, default=18901); ap.add_argument("--host", default="127.0.0.1"); ap.add_argument("--log"); ap.add_argument("--dump")
ap.add_argument("--fast", action="store_true", help="no pauses"); ap.add_argument("--root", help="project folder, when it can't be read from the prompt")
ap.add_argument("--limit-after", type=int, help="after so many requests the plan is used up"); ap.add_argument("--most", type=int, help="refuse a request when so many are being answered")
ap.add_argument("--script", help="JSON: {prompt marker: [[text, [[op, args], ...]], ...]}")
ARGS = ap.parse_args()
Handler.room = threading.Semaphore(ARGS.most or 1)
if ARGS.script: EXTRA.update({k.lower(): [(t, [tuple(x) for x in acts]) for t, acts in v] for k, v in json.load(open(ARGS.script)).items()})
if __name__ == "__main__": ThreadingHTTPServer((ARGS.host, ARGS.port), Handler).serve_forever()
