"""Offline tests of noise.py and of the parts of run.py that a long run leans on:
python3 evals/cross-harness/test_noise.py (no agent, no model, no network)."""
import io
import json
import os
import random
import stat
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
sys.dont_write_bytecode = True
sys.path.insert(0, HERE)
import noise  # noqa: E402
import run  # noqa: E402


def made_up(tasks=44, attempts=6, spread=0.1, fail=(), second=1.0, seed=1):
    """Rows of one build: a run costs 4 cents give or take `spread`, `second` times that in the later half."""
    rng, rows = random.Random(seed), {}
    for t in range(tasks):
        name = "t%02d" % t
        rows[name] = [{"task": name, "config": "c", "attempt": k, "pass": (t, k) not in fail, "wall_s": 20 * rng.gauss(1, spread),
                       "cost_usd": 0.04 * rng.gauss(1, spread) * (second if k > attempts // 2 else 1)} for k in range(1, attempts + 1)]
    return rows


def text(rows, suite=()):
    return "\n".join(noise.report("c", noise.analyse(rows), suite))


class Verdict(unittest.TestCase):
    def test_a_steady_build(self):
        out = text(made_up())
        self.assertIn("VERDICT: steady enough", out)
        self.assertNotIn("To see 10%", out)
        self.assertIn("44 of 44 tasks always passed", out)
        self.assertIn("happens by luck in 0% of comparisons", out)

    def test_a_noisy_build(self):
        out = text(made_up(tasks=6, spread=0.45))
        self.assertIn("VERDICT: too noisy", out)
        self.assertIn("Don't start a loop", out)
        self.assertIn("To see 10%, use about", out)

    def test_a_build_just_within_the_limit_needs_more_attempts_for_a_small_saving(self):
        out = text(made_up(spread=0.35))
        self.assertIn("VERDICT: steady enough", out)
        self.assertIn("To see 10%, use about", out)

    def test_the_luck_limit_is_right_about_new_runs(self):
        # Two fresh sets of three attempts of the same build differ by more than the limit about 5 times in 100.
        limit = noise.analyse(made_up(spread=0.3))["luck"]["cost"]
        over = 0
        for seed in range(400):
            f = noise.analyse(made_up(spread=0.3, seed=1000 + seed), draws=1)["first"]
            over += abs(noise.pct(f[1], f[4])) > limit
        self.assertTrue(6 <= over <= 44, over)

    def test_a_real_change_in_the_second_half_shows(self):
        out = text(made_up(second=1.3))
        self.assertIn("differ by more than luck in: cost", out)
        self.assertNotIn("more than luck in: cost, minutes", out)

    def test_an_unsteady_task_is_named_and_its_false_alarm_counted(self):
        rows = made_up(fail={(3, 1), (3, 2), (3, 5)})
        a = noise.analyse(rows)
        self.assertEqual(a["flips"], ["t03"])
        # 3 of 6 passed: only 1 of the 20 ways puts all three passes first.
        self.assertAlmostEqual(a["false_alarm"], 5.0)
        self.assertIn("t03 (3 of 6)", text(rows))

    def test_an_unfinished_run_gives_no_verdict(self):
        rows = made_up()
        rows["t43"] = rows["t43"][:2]
        out = text(rows)
        self.assertIn("VERDICT: not finished. 1 of 44 tasks", out)
        self.assertNotIn("steady enough", out)

    def test_a_part_of_the_suite_says_so(self):
        self.assertIn("Only 3 of the suite's 5 tasks", text(made_up(tasks=3), ["t%02d" % i for i in range(5)]))

    def test_a_task_out_of_time_stays_out_of_the_cost(self):
        rows = made_up()
        rows["t00"][0].update({"pass": False})
        del rows["t00"][0]["cost_usd"]
        self.assertIn("hit its time limit: t00", text(rows))

    def test_odd_or_too_few_attempts_are_refused(self):
        for n in (1, 2, 5):
            with self.assertRaises(SystemExit):
                noise.analyse(made_up(attempts=n))

    def test_the_file_is_read_and_a_later_row_wins(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "r.jsonl")
            rows = [r for a in made_up(tasks=2).values() for r in a]
            with open(path, "w") as fh:
                fh.writelines(json.dumps(r) + "\n" for r in rows + [dict(rows[0], cost_usd=9.0)])
            config, tasks = noise.load([path])
            self.assertEqual((config, tasks["t00"][0]["cost_usd"], len(tasks["t00"])), ("c", 9.0, 6))
            out = io.StringIO()
            with redirect_stdout(out):
                noise.main([path])
            self.assertIn("VERDICT", out.getvalue())


FAKE = """#!%s
import os, sys
with open(os.environ["CALLS"], "a") as fh: fh.write(" ".join(sys.argv[2:]) + "\\n")
n = len(open(os.environ["CALLS"]).readlines())
if n in eval(os.environ["SILENT"]):
    sys.exit("Error: provider failed: usage limit reached")
print("done\\n\\ntotal  100  20  50  50%%  $0.0400\\n\\nsession: 0-0  (turns: 2, tool calls: 1)")
"""


class LongRun(unittest.TestCase):
    """run.py with a stand-in agent, on one made-up task."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = tmp.name
        for d in ("repo", "hidden"):
            os.makedirs(os.path.join(self.tmp, "tasks", "a", d))
        for name, body in (("repo/x", "1"), ("hidden/h", "1"), ("prompt.txt", "go"), ("check.json", json.dumps(
                {"visible": ["true"], "hidden": ["true"], "typecheck": None, "hidden_dest": "h", "protected": ["x"]}))):
            with open(os.path.join(self.tmp, "tasks", "a", name), "w") as fh:
                fh.write(body)
        self.agent = os.path.join(self.tmp, "agent")
        with open(self.agent, "w") as fh:
            fh.write(FAKE % sys.executable)
        os.chmod(self.agent, os.stat(self.agent).st_mode | stat.S_IXUSR)
        self.calls = os.path.join(self.tmp, "calls")

    def go(self, silent="()", *more):
        argv = ["run.py", "--configs", "modron-pair", "--teumi-bin", self.agent, "--run-id", "r", "--repeat", "6", *more]
        out, code = io.StringIO(), None
        with mock.patch.multiple(run, HERE=self.tmp, TASKS=os.path.join(self.tmp, "tasks"), RUNS=os.path.join(self.tmp, "runs")), \
                mock.patch.object(sys, "argv", argv), mock.patch.dict(os.environ, CALLS=self.calls, SILENT=silent), redirect_stdout(out):
            try:
                run.main()
            except SystemExit as e:
                code = e.code
        with open(self.calls) as fh:
            calls = fh.read().splitlines()
        with open(os.path.join(self.tmp, "results", "r.jsonl")) as fh:
            return code, calls, [json.loads(line) for line in fh]

    def test_it_stops_at_a_limit_and_goes_on_from_there(self):
        code, calls, rows = self.go("(3, 4, 5)")
        self.assertIn("--resume", code)
        self.assertEqual((len(calls), len(rows)), (5, 2))
        code, calls, rows = self.go("()", "--resume")
        self.assertIsNone(code)
        self.assertEqual([r["attempt"] for r in rows], [1, 2, 3, 4, 5, 6])
        self.assertEqual(len(calls), 9)

    def test_one_run_that_broke_off_is_told_and_not_counted(self):
        code, calls, rows = self.go("(2,)")
        self.assertIn("1 runs broke off", code)
        self.assertEqual([r["attempt"] for r in rows], [1, 3, 4, 5, 6])

    def test_no_run_inside_a_cargo_workspace(self):
        with open(os.path.join(self.tmp, "Cargo.toml"), "w") as fh:
            fh.write("[workspace]\n")
        with open(self.calls, "w"), self.assertRaises(FileNotFoundError):  # nothing ran, so there are no results
            self.go()
        self.assertEqual(os.path.getsize(self.calls), 0)
        self.assertNotIn(os.path.realpath(HERE), os.path.realpath(run.RUNS))

    def test_mcp_servers_stay_out_only_when_asked(self):
        _, calls, _ = self.go("()")
        self.assertNotIn("--no-mcp", calls[0])
        _, calls, _ = self.go("()", "--no-mcp")
        self.assertIn("--no-mcp", calls[-1])

    def test_what_counts_as_broken_off(self):
        self.assertFalse(run.broke_off(0, {"turns": 3}, ""))
        self.assertFalse(run.broke_off(1, {"turns": 3}, ""))
        self.assertTrue(run.broke_off(1, {"turns": None}, "Error: not signed in"))
        self.assertFalse(run.broke_off(124, {"turns": None}, "INFO turn start turn=9"))
        self.assertTrue(run.broke_off(124, {"turns": None}, "WARN retry: provider failed with no observed output"))


if __name__ == "__main__":
    unittest.main(warnings="ignore")
