"""What a run of omp.sh means. The bars are written down here before the run, so that the result can't move them.

    python3 evals/chats/gap.py NAME [ROUNDS]     how Teumi and oh-my-pi stand in that results folder; the verdict comes once ROUNDS (3) are done
"""
import argparse
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import chats  # noqa: E402
import report  # noqa: E402

LEVEL = 0.05   # Teumi may take so much longer over all chats and still count as level
MOST = 0.10    # and luck must not be able to hide more than this
WORST = 8      # chats to name

MINUTES, PRICE = (lambda r: r["seconds"] / 60), (lambda r: r.get("usd", 0))
RIGHT, IN_THE_END, CORRECTIONS = (lambda r: r["first_time"]), (lambda r: r["right"]), (lambda r: r["corrections"])


def pairs(rows):
    """{chat: [(Teumi, oh-my-pi) for each round that both have finished]}"""
    by, out = {(r["round"], r["chat"], r["agent"]): r for r in rows}, {}
    for rnd, chat, agent in sorted(by):
        if agent == "teumi" and (rnd, chat, "omp") in by:
            out.setdefault(chat, []).append((by[(rnd, chat, "teumi")], by[(rnd, chat, "omp")]))
    return out


def total(groups, i, f):
    return sum(f(x[i]) for group in groups for x in group)


def share(both, f):
    """(how much more Teumi takes, and the middle 90% of that when the chats are drawn again at random)"""
    how = lambda g: total(g, 0, f) / max(total(g, 1, f), 1e-9) - 1
    return (how(list(both.values())), *report.spread(list(both.values()), how))


def gap(both, f):
    """The same for a count: how many more Teumi has."""
    how = lambda g: total(g, 0, f) - total(g, 1, f)
    return (how(list(both.values())), *report.spread(list(both.values()), how))


def judge(both):
    """("CLOSED", "STILL SLOWER" or "NOT SETTLED", why), about minutes alone"""
    more, lo, hi = share(both, MINUTES)
    band = "Teumi took %+.0f%% in time, and luck alone could make that %+.0f%% to %+.0f%%." % (100 * more, 100 * lo, 100 * hi)
    if more <= LEVEL and hi < MOST:
        return "CLOSED", band + (" It is faster." if hi < 0 else "")
    if more > LEVEL and lo > 0:
        return "STILL SLOWER", band
    return "NOT SETTLED", band + " Two more rounds would say more (ROUNDS=%d)." % (2 + max(map(len, both.values())))


def answers(both):
    more, lo, hi = gap(both, RIGHT)
    return "Right at once: %s. Teumi has %+d, and luck alone could make that %+d to %+d." % ("TEUMI IS WORSE" if hi < 0 else "Teumi is better" if lo > 0 else "level", more, lo, hi)


def price(both):
    more, lo, hi = share(both, PRICE)
    return "Price: %s. Teumi costs %+.0f%%, and luck alone could make that %+.0f%% to %+.0f%%." % ("TEUMI IS DEARER" if lo > 0 else "Teumi is cheaper" if hi < 0 else "level", 100 * more, 100 * lo, 100 * hi)


def show(both):
    groups, count = list(both.values()), lambda k: (lambda r: r.get(k, 0))
    out = ["| | Chats | Right at once | Right in the end | Corrections | Minutes | List price | Model turns | Failed steps | Checks after the answer |", "|" + "---|" * 10]
    for i, name in enumerate(("teumi", "omp")):
        t = lambda f: total(groups, i, f)
        out.append("| %s | %d | %d | %d | %d | %.1f | $%.2f | %d | %d | %s |" % (report.shown(name), t(lambda r: 1), t(RIGHT), t(IN_THE_END), t(CORRECTIONS), t(MINUTES), t(PRICE), t(count("turns")), t(count("failed")), t(count("checks")) if name == "teumi" else "none"))
    # Chats that are kept apart count above and have no name here.
    open_ = {c: g for c, g in both.items() if not g[0][0].get("sealed")}
    lost = lambda c: total([open_[c]], 0, MINUTES) - total([open_[c]], 1, MINUTES)
    worst = [c for c in sorted(open_, key=lost, reverse=True)[:WORST] if lost(c) > 0]
    if worst:
        out += ["", "Where Teumi lost the most time, in seconds a round:", "", "| Chat | Teumi, each round | oh-my-pi, each round | Model turns | Failed steps | Checks after the answer |", "|" + "---|" * 6]
        for c in worst:
            g, n = [open_[c]], len(open_[c])
            out.append("| %s | %s | %s | %s | %s | %.1f |" % (c, *(", ".join("%.0f" % x[i]["seconds"] for x in open_[c]) for i in (0, 1)), *(" / ".join("%.1f" % (total(g, i, count(k)) / n) for i in (0, 1)) for k in ("turns", "failed")), total(g, 0, count("checks")) / n))
    return "\n".join(out)


def main():
    if len(sys.argv) < 2:
        sys.exit(__doc__.strip())
    name, asked = os.path.basename(sys.argv[1]), int(sys.argv[2]) if len(sys.argv) > 2 else 3
    both = pairs([r for r in chats.results(argparse.Namespace(name=name)).values() if r["outcome"] not in chats.AGAIN])
    if not both:
        sys.exit("There is no chat in %s that both have finished." % name)
    done = min(map(len, both.values()))
    print("\n%s\n" % show(both))
    word, why = judge(both)
    if done < asked:
        return print("%d of %d rounds are done, so there is no verdict yet. So far: %s\n" % (done, asked, why))
    print("%s: %s\n%s\n%s" % (word, why, answers(both), price(both)))


if __name__ == "__main__":
    main()
