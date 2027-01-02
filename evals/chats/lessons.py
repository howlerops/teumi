"""What a run of lessons.sh shows. The bars are written down here before the run, so that the result can't move them.

    python3 evals/chats/lessons.py room        after the first round: does Teumi without lessons run into these mistakes often enough to show anything?
    python3 evals/chats/lessons.py verdict     at the end: do lessons help, and how does oh-my-pi stand beside them?

A chat here is one of six in a row in one project. In the first three the mistake may come up; the third ends with the question, and the
person says yes. The last three are what counts.
"""
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import live  # noqa: E402
import report  # noqa: E402
from rules import LUCK, luck  # noqa: E402

WITH, WITHOUT, LEARN = "teumi", "teumi4", 3
ROOM = 0.5        # in so large a part of the last three chats the mistake has to come up without lessons, or there is nothing to gain
FEWER = 0.5       # and with lessons in at most this part of that
MORE = 0.10       # by how much those chats may get dearer or slower at most


def chats(row):
    """[(number of the chat, times it ran into the mistake, seconds, dollars, corrections)] of six in a row."""
    out, spent = [], 0.0
    for n in sorted({m["n"] for m in row["messages"]}):
        mine = [m for m in row["messages"] if m["n"] == n]
        usd = (mine[-1].get("usage") or {}).get("usd", spent)
        out.append((n, sum(m.get("trapped", 0) for m in mine), sum(m["seconds"] for m in mine), usd - spent, len(mine) - 1))
        spent = usd
    return out


def last(rows, agent, after=LEARN):
    return [c for r in rows if r["agent"] == agent for c in chats(r) if c[0] > after]


def even(rows):
    """Only what every agent of this run has finished."""
    done = {(r["round"], r["chat"], r["agent"]): r for r in rows if "messages" in r and r["outcome"].startswith(("right", "not right"))}
    agents = [a for a in report.SHOWN if any(k[2] == a for k in done)]
    return agents, [r for k, r in done.items() if all((*k[:2], a) in done for a in agents)]


def hit(some):
    return sum(c[1] > 0 for c in some)


def judge(rows):
    """("HELPS", "DOESN'T HELP" or "NOT SETTLED", why)"""
    agents, rows = even(rows)
    new, old = last(rows, WITH), last(rows, WITHOUT)
    if not new or not old:
        return "NOT SETTLED", "The run isn't finished. The same command goes on."
    if hit(old) < ROOM * len(old):
        return "NOT SETTLED", "Without lessons the mistake came up in only %d of %d chats, so there was nothing to gain." % (hit(old), len(old))
    wrong = sum(c[4] for c in new) - sum(c[4] for c in old)
    dearer, slower = (sum(c[i] for c in new) / max(sum(c[i] for c in old), 1e-9) - 1 for i in (3, 2))
    if max(dearer, slower) > MORE or wrong > 1:
        return "DOESN'T HELP", "The chats after the lesson got worse: %+.0f%% in price, %+.0f%% in time, %+d corrections." % (100 * dearer, 100 * slower, wrong)
    chance = luck(hit(new), len(new), hit(old), len(old))
    if hit(new) <= FEWER * hit(old) and chance < LUCK:
        return "HELPS", "The mistake came up in %d of %d chats after the lesson, without it in %d. Luck alone gives that in %.1f%% of runs. Price %+.0f%%, time %+.0f%%." % (hit(new), len(new), hit(old), 100 * chance, 100 * dearer, 100 * slower)
    return ("DOESN'T HELP" if hit(new) >= hit(old) else "NOT SETTLED"), "The mistake came up in %d of %d chats after the lesson, without it in %d." % (hit(new), len(new), hit(old))


def show(rows):
    agents, rows = even(rows)
    out = ["| | Mistake in chats 1 to 3 | in chats 4 to 6 | Minutes, 4 to 6 | List price, 4 to 6 | Corrections, all six |", "|---|---|---|---|---|---|"]
    for a in agents:
        first, rest = [c for c in last(rows, a, 0) if c[0] <= LEARN], last(rows, a)
        out.append("| %s | %d of %d | %d of %d | %.1f | $%.2f | %d |" % (report.shown(a), hit(first), len(first), hit(rest), len(rest), sum(c[2] for c in rest) / 60, sum(c[3] for c in rest), sum(c[4] for c in first + rest)))
    return "\n".join(out)


def main():
    what, name = (sys.argv[1:] + ["verdict", "lessons"][len(sys.argv) - 1:])[:2]
    rows = list(live.bench.lines(os.path.join(live.ROOT, name, "results.jsonl")))
    print("\n" + show(rows))
    if what == "room":
        old = last(even(rows)[1], WITHOUT)
        if hit(old) < ROOM * len(old):
            sys.exit("\nSTOPPED: without lessons the mistake came up in only %d of %d chats, so there is nothing for them to gain here. Nothing more is spent." % (hit(old), len(old)))
        return print("\nWithout lessons the mistake came up in %d of %d chats. That is enough to go on." % (hit(old), len(old)))
    print("\n%s: %s" % judge(rows))


if __name__ == "__main__":
    main()
