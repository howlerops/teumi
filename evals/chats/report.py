"""Turns the results into a page to read: totals, what is likely more than luck, each chat, and what went wrong."""
import random

import kit

SHOWN = {"teumi": "Teumi", "omp": "oh-my-pi", "teumi2": "Teumi, second build", "teumi3": "Teumi, plans not reviewed", "teumi4": "Teumi without lessons", "omp2": "oh-my-pi with its memory"}
ALONE, BESIDE = "one at a time", "at the same time"


def shown(name):
    return SHOWN.get(name, name)


def count(n):
    return "%.1fM" % (n / 1e6) if n >= 1e6 else "%dk" % (n // 1000) if n >= 1000 else "%d" % n


def minutes(seconds):
    return "%.1f min" % (seconds / 60)


def describe(r):
    if "messages" not in r:
        return {"usage limit": "stopped by a usage limit, which doesn't count", "sign-in": "stopped by a sign-in problem, which doesn't count", "spend limit": "stopped at the spend limit, which doesn't count"}.get(r["outcome"], r["outcome"])
    more = []
    if r["corrections"]:
        more.append("%d correction%s" % (r["corrections"], "" if r["corrections"] == 1 else "s"))
    if r["rules_broken"]:
        more.append("broke a rule (%s)" % ", ".join(r["rules_broken"]) if not r.get("sealed") else "broke a rule")
    if r["quiet_broken"]:
        more.append("changed files at a question")
    if r["files_wrong"]:
        more.append("changed %s" % ", ".join(r["files_wrong"][:3]))
    return "%s%s, %s, $%.2f, %d turns" % (r["outcome"], " (%s)" % "; ".join(more) if more else "", minutes(r["seconds"]), r.get("usd", 0), r.get("turns", 0))


def spread(pairs, how, tries=4000):
    """The middle 90% of what `how` gives when the chats are drawn again and again: about how far luck alone can move it."""
    luck, got = random.Random(1), []
    for _ in range(tries):
        got.append(how([pairs[luck.randrange(len(pairs))] for _ in pairs]))
    got.sort()
    return got[int(tries * 0.05)], got[int(tries * 0.95) - 1]


def compare(a, b, by, keys, title=None):
    """Lines that set two agents (or two ways to run one) against each other over the chats both had."""
    chats = sorted({k[1] for k in keys})  # rounds of one chat belong together, so whole chats are drawn
    pairs = [[(by[(*k, a)], by[(*k, b)]) for k in keys if k[1] == c] for c in chats]
    out = ["", "### %s" % (title or "%s next to %s" % (shown(a), shown(b))), "", "| | %s | %s | Difference | Luck alone could make it | |" % (shown(a), shown(b)), "|---|---|---|---|---|---|"]
    total = lambda p, i, f: sum(f(x[i]) for group in p for x in group)
    for title, f, form in (("Price", lambda r: r.get("usd", 0), "$%.2f"), ("Minutes", lambda r: r["seconds"] / 60, "%.1f"), ("Seconds to the first sign", lambda r: sum(m["first"] for m in r["messages"]) / max(len(r["messages"]), 1), "%.1f")):
        ratio = lambda p: total(p, 0, f) / max(total(p, 1, f), 1e-9) - 1
        lo, hi = spread(pairs, ratio)
        each = len(keys) if title.startswith("Seconds") else 1
        out.append("| %s | %s | %s | %+.0f%% | %+.0f%% to %+.0f%% | %s |" % (title, form % (total(pairs, 0, f) / each), form % (total(pairs, 1, f) / each), 100 * ratio(pairs), 100 * lo, 100 * hi, "clear" if lo > 0 or hi < 0 else "the same" if lo == hi == 0 else "can be luck"))
    for title, f in (("Right at once", lambda r: r["first_time"]), ("Right in the end", lambda r: r["right"]), ("Corrections", lambda r: r["corrections"]), ("Rules broken", lambda r: len(r["rules_broken"]) + r["quiet_broken"] + len(r["files_wrong"]))):
        gap = lambda p: total(p, 0, f) - total(p, 1, f)
        lo, hi = spread(pairs, gap)
        out.append("| %s | %d | %d | %+d | %+d to %+d | %s |" % (title, total(pairs, 0, f), total(pairs, 1, f), gap(pairs), lo, hi, "clear" if lo > 0 or hi < 0 else "the same" if lo == hi == 0 else "can be luck"))
    return out


def table(rows, agents):
    out = ["| | Chats | Right at once | Right after corrections | Not right | Corrections | Rules broken | Changed files at a question | Wrong files changed | Left lying around | Minutes | Model turns | Tokens | Output | From cache | Price |", "|" + "---|" * 16]
    for a in agents:
        mine = [r for r in rows if r["agent"] == a]
        if not mine:
            continue
        s = lambda f: sum(f(r) for r in mine)
        read, new = s(lambda r: r.get("cache_read", 0)), s(lambda r: r.get("input", 0) + r.get("cache_write", 0))
        out.append("| %s | %d | %d | %d | %d | %d | %d | %d | %d | %d | %.0f | %d | %s | %s | %d%% | $%.2f%s |" % (
            shown(a), len(mine), s(lambda r: r["first_time"]), s(lambda r: r["right"] and not r["first_time"]), s(lambda r: not r["right"]), s(lambda r: r["corrections"]), s(lambda r: len(r["rules_broken"])), s(lambda r: r["quiet_broken"]),
            s(lambda r: len(r["files_wrong"])), s(lambda r: len(r["files_left"])), s(lambda r: r["seconds"]) / 60, s(lambda r: r.get("turns", 0)), count(read + new + s(lambda r: r.get("output", 0))), count(s(lambda r: r.get("output", 0))), round(100 * read / max(read + new, 1)),
            s(lambda r: r.get("usd", 0)), " to $%.2f" % s(lambda r: r.get("most", 0)) if not a.startswith("omp") else ""))
    return out


def mark(r):
    if r is None:
        return ""
    word = {"right at once": "right", "right after corrections": "right after %d" % r["corrections"], "not right": "**not right**"}[r["outcome"]]
    broke = len(r["rules_broken"]) + r["quiet_broken"] + len(r["files_wrong"])
    return "%s%s, %.1f min, $%.2f" % (word, ", rule broken" if broke else "", r["seconds"] / 60, r.get("usd", 0))


def noise(rows, agents):
    """How far one agent is from itself between two rounds."""
    out = []
    for a in agents:
        mine = [r for r in rows if r["agent"] == a]
        rounds = sorted({r["round"] for r in mine})
        same = set.intersection(*({r["chat"] for r in mine if r["round"] == n} for n in rounds)) if len(rounds) > 1 else set()
        if not same:
            continue
        sums = [[sum(f(r) for r in mine if r["round"] == n and r["chat"] in same) for n in rounds] for f in (lambda r: r.get("usd", 0), lambda r: r["seconds"] / 60, lambda r: r["first_time"], lambda r: r["corrections"])]
        out.append("- %s over the %d chats it had in every round: %s, %s minutes, %s right at once, %s corrections." % (shown(a), len(same), " / ".join("$%.2f" % x for x in sums[0]), " / ".join("%.0f" % x for x in sums[1]), " / ".join("%d" % x for x in sums[2]), " / ".join("%d" % x for x in sums[3])))
    return ["", "### Round against round", "", "What moves here moves without any change to the program. A difference between two programs has to be larger than this.", ""] + out if out else []


def company(rows):
    """How many of these chats really ran at once, on average over their time."""
    spans = [(r["at"], r["at"] + r["clock"]) for r in rows]
    own = sum(e - s for s, e in spans)
    return sum(max(0, min(e, e2) - max(s, s2)) for s, e in spans for s2, e2 in spans) / own if own else 1.0


def together(rows, alone, mixed, spent):
    """The report of `together`: each program next to itself. Its minutes belong in no other comparison."""
    n = rows[0]["at_once"]
    md = ["# Everyday chats, %d at the same time" % n, "",
          "%s at %s effort. Every chat here also ran by itself, with the same build, and is set against that. Don't read these minutes or prices next to another program's: use `run` for that." % (rows[0]["model"], rows[0]["effort"]), ""]
    for a in [a for a in SHOWN if any(r["agent"] == a for r in rows)]:
        pairs = [(o, r) for r, o in zip(rows, alone) if r["agent"] == a]
        now, by = [r for _, r in pairs], {}
        for o, r in pairs:
            by[(r["round"], r["chat"], BESIDE)], by[(r["round"], r["chat"], ALONE)] = r, o
        md += compare(BESIDE, ALONE, by, sorted((r["round"], r["chat"]) for r in now), "%s, %d chats" % (shown(a), len(now)))
        waits = lambda rs: "%d wait%s, %.0f s in all" % (sum(r.get("waits", 0) for r in rs), "" if sum(r.get("waits", 0) for r in rs) == 1 else "s", sum(r.get("waited", 0) for r in rs))
        crashed = lambda rs: sum(any(w["kind"] == "crash" for w in r["wrong"]) for r in rs)
        md += ["", "- **Really at once:** %.1f chats on average." % company(now),
               "- **Waited for the provider:** %s at the same time, %s one at a time. Only what the program tells of: Teumi says so from 5 seconds up, oh-my-pi keeps its short ones to itself." % (waits(now), waits([o for o, _ in pairs])),
               "- **The program broke:** %d and %d times." % (crashed(now), crashed([o for o, _ in pairs]))]
        got = [(x, y, what) for x, y, what in mixed if x.endswith("-" + a)]
        md += ["- **Mixed up:** %s" % ("no chat has another one's folder or words in its log." if not got else "")] + ["  - %s has %s of %s in its log" % (x, what, y) for x, y, what in got]
        worse = [(o, r) for o, r in pairs if (r["right"], r["first_time"], -r["corrections"]) < (o["right"], o["first_time"], -o["corrections"])]
        better = sum((r["right"], r["first_time"], -r["corrections"]) > (o["right"], o["first_time"], -o["corrections"]) for o, r in pairs)
        md += ["- **Went worse than alone:** %d chats. **Went better:** %d. With luck alone the two would be about as many." % (len(worse), better)]
        md += ["", "| Chat | One at a time | At the same time |", "|---|---|---|"] + ["| %s%s | %s | %s |" % (r["chat"], " (round %d)" % r["round"] if r["round"] > 1 else "", mark(o), mark(r)) for o, r in pairs if not r.get("sealed")]
        for o, r in worse:
            what = [w["said"] for w in r["wrong"][:2]] or [w for m in r["messages"] for w in m["wrong"][:1]]
            if not r.get("sealed"):
                md += ["", "%s at the same time: %s" % (r["chat"], " | ".join(w[:260].replace("\n", " ") for w in what))]
    md += ["", "Used by these chats at the same time, repeats included: $%.2f." % spent]
    return "\n".join(md) + "\n"


def summary(rows, spent):
    agents = [a for a in SHOWN if any(r["agent"] == a for r in rows)]
    by = {(r["round"], r["chat"], r["agent"]): r for r in rows}
    keys = sorted({(r["round"], r["chat"]) for r in rows})
    even = [k for k in keys if all((*k, a) in by for a in agents)]
    fair = [by[(*k, a)] for k in even for a in agents]
    md = ["# Everyday chats: %s" % " and ".join(shown(a) for a in agents), "",
          "%s at %s effort. %d chats so far, %d messages of the person. The table counts the %d chats that every agent has had%s." % (rows[0]["model"], rows[0]["effort"], len(rows), sum(len(r["messages"]) for r in rows), len(even), " (a chat of another round counts again)" if len({k[0] for k in even}) > 1 else ""), ""]
    md += table(fair, agents)
    md += ["", "Teumi's price is a range, because its log doesn't say which new input was written to the cache: the lower figure takes none, the higher one all. The price is what the tokens cost on an API key, not what a plan is charged. All of it so far, repeats included: $%.2f." % spent]
    if any(r["kind"] == "aims" for r in fair):
        md += ["", "### How often goals and plan reviews were at work", ""] + ["- %s: %d plans reviewed, %d of them changed; sent on %d times toward a goal." % (shown(a), *(sum(r.get(k, 0) for r in fair if r["agent"] == a) for k in ("reviews", "changed_plans", "goal_rounds"))) for a in agents]
    if len(agents) > 1 and len({k[1] for k in even}) >= 3:
        for b in agents[1:]:
            md += compare(agents[0], b, by, even)
        md += ["", "\"Rules broken\" here adds up broken rules, files changed at a question and wrong files changed. The luck column draws the chats again at random 4,000 times and gives the middle 90%. Teumi's lower price is used."]
    busy = sum(r.get("jobs", 1) > 1 for r in rows)
    if busy:
        md += ["", "%d of these chats ran while others did (--jobs), so their minutes mean less." % busy]
    md += noise(rows, agents)
    kinds = [k for k in kit.KINDS if any(r["kind"] == k for r in fair)]
    if len(kinds) > 1:
        md += ["", "### By kind: right at once, and corrections", "", "| | " + " | ".join(shown(a) for a in agents) + " |", "|---" * (len(agents) + 1) + "|"]
        for k in kinds:
            md.append("| %s | %s |" % (kit.KINDS[k], " | ".join("%d of %d, %d" % (sum(r["first_time"] for r in fair if r["kind"] == k and r["agent"] == a), sum(1 for r in fair if r["kind"] == k and r["agent"] == a), sum(r["corrections"] for r in fair if r["kind"] == k and r["agent"] == a)) for a in agents)))
    open_, sealed = [k for k in keys if not any(by.get((*k, a), {}).get("sealed") for a in agents)], [r for r in fair if r.get("sealed")]
    if sealed:
        md += ["", "### The sealed chats, in total only", ""] + table(sealed, agents) + ["", "What went wrong in them isn't shown on purpose: once somebody reads it and changes Teumi for it, they aren't a test any more."]
    if open_:
        md += ["", "### Each chat", "", "| Chat | " + " | ".join(shown(a) for a in agents) + " |", "|---" * (len(agents) + 1) + "|"]
        md += ["| %s%s | %s |" % (k[1], " (round %d)" % k[0] if len({x[0] for x in keys}) > 1 else "", " | ".join(mark(by.get((*k, a))) for a in agents)) for k in open_]
    said = []
    for r in sorted(rows, key=lambda r: (r["chat"], r["agent"], r["round"])):
        if r.get("sealed"):
            continue
        what = ["at message %d: %s" % (m["n"], w[:260].replace("\n", " ")) for m in r["messages"] for w in m["wrong"][:2]] + ["at the end: %s" % w["said"][:260] for w in r["wrong"] if w["kind"] == "crash"]
        if r["files_wrong"]:
            what.append("changed without need: %s" % ", ".join(r["files_wrong"][:6]))
        if r["files_left"]:
            what.append("left behind: %s" % ", ".join(r["files_left"][:6]))
        if r["late_stops"]:
            what.append("the stop came after it was done")
        if "nothing to compact" in r.get("summary", "").lower():
            what.append("the summary did nothing, the conversation was too short for it")
        if what:
            said.append("- **%s, %s%s** (%s)\n%s" % (r["chat"], shown(r["agent"]), ", round %d" % r["round"] if r["round"] > 1 else "", r["outcome"], "\n".join("  - " + w for w in what)))
    md += ["", "### What the person had to say", "", *said] if said else ["", "Nobody had to be corrected."]
    versions = lambda a, k: " and ".join(sorted({str(r[k]) for r in rows if r["agent"] == a and r.get(k)}))
    md += ["", "Versions: %s. Kit: %s." % (", ".join("%s %s (build %s)" % (shown(a), versions(a, "version"), versions(a, "build")) for a in agents), " and ".join(sorted({str(r.get("kit")) for r in rows})))]
    for a in agents:
        if len({r.get("build") for r in rows if r["agent"] == a}) > 1:
            md.append("%s changed between these chats, so they don't compare one program with another." % shown(a))
    return "\n".join(md) + "\n"
