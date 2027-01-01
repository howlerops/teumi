"""What a run of rules.sh means. The bars are written down here before the run, so that the result can't move them.

    python3 evals/chats/rules.py room        after four rounds: does the version without the check go wrong often enough to show anything?
    python3 evals/chats/rules.py verdict     at the end: merge the check, drop it, or not settled
"""
import math
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import live  # noqa: E402

OLD, NEW = "teumi2", "teumi"
ROOM = 4          # so many wrong answers of the version without the check, or there is nothing to gain
LUCK = 0.05       # a difference that luck makes less often than this counts
MORE = 0.15       # by how much the jobs that state nothing may get dearer or slower at most
WORSE = 1         # and so many more of them may go wrong, which is luck


def luck(wrong_new, n_new, wrong_old, n_old):
    """How often luck alone would leave the new version with this few wrong answers or fewer (Fisher's exact test, one side)."""
    wrong, n = wrong_new + wrong_old, n_new + n_old
    ways = lambda k: math.comb(n_new, k) * math.comb(n_old, wrong - k) if 0 <= wrong - k <= n_old else 0
    return sum(ways(k) for k in range(wrong_new + 1)) / math.comb(n, wrong)


def both(rows, limits):
    """{agent: rows} of the jobs that state something, or of the others, where both versions have finished the same round."""
    done = {(r["round"], r["chat"], r["agent"]): r for r in rows if "messages" in r and r["outcome"].startswith(("right", "not right")) and (r["kind"] == "limits") == limits}
    pairs = [k[:2] for k in done if k[2] == NEW and (*k[:2], OLD) in done]
    return {a: [done[(*k, a)] for k in pairs] for a in (OLD, NEW)}


def wrong(rows):
    return sum(not r["first_time"] for r in rows)


def judge(rows):
    """("MERGE", "DROP" or "NOT SETTLED", why)"""
    jobs, rest = both(rows, True), both(rows, False)
    n, old, new = len(jobs[OLD]), wrong(jobs[OLD]), wrong(jobs[NEW])
    if not n or not rest[OLD]:
        return "NOT SETTLED", "The run isn't finished. The same command goes on."
    if not sum(r.get("checks", 0) for r in jobs[NEW]):
        return "NOT SETTLED", "No check was asked in any of these jobs, so the run says nothing about it."
    more = wrong(rest[NEW]) - wrong(rest[OLD])
    dearer, slower = (sum(r[what] for r in rest[NEW]) / max(sum(r[what] for r in rest[OLD]), 1e-9) - 1 for what in ("usd", "seconds"))
    if more > WORSE or max(dearer, slower) > MORE:
        return "DROP", "It gets in the way of jobs that state nothing: %+d wrong, %+.0f%% in price, %+.0f%% in time." % (more, 100 * dearer, 100 * slower)
    if new >= old:
        return "DROP", "It doesn't make the answers better."
    chance = luck(new, n, old, n)
    if new * 2 <= old and chance < LUCK:
        return "MERGE", "At most half as many wrong answers, which luck alone gives in %.1f%% of runs, and the other jobs don't suffer." % (100 * chance)
    return "NOT SETTLED", "Fewer wrong answers, but luck alone gives that in %.0f%% of runs. Don't merge on this." % (100 * chance)


def show(rows):
    out = ["| | Jobs | Wrong at first | Checks asked | Minutes | List price |", "|---|---|---|---|---|---|"]
    for limits, title in ((True, "States a count, a limit or a list"), (False, "States none")):
        for agent, name in ((OLD, "without the check"), (NEW, "with it")):
            mine = both(rows, limits)[agent]
            out.append("| %s, %s | %d | %d | %d | %.0f | $%.2f |" % (title, name, len(mine), wrong(mine), sum(r.get("checks", 0) for r in mine), sum(r["seconds"] for r in mine) / 60, sum(r["usd"] for r in mine)))
    return "\n".join(out)


def main():
    what = sys.argv[1] if len(sys.argv) > 1 else "verdict"
    rows = list(live.bench.lines(os.path.join(live.ROOT, "rules", "results.jsonl")))
    print("\n" + show(rows))
    if what == "room":
        old = wrong(both(rows, True)[OLD])
        if old < ROOM:
            sys.exit("\nSTOPPED: without the check only %d of these answers were wrong, so there is nothing for it to gain here. That means: don't merge it on this evidence." % old)
        return print("\nWithout the check %d answers were wrong. That is enough to go on." % old)
    word, why = judge(rows)
    print("\n%s: %s" % (word, why))


if __name__ == "__main__":
    main()
