#!/usr/bin/env python3
"""How good the model picker's choices are, without asking a model.

    cargo build -p teumi-router --example picks
    python3 evals/router/picks.py                 what it gets right and wrong, by kind of message
    python3 evals/router/picks.py wrong           every wrong pick, with the reason the picker gave
    python3 evals/router/picks.py fresh           the same for messages that were written after the picker's rules, by someone who didn't see them
    python3 evals/router/picks.py steady          the same request in other words: does the pick stay?
    python3 evals/router/picks.py who             who answers with default settings, for each set of sign-ins
    python3 evals/router/picks.py blind FILE      writes the messages without their labels, for a second opinion

README.md beside this says what the labels mean.
"""
import collections
import json
import os
import subprocess
import sys

import everyday

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
TOOL = os.environ.get("PICKS", os.path.join(ROOT, "target", "debug", "examples", "picks"))


def written():
    with open(os.path.join(HERE, "cases.tsv"), encoding="utf-8") as f:
        rows = [line.rstrip("\n").split("\t") for line in f][1:]
    return [{"need": need, "group": group, "text": text.replace("\\n", "\n") if group == "pasted" else text, "chat": before} for need, group, text, before in rows]


def fresh():
    with open(os.path.join(HERE, "fresh.tsv"), encoding="utf-8") as f:
        return [dict(zip(("need", "text"), line.rstrip("\n").split("\t")), group="fresh") for line in f]


def cases():
    return written() + everyday.cases()


def ask(requests):
    """One answer of the picker for each request."""
    lines = "".join(json.dumps(r) + "\n" for r in requests)
    out = subprocess.run([TOOL], input=lines, capture_output=True, text=True, check=True).stdout
    return [json.loads(line) for line in out.splitlines()]


def score(rows, pick):
    """Right picks, strong work given to the cheap model, and look-ups given to the strong one. `either` is left out."""
    s = collections.Counter()
    for row in rows:
        if row["need"] == "either":
            continue
        got = pick(row)
        s["n"] += 1
        s[row["need"]] += 1
        s["right"] += got == row["need"]
        s["weak"] += row["need"] == "strong" and got == "cheap"
        s["waste"] += row["need"] == "cheap" and got == "strong"
    return s


def line(name, s):
    weak = "%d of %d" % (s["weak"], s["strong"]) if s["strong"] else "-"
    waste = "%d of %d" % (s["waste"], s["cheap"]) if s["cheap"] else "-"
    print("| %s | %d | %d%% | %s | %s |" % (name, s["n"], round(100 * s["right"] / max(1, s["n"])), weak, waste))


def table(rows, pick, title):
    print("\n%s\n\n| Messages | Scored | Right | Hard work to the cheap model | Look-ups to the strong model |\n|---|---|---|---|---|" % title)
    for group in dict.fromkeys(r["group"] for r in rows):
        line(group, score([r for r in rows if r["group"] == group], pick))
    line("**all**", score(rows, pick))


def results(rows=None):
    rows = cases() if rows is None else rows
    for row, answer in zip(rows, ask([{"text": r["text"]} for r in rows])):
        row["answer"] = answer
    return rows


def report(rows=None):
    rows = results(rows)
    table(rows, lambda r: r["answer"]["learned"]["tier"], "The picker as shipped")
    print("\nAll messages, other ways to pick:\n\n| Way | Scored | Right | Hard work to the cheap model | Look-ups to the strong model |\n|---|---|---|---|---|")
    line("as shipped", score(rows, lambda r: r["answer"]["learned"]["tier"]))
    line('only the rules (`mode = "heuristic"`)', score(rows, lambda r: r["answer"]["rules"]["tier"]))
    line("always the strong model", score(rows, lambda r: "strong"))
    line("always the cheap model", score(rows, lambda r: "cheap"))
    unsure = [r for r in rows if not r["answer"]["learned"]["sure"]]
    print("\nToo close to call, so the rules decided: %d of %d messages." % (len(unsure), len(rows)))
    line_ = score([r for r in rows if r["answer"]["learned"]["sure"]], lambda r: r["answer"]["learned"]["tier"])
    print("Where the picker was sure it was right %d times of %d." % (line_["right"], line_["n"]))


def wrong():
    for r in results():
        got = r["answer"]["learned"]
        if r["need"] not in ("either", got["tier"]):
            print("%s, needs %s | %s | %s\n    %s" % (got["tier"], r["need"], r["group"], r["text"].replace("\n", " ")[:110], got["reason"]))


SAME = ["implement rate limiting for the login endpoint", "fix the crash when the cart is empty", "refactor the mail module into smaller files",
        "add paging to the orders list", "write tests for the date parser", "review the last commit for bugs", "design a cache for the search results",
        "migrate the settings from json to yaml", "optimize the slow report query", "debug the failing upload",
        "list the files in the scripts folder", "show the last ten commits", "find where the api key is read", "count the open todos", "summarize the contributing guide"]
WORDS = ["{}", "{}.", "please {}", "could you {}", "hey, can you {}?", "I'd like you to {}", "{}, thanks", "ok, now {}", "next: {}", "{} (see src/app.ts)",
         "we talked about this yesterday in the team, so: {}", "{}. take your time"]


def steady():
    asked = [(t, w.format(t)) for t in SAME for w in WORDS]
    got = ask([{"text": text} for _, text in asked])
    picks = collections.defaultdict(list)
    for (t, text), answer in zip(asked, got):
        picks[t].append((answer["learned"]["tier"], text))
    print("| Request | Strong model, of %d wordings | Cheap model for |\n|---|---|---|" % len(WORDS))
    for t, found in picks.items():
        cheap = [text for tier, text in found if tier == "cheap"]
        print("| %s | %d | %s |" % (t, len(found) - len(cheap), "all" if len(cheap) == len(found) else "; ".join(cheap) or "none"))
    print("\nThe pick changed with the wording for %d of %d requests." % (sum(len({x for x, _ in f}) > 1 for f in picks.values()), len(picks)))


def who():
    rows = [json.loads(x) for x in subprocess.run([TOOL, "who"], capture_output=True, text=True, check=True).stdout.splitlines()]
    print("| Providers signed in to | Sets | Pair mode | One model only | The picker |\n|---|---|---|---|---|")
    for size in (1, 2, 3):
        some = [r["who"] for r in rows if len(r["set"]) == size]
        print("| %d | %d | %d | %d | %d |" % (size, len(some), some.count("pair mode"), some.count("one model"), some.count("the picker")))
    print("\nThe picker answers with:")
    for r in rows:
        if r["who"] == "the picker" and len(r["set"]) < 3:
            print("- %s: %s and %s" % (" + ".join(r["set"]), r["cheap"], r["strong"]))


def blind(path):
    with open(path, "w", encoding="utf-8") as f:
        for i, r in enumerate(cases()):
            f.write(json.dumps({"id": i, "text": r["text"][:1500]}, ensure_ascii=False) + "\n")


if __name__ == "__main__":
    what = sys.argv[1] if len(sys.argv) > 1 else "report"
    if what == "blind":
        blind(sys.argv[2])
    else:
        {"report": report, "fresh": lambda: report(fresh()), "wrong": wrong, "steady": steady, "who": who}[what]()
