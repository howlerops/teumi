#!/usr/bin/env python3
"""Reads the three results folders of paid.sh and says what the model picker is worth on real answers.

The bars are fixed before the run. HURTS: it gets fewer chats right at once than the strong model alone, and luck can't explain it.
PAYS: at most 2 fewer of 42 chats, and at least 15% cheaper. Everything else is NOT SETTLED.
"""
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(os.path.dirname(HERE), "chats"))
import live  # noqa: E402
import report  # noqa: E402

ARMS = ("strong", "picker", "cheap")
NAMES = {"strong": "the strong model alone", "picker": "the picker", "cheap": "the cheap model alone"}


def rows(arm):
    found = {(r["round"], r["chat"]): r for r in live.bench.lines(os.path.join(live.ROOT, "router-" + arm, "results.jsonl"))}
    return {k: r for k, r in found.items() if "messages" in r}


def verdict(pairs):
    """`pairs`: (result of the strong model, result of the picker) for each chat."""
    gap = lambda p: sum(b["first_time"] - a["first_time"] for a, b in p)
    price = lambda i: sum(x[i].get("usd", 0) for x in pairs)
    saved = 1 - price(1) / max(price(0), 1e-9)
    if report.spread(pairs, gap)[1] < 0:
        return "HURTS", gap(pairs), saved
    return "PAYS" if gap(pairs) >= -2 * len(pairs) / 42 and saved >= 0.15 else "NOT SETTLED", gap(pairs), saved


def main():
    got = {arm: rows(arm) for arm in ARMS}
    keys = sorted(set.intersection(*(set(g) for g in got.values())))
    if not keys:
        sys.exit("No chat was played all three ways yet.")
    print("%d chats, each played three ways\n\n| | Right at once | Right in the end | Corrections | Minutes | List price |\n|---|---|---|---|---|---|" % len(keys))
    for arm in ARMS:
        some = [got[arm][k] for k in keys]
        print("| %s | %d | %d | %d | %.1f | $%.2f |" % (NAMES[arm], sum(r["first_time"] for r in some), sum(r["right"] for r in some), sum(r["corrections"] for r in some), sum(r["seconds"] for r in some) / 60, sum(r.get("usd", 0) for r in some)))
    word, gap, saved = verdict([(got["strong"][k], got["picker"][k]) for k in keys])
    print("\n%s: the picker got %+d chats right at once next to the strong model alone, for %.0f%% less money." % (word, gap, 100 * saved))
    for arm in ("picker", "cheap"):
        lost = [k for k in keys if got["strong"][k]["first_time"] and not got[arm][k]["first_time"]]
        print("Lost by %s: %s" % (NAMES[arm], ", ".join("%s (message %s)" % (k[1], "/".join(str(m["n"]) for m in got[arm][k]["messages"] if m["wrong"]) or "?") for k in lost) or "none"))


if __name__ == "__main__":
    main()
