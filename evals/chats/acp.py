"""Talks to a coding agent the way an editor does: the Agent Client Protocol, JSON lines over its stdin and stdout.

Teumi (`teumi acp`) and oh-my-pi (`omp --mode acp`) both speak it, so both get the same words through the same door,
in one program that stays up for the whole chat. No packages.
"""
import json
import subprocess
import threading
import time

WRITE = "com.howlerops.teumi/instructionWrite"  # Teumi asks before AGENTS.md changes, and only a client that says it answers is asked
STEER = {"teumi": "_com.howlerops.teumi/steer", "omp": "_session/steering"}
DRAWS = "com.howlerops.teumi/ui"  # charts, tables and forms come as they are written, not as markdown
SUMMARY = "com.howlerops.teumi/compact"  # Teumi takes /compact over this door from the version that says so
TAKEN = ("delivered", "injected")  # what each says when a running answer took the word up


class Gone(Exception):
    """The agent's program ended, or refused a request."""


class Agent:
    """One running agent and one conversation with it."""

    def __init__(self, kind, cmd, cwd, env, log, errors):
        self.kind, self.cwd, self.session, self.usual = kind, cwd, None, None
        self.can = {}
        self.log, self.errors = open(log, "a", buffering=1), open(errors, "ab")
        self.p = subprocess.Popen(cmd, cwd=cwd, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self.errors, start_new_session=True)
        self.ids, self.answers, self.cond = 0, {}, threading.Condition()
        self.turn = None  # what the running answer has shown so far
        self.asked, self.pause = 0, None
        threading.Thread(target=self.read, daemon=True).start()

    # -- the wire
    def write(self, message):
        try:
            with self.cond:
                self.log.write(json.dumps({"at": round(time.time(), 3), "to": message}) + "\n")
                self.p.stdin.write(json.dumps(dict(message, jsonrpc="2.0")).encode() + b"\n")
                self.p.stdin.flush()
        except (OSError, ValueError):
            raise Gone("the program has ended")

    def read(self):
        for raw in self.p.stdout:
            try:
                m = json.loads(raw)
            except ValueError:
                continue
            with self.cond:
                if not self.log.closed:
                    self.log.write(json.dumps({"at": round(time.time(), 3), "from": m}) + "\n")
                if "method" in m and "id" in m:
                    reply = self.answer(m)
                elif "method" in m:
                    reply = None
                    if m["method"] == "session/update":
                        self.update(m.get("params", {}).get("update") or {})
                    elif m["method"].startswith("_omp/retry/"):
                        self.waits(m["method"].endswith("start"), str((m.get("params") or {}).get("errorMessage")))
                else:
                    self.answers[m.get("id")], reply = m, None
                self.cond.notify_all()
            if reply:
                try:
                    self.write(reply)
                except Gone:
                    pass
        with self.cond:
            self.answers["gone"] = True
            self.cond.notify_all()

    def answer(self, m):
        """Both run without asking. What still comes is a question about AGENTS.md, and the person of these chats says yes."""
        if m["method"] != "session/request_permission":
            return {"id": m["id"], "error": {"code": -32601, "message": "not supported"}}
        self.asked += 1
        options = m.get("params", {}).get("options") or []
        pick = next((o for o in options if o.get("kind") == "allow_once"), next((o for o in options if str(o.get("kind", "")).startswith("allow")), None))
        return {"id": m["id"], "result": {"outcome": {"outcome": "selected", "optionId": pick["optionId"]} if pick else {"outcome": "cancelled"}}}

    def send(self, method, params):
        with self.cond:
            self.ids += 1
            n = self.ids
        self.write({"id": n, "method": method, "params": params})
        return n

    def wait(self, n, seconds, look=None, every=0.1):
        """The answer to request `n`, or None when the time is up. `look` is called while it waits; a true result ends the wait."""
        end = time.monotonic() + seconds
        while True:
            with self.cond:
                if n in self.answers:
                    return self.answers.pop(n)
                if "gone" in self.answers:
                    raise Gone("the program has ended")
                self.cond.wait(every)
            if look and look():
                return None
            if time.monotonic() > end:
                return None

    def ask(self, method, params, seconds=120):
        m = self.wait(self.send(method, params), seconds)
        if m is None:
            raise Gone("no answer to %s in %d s" % (method, seconds))
        if "error" in m:
            raise Gone("%s: %s" % (method, m["error"].get("message")))
        return m.get("result") or {}

    # -- the conversation
    def open(self, session=None, draws=False):
        hello = self.ask("initialize", {"protocolVersion": 1, "clientInfo": {"name": "teumi-chats", "version": "1"},
                                        "clientCapabilities": {"fs": {"readTextFile": False, "writeTextFile": False}, "terminal": False, "_meta": {WRITE: True, **({DRAWS: True} if draws else {})}}})
        self.can = {**(hello.get("_meta") or {}), **((hello.get("agentCapabilities") or {}).get("_meta") or {})}
        if session:
            self.turn = blank()  # what is told again of the old conversation counts for nothing
            self.ask("session/load", {"sessionId": session, "cwd": self.cwd, "mcpServers": []})
            self.session = session
        else:
            new = self.ask("session/new", {"cwd": self.cwd, "mcpServers": []})
            self.session, self.usual = new["sessionId"], (new.get("modes") or {}).get("currentModeId")
        self.turn = None

    def waits(self, begins, why):
        """The provider makes it wait: a limit, or an overloaded server. Both programs say so and try again by themselves."""
        t = self.turn
        if t is not None and begins and not (t["waits"] and t["waits"][-1]["seconds"] is None):
            t["waits"].append({"why": why[:200], "from": time.monotonic(), "seconds": None})
        elif t is not None and not begins and t["waits"] and t["waits"][-1]["seconds"] is None:
            t["waits"][-1]["seconds"] = round(time.monotonic() - t["waits"][-1]["from"], 1)

    def update(self, u):
        t, kind = self.turn, u.get("sessionUpdate")
        if t is None:
            return
        if kind == "tool_call" and str(u.get("title")).startswith("Waiting: "):  # Teumi shows a wait as a step
            self.pause = u.get("toolCallId")
            return self.waits(True, u["title"])
        if kind == "tool_call_update" and self.pause and u.get("toolCallId") == self.pause:
            if u.get("status") in ("completed", "failed"):
                self.waits(False, "")
            return
        now = time.monotonic()
        if kind == "tool_call" or kind in ("agent_message_chunk", "agent_thought_chunk") and (u.get("content") or {}).get("text"):
            t["first"] = t["first"] or now  # a list of commands or a title comes at once, before the model has said anything
        if kind == "agent_message_chunk":
            text = (u.get("content") or {}).get("text") or ""
            t["said"] += text
            t["last"] += text
        elif kind == "plan":
            t["plan"] = "\n".join(str(e.get("content")) for e in u.get("entries") or [])
        elif kind in ("tool_call", "tool_call_update"):
            call = t["calls"].setdefault(u.get("toolCallId"), {"kind": "", "title": "", "input": "", "status": ""})
            for k in ("kind", "title", "status"):
                call[k] = u.get(k) or call[k]
            if u.get("rawInput"):
                call["input"] = json.dumps(u["rawInput"])
            if kind == "tool_call":
                t["last"] = ""  # what it says after its last step is its answer
                t["said"] += "\n" if t["said"] and not t["said"].endswith("\n") else ""

    def prompt(self, text, pictures=(), seconds=900, look=None):
        """Send a message and wait for the end of the answer: (what came of it, what it showed).

        `look(turn)` runs about ten times a second. When it returns "stop", the answer is stopped as with Esc."""
        self.turn = t = blank()
        blocks = [{"type": "text", "text": text}] + [{"type": "image", "mimeType": "image/png", "data": p} for p in pictures]
        began = time.monotonic()
        n = self.send("session/prompt", {"sessionId": self.session, "prompt": blocks})
        why = []

        def watch():
            word = look(t) if look else None
            if word:
                why.append(word)
            return word
        m = self.wait(n, seconds, watch)
        if m is None:  # stopped by us, or out of time
            why = why or ["time"]
            self.write({"method": "session/cancel", "params": {"sessionId": self.session}})
            m = self.wait(n, 60)
            if m is None:
                raise Gone("it did not stop within 60 s of being asked to")
        t["seconds"] = time.monotonic() - began
        t["first"] = t["first"] - began if t["first"] else t["seconds"]
        if "error" in m:
            t["error"] = json.dumps(m["error"])[:2000]
        t["stop"] = (m.get("result") or {}).get("stopReason", "")
        t["why"] = why[0] if why else ""
        with self.cond:
            self.waits(False, "")
            self.turn = None
        return t

    def word(self, text):
        """Say something while it works, as when you type during an answer. Gives the number to wait for."""
        return self.send(STEER[self.kind], {"sessionId": self.session, "prompt": [{"type": "text", "text": text}]})

    def mode(self, name):
        """Plan only, or work as at the start."""
        self.ask("session/set_mode", {"sessionId": self.session, "modeId": "plan" if name == "plan" else self.usual})

    def close(self):
        try:
            self.p.stdin.close()
        except OSError:
            pass
        try:
            self.p.wait(8)
        except subprocess.TimeoutExpired:
            pass

    def shut(self):
        with self.cond:
            self.log.close()
            self.errors.close()


def blank():
    return {"said": "", "last": "", "plan": "", "calls": {}, "first": None, "seconds": 0.0, "error": "", "stop": "", "why": "", "waits": []}
