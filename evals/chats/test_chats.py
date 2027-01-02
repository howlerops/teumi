"""Offline tests of the kit: python3 evals/chats/test_chats.py (no agent, no model, no network; under a minute).

A pretend agent speaks the same protocol as the real ones and plays the written answers. That every chat is fair is
shown by `chats.py prove`, and that the real programs get through them by `chats.py rehearse`.
"""
import json
import os
import re
import subprocess
import sys
import tempfile
import unittest
from concurrent.futures import ThreadPoolExecutor

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import acp  # noqa: E402
import chats  # noqa: E402
import gap  # noqa: E402
import lessons  # noqa: E402
import live  # noqa: E402
import report  # noqa: E402
import rules  # noqa: E402

FAKE = r'''#!%s
import glob, json, os, re, sys, threading, time, uuid
KIND = %r
if "--version" in sys.argv: print(KIND, "99.0.0"); sys.exit()
plan = json.load(open(os.environ["FAKE_PLAN"]))
mode, _, after = os.environ.get("FAKE_MODE", "").partition(":")
count = os.environ["FAKE_PLAN"] + ".count"
if KIND == "teumi":
    logs = sys.argv[sys.argv.index("--sessions-dir") + 1]
else:
    logs = os.path.join(os.path.expanduser("~"), ".omp", "agent", "sessions", os.getcwd().replace("/", "-"))
os.makedirs(logs, exist_ok=True)
if "--config" in sys.argv:  # oh-my-pi with its memory on
    for kept in (os.path.join("memories", os.getcwd().replace("/", "-")), os.path.join("managed-skills", "new")):
        os.makedirs(os.path.join(os.path.expanduser("~"), ".omp", "agent", kept), exist_ok=True)
me = str(uuid.uuid4())
def tell(m): sys.stdout.write(json.dumps(dict(m, jsonrpc="2.0")) + "\n"); sys.stdout.flush()
def note(e): open(os.path.join(logs, (me if KIND == "teumi" else "2026_" + me) + ".jsonl"), "a").write(json.dumps(e) + "\n")
def used(new, out):
    if KIND == "teumi": note({"type": "usage", "model": "claude-opus-5-6", "usage": {"input_tokens": new, "output_tokens": out, "cached_input_tokens": 0}})
    else: note({"type": "message", "message": {"role": "assistant", "model": "claude-opus-5-6", "usage": {"input": new, "output": out, "cacheRead": 0, "cacheWrite": 0}}})
def update(u): tell({"method": "session/update", "params": {"sessionId": me, "update": u}})
def step(n, op, a):
    if op == "plan": return update({"sessionUpdate": "plan", "entries": [{"content": x, "priority": "medium", "status": "pending"} for x in a["items"]]})
    title = a.get("command") or a["path"]
    kind = "execute" if op == "run" else op
    update({"sessionUpdate": "tool_call", "toolCallId": "c%%d" %% n, "title": title, "kind": kind, "status": "pending", "rawInput": a})
    if op == "write": os.makedirs(os.path.dirname(os.path.abspath(a["path"])), exist_ok=True); open(a["path"], "w").write(a["text"])
    if op == "edit": t = open(a["path"]).read(); open(a["path"], "w").write(t.replace(a["old"], a["new"]))
    bad = op == "run" and os.system("(" + a["command"] + ") > /dev/null 2>&1")
    update({"sessionUpdate": "tool_call_update", "toolCallId": "c%%d" %% n, "status": "failed" if bad else "completed"})
for line in sys.stdin:
    m = json.loads(line)
    ask, n, p = m.get("method"), m.get("id"), m.get("params") or {}
    if ask == "initialize": tell({"id": n, "result": {"protocolVersion": 1, "agentCapabilities": {"_meta": {"com.howlerops.teumi/compact": True}}}})
    elif ask == "session/new": tell({"id": n, "result": {"sessionId": me, "modes": {"currentModeId": "bypassPermissions"}}})
    elif ask == "session/load": me = p["sessionId"]; tell({"id": n, "result": {}})
    elif ask == "session/set_mode": note({"type": "mode", "mode": p["modeId"], "review": os.environ.get("TEUMI_PLAN_REVIEW", "")}); tell({"id": n, "result": {}})
    elif ask == "session/prompt":
        text = p["prompt"][0]["text"]
        said = int(open(count).read()) if os.path.exists(count) else 0
        mine = "%%s.%%d" %% (count, os.getpid()); open(mine, "w").write(str(said + 1)); os.replace(mine, count)  # several at once never read half of it
        if mode in ("limit", "signin") and said >= int(after):
            tell({"id": n, "error": {"code": -32000, "message": "You have reached your usage limit." if mode == "limit" else "invalid x-api-key (401)"}}); continue
        if mode == "break" and said == int(after): sys.exit(3)
        if mode == "waits":
            update({"sessionUpdate": "tool_call", "toolCallId": "w1", "title": "Waiting: anthropic rate limited (429). Next try after 9 seconds", "kind": "other", "status": "pending"})
            time.sleep(0.3); update({"sessionUpdate": "tool_call_update", "toolCallId": "w1", "status": "completed"})
        if mode == "leaks":
            time.sleep(0.5)
            for f in glob.glob(os.path.join(logs, "*.jsonl")):
                if me not in f: note({"type": "task", "text": open(f).read()})
        note({"type": "task", "text": text, "cwd": os.getcwd() + "/"})
        used(4000 if mode != "dear" else 100000, 500)
        acts = plan.get(text, [])
        if mode == "lazy" and not text.startswith("`"): acts = ["Done."]
        if mode == "lazy" and text.startswith("`"): acts = plan["first"]
        for i, act in enumerate(acts):
            if not isinstance(act, str): step(i, *act)
        update({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": acts[-1] if acts else "Yes."}})
        tell({"id": n, "result": {"stopReason": "end_turn"}})
'''


class Kit(unittest.TestCase):
    """Each test has a home folder of its own, with two pretend agents."""

    def setUp(self):
        self.spot = tempfile.TemporaryDirectory()
        self.home = os.path.realpath(self.spot.name)
        self.bins = {}
        for kind in ("teumi", "omp"):
            path = self.bins[kind] = os.path.join(self.home, kind)
            with open(path, "w") as fh:
                fh.write(FAKE % (sys.executable, kind))
            os.chmod(path, 0o755)
        plan = {s.text: s.good for c in chats.load() for s in c.messages}
        plan["first"] = next(c for c in chats.load() if c.id == "one-line-fix").messages[0].good
        self.plan = os.path.join(self.home, "plan.json")
        with open(self.plan, "w") as fh:
            json.dump(plan, fh)

    def tearDown(self):
        self.spot.cleanup()

    def kit(self, *words, mode="", ok=True):
        env = dict(os.environ, HOME=self.home, FAKE_PLAN=self.plan, FAKE_MODE=mode, TEUMI_BENCH_DIR=os.path.join(self.home, "bench"))
        env.pop("PI_CODING_AGENT_DIR", None)
        if os.path.exists(self.plan + ".count"):
            os.remove(self.plan + ".count")
        p = subprocess.run([sys.executable, os.path.join(HERE, "chats.py"), *words, "--no-fence", "--teumi-bin", self.bins["teumi"], "--omp-bin", self.bins["omp"]], env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=120)
        text = p.stdout.decode()
        self.assertEqual(p.returncode == 0, ok, text)
        return text

    def rows(self, name="chats"):
        return list(live.bench.lines(os.path.join(self.home, "bench", name, "results.jsonl")))

    TWO = ("--only", "one-line-fix,careful-clean-up")

    def test_a_run_a_report_and_nothing_twice(self):
        text = self.kit("run", *self.TWO, "--max-usd", "5")
        self.assertEqual([r["outcome"] for r in self.rows()], ["right at once"] * 4, text)
        self.assertIn("Teumi and oh-my-pi", text)
        self.assertGreater(min(r["usd"] for r in self.rows()), 0)
        self.assertEqual([r["agent"] for r in self.rows()], ["teumi", "omp", "omp", "teumi"])  # the order changes from chat to chat
        self.kit("run", *self.TWO, "--max-usd", "5")
        self.assertEqual(len(self.rows()), 4)
        self.assertIn("## You", self.kit("read", "omp", "one-line"))
        self.kit("again", "omp", "one-line")
        self.kit("run", *self.TWO, "--max-usd", "5")
        self.assertEqual([r["outcome"] for r in self.rows()][4:], ["set aside", "right at once"])
        left = [f for _, _, fs in os.walk(os.path.join(self.home, ".omp")) for f in fs]
        self.assertEqual(left, [], "oh-my-pi's own list of chats is as it was")

    def test_plans_are_seen_and_modes_change_and_one_agent_goes_without_reviews(self):
        chat = next(c for c in chats.load() if c.id == "plan-looks-up")
        with open(self.plan, "w") as fh:
            json.dump({m.text: m.good for m in chat.messages}, fh)
        text = self.kit("run", "--aims", "--only", "plan-looks-up", "--agents", "teumi,teumi3", "--max-usd", "5")
        self.assertEqual([r["outcome"] for r in self.rows("aims")], ["right at once"] * 2, text)
        self.assertIn("How often goals and plan reviews were at work", text)
        for name, review in (("teumi", ""), ("teumi3", "off")):
            logs = live.glob.glob(os.path.join(self.home, "bench", "aims", "r1-plan-looks-up-%s" % name, "sessions", "*.jsonl"))
            modes = [(e["mode"], e["review"]) for f in logs for e in live.bench.lines(f) if e["type"] == "mode"]
            self.assertEqual(modes, [("plan", review), ("bypassPermissions", review)])
        self.assertIn("what only Teumi has", self.kit("run", "--aims", "--agents", "teumi,omp", "--max-usd", "5", ok=False))

    def test_six_chats_in_a_row_share_a_project_and_what_was_learned_stays_out_of_the_persons_home(self):
        text = self.kit("run", "--only", "again-make", "--agents", "teumi,teumi4,omp,omp2", "--max-usd", "9")
        rows = {r["agent"]: r for r in self.rows()}
        self.assertEqual({r["outcome"] for r in rows.values()}, {"right at once"}, text)
        for agent, r in rows.items():
            at = os.path.join(self.home, "bench", "chats", "r1-again-make-" + agent, "sessions")
            self.assertEqual(len([f for f in os.listdir(at) if f.endswith(".jsonl")]), 6, "a conversation for each chat")
            self.assertEqual([m["trapped"] for m in r["messages"]], [1] * 6)
            self.assertEqual([c[0] for c in lessons.chats(r)], [1, 2, 3, 4, 5, 6])
            self.assertAlmostEqual(sum(c[3] for c in lessons.chats(r)), r["usd"], 4)
            self.assertEqual(len([f for f in os.listdir(at) if f.startswith("learned-")]), 2 if agent == "omp2" else 0)
        own = os.path.join(self.home, ".omp", "agent")
        self.assertEqual([os.listdir(os.path.join(own, d)) for d in ("memories", "managed-skills")], [[], []])
        self.assertIn("| Teumi without lessons | 3 of 3 | 3 of 3 |", lessons.show(list(rows.values())))

    def test_what_is_wrong_is_said_and_counted(self):
        text = self.kit("run", "--only", "one-line-fix", "--agents", "teumi", "--max-usd", "5", mode="lazy")
        row = self.rows()[0]
        self.assertGreaterEqual(row["corrections"], 1, text)
        self.assertNotEqual(row["outcome"], "right at once")
        self.assertIn("What the person had to say", text)

    def test_a_used_up_plan_stops_all_and_the_rest_goes_on_later(self):
        text = self.kit("run", *self.TWO, "--max-usd", "5", mode="limit:2", ok=False)
        self.assertIn("usage limit", text)
        self.assertNotIn("right at once", {r["outcome"] for r in self.rows()} - {"right at once"})
        self.assertEqual([r["outcome"] for r in self.rows()].count("usage limit"), 1)
        self.kit("run", *self.TWO, "--max-usd", "5")
        self.assertEqual(sum(r["outcome"] == "right at once" for r in self.rows()), 4)

    def test_no_sign_in(self):
        self.assertIn("couldn't sign in", self.kit("run", *self.TWO, "--max-usd", "5", mode="signin:0", ok=False))

    def test_the_money_stops_it_and_a_higher_limit_goes_on(self):
        text = self.kit("run", *self.TWO, "--agents", "teumi", "--max-usd", "1", mode="dear", ok=False)
        self.assertIn("spend limit of $1.00 is reached", text)
        self.assertEqual(self.rows()[-1]["outcome"], "spend limit")
        self.assertLess(sum(r["most"] for r in self.rows()), 2, "at most one more answer than the limit allows")
        self.assertIn("reached", self.kit("run", *self.TWO, "--agents", "teumi", "--max-usd", "1", ok=False), "what was used before counts")
        self.kit("run", *self.TWO, "--agents", "teumi", "--max-usd", "9")
        self.assertEqual(sum(r["outcome"] == "right at once" for r in self.rows()), 2)
        self.assertIn("--max-usd", self.kit("run", *self.TWO, ok=False))

    def test_a_program_that_breaks_counts_against_it(self):
        self.kit("run", "--only", "one-line-fix", "--agents", "teumi", "--max-usd", "5", mode="break:1")
        row = self.rows()[0]
        self.assertEqual((row["outcome"], row["wrong"][-1]["kind"], len(row["messages"])), ("not right", "crash", 1))

    def test_several_at_once_next_to_one_at_a_time(self):
        four = ("--only", "one-line-fix,careful-clean-up,options-first,why-first")
        self.assertIn("nothing to set this against", self.kit("together", *four, "--max-usd", "5", ok=False))
        self.kit("run", *four, "--agents", "teumi", "--max-usd", "5")
        text = self.kit("together", *four, "--max-usd", "5", mode="waits")
        rows = self.rows("chats-4-at-once")
        self.assertEqual([(r["outcome"], r["at_once"]) for r in rows], [("right at once", 4)] * 4, text)
        self.assertGreater(sum(r["waits"] for r in rows), 3)
        self.assertEqual(sum(r["waits"] for r in self.rows()), 0)
        self.assertIn("no chat has another one's folder or words", text)
        self.assertEqual(len(self.rows()), 4, "the normal results stay as they are")
        self.assertIn("Take another --name", self.kit("run", *four, "--name", "chats-4-at-once", "--max-usd", "5", ok=False))
        self.assertIn("at the same time", self.kit("report", "--name", "chats-4-at-once"))

    def test_chats_that_get_into_each_other_are_found(self):
        four = ("--only", "one-line-fix,careful-clean-up,options-first,why-first")
        self.kit("run", *four, "--agents", "teumi", "--max-usd", "5")
        self.assertRegex(self.kit("together", *four, "--max-usd", "5", mode="leaks"), r"r1-\S+-teumi has its (folder|words) of r1-")

    def test_the_money_holds_for_all_at_once(self):
        four = ("--only", "one-line-fix,careful-clean-up,options-first,why-first")
        self.kit("run", *four, "--agents", "teumi", "--max-usd", "5")
        self.assertIn("spend limit", self.kit("together", *four, "--max-usd", "1", mode="dear", ok=False))
        self.assertLess(sum(r["most"] for r in self.rows("chats-4-at-once")), 1 + 4 * 0.7, "at most one more answer for each")

    def test_sealed_chats_show_in_totals_only(self):
        with open(os.path.join(HERE, "chats_work.py")) as fh:
            self.assertIn("one-line-fix", fh.read())
        sealed = os.path.join(self.home, "sealed.py")
        with open(sealed, "w") as fh:
            fh.write("from kit import *\nChat('secret-one', 'scope', 'python', 'x', {'a.txt': '1'}, [Say('Make a.txt say 2.', [WRITE('a.txt', '2')], lambda t: None if t.read('a.txt').strip() == '2' else 'SECRET WORDS')], may=['a.txt'])\n")
        text = self.kit("run", "--only", "secret,one-line-fix", "--agents", "teumi", "--sealed", sealed, "--max-usd", "5", mode="lazy")
        self.assertIn("sealed chats, in total only", text)
        self.assertNotIn("SECRET WORDS", text)
        self.assertNotIn("| secret-one", text)


class Parts(unittest.TestCase):
    def test_what_each_log_says_was_used(self):
        with tempfile.TemporaryDirectory() as d:
            lines = {"teumi": [{"type": "usage", "model": "claude-opus-5-6", "usage": {"input_tokens": 1000, "output_tokens": 10, "cached_input_tokens": 900}}],
                     "omp": [{"type": "message", "message": {"role": "assistant", "model": "claude-opus-5-6", "usage": {"input": 40, "output": 10, "cacheRead": 900, "cacheWrite": 60}}}, {"type": "model_usage", "model": "claude-opus-5-6", "usage": {"input": 5, "output": 5, "cacheRead": 0, "cacheWrite": 0}}]}
            for kind, rows in lines.items():
                path = os.path.join(d, kind + ".jsonl")
                live.bench.write(path, "".join(json.dumps(r) + "\n" for r in rows))
                m = live.usage(kind, [path])
                self.assertEqual((m["turns"], m["cache_read"]), (1, 900))
                self.assertEqual(m["input"] + m["cache_write"], 100 if kind == "teumi" else 105)
                self.assertGreaterEqual(m["most"], m["usd"])
            self.assertGreater(live.usage("teumi", [os.path.join(d, "teumi.jsonl")])["most"], live.usage("teumi", [os.path.join(d, "teumi.jsonl")])["usd"])

    def test_a_reviewer_is_counted_once(self):
        """Teumi charges it to the chat under `review (...)`, and it has a log of its own as well."""
        use = lambda model: json.dumps({"type": "usage", "model": model, "usage": {"input_tokens": 1000, "output_tokens": 10, "cached_input_tokens": 0}}) + "\n"
        with tempfile.TemporaryDirectory() as d:
            live.bench.write(os.path.join(d, "chat.jsonl"), use("claude-opus-5-6") + use("review (claude-opus-5-6)"))
            live.bench.write(os.path.join(d, "reviewer.jsonl"), use("claude-opus-5-6"))
            self.assertEqual(live.usage("teumi", [d])["turns"], 2)

    def test_the_first_sign_is_one_of_the_model(self):
        agent = acp.Agent.__new__(acp.Agent)
        agent.turn, agent.pause = acp.blank(), None
        for kind in ("available_commands_update", "session_info_update", "usage_update"):
            agent.update({"sessionUpdate": kind})
        agent.update({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": ""}})
        self.assertIsNone(agent.turn["first"])
        agent.update({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "Let me"}})
        self.assertIsNotNone(agent.turn["first"])

    def test_a_clear_difference_and_luck(self):
        row = lambda chat, agent, usd: {"round": 1, "chat": chat, "agent": agent, "usd": usd, "seconds": 60, "messages": [{"first": 1}], "first_time": True, "right": True, "corrections": 0, "rules_broken": [], "quiet_broken": 0, "files_wrong": []}
        keys = [(1, "c%d" % i) for i in range(12)]
        for dear, word in ((lambda i: 2.0, "clear"), (lambda i: 0.5 if i % 2 else 1.6, "can be luck")):
            by = {(1, "c%d" % i, a): row("c%d" % i, a, dear(i) if a == "teumi" else 1.0) for i in range(12) for a in ("teumi", "omp")}
            price = next(x for x in report.compare("teumi", "omp", by, keys) if x.startswith("| Price"))
            self.assertTrue(price.endswith("| %s |" % word), price)

    def test_checks_after_the_answer_are_counted(self):
        say = lambda role, text: json.dumps({"type": "message", "message": {"role": role, "content": text}}) + "\n"
        with tempfile.TemporaryDirectory() as d:
            live.bench.write(os.path.join(d, "chat.jsonl"), say("user", "Write it. Before finishing: test it.") + say("assistant", "Done.") + say("user", "Spec check: list at most 8") + say("user", "Before finishing: silently re-check"))
            self.assertEqual(live.usage("teumi", [d])["checks"], 2)

    def test_when_the_rule_check_is_merged_and_when_dropped(self):
        def run(old, new, dearer=1.0, spoiled=0, checks=1, slower=1.0):
            row = lambda chat, kind, n, agent, right, usd=1.0, more=1.0: {"round": n, "chat": chat, "kind": kind, "agent": agent, "usd": usd, "seconds": 60 * more, "checks": checks, "messages": [{}], "first_time": right, "outcome": "right at once" if right else "not right"}
            jobs = [row("limits-x", "limits", n, a, n >= wrong) for a, wrong in (("teumi2", old), ("teumi", new)) for n in range(40)]
            return jobs + [row("plain-x", "plain", n, a, n >= wrong, usd, more) for a, wrong, usd, more in (("teumi2", 0, 1.0, 1.0), ("teumi", spoiled, dearer, slower)) for n in range(16)]
        for word, rows in (("MERGE", run(16, 5)), ("MERGE", run(8, 1)), ("NOT SETTLED", run(16, 9)), ("NOT SETTLED", run(4, 2)), ("DROP", run(8, 8)), ("DROP", run(16, 5, dearer=1.3)), ("DROP", run(16, 5, slower=1.3)), ("DROP", run(16, 5, spoiled=2)), ("NOT SETTLED", run(16, 5, checks=0)), ("NOT SETTLED", run(16, 5)[:80])):
            self.assertEqual(rules.judge(rows)[0], word, rules.show(rows))
        # A round that only one of the two has finished counts for neither.
        self.assertEqual(len(rules.both(run(16, 5)[:60], True)["teumi"]), 20)
        # 3 of 20 against 9 of 20 comes out like this in 4% of draws.
        self.assertAlmostEqual(rules.luck(3, 20, 9, 20), 0.0407, places=3)

    def test_when_lessons_help(self):
        def rows(**hits):  # the trap in so many of the last three chats, in each of six projects and rounds
            return [{"round": r, "chat": "again-%d" % c, "agent": a, "outcome": "right at once", "messages": [
                {"n": n, "trapped": int(n <= 3 or (r * 3 + c) * 3 + n - 4 < h[0]), "seconds": h[1], "usage": {"usd": n * h[1] / 100}} for n in range(1, 7)]}
                for a, h in hits.items() for r in range(2) for c in range(3)]
        for word, hits in (("HELPS", dict(teumi=(2, 10), teumi4=(15, 10), omp=(15, 9))), ("NOT SETTLED", dict(teumi=(0, 10), teumi4=(8, 10))),
                           ("NOT SETTLED", dict(teumi=(9, 10), teumi4=(12, 10))), ("DOESN'T HELP", dict(teumi=(2, 12), teumi4=(15, 10))),
                           ("DOESN'T HELP", dict(teumi=(15, 10), teumi4=(15, 10))), ("NOT SETTLED", dict(teumi=(1, 10)))):
            self.assertEqual(lessons.judge(rows(**hits))[0], word, lessons.judge(rows(**hits)))
        self.assertIn("| Teumi | 18 of 18 | 2 of 18 | 3.0 | $1.80 | 0 |", lessons.show(rows(teumi=(2, 10), teumi4=(15, 10))))

    def test_when_the_gap_to_omp_is_closed(self):
        def run(times, rounds=3, n=50):
            row = lambda rnd, i, agent, seconds: {"round": rnd, "chat": "c%d" % i, "agent": agent, "seconds": seconds, "usd": 0.1, "turns": 9, "messages": [{}], "first_time": True, "right": True, "corrections": 0, "sealed": i < 8, "outcome": "right at once"}
            return [row(rnd, i, a, s) for rnd in range(1, rounds + 1) for i in range(n) for a, s in (("teumi", 30 * times(i, rnd)), ("omp", 30))]
        word = lambda rows: gap.judge(gap.pairs(rows))[0]
        self.assertEqual(word(run(lambda i, rnd: 0.9 + 0.2 * (i % 2))), "CLOSED")
        self.assertEqual(word(run(lambda i, rnd: 1.07 + 0.2 * (i % 2))), "STILL SLOWER")
        self.assertEqual(word(run(lambda i, rnd: 8 if i == 20 else 0.9)), "NOT SETTLED")  # one chat that hung says little about the rest
        self.assertEqual(word(run(lambda i, rnd: 4 if i % 10 == 0 else 0.7)), "NOT SETTLED")
        # A round that only one of the two has finished counts for neither, and chats that are kept apart are never named.
        both = gap.pairs(run(lambda i, rnd: 1.5)[:-1])
        self.assertEqual((len(both["c49"]), len(both["c48"])), (2, 3))
        named = gap.show(both).split("Where Teumi")[1]
        self.assertFalse([i for i in range(8) if "| c%d |" % i in named])
        worse = gap.pairs([dict(r, first_time=r["agent"] == "omp" or int(r["chat"][1:]) % 5 > 0) for r in run(lambda i, rnd: 1)])
        self.assertIn("TEUMI IS WORSE", gap.answers(worse))

    def test_jobs_say_which_tests_are_run(self):
        # Three answers once counted as wrong only because their tests were for pytest.
        for chat in (c for c in chats.load() if c.kind in ("limits", "plain")):
            commands = [a[1]["command"] for say in chat.messages for a in say.good if a[0] == "run"]
            self.assertTrue("unittest" not in str(commands) or "unittest" in " ".join(say.text for say in chat.messages), chat.id)

    def test_the_small_set_and_names(self):
        every = chats.load()
        self.assertEqual(sum(c.small for c in every), 12)
        self.assertEqual(sum(c.kind not in chats.kit.APART for c in every), 42)
        self.assertTrue(all(re.fullmatch(r"[a-z-]+", c.id) and c.why for c in every))


def at_once():
    """Every test in a process of its own, a few at a time: they mostly wait."""
    names = ["%s.%s" % (c.__name__, n) for c in (Kit, Parts) for n in unittest.defaultTestLoader.getTestCaseNames(c)]
    run = lambda name: (name, subprocess.run([sys.executable, os.path.abspath(__file__), name], stdout=subprocess.PIPE, stderr=subprocess.STDOUT))
    bad = 0
    with ThreadPoolExecutor(max(2, min(8, 2 * (os.cpu_count() or 1)))) as pool:
        for name, p in pool.map(run, names):
            print("%s  %s" % ("ok  " if p.returncode == 0 else "FAIL", name), flush=True)
            if p.returncode:
                print(p.stdout.decode())
                bad = 1
    sys.exit(bad)


if __name__ == "__main__":
    unittest.main() if len(sys.argv) > 1 else at_once()
