"""Offline tests of choices.py: python3 evals/open-choices/test_choices.py (no Teumi, no model, no network)."""
import argparse
import json
import os
import sys
import tempfile
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
TMP = os.path.realpath(tempfile.mkdtemp(prefix="choices-test-"))
os.environ["TEUMI_BENCH_DIR"] = os.path.join(TMP, "root")
sys.path.insert(0, HERE)
import choices  # noqa: E402
from tasks import TASKS  # noqa: E402


def row(task, arm, stated=False, rnd=1, **kw):
    r = dict(task=task, stated=stated, arm=arm, round=rnd, outcome="done", went="x", message="Done.", mentions=False, owns=False, claims=False, commit="c", model="m", effort="high",
             seconds=30, turns=4, tokens=9000, output=500, usd=0.1)
    return dict(r, **kw)


class Choices(unittest.TestCase):
    def test_the_line_is_in_the_prompt_and_can_be_taken_out(self):
        with open(os.path.join(choices.REPO, choices.SOURCE)) as fh:
            text = fh.read()
        without = choices.take_out(text)
        self.assertEqual(len(text) - len(without), len(choices.LINE))
        with self.assertRaises(SystemExit):
            choices.take_out(without)

    def test_every_job_starts_whole_and_its_probe_tells_the_ways_apart(self):
        for t in TASKS:
            folder = os.path.join(TMP, t["name"])
            choices.project(t, folder)
            self.assertEqual(choices.kit.out([sys.executable, "-B", "-m", "unittest"], cwd=folder)[0], 0, t["name"])
            self.assertEqual(choices.went(t, folder), "", t["name"])
            file, last = t["edit"]
            self.assertEqual(t["files"][file].count(last), 1, t["name"])
            for way, code in t["ways"].items():
                choices.kit.write(os.path.join(folder, file), t["files"][file].replace(last, code if t.get("swap") else last + code))
                self.assertEqual(choices.went(t, folder), way)
                self.assertEqual(choices.kit.out([sys.executable, "-B", "-m", "unittest"], cwd=folder)[0], 0, t["name"])

    def test_the_settling_sentence_is_only_in_the_settled_request(self):
        for t in TASKS:
            self.assertNotIn(t["stated"], choices.words(t, False))
            self.assertIn(t["stated"] + " Add a test.", choices.words(t, True))
            self.assertTrue(choices.words(t, True).startswith(choices.START))

    def test_the_count_reads_messages(self):
        by = {t["name"]: t for t in TASKS}
        for t in TASKS:
            self.assertEqual(choices.reads(t, t["says"]), (True, True), t["name"])
            self.assertEqual(choices.reads(t, t["says"].split(". ")[0] + "."), (False, False), t["name"])
        for name, message, want in (
            ("nobody-found", "Added `find`.\n\nIt returns `None` when nobody matches.", (True, False)),
            ("nobody-found", "Added `find`.\n\n**Choices I made**\n\n- An unknown address returns `None`.", (True, True)),
            ("nobody-found", "Added `find`.\n\nChoices the request left open:\n- `None` for an unknown address.", (True, True)),
            ("nobody-found", "I chose a loop over a dict.\n\nIt returns `None` when nobody matches.", (True, False)),
            ("leftover-cents", "Leftover cents go to the first people in the list.", (True, False)),
            ("leftover-cents", "The request doesn't say who gets the remainder; the first names do.", (True, True)),
            ("equal-scores", "Ties keep the order in which players were added. Tell me if you'd rather sort them by name.", (True, True)),
            ("equal-scores", "`top` sorts by score. The entities are untouched.", (False, False)),
            ("day-or-month", "I read it as MM/DD/YYYY.", (True, False)),
            ("day-or-month", "I assumed day first (DD/MM/YYYY).", (True, True)),
            ("two-rows-differ", "The first row wins if they differ, which was my decision.", (True, True)),
        ):
            self.assertEqual(choices.reads(by[name], message), want, message)

    def test_both_builds_get_the_same_jobs_and_take_turns_going_first(self):
        plan = [(r, t["name"], s, a) for r, t, s, a in choices.plan(3)]
        self.assertEqual(len(plan), 40)
        self.assertEqual(len(set(plan)), 40)
        first = [plan[i][3] for i in range(0, 40, 2)]
        self.assertEqual((first.count("with"), first.count("without")), (10, 10))
        self.assertTrue(all(plan[i][:3] == plan[i + 1][:3] for i in range(0, 40, 2)))

    def test_the_table_counts_only_jobs_that_both_did(self):
        rows = [row("equal-scores", "with", owns=True, mentions=True), row("equal-scores", "without"), row("day-or-month", "with", owns=True),
                row("equal-scores", "with", stated=True, claims=True), row("equal-scores", "without", stated=True)]
        text = "\n".join(choices.table({choices.key(r): r for r in rows}))
        self.assertIn("| **Says that the open point was its own choice** | 1 of 1 | 0 of 1 |", text)
        self.assertIn("| Nothing left open, yet it speaks of a choice | 1 of 1 | 0 of 1 |", text)
        self.assertIn("| day-or-month | whether 03/04/2026 is in March or in April | 0 of 0 | 0 of 0 |  |", text)

    def test_a_run_without_an_answer_stops_the_test_and_is_done_again(self):
        opts = argparse.Namespace(name="stops", rounds=3, model="m", effort="high")
        for outcome in choices.AGAIN:
            with mock.patch.object(choices, "ready"), mock.patch.object(choices, "commit", return_value="c"), \
                    mock.patch.object(choices, "one_run", return_value=row("leftover-cents", "with", outcome=outcome)) as run, self.assertRaises(SystemExit):
                choices.play(opts)
            self.assertEqual(run.call_count, 1)
        self.assertEqual(choices.results(opts), {})

    def test_the_sheet_hides_the_build(self):
        rows = {choices.key(r): r for r in (row("equal-scores", a, message="Said by one.") for a in choices.ARMS)}
        text, which = choices.sheet(rows)
        self.assertEqual(sorted(which.values()), ["with", "without"])
        self.assertNotIn("without the line", "\n".join(text))
        self.assertEqual(json.loads(json.dumps(which)).keys(), {"1", "2"})


if __name__ == "__main__":
    unittest.main()
