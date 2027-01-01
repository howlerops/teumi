"""Offline tests of bench.py: python3 evals/deepswe/test_bench.py (no Docker, no agent, no network)."""
import argparse
import json
import os
import re
import stat
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
TMP = os.path.realpath(tempfile.mkdtemp(prefix="bench-test-"))
os.environ["TEUMI_BENCH_DIR"] = os.path.join(TMP, "root")
sys.path.insert(0, HERE)
import bench  # noqa: E402

# Runs `docker exec ... CONTAINER command` here instead, in the folder TEST_APP stands for /app.
FAKE_DOCKER = """#!%s
import os, subprocess, sys
a = sys.argv[2:]
cwd = os.environ["TEST_APP"]
while a[0].startswith("-"):
    if a[0] == "-w": cwd = a[1].replace("/app", cwd, 1); a = a[2:]
    elif a[0] == "-e": k, v = a[1].split("=", 1); os.environ[k] = v; a = a[2:]
    else: a = a[1:]
os.chdir(cwd)
if a[1] == "setsid": sys.exit(subprocess.run(a[3:], start_new_session=True).returncode)
os.execvp(a[1], a[1:])
"""


def row(task, agent, outcome="solved", rnd=1, **kw):
    r = dict(task=task, agent=agent, round=rnd, outcome=outcome, version="1.0.0", model="claude-opus-5-6", effort="high", seconds=600, asleep=0, files=3, added=10, removed=2,
             graded=True, new=[5, 5], old=[7, 7], turns=9, tools=12, retries=0, compactions=0, input=1000, cache_write=0, cache_read=9000, output=500, usd=0.02)
    return dict(r, **kw)


class Bench(unittest.TestCase):
    def test_tasks_are_picked_by_the_start_of_their_names(self):
        tasks = [dict(id=i) for i in ("scc-bounded", "koota-query", "vitest-duration", "koota-second")]
        got = [t["id"] for t in bench.named(tasks, "vitest, koota,koota-q")]
        self.assertEqual(got, ["vitest-duration", "koota-query"])
        for wrong in ("nope", " , "):
            with self.assertRaises(SystemExit):
                bench.named(tasks, wrong)

    def setUp(self):
        self.dir = tempfile.mkdtemp(dir=TMP)

    def put(self, name, rows):
        bench.write(os.path.join(self.dir, name), "".join(json.dumps(r) + "\n" for r in rows))

    def test_tasks_are_complete(self):
        tasks = bench.load_tasks()
        self.assertEqual(len(tasks), 24)
        self.assertEqual(len({t["id"] for t in tasks}), 24)
        for t in tasks:
            self.assertIn(t["lang"], bench.SHIMS)
            self.assertRegex(t["base"], r"^[0-9a-f]{40}$")
        self.assertEqual(len({t["lang"] for t in tasks[:4]}), 4)

    def test_every_agent_goes_first_equally_often(self):
        orders = [bench.order(bench.AGENTS, 1, i) for i in range(12)]
        for place in range(3):
            for a in bench.AGENTS:
                self.assertEqual(sum(o[place] == a for o in orders), 4)
        self.assertNotEqual(bench.order(bench.AGENTS, 1, 0), bench.order(bench.AGENTS, 2, 0))

    def test_reads_claude(self):
        use = lambda i, n: {"type": "assistant", "message": {"id": i, "content": [{"type": "tool_use"}] * n}}
        self.put("output.txt", [use("a", 1), use("a", 1), use("b", 0), {"type": "system", "subtype": "api_retry"},
                                {"type": "user", "message": {"content": [{"type": "tool_result", "is_error": True}, {"type": "tool_result"}]}}, {"type": "user", "message": {"content": "text"}},
                                {"type": "result", "is_error": False, "result": "done", "modelUsage": {"claude-opus-5-6": {"inputTokens": 10, "outputTokens": 20, "cacheReadInputTokens": 30, "cacheCreationInputTokens": 40}}}])
        m = bench.read_claude(self.dir)
        self.assertEqual((m["turns"], m["tools"], m["retries"], m["input"], m["output"], m["cache_read"], m["cache_write"], m["finished"]), (2, 2, 1, 10, 20, 30, 40, True))
        self.assertEqual(m["failed"], 1)
        self.assertAlmostEqual(m["usd"], (10 * 4 + 40 * 5 + 30 * 0.2 + 20 * 20) / 1e6)

    def test_reads_omp_with_its_helpers(self):
        msg = {"message": {"role": "assistant", "model": "claude-opus-5-6", "usage": {"input": 5, "output": 2, "cacheRead": 3, "cacheWrite": 1}, "content": [{"type": "toolCall"}]}}
        self.put("sessions/a.jsonl", [msg, {"message": {"role": "user"}}])
        self.put("sessions/a/helper.jsonl", [msg])
        self.put("output.txt", [{"type": "turn_end", "message": {"stopReason": "error", "errorMessage": "429 usage limit", "content": []}}])
        m = bench.read_omp(self.dir)
        self.assertEqual((m["turns"], m["tools"], m["input"], m["finished"]), (2, 2, 10, False))
        self.assertTrue(bench.LIMIT.search(m["error"]))

    def test_reads_teumi_and_counts_helpers_once(self):
        use = lambda model, i, c, o=2: {"type": "usage", "model": model, "usage": {"input_tokens": i, "output_tokens": o, "cached_input_tokens": c}}
        self.put("sessions/teumi/1.jsonl", [{"type": "task", "text": bench.PROMPT[:60]}, use("claude-opus-5-6", 100, 80), use("subagent (delegate: claude-haiku-5-5)", 50, 0), use("review (claude-haiku-5-5)", 50, 0),
                                          {"type": "message", "message": {"role": "assistant", "content": "All done.", "tool_calls": [{}, {}]}}, {"type": "turn_trace", "failure_label": "end_turn"}])
        self.put("sessions/teumi/2.jsonl", [{"type": "task", "text": "help"}, use("claude-haiku-5-5", 50, 0), use("claude-haiku-5-5", 900, 900, 1), {"type": "tool_result", "outcome": {"is_error": True}}])
        m = bench.read_teumi(self.dir)
        self.assertEqual((m["cache_write"], m["failed"]), (0, 1))
        self.assertEqual((m["input"], m["cache_read"], m["turns"], m["tools"], m["answer"], m["finished"]), (70, 980, 2, 2, "All done.", True))
        # The log ends on the reply to a closing check; what Teumi printed is the answer.
        bench.write(os.path.join(self.dir, "output.txt"), "It is in.\n\nWith tests.\n\nusage per model (estimated)\n  x 1\n")
        self.assertEqual(bench.read_teumi(self.dir)["answer"], "It is in.\n\nWith tests.")

    def test_report_counts_only_tasks_everyone_had(self):
        opts = argparse.Namespace(name="rep")
        rows = [row("t1", a) for a in bench.AGENTS] + [row("t2", "omp", "not solved"), row("t2", "teumi", "usage limit")]
        bench.write(bench.results_file(opts), "".join(json.dumps(r) + "\n" for r in rows))
        bench.report(opts)
        text = bench.tail(os.path.join(bench.ROOT, "rep", "summary.md"), 10 ** 5)
        self.assertIn("| oh-my-pi 1.0.0 | 1 of 1 | 0 | 10 | 9 | 12 | 10k | 500 | not logged | 1k | 90% | 0 | $0.02 | 0 |", text)
        self.assertIn("t2 (round 1)", text)
        self.assertNotIn("usage limit", text)

    def test_box_runs_in_the_container_and_nowhere_else(self):
        app, bin_ = os.path.join(self.dir, "app"), os.path.join(self.dir, "bin")
        os.makedirs(os.path.join(app, "sub"))
        os.makedirs(bin_)
        bench.write(os.path.join(bin_, "docker"), FAKE_DOCKER % sys.executable)
        os.chmod(os.path.join(bin_, "docker"), stat.S_IRWXU)
        old = os.environ["PATH"]
        os.environ.update(PATH=bin_ + os.pathsep + old, TEST_APP=app)
        box = bench.Box("c", app, os.path.join(self.dir, "box.jsonl"))
        try:
            script = os.path.join(self.dir, "box")
            bench.write(script, bench.box_script(self.dir, box.port, box.token))
            run = lambda *a, **kw: subprocess.run([sys.executable, script, *a], stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=30, **kw)
            p = run("sh", "-c", "pwd; echo bad >&2; exit 7", cwd=os.path.join(app, "sub"), stdin=subprocess.DEVNULL)
            self.assertEqual((p.returncode, p.stdout.decode().strip(), p.stderr.decode().strip()), (7, os.path.join(app, "sub"), "bad"))
            self.assertEqual(run("cat", input=b"x" * 200000, cwd=app).stdout, b"x" * 200000)
            self.assertEqual(run("echo a | tr a b", cwd=app, stdin=subprocess.DEVNULL).stdout, b"b\n")
            env = dict(os.environ, GOFLAGS="-v", GO_TOKEN="no", ANTHROPIC_API_KEY="no")
            seen = [bench.PASS_ENV.match(k) and not bench.SECRET.search(k) for k in ("GOFLAGS", "GO_TOKEN", "ANTHROPIC_API_KEY", "PATH")]
            self.assertEqual([bool(x) for x in seen], [True, False, False, False])
            self.assertEqual(run("sh", "-c", "echo $GOFLAGS", cwd=app, env=env, stdin=subprocess.DEVNULL).stdout, b"-v\n")
            wrong = os.path.join(self.dir, "wrong")
            bench.write(wrong, bench.box_script(self.dir, box.port, "guess"))
            self.assertNotEqual(subprocess.run([sys.executable, wrong, "echo", "x"], stdout=subprocess.PIPE, stderr=subprocess.PIPE, cwd=app, stdin=subprocess.DEVNULL).returncode, 0)
            mark = os.path.join(app, "late")
            slow = subprocess.Popen([sys.executable, script, "sh", "-c", "sleep 4; touch late"], cwd=app, stdin=subprocess.DEVNULL)
            time.sleep(1)
            slow.kill()
            slow.wait()
            time.sleep(4.5)
            self.assertFalse(os.path.exists(mark), "a command the agent gave up on must end in the container too")
        finally:
            box.close()
            os.environ["PATH"] = old

    def test_a_hook_gets_this_computers_own_program(self):
        """A plugin's `python3 ~/.claude/plugins/x/hook.py` went to the container, wasn't there, and blocked every tool."""
        home = os.path.join(self.dir, "home")
        run, own, plugin = os.path.join(home, "teumi-bench", "r1"), os.path.join(self.dir, "own"), os.path.join(home, ".claude", "plugins", "p")
        app, bin_ = os.path.join(run, "app"), os.path.join(run, "bin")
        for d in (app, bin_, own, plugin):
            os.makedirs(d)
        for path, text in ((os.path.join(own, "docker"), FAKE_DOCKER % sys.executable), (os.path.join(own, "node"), "#!/bin/sh\necho own \"$@\"\n")):
            bench.write(path, text)
            os.chmod(path, stat.S_IRWXU)
        for path in (os.path.join(plugin, "hook.js"), os.path.join(app, "x.js")):
            bench.write(path, "")
        old = os.environ["PATH"]
        os.environ.update(PATH=own + os.pathsep + old, TEST_APP=app)
        box = bench.Box("c", app, os.path.join(run, "box.jsonl"))
        try:
            bench.write(os.path.join(bin_, "box"), bench.box_script(run, box.port, box.token, home=home))
            os.chmod(os.path.join(bin_, "box"), stat.S_IRWXU)
            os.symlink("box", os.path.join(bin_, "node"))

            def went(words, cwd=app, **env):
                """Whether `node` ran in the container, and what it said."""
                before = box.count
                p = subprocess.run(words, shell=isinstance(words, str), cwd=cwd, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, timeout=30,
                                   env=dict(os.environ, PATH=bin_ + os.pathsep + os.environ["PATH"], **env))
                return box.count > before, p.stdout.decode().strip()

            hook = os.path.join(plugin, "hook.js")
            for words, kw in ((["node", hook], {}), (["node", "--no-warnings", hook, "a"], {}), ("node hook.js", {"cwd": plugin}),
                              ("node -e 1", {"CLAUDE_PROJECT_DIR": app}), ("node x.js", {"TEUMI_TOOL_NAME": "bash"})):
                self.assertEqual(went(words, **kw)[0], False, words)
                self.assertTrue(went(words, **kw)[1].startswith("own"), words)
            for words in ("node x.js", "node -e 1", ["node", os.path.join(app, "x.js")], ["node", "/usr/lib/x.js"]):
                self.assertTrue(went(words)[0], words)
        finally:
            box.close()
            os.environ["PATH"] = old

    def test_an_agents_notes_are_not_part_of_the_change(self):
        new = lambda p: "diff --git a/%s b/%s\nnew file mode 100644\nindex 0000000..1111111\n--- /dev/null\n+++ b/%s\n@@ -0,0 +1 @@\n+diff --git a line of the file\n" % (p, p, p)
        mine = "diff --git a/.claude/settings.json b/.claude/settings.json\nindex 1..2 100644\n--- a/.claude/settings.json\n+++ b/.claude/settings.json\n@@ -1 +1 @@\n-a\n+b\n"
        patch = "".join((new("src/a.py"), new(".omc/state/x.json"), mine, new("pkg/.omc/log"), new("docs/omc/x"))).encode()
        kept = bench.without_state(patch)
        self.assertEqual(kept.decode(), new("src/a.py") + mine + new("docs/omc/x"))
        self.assertEqual(bench.patch_size(kept), {"files": 3, "added": 3, "removed": 1})
        self.assertEqual(bench.without_state(b""), b"")

    def test_again_sets_only_the_named_runs_aside(self):
        opts = argparse.Namespace(name="again", agent="claude", task="ban,kom", tasks=3, rounds=1, agents=bench.AGENTS)
        tasks = [{"id": t} for t in ("bandit-x", "kombu-y", "scc-z")]
        early = dict(outcome="not solved", seconds=50, new=[0, 9], tools=6, failed=6)
        rows = [row(t["id"], a, **(dict(early) if a == "claude" and t["id"] != "scc-z" else {})) for t in tasks for a in bench.AGENTS]
        bench.write(bench.results_file(opts), "".join(json.dumps(r) + "\n" for r in rows))
        folder = os.path.join(bench.ROOT, "again", "r1-bandit-x-claude")
        bench.write(os.path.join(folder, "answer.md"), "blocked")
        summary = lambda: bench.report(opts) or bench.tail(os.path.join(bench.ROOT, "again", "summary.md"), 10 ** 5)
        self.assertIn("- Claude Code on bandit-x (round 1): 0 min, 9 turns, 6 of 6 tool calls failed", summary())
        with self.assertRaises(SystemExit):
            bench.again(argparse.Namespace(**dict(vars(opts), task="ban,nothing")), tasks)
        self.assertEqual(len(list(bench.lines(bench.results_file(opts)))), 9)
        bench.again(opts, tasks)
        self.assertEqual(sorted(k[1:] for k, r in bench.results(opts).items() if r["outcome"] in bench.AGAIN), [("bandit-x", "claude"), ("kombu-y", "claude")])
        self.assertEqual((os.path.exists(folder), os.path.exists(folder + "-aside-1/answer.md")), (False, True))
        self.assertNotIn("Look at these", summary())

    def test_the_mac_fence_reads_right(self):
        was = bench.MAC
        bench.MAC = True
        try:
            cmd = bench.fence(self.dir, "/Users/a b", ["/Users/a b/.claude"])
            text = bench.tail(cmd[2], 10 ** 5)
        finally:
            bench.MAC = was
        self.assertEqual(cmd[:2], ["/usr/bin/sandbox-exec", "-f"])
        rules = text.splitlines()
        self.assertLess(rules.index("(deny file-write*)"), rules.index('(allow file-write* (subpath "/Users/a b/.claude"))'))
        self.assertTrue(rules[rules.index("(deny file-write*)") + 1].startswith("(allow"))
        self.assertIn('(deny file-read* file-write* (subpath "%s"))' % os.path.realpath(bench.SUITE), rules)
        self.assertEqual(text.count("("), text.count(")"))

    def fake_teumi(self, body):
        path = os.path.join(self.dir, "teumi")
        bench.write(path, "#!%s\nimport sys\na = sys.argv[1:]\nhelp_ = '--help' in a\n%s" % (sys.executable, body))
        os.chmod(path, stat.S_IRWXU)
        return path

    # Teumi 0.1.20 with two servers of its own and one from another agent, which shows a second name once the first is out.
    OLD = """
conf = open(a[1]).read() if a[0] == "--config" and TAKEN else ""
rows = [("prod db", "config.toml"), ("web", "config.toml"), ("tracker", "brought in with /sync")]
if '"tracker"' in conf: rows = rows[:2] + [("tracker", "config.toml"), ("tickets", "brought in with /sync")]
if '"tickets"' in conf: rows[3] = ("tickets", "config.toml")
if "teumi-bench-probe" in conf: rows.append(("teumi-bench-probe", "config.toml"))
print("--no-pair" if help_ else "".join("%-20s %-28s %s\\n" % (n, "starts with Teumi", f) for n, f in rows) + "local                untrusted (not started)      .mcp.json\\nold                  not started: it needs X")
"""

    def test_teumi_starts_without_the_users_servers(self):
        path = self.fake_teumi("TAKEN = True" + self.OLD)
        words, names = bench.teumi_alone(path, self.dir)
        self.assertEqual((words, names), (["--config", os.path.join(self.dir, "no-mcp.toml")], ["prod db", "web", "tracker", "tickets"]))
        text = bench.tail(words[1], 10 ** 5)
        self.assertEqual((text.count("command = "), text.count("url = "), bench.PROBE in text), (4, 4, False))
        cmd = bench.agent_command("teumi", path, "do it", self.dir, argparse.Namespace(model="m", effort="high"), words)
        self.assertLess(cmd.index("--config"), cmd.index("--yolo"))
        with self.assertRaisesRegex(RuntimeError, "prod db, web, tracker"):
            bench.teumi_alone(path, self.dir, app=True)

    def test_teumi_does_not_start_when_the_servers_would(self):
        with self.assertRaisesRegex(RuntimeError, "prod db, web, tracker"):  # it ignores our file
            bench.teumi_alone(self.fake_teumi("TAKEN = False" + self.OLD), self.dir)
        with self.assertRaisesRegex(RuntimeError, "nothing was started"):  # it can't say what it would start
            bench.teumi_alone(self.fake_teumi("sys.exit(1)"), self.dir)

    def test_a_newer_teumi_has_a_switch(self):
        body = "print('  --no-mcp' if help_ else '' if a[0] == '--no-mcp' else 'web                  starts with Teumi            config.toml')"
        self.assertEqual(bench.teumi_alone(self.fake_teumi(body), self.dir, app=True), (["--no-mcp"], ["web"]))
        self.assertEqual(bench.teumi_alone(self.fake_teumi("print('no project MCP servers')"), self.dir), ([], []))

    def pulls(self, *answers):
        """bench.pull with a docker that gives these answers in turn: (its error or None, tries, seconds waited, what it printed)."""
        tries, waited, printed = [], [], []
        def docker(cmd, *_, **__):
            self.assertEqual(cmd[:2], ["docker", "pull"])
            tries.append(cmd)
            return answers[min(len(tries), len(answers)) - 1]
        with mock.patch.object(bench, "out", docker), mock.patch.object(bench.time, "sleep", waited.append), \
                mock.patch.object(bench, "say", printed.append), mock.patch.object(bench, "MAC", False):
            try:
                bench.pull("an/image:1")
                error = None
            except RuntimeError as e:
                error = str(e)
        return error, len(tries), waited, "\n".join(printed)

    BUSY = (1, "Error response from daemon: toomanyrequests: Rate exceeded\n")

    def test_a_busy_image_server_is_asked_again_after_a_wait(self):
        error, tries, waited, printed = self.pulls(self.BUSY, self.BUSY, (1, "net/http: TLS handshake timeout"), (0, "an/image:1"))
        self.assertEqual((error, tries, waited), (None, 4, [30, 60, 60, 60]))
        self.assertIn("toomanyrequests: Rate exceeded", printed)
        self.assertIn("waits 30 s and tries again (try 2 of 7)", printed)
        self.assertIn("waits 2 min and tries again (try 4 of 7)", printed)
        self.assertIn("still waiting, 1 min left", printed)

    def test_an_image_server_that_stays_busy_ends_the_tries(self):
        error, tries, waited, _ = self.pulls(self.BUSY)
        self.assertEqual((tries, sum(waited)), (7, sum(bench.WAITS)))
        self.assertLessEqual(max(waited), 60)  # so something new shows every minute
        self.assertIn("failed 7 times", error)
        self.assertIn("Rate exceeded", error)

    def test_what_waiting_cannot_fix_fails_at_once(self):
        for text in ("Error response from daemon: manifest for an/image:1 not found: manifest unknown", "pull access denied for an/image, repository does not exist",
                     "no matching manifest for linux/amd64 in the manifest list entries", "write /var/lib/docker/tmp/x: no space left on device", "not found", "no answer in 3600 s",
                     "Cannot connect to the Docker daemon at unix:///docker.sock. Is the docker daemon running?", "error during connect: Get http://x: connection refused"):
            error, tries, waited, _ = self.pulls((1, text))
            self.assertEqual((tries, waited), (1, []), text)
            self.assertIn(text, error)

    def test_a_download_that_keeps_failing_stops_the_run_and_the_same_command_goes_on(self):
        opts = argparse.Namespace(name="pull-test", agents=("teumi",), only=None)
        task, printed, played, answers = bench.load_tasks()[0], [], [], [self.BUSY] * 7 + [(0, "")]
        def docker(cmd, *_, **__):
            return answers.pop(0) if cmd[1] == "pull" else (1, "")
        def one_run(*_):
            played.append(len(answers))
            return {k: v for k, v in row(task["id"], "teumi").items() if k != "round"}
        with mock.patch.multiple(bench, out=docker, check=lambda o: {"teumi": ("teumi", "1")}, get_suite=lambda: None, prove=lambda t: True, one_run=one_run,
                                 report=lambda o: None, say=printed.append, pause=lambda s: None, free_space=lambda: 100 * bench.GB):
            with self.assertRaises(SystemExit):
                bench.play(opts, [task], 1)
            self.assertEqual(played, [])  # no run began, so no minutes were counted
            self.assertIn("the same command goes on from here", printed[-1])
            bench.play(opts, [task], 1)
        self.assertEqual(played, [0])
        self.assertEqual(len(bench.results(opts)), 1)

    def test_a_usage_limit_stops_the_run_and_only_the_rest_runs_after_it(self):
        opts = argparse.Namespace(name="limit-test", agents=("teumi", "omp"), only=None)
        tasks, played, printed = bench.load_tasks()[:6], [], []
        def one_run(task, name, *_):
            played.append((task["id"], name))
            outcome = "usage limit" if len(played) == 6 else "solved"
            return {k: v for k, v in row(task["id"], name, outcome).items() if k != "round"}
        with mock.patch.multiple(bench, check=lambda o: {a: (a, "1") for a in o.agents}, get_suite=lambda: None, get_image=lambda t: None, prove=lambda t: True, one_run=one_run,
                                 report=lambda o: None, say=printed.append, drop_image=lambda i: None, free_space=lambda: 100 * bench.GB):
            with self.assertRaises(SystemExit):
                bench.play(opts, tasks, 1)
            self.assertEqual(len(played), 6)
            self.assertIn("usage limit", printed[-1])
            bench.play(opts, tasks, 1)
        every = [(t["id"], a) for i, t in enumerate(tasks) for a in bench.order(opts.agents, 1, i)]
        self.assertEqual(played, every[:6] + every[5:])  # the stopped run again, and none that was finished
        self.assertEqual([a for _, a in every[::2]].count("teumi"), 3)  # each goes first on half of the tasks
        self.assertEqual({r["outcome"] for r in bench.results(opts).values()}, {"solved"})

    def test_time_spent_waiting_for_a_limit_is_not_the_agents(self):
        for text in ("You've hit your weekly limit", "Claude usage limit reached"):
            self.assertTrue(bench.STUCK.search(text), text)
        for text in ("429 too many requests, retrying", "rate limit, retry in 5 s"):
            self.assertFalse(bench.STUCK.search(text), text)

    def test_the_summary_names_what_ran(self):
        opts, me = argparse.Namespace(name="builds"), bench.which_build(__file__)
        self.assertRegex(me["build"], r"^[0-9a-f]{8}$")
        rows = [dict(row(t, a), build=a[:1] + "1", kit="k1") for t in ("t1", "t2") for a in ("teumi", "omp")]
        def summary():
            bench.write(bench.results_file(opts), "".join(json.dumps(r) + "\n" for r in rows))
            bench.report(opts)
            return bench.tail(os.path.join(bench.ROOT, "builds", "summary.md"), 10 ** 5)
        text = summary()
        self.assertIn("Versions: Teumi 1.0.0 (build t1), oh-my-pi 1.0.0 (build o1). Kit: k1.", text)
        self.assertIn("Added up over these 2: Teumi 20 min, $0.04; oh-my-pi 20 min, $0.04.", text)
        self.assertNotIn("changed between these runs", text)
        rows[2]["build"] = "t2"
        self.assertIn("Teumi changed between these runs", summary())

    def test_packages_and_builds_stay_on_the_containers_own_disk(self):
        def words(lang, ignored, *folders):
            top = tempfile.mkdtemp(dir=TMP)
            subprocess.run(["git", "init", "-q", top], check=True)
            bench.write(os.path.join(top, ".gitignore"), ignored)
            for d in folders:
                os.makedirs(os.path.join(top, d))
            return bench.own_disk({"lang": lang}, "L", top, ["/here"])
        self.assertEqual(words("typescript", "node_modules\n", "node_modules", "target"),
                         (["-v", "L-node_modules:/app/node_modules", "-v", "L-node_modules:/here/node_modules"], ["node_modules"]))
        self.assertEqual(words("rust", "/target/\n")[1], ["target"])  # cargo has not built there yet
        self.assertEqual(words("rust", "")[1], [])  # git would show it, so it can be part of a change
        self.assertEqual(words("go", "node_modules\ntarget\n")[1], [])
        self.assertIn("own copy of `node_modules`", bench.told(["node_modules"]))
        self.assertEqual(bench.told([]), "")
        self.assertNotIn("{", bench.PROMPT.format(own="", shims="go", box="/b", task="x"))

    def test_waits_shows_what_stood_in_line_and_no_command(self):
        top = tempfile.mkdtemp(dir=TMP)
        call = lambda n, cmd, **more: {"id": "c%d" % n, "name": "bash", "arguments": dict(command=cmd, **more)}
        done = lambda n, secs, text: {"type": "tool_result", "call_id": "c%d" % n, "outcome": {"content": text, "meta": {"timing": {"wall_us": secs * 10 ** 6}}}}
        teumi = [{"type": "task", "text": "The project is in the current folder. SECRET-TASK"},
                 {"type": "message", "message": {"role": "assistant", "tool_calls": [call(1, "go test ./SECRET", timeout_ms=600000), call(2, "go vet ./... 2>&1")]}},
                 done(1, 180, "still running, but silent for 180 s, with no CPU used for it on this computer; moved"), done(2, 60, "ok"),
                 {"type": "message", "message": {"role": "user", "content": "[background command bg1 ended by a signal, after 308s] `SECRET`"}},
                 {"type": "message", "message": {"role": "assistant", "tool_calls": [call(3, "./SECRET.sh", independent=True), call(4, "python3 SECRET.py", independent=True)]}}, done(3, 60, ""), done(4, 120, "")]
        said = lambda at, role, **more: {"type": "message", "timestamp": "2026-12-29T21:%s.000Z" % at, "message": dict(role=role, **more)}
        omp = [said("00:00", "assistant", content=[{"type": "toolCall", "id": i, "name": "bash", "arguments": {"command": "go test ./" + i}} for i in "ab"]),
               said("01:00", "toolResult", toolCallId="a", content=[]), said("02:00", "toolResult", toolCallId="b", content=[])]
        for name, where, rows in (("teumi", "sessions/teumi", teumi), ("omp", "sessions", omp)):
            run = os.path.join(top, "r1-one-" + name)
            os.makedirs(os.path.join(run, where))
            bench.write(os.path.join(run, where, "s.jsonl"), "".join(json.dumps(r) + "\n" for r in rows))
            bench.write(os.path.join(run, "change.diff"), "diff --git a/x b/a_test.go\n+++ b/a_test.go\n+one\ndiff --git a/x b/a.go\n+two\n+three\n")
        text = subprocess.run([sys.executable, "-I", os.path.join(HERE, "waits.py"), top], stdout=subprocess.PIPE, check=True, text=True).stdout
        self.assertNotIn("SECRET", text)
        self.assertIn("one-teumi: 4 calls in 2 turns | tool minutes: one by one 7.0, longest of each turn 5.0, with the new rule 5.0, with commands side by side 5.0", text)
        self.assertIn("one-omp: 2 calls in 1 turns | tool minutes: one by one 3.0, longest of each turn 2.0", text)
        self.assertIn("turn 1: test 180s (limit 600 s) given back after silence | check 60s", text)
        self.assertIn("bg1 ended by a signal after 308 s, told in turn 1", text)
        self.assertIn("turn 2: script 60s independent | script 120s independent", text)
        self.assertIn("called independent 2 | lines added: tests 1, other 2", text)

    def test_no_secret_word_is_ever_written_down(self):
        source = bench.tail(os.path.join(HERE, "bench.py"), 10 ** 6)
        self.assertEqual(re.findall(r"environ(?:\.get\(|\[)[\"'][A-Z_]*(?:KEY|TOKEN)[A-Z_]*", source), [])


if __name__ == "__main__":
    unittest.main()
