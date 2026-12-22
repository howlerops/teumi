"""Compare configs across repeated attempts: mean and spread per config, plus
cost-normalised and turn-based metrics.

  python3 -I eval/compare.py eval/results/<run>.jsonl [more.jsonl ...] [--tasks 'ho-*,*-L*']

Per config and attempt it totals pass, $, turns, wall; then reports the mean and
min..max across attempts. Pass per $ = passes / estimated $. Turn-weighted cost
follows TurnCost (arXiv 2610.15093): mean $ per turn and turns per pass.
"""
import collections
import fnmatch
import json
import statistics as st
import sys


def main():
    args = [a for a in sys.argv[1:] if not a.startswith("--")]
    pats = None
    if "--tasks" in sys.argv:
        pats = sys.argv[sys.argv.index("--tasks") + 1].split(",")
        args = [a for a in args if a != sys.argv[sys.argv.index("--tasks") + 1]]
    rows = [json.loads(l) for p in args for l in open(p) if l.strip()]
    if pats:
        rows = [r for r in rows if any(fnmatch.fnmatch(r["task"], p) for p in pats)]
    per = collections.defaultdict(lambda: collections.defaultdict(lambda: collections.Counter()))
    tasks = collections.defaultdict(set)
    for r in rows:
        c = per[r["config"]][r.get("attempt", 1)]
        c["n"] += 1
        c["pass"] += int(bool(r["pass"]))
        for k in ("cost_usd", "turns", "wall_s", "output"):
            c[k] += float(r.get(k) or 0)
        tasks[r["config"]].add(r["task"])

    def fmt(vals, f="{:.0f}"):
        if len(vals) == 1:
            return f.format(vals[0])
        return f"{f.format(st.mean(vals))} ({f.format(min(vals))}..{f.format(max(vals))})"

    print("| Config | Tasks | Attempts | Pass | Est. $ | Turns | Wall s | Pass per $ | Turns per pass |")
    print("|---|---|---|---|---|---|---|---|---|")
    for cfg in sorted(per):
        att = per[cfg]
        passes = [a["pass"] for a in att.values()]
        cost = [a["cost_usd"] for a in att.values()]
        turns = [a["turns"] for a in att.values()]
        wall = [a["wall_s"] for a in att.values()]
        ppd = [a["pass"] / a["cost_usd"] for a in att.values() if a["cost_usd"]]
        tpp = [a["turns"] / a["pass"] for a in att.values() if a["pass"]]
        print(f"| {cfg} | {len(tasks[cfg])} | {len(att)} | {fmt(passes, '{:.1f}')} | {fmt(cost, '{:.2f}')} | "
              f"{fmt(turns)} | {fmt(wall)} | {fmt(ppd, '{:.1f}')} | {fmt(tpp, '{:.2f}')} |")


if __name__ == "__main__":
    main()
