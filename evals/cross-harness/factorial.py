"""Full-factorial ablation of modron switches on a representative task subset.

  python3 -I eval/factorial.py --run-id fact1 [--features rev,auto,nocompress,preflight]
  python3 -I eval/factorial.py --analyze fact1

Runs modron-pair with every subset of the feature overlays (2^n configs) on SUBSET,
then reports per-config totals, main effects and pairwise interactions for pass,
cost, turns and wall time.
"""
import argparse
import itertools
import json
import os
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))

# One task per tier, rotating languages, plus extra hard/loop and the long tier.
SUBSET = [
    "go-1-easy", "ts-2-medium", "rust-3-hard", "ts-3-hard", "js-4-harder", "go-5-impossible",
    "ts-6-feature", "rust-7-search", "js-8-sweep", "go-9-loop", "rust-9-loop",
    "ts-L1-bugfarm", "go-L2-port", "ts-L3-build",
]


def configs(features):
    out = []
    for n in range(len(features) + 1):
        for combo in itertools.combinations(features, n):
            out.append("+".join(["modron-pair", *combo]))
    return out


def run(run_id, features):
    cfgs = configs(features)
    cmd = [sys.executable, "-I", os.path.join(HERE, "run.py"), "--configs", ",".join(cfgs),
           "--tasks", ",".join(SUBSET), "--run-id", run_id]
    print(f"{len(cfgs)} configs x {len(SUBSET)} tasks = {len(cfgs) * len(SUBSET)} runs", flush=True)
    subprocess.run(cmd, check=False)


def analyze(run_id, features):
    rows = [json.loads(l) for l in open(os.path.join(HERE, "results", f"{run_id}.jsonl"))]
    metrics = ("pass", "cost_usd", "turns", "wall_s")
    by = {}
    for r in rows:
        feats = frozenset(r["config"].split("+")[1:])
        agg = by.setdefault(feats, {m: 0.0 for m in metrics} | {"n": 0})
        agg["n"] += 1
        for m in metrics:
            agg[m] += float(r.get(m) or 0)
    print("| Config | n | Pass | Est. $ | Turns | Wall s |\n|---|---|---|---|---|---|")
    for feats, a in sorted(by.items(), key=lambda kv: (-kv[1]["pass"], kv[1]["cost_usd"])):
        name = "+".join(sorted(feats)) or "baseline"
        print(f"| {name} | {a['n']} | {a['pass']:.0f} | {a['cost_usd']:.2f} | {a['turns']:.0f} | {a['wall_s']:.0f} |")

    def mean(m, pred):
        vals = [a[m] for f, a in by.items() if pred(f)]
        return sum(vals) / len(vals) if vals else float("nan")

    print("\nMain effects (mean with feature - mean without):\n")
    print("| Feature | " + " | ".join(metrics) + " |\n|---|" + "---|" * len(metrics))
    for f in features:
        cells = [f"{mean(m, lambda s: f in s) - mean(m, lambda s: f not in s):+.2f}" for m in metrics]
        print(f"| {f} | " + " | ".join(cells) + " |")

    print("\nPairwise interactions ((AB - A) - (B - base), averaged over the other features):\n")
    print("| Pair | " + " | ".join(metrics) + " |\n|---|" + "---|" * len(metrics))
    for x, y in itertools.combinations(features, 2):
        cells = []
        for m in metrics:
            both = mean(m, lambda s: x in s and y in s)
            onlyx = mean(m, lambda s: x in s and y not in s)
            onlyy = mean(m, lambda s: y in s and x not in s)
            none = mean(m, lambda s: x not in s and y not in s)
            cells.append(f"{(both - onlyx) - (onlyy - none):+.2f}")
        print(f"| {x} x {y} | " + " | ".join(cells) + " |")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--run-id")
    ap.add_argument("--analyze")
    ap.add_argument("--features", default="rev,auto,nocompress,preflight")
    a = ap.parse_args()
    feats = [f for f in a.features.split(",") if f]
    if a.analyze:
        analyze(a.analyze, feats)
    else:
        run(a.run_id, feats)


if __name__ == "__main__":
    main()
