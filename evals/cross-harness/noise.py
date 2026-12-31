"""How much does Teumi move when nothing changes?

  python3 -I noise.py results/<run>.jsonl [--config modron-pair]

Reads a run in which ONE build did every task several times (run.py --repeat 6),
plays the first half of the attempts as "before" and the second as "after", and
says how large a difference has to be before it means anything. Free: it runs no
model.

A luck limit comes from the attempts themselves: each task's attempts are dealt
into two halves at random, 4,000 times (always the same way), and 95 of 100 such
do-nothing comparisons stay within it. It holds for as many attempts a side as one
half has, on the same tasks and model.
"""
import argparse
import collections
import itertools
import json
import math
import os
import random
import sys

COST_LIMIT = 10.0  # percent: the smallest saving worth a change
SURE = (1.96 + 0.84) / 1.96  # a real gap this many luck limits wide crosses the limit 4 times in 5
DRAWS = 4000
TASKS = os.path.join(os.path.dirname(os.path.abspath(__file__)), "tasks")


def load(paths, config=None):
    """{task: [row, ...] by attempt} of one config; a later row of the same attempt wins."""
    rows = []
    for p in paths:
        with open(p) as fh:
            rows += [json.loads(line) for line in fh if line.strip()]
    configs = sorted({r["config"] for r in rows})
    if config is None:
        if len(configs) != 1:
            raise SystemExit("name one config with --config: " + (", ".join(configs) or "the file has no runs"))
        config = configs[0]
    tasks = collections.defaultdict(dict)
    for r in rows:
        if r["config"] == config:
            tasks[r["task"]][r.get("attempt", 1)] = r
    if not tasks:
        raise SystemExit("no runs of %s in there (it has: %s)" % (config, ", ".join(configs)))
    return config, {t: [a[k] for k in sorted(a)] for t, a in sorted(tasks.items())}


def split_sums(rows, half):
    """(pass, cost, seconds) of both sides, for every way to deal the attempts into two halves."""
    cells = [(int(bool(r["pass"])), r.get("cost_usd"), r["wall_s"]) for r in rows]
    if any(c[1] is None for c in cells):  # a run that hit its time limit prints no cost
        cells = [(p, 0.0, w) for p, _, w in cells]
    out = []
    for left in itertools.combinations(range(len(cells)), half):
        a = [cells[i] for i in left]
        b = [cells[i] for i in range(len(cells)) if i not in left]
        out.append(tuple(sum(c[k] for c in side) for side in (a, b) for k in range(3)))
    return out


def pct(a, b):
    """How far b is from a, in percent of their mean, so that it reads the same both ways."""
    return 200.0 * (b - a) / (a + b) if a + b else 0.0


def analyse(tasks, draws=DRAWS):
    n = max(len(rows) for rows in tasks.values())
    if n < 4 or n % 2:
        raise SystemExit("needs an even number of attempts, 4 or more (run.py --repeat 6); this has %d" % n)
    half = n // 2
    whole = {t: rows for t, rows in tasks.items() if len(rows) == n}
    splits = {t: split_sums(rows, half) for t, rows in whole.items()}
    # itertools deals the attempts in order, so the first way is "first half, second half".
    first = [sum(s[0][k] for s in splits.values()) for k in range(6)]
    rng = random.Random(0)
    gaps = {"pass": [], "cost": [], "minutes": []}
    for _ in range(draws):
        t = [0.0] * 6
        for s in splits.values():
            for k, v in enumerate(s[rng.randrange(len(s))]):
                t[k] += v
        gaps["pass"].append(abs(t[3] - t[0]))
        gaps["cost"].append(abs(pct(t[1], t[4])))
        gaps["minutes"].append(abs(pct(t[2], t[5])))
    luck = {k: sorted(v)[math.ceil(0.95 * len(v)) - 1] for k, v in gaps.items()}
    calm = 1.0  # chance that no task falls from all passed to a third or fewer, though nothing changed
    for s in splits.values():
        calm *= 1 - sum(x[0] == half and x[3] * 3 <= half for x in s) / len(s)
    return {"n": n, "half": half, "whole": whole, "left_out": sorted(set(tasks) - set(whole)), "splits": splits, "first": first, "luck": luck,
            "false_alarm": 100 * (1 - calm), "no_cost": [t for t, rows in whole.items() if any(r.get("cost_usd") is None for r in rows)],
            "flips": [t for t, rows in whole.items() if 0 < sum(bool(r["pass"]) for r in rows) < n],
            "never": [t for t, rows in whole.items() if not any(r["pass"] for r in rows)]}


def report(config, a, suite=()):
    """The lines to print. `suite`: the names of all tasks there are, to say so when some are not in the run."""
    n, half, f, luck = a["n"], a["half"], a["first"], a["luck"]
    runs, side = len(a["whole"]) * n, len(a["whole"]) * half
    d_cost, d_min = pct(f[1], f[4]), pct(f[2], f[5])
    steady = luck["cost"] <= COST_LIMIT
    out = []
    if not a["whole"] or not f[1] + f[4]:
        return ["VERDICT: none. No task has all its attempts with a cost."]
    if a["left_out"]:
        out.append("VERDICT: not finished. %d of %d tasks lack attempts; run the same command with --resume. So far:" % (
            len(a["left_out"]), len(a["left_out"]) + len(a["whole"])))
    else:
        out.append("VERDICT: %s. By luck alone the same build costs up to %.1f%% more or less than itself, %s the limit of %.0f%%." % (
            "steady enough" if steady else "too noisy", luck["cost"], "within" if steady else "over", COST_LIMIT))
        if not steady:
            out.append("Don't start a loop on this suite with %d attempts a side." % half)
    if not a["left_out"]:
        sure = luck["cost"] * SURE
        out.append("A real saving shows 4 times in 5 from about %.0f%% on.%s" % (
            math.ceil(sure), "" if sure <= COST_LIMIT else " To see %.0f%%, use about %d attempts a side." % (COST_LIMIT, math.ceil(half * (sure / COST_LIMIT) ** 2))))
    absent = sorted(set(suite) - set(a["whole"]) - set(a["left_out"]))
    if absent:
        out.append("Only %d of the suite's %d tasks are in this run, so this holds for those alone." % (len(suite) - len(absent), len(suite)))
    out += ["", "%s, %d tasks x %d attempts = %d runs, $%.2f, %.0f minutes" % (config, len(a["whole"]), n, runs, f[1] + f[4], (f[2] + f[5]) / 60), "",
            "| Same build, twice | Attempts 1 to %d | Attempts %d to %d | Difference | Luck limit |" % (half, half + 1, n), "|---|---|---|---|---|",
            "| Passed, of %d | %d | %d | %+d | %d |" % (side, f[0], f[3], f[3] - f[0], luck["pass"]),
            "| Cost | $%.2f | $%.2f | %+.1f%% | %.1f%% |" % (f[1], f[4], d_cost, luck["cost"]),
            "| Minutes | %.1f | %.1f | %+.1f%% | %.1f%% |" % (f[2] / 60, f[5] / 60, d_min, luck["minutes"]), "",
            "With %d attempts a side, a difference within the luck limit says nothing." % half, ""]
    always = len(a["whole"]) - len(a["flips"]) - len(a["never"])
    out.append("- Room to improve: %d of %d tasks always passed%s." % (always, len(a["whole"]), ", never passed: " + ", ".join(a["never"]) if a["never"] else ""))
    out.append("- Unsteady tasks, passed sometimes: %s." % (", ".join("%s (%d of %d)" % (t, sum(bool(r["pass"]) for r in a["whole"][t]), n) for t in a["flips"]) or "none"))
    out.append("- A task that falls from %d of %d to %d or fewer: happens by luck in %.0f%% of comparisons.%s" % (
        half, half, half // 3, a["false_alarm"], " Run it again before you believe it." if a["false_alarm"] > 5 else ""))
    drift = [k for k, d in (("cost", abs(d_cost)), ("minutes", abs(d_min)), ("pass", abs(f[3] - f[0]))) if d > luck[k]]
    if drift:
        out.append("- The two halves differ by more than luck in: %s. Something changed on the way, such as other work on the computer or a warm cache." % ", ".join(drift))
    if a["no_cost"]:
        out.append("- Left out of the cost, since a run hit its time limit: %s." % ", ".join(a["no_cost"]))
    if a["left_out"]:
        out.append("- Left out, attempts missing: %s." % ", ".join(a["left_out"]))
    out += ["", "| Task | Passed | Cost | Difference | Cheapest to dearest run | Minutes |", "|---|---|---|---|---|---|"]
    for t, rows in a["whole"].items():
        s = a["splits"][t][0]
        costs = [r["cost_usd"] for r in rows if r.get("cost_usd") is not None]
        cost = "| - | - | - |" if t in a["no_cost"] else "| $%.3f, $%.3f | %+.0f%% | $%.3f to $%.3f |" % (s[1], s[4], pct(s[1], s[4]), min(costs), max(costs))
        out.append("| %s | %d, %d %s %.1f, %.1f |" % (t, s[0], s[3], cost, s[2] / 60, s[5] / 60))
    return out


def main(argv=None):
    ap = argparse.ArgumentParser(description="How much Teumi moves when nothing changes")
    ap.add_argument("results", nargs="+", help="results/<run>.jsonl")
    ap.add_argument("--config", help="which config to look at, when the run has several")
    a = ap.parse_args(argv)
    config, tasks = load(a.results, a.config)
    suite = [t for t in os.listdir(TASKS) if not t.startswith("ho-")] if os.path.isdir(TASKS) else []
    print("\n".join(report(config, analyse(tasks), suite)))


if __name__ == "__main__":
    sys.exit(main())
