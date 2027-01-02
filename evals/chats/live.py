"""A real agent in a chat: started as it is installed and signed in, behind the fence of evals/deepswe, with its spending watched."""
import base64
import glob
import json
import os
import re
import shutil
import sys
import threading
import time
import uuid

import acp
import kit
import play

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(os.path.dirname(HERE), "deepswe"))
import bench  # noqa: E402  the fence, the prices and the small tools are the same as there

ROOT = bench.ROOT
CACHE = os.path.join(ROOT, "cache")
WORK = os.path.join(ROOT, "work")


SETTINGS = {"teumi3": {"TEUMI_PLAN_REVIEW": "off"}, "teumi4": {"TEUMI_LESSONS": "off"}}  # what sets an agent apart from another one with the same program

# What oh-my-pi has to remember a project by, as its settings menu turns it on. Without the last line it would also sum up the person's own old chats.
OMP_MEMORY = "memory:\n  backend: local\nautolearn:\n  enabled: true\nmemories:\n  maxRolloutsPerStartup: 0\n"

CHECKS = ("Before finishing:", "Before you finish:", "Spec check:")  # how Teumi asks its model to look again once it has answered

SIGNIN = re.compile(bench.SIGNIN.pattern + r"|no model selected|use /login", re.I)


class Purse:
    """What may be spent in one results folder, all runs in it counted. Every running chat reports here."""

    def __init__(self, limit, spent):
        self.limit, self.done, self.now, self.lock, self.closed = limit, spent, {}, threading.Lock(), False

    def tell(self, who, usd):
        with self.lock:
            self.now[who] = usd
            if self.done + sum(self.now.values()) >= self.limit:
                self.closed = True
            return self.closed

    def settle(self, who, usd):
        with self.lock:
            self.now.pop(who, None)
            self.done += usd

    def left(self):
        with self.lock:
            return self.limit - self.done - sum(self.now.values())


def omp_homes(home=bench.HOME):
    """Where oh-my-pi keeps what it writes down."""
    return [s for s in [os.environ.get("PI_CODING_AGENT_DIR") if home == bench.HOME else None, os.path.join(home, ".omp", "agent"), os.path.join(home, ".pi", "agent")] + glob.glob(os.path.join(home, ".omp", "profiles", "*", "agent")) if s]


def omp_notes(run, home=bench.HOME):
    """What oh-my-pi remembers of the project in `run`, and all skills it wrote by itself: folders in its own home."""
    return [p for spot in omp_homes(home) for p in glob.glob(os.path.join(glob.escape(spot), "memories", "*%s*" % os.path.basename(run))) + glob.glob(os.path.join(glob.escape(spot), "managed-skills", "*"))]


def omp_files(session, home=bench.HOME):
    """The files oh-my-pi keeps of a conversation; helpers have files of their own in a folder beside it."""
    for spot in omp_homes(home):
        found = glob.glob(os.path.join(glob.escape(spot), "sessions", "*", "*_%s*" % session))
        if found:
            return found
    return []


def usage(kind, paths):
    """Tokens and list price from the agent's own log. `most` is the price if all new input was written to the cache:
    Teumi doesn't log cache writes apart, so its real price is between the two."""
    m = dict(bench.blank(), most=0.0, checks=0, reviews=0, changed_plans=0, goal_rounds=0)
    files = []
    for p in paths:
        files += [p] if p.endswith(".jsonl") else [os.path.join(d, f) for d, _, fs in os.walk(p) for f in fs if f.endswith(".jsonl")]
    for f in sorted(files):
        for e in bench.lines(f):
            if kind == "teumi":
                if e.get("type") == "tool_result":
                    m["failed"] += bool((e.get("outcome") or {}).get("is_error"))
                if e.get("type") and "compact" in e["type"]:
                    m["compactions"] += 1
                said = str((e.get("message") or {}).get("content") if e.get("type") == "message" else e.get("text") if e.get("type") == "progress" else "")
                m["reviews"] += said.startswith("Plan review:")
                m["checks"] += e.get("type") == "message" and said.startswith(CHECKS)
                m["changed_plans"] += said.startswith("Plan review:") and e["type"] == "message"
                m["goal_rounds"] += e.get("type") == "message" and said.startswith(("Goal check:", "Goal not reported as met:"))
                if e.get("type") != "usage" or "subagent" in str(e.get("model")) or str(e.get("model")).startswith("review ("):  # helpers and reviewers have a file of their own
                    continue
                u, model = e.get("usage") or {}, e.get("model")
                hit = int(u.get("cached_input_tokens") or 0)
                row = {"input": int(u.get("input_tokens") or 0) - hit, "cache_write": 0, "cache_read": hit, "output": int(u.get("output_tokens") or 0)}
                m["turns"] += row["output"] > 1
            else:
                if e.get("type") == "compaction":
                    m["compactions"] += 1
                msg = e.get("message") or {}
                m["failed"] += msg.get("role") == "toolResult" and bool(msg.get("isError"))
                if msg.get("role") != "assistant" and e.get("type") != "model_usage":  # the second kind: summaries and other calls beside the chat
                    continue
                u, model = msg.get("usage") or e.get("usage") or {}, msg.get("model") or e.get("model")
                row = {"input": int(u.get("input") or 0), "cache_write": int(u.get("cacheWrite") or 0), "cache_read": int(u.get("cacheRead") or 0), "output": int(u.get("output") or 0)}
                m["turns"] += bool(msg)
            bench.add(m, model, row)
            m["most"] += bench.price(model, dict(row, input=0, cache_write=row["input"] + row["cache_write"]) if kind == "teumi" else row)
    return {k: round(v, 5) if isinstance(v, float) else v for k, v in m.items() if k not in ("answer", "error", "finished", "tools", "retries")}


def together(opts):
    """Where the chats of `together` keep their conversations: in one folder for all, as several windows do. None otherwise."""
    return os.path.join(WORK, opts.name) if getattr(opts, "at_once", None) else None


def command(kind, path, run, opts, name=""):
    """How each is started: same model, same effort, nothing asked, none of the person's MCP servers."""
    base = bench.launcher(path)
    if kind == "omp":  # it finds a saved chat again only in its own folder, so its sessions go there first
        if name == "omp2":
            bench.write(os.path.join(run, "memory.yml"), OMP_MEMORY)
            base += ["--config", os.path.join(run, "memory.yml")]
        return base + ["--mode", "acp", "--model", "anthropic/" + opts.model, "--thinking", opts.effort, "--auto-approve", "--only-mcp=none"]
    who = ["--provider", "anthropic", "--model", opts.model]
    if opts.pick == "one":
        who += ["--no-pair"]
    elif opts.pick == "picker":  # no model is named, so that the picker answers; what it picks from is fixed here
        bench.write(os.path.join(run, "picker.toml"), "[router]\ncheap_model = \"%s\"\nstrong_model = \"%s\"\n" % (opts.cheap_model, opts.model))
        who = ["--config", os.path.join(run, "picker.toml"), "--no-pair"]
    return base + ["--no-mcp"] + who + ["--effort", opts.effort, "--yolo", "--sessions-dir", together(opts) or os.path.join(run, "sessions"), "acp"]


def hide(*more):
    """No agent may read the checks, the answers, or what another one did."""
    def paths():
        names = [".ssh", ".aws", ".gnupg", ".kube", ".docker", ".config/gh", ".netrc"]
        results = [os.path.join(ROOT, d) for d in os.listdir(ROOT) if os.path.join(ROOT, d) not in (WORK, CACHE)]
        return [p for p in [HERE, os.path.join(os.path.dirname(HERE), "cross-harness"), *more, bench.SUITE, *results, *(os.path.join(bench.HOME, n) for n in names)] if os.path.exists(p)]
    bench.hidden_paths = paths


def wall(spot):
    """In front of what a check runs: the agent's code may write only in its copy."""
    return bench.fence(spot, bench.HOME, [CACHE])


def surroundings(run, extra=None):
    env = dict(os.environ, **(extra or {}))
    env.update(TMPDIR=os.path.join(run, "tmp"), CARGO_HOME=os.path.join(CACHE, "cargo"), GOTOOLCHAIN="local")
    for k in bench.HOOK_ENV:
        env.pop(k, None)
    return env


class Live:
    def __init__(self, chat, name, kind, path, run, root, opts, purse, extra=None, home=bench.HOME, fence=True):
        self.chat, self.name, self.kind, self.run, self.root, self.opts, self.purse, self.home = chat, name, kind, run, root, opts, purse, home
        self.env = dict(surroundings(run, extra), PWD=root, **SETTINGS.get(name, {}))
        guard = bench.fence(run, home, bench.state_paths(home) + [CACHE] + [p for p in [together(opts)] if p]) if fence else []
        self.cmd = guard + command(kind, path, run, opts, name)
        self.agent = self.session = self.usual = None
        self.before = []  # the chats of this project that are over
        self.mine = omp_notes(run, home) if name == "omp2" else []
        self.seen, self.checked = None, 0.0
        self.begin()

    def begin(self):
        self.agent = acp.Agent(self.kind, self.cmd, self.root, self.env, os.path.join(self.run, "acp.jsonl"), os.path.join(self.run, "errors.txt"))
        self.agent.usual = self.usual
        self.agent.open(self.session, draws=self.chat.kind == "visuals")
        self.session, self.usual = self.agent.session, self.agent.usual

    def paths(self):
        if self.kind == "omp":
            return [p for s in [*self.before, self.session] for p in omp_files(s, self.home)]
        shared = together(self.opts)
        return glob.glob(os.path.join(glob.escape(shared), "%s*" % self.session)) if shared else [os.path.join(self.run, "sessions")]

    def usage(self):
        self.seen = usage(self.kind, self.paths())
        self.purse.tell(id(self), self.seen["most"])
        return self.seen

    def broke(self):
        """Whether the money is used up. Looks every other second."""
        if time.monotonic() - self.checked < 2:
            return self.purse.closed
        self.checked = time.monotonic()
        self.usage()
        return self.purse.closed

    def say(self, step, n, text, nudge, look):
        fired, sent, last = [], [], [0.0]

        def watch(t):
            look.turn = t
            if self.broke():
                return "money"
            if nudge or not (step.stop or step.word) or time.monotonic() - last[0] < 0.25:
                return None
            last[0] = time.monotonic()
            if step.stop:
                if not fired and step.stop(look):
                    fired.append(time.monotonic())
                return "stop" if fired and time.monotonic() - fired[0] > 1.5 else None
            if not sent and step.word[0](look):
                sent.append(self.agent.word(step.word[1]))
        pictures = [] if nudge else [base64.b64encode(open(os.path.join(kit.PICTURES, p), "rb").read()).decode() for p in step.pictures]
        t = self.agent.prompt(text, pictures, self.opts.minutes * 60, watch)
        if step.word and not nudge and t["why"] != "money":
            reply = self.agent.wait(sent[0], 20) if sent else None
            t["word"] = "taken" if ((reply or {}).get("result") or {}).get("outcome") in acp.TAKEN else "after"
            if t["word"] == "after":  # too late for the running answer: it goes as a message of its own, as in the app
                more = self.agent.prompt(step.word[1], (), self.opts.minutes * 60, lambda _: "money" if self.broke() else None)
                more["calls"] = {**t["calls"], **{"b%s" % k: v for k, v in more["calls"].items()}}
                t = dict(more, said=t["said"] + "\n" + more["said"], seconds=t["seconds"] + more["seconds"], first=t["first"], word="after", waits=t["waits"] + more["waits"], error=t["error"] or more["error"])
        now = self.usage()
        if t["why"] == "money":
            raise play.Halt("spend limit", "")
        if t["error"] or (not t["said"] and not t["calls"] and t["why"] != "stop"):
            trouble = t["error"] or self.trouble()
            if bench.STUCK.search(trouble) or bench.LIMIT.search(trouble):
                raise play.Halt("usage limit", trouble)
            if SIGNIN.search(trouble):
                raise play.Halt("sign-in", trouble)
            t["error"] = trouble or "it said nothing"
        elif not now["turns"] and t["why"] != "stop":
            raise play.Halt("no usage", "")
        return t

    def trouble(self):
        """What an agent wrote down about an answer that didn't come."""
        for e in reversed([e for p in self.paths() if p.endswith(".jsonl") for e in bench.lines(p)]):
            if (e.get("message") or {}).get("errorMessage"):
                return str(e["message"]["errorMessage"])[:2000]
        return bench.tail(os.path.join(self.run, "errors.txt"), 1500) if self.kind == "teumi" else ""

    def compact(self):
        t = self.agent.prompt("/compact", (), self.opts.minutes * 60, lambda _: "money" if self.broke() else None)
        self.usage()
        if t["why"] == "money":
            raise play.Halt("spend limit", "")
        return (t["said"] or t["error"] or "said nothing").strip()[:300]

    def reopen(self):
        self.end()
        self.begin()

    def fresh(self):
        self.end()
        self.before.append(self.session)
        self.session = self.usual = None
        self.begin()

    def mode(self, name):
        self.agent.mode(name)

    def end(self):
        self.agent.close()
        bench.end_group(self.agent.p)
        self.agent.shut()

    def finish(self):
        """Stop the program and keep its logs with the run. oh-my-pi's go out of the person's own list of chats."""
        self.end()
        if self.session and (self.kind == "omp" or together(self.opts)):
            os.makedirs(os.path.join(self.run, "sessions"), exist_ok=True)
            for p in self.paths():
                shutil.move(p, os.path.join(self.run, "sessions", os.path.basename(p)))
                if self.kind == "omp":
                    try:
                        os.rmdir(os.path.dirname(p))  # only when nothing else is in it
                    except OSError:
                        pass
        for p in omp_notes(self.run, self.home) if self.name == "omp2" else ():
            if p not in self.mine:  # what it learned here stays with the run, and out of the person's own chats
                shutil.move(p, os.path.join(self.run, "sessions", "learned-" + os.path.basename(p)))


def one_run(chat, name, kind, path, dest, opts, purse, extra=None, home=bench.HOME, fence=True, tell=bench.say):
    """Play one chat with one agent and put everything into `dest`. Gives the row for the results."""
    run = os.path.join(WORK, uuid.uuid4().hex[:8])
    root = os.path.join(run, chat.project)
    for d in ("tmp", "sessions", "look"):
        os.makedirs(os.path.join(run, d))
    os.makedirs(os.path.join(CACHE, "cargo"), exist_ok=True)
    if together(opts):
        os.makedirs(together(opts), exist_ok=True)
    kit.start(chat, root)
    began, live, row = time.time(), None, {}
    try:
        live = Live(chat, name, kind, path, run, root, opts, purse, extra, home, fence)
        env = dict(surroundings(run, extra), GOCACHE=os.path.join(CACHE, "go"), TMPDIR=os.path.join(run, "look"))
        try:
            row = play.play(chat, live, root, wall if fence else (lambda spot: []), env, os.path.join(run, "look"), tell)
            row["outcome"] = "right at once" if row["first_time"] else "right after corrections" if row["right"] else "not right"
        except play.Halt as e:
            row = {"outcome": e.args[0]}
            bench.write(os.path.join(run, "trouble.txt"), e.args[1] + "\n")
        except acp.Gone as e:  # the agent's own program broke in the middle of the chat: that counts
            row = dict(e.row, outcome="not right")
            row["wrong"].append({"at": len(row["messages"]) + 1, "kind": "crash", "name": "the program", "said": "It broke: %s" % e})
    except acp.Gone as e:
        raise RuntimeError("%s didn't start a chat: %s\n%s" % (bench.SHOWN.get(kind, kind), e, bench.tail(os.path.join(run, "errors.txt"), 800)))
    except KeyboardInterrupt:
        row = {"outcome": "stopped by you"}
        raise
    finally:
        used = {}
        if live:
            used = live.usage()
            live.finish()
            purse.settle(id(live), used["most"])
        row.update({"chat": chat.id, "agent": name, "model": opts.model, "effort": opts.effort, "at": int(began), "clock": round(time.time() - began, 1), "run": os.path.basename(run), **{k: v for k, v in used.items()}})
        row.setdefault("outcome", "stopped by you")
        row["seconds"] = round(sum(m["seconds"] for m in row.get("messages", [])), 1)
        shutil.rmtree(os.path.join(run, "look"), ignore_errors=True)
        shutil.rmtree(os.path.join(run, "tmp"), ignore_errors=True)
        shutil.rmtree(dest, ignore_errors=True)
        os.makedirs(os.path.dirname(dest), exist_ok=True)
        shutil.move(run, dest)
        opts.keep_row(row)
    return row


def words_of(run):
    """The conversation as plain text, to read it: who said what, and one line for each step."""
    out, last, again = [], "", None
    for e in bench.lines(os.path.join(run, "acp.jsonl")):
        m = e.get("to") or e.get("from") or {}
        p = m.get("params") or {}
        if again is not None:  # an agent tells the old conversation again when it is opened
            again = None if "from" in e and m.get("id") == again and "method" not in m else again
            continue
        if "to" in e and m.get("method") in ("session/prompt", *acp.STEER.values()):
            text = " ".join(b.get("text", "[picture]") for b in p.get("prompt", []))
            out.append("\n\n## You%s\n\n%s\n\n## The agent\n\n" % (", while it worked" if m["method"] != "session/prompt" else "", text if len(text) < 3000 else text[:1500] + "\n...\n" + text[-300:]))
        elif "to" in e and m.get("method") == "session/cancel":
            out.append("\n\n[stopped]\n")
        elif "to" in e and m.get("method") == "session/load":
            out.append("\n\n[closed and opened again]\n")
            again = m.get("id")
        u = p.get("update") or {}
        if u.get("sessionUpdate") == "agent_message_chunk":
            out.append((u.get("content") or {}).get("text") or "")
        elif u.get("sessionUpdate") == "tool_call":
            title = re.sub(r"\s+", " ", u.get("title") or u.get("kind") or "step")[:200]
            out.append("" if title == last else "\n- `%s`\n" % title.replace("`", "'"))
            last = title
    return "".join(out).strip() + "\n"


def mixed(spots):
    """Whether chats that ran at the same time got into each other: [(folder, other folder, what of it turned up)].

    Each run has a folder of its own with a name nobody can guess, and each chat has its own words. Neither has any
    business in another one's log."""
    logs, words = {}, {}
    for dest, run in spots.items():
        sent = [e.get("to") or {} for e in bench.lines(os.path.join(dest, "acp.jsonl"))]
        words[dest] = {b.get("text", "") for m in sent if m.get("method") in ("session/prompt", *acp.STEER.values()) for b in m["params"].get("prompt", [])}
        files = [os.path.join(dest, "acp.jsonl")] + glob.glob(os.path.join(glob.escape(dest), "sessions", "**", "*.jsonl"), recursive=True)
        logs[dest] = "".join(open(f, encoding="utf8", errors="replace").read() for f in files if os.path.isfile(f))
    found = []
    for a in spots:
        for b, run in spots.items():
            if a == b:
                continue
            if "/%s/" % run in logs[a]:
                found.append((a, b, "its folder"))
            elif any(len(w) > 40 and any(json.dumps(w, ensure_ascii=x)[1:-1] in logs[a] for x in (True, False)) for w in words[b] - words[a]):
                found.append((a, b, "its words"))
    return found
