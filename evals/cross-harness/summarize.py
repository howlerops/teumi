"""Markdown tables from eval/results/<run-id>.jsonl.

  python3 -I eval/summarize.py eval/results/<run-id>.jsonl [more.jsonl ...]
"""
import collections
import json
import sys


def pct(a, b):
    return f"{100 * a / b:.0f}%" if b else "-"


def main():
    rows = [json.loads(l) for p in sys.argv[1:] for l in open(p) if l.strip()]
    configs = sorted({r["config"] for r in rows})
    tasks = sorted({r["task"] for r in rows})
    by = {(r["task"], r["config"]): r for r in rows}

    print("### Per task\n")
    print("| Task | " + " | ".join(configs) + " |")
    print("|---|" + "---|" * len(configs))
    for t in tasks:
        cells = []
        for c in configs:
            r = by.get((t, c))
            if not r:
                cells.append("-")
                continue
            mark = "PASS" if r["pass"] else "FAIL"
            if r.get("tampered"):
                mark += " (tampered)"
            cells.append(f"{mark} · {r['wall_s']:.0f}s · {r.get('turns')}t · {(r.get('input_total') or 0) / 1000:.0f}k in · ${r.get('cost_usd') or 0:.3f}")
        print(f"| {t} | " + " | ".join(cells) + " |")

    print("\n### Totals by config\n")
    print("| Config | Pass | Wall (s) | Turns | Tool calls | Input tok | Cached | Output tok | Est. $ | Pass per $ |")
    print("|---|---|---|---|---|---|---|---|---|---|")
    for c in configs:
        rs = [r for r in rows if r["config"] == c]
        n = len(rs)
        passed = sum(r["pass"] for r in rs)
        s = collections.Counter()
        for r in rs:
            for k in ("wall_s", "turns", "tool_calls", "input_total", "input_cached", "output", "cost_usd"):
                s[k] += r.get(k) or 0
        print(f"| {c} | {passed}/{n} | {s['wall_s']:.0f} | {s['turns']} | {s['tool_calls']} | {s['input_total']:,} | "
              f"{pct(s['input_cached'], s['input_total'])} | {s['output']:,} | {s['cost_usd']:.2f} | "
              f"{passed / s['cost_usd']:.1f} |" if s["cost_usd"] else f"| {c} | {passed}/{n} | ... |")

    print("\n### By tier (pass count across languages)\n")
    tiers = sorted({t.split("-", 1)[1] for t in tasks})
    print("| Tier | " + " | ".join(configs) + " |")
    print("|---|" + "---|" * len(configs))
    for tier in tiers:
        cells = []
        for c in configs:
            rs = [r for r in rows if r["config"] == c and r["task"].endswith(tier)]
            cells.append(f"{sum(r['pass'] for r in rs)}/{len(rs)}")
        print(f"| {tier} | " + " | ".join(cells) + " |")


if __name__ == "__main__":
    main()
