"""The failed steps of a finished chat run with what each said and what came after it, the waits with `sleep`, and every
command of the chats that are named. Reads only. Chats that are kept apart are left out: nobody tunes on those.
   python3 evals/chats/failed.py [~/teumi-bench/NAME] [CHAT,CHAT]"""
import collections
import glob
import json
import os
import re
import sys

ROOT = os.path.expanduser(sys.argv[1] if len(sys.argv) > 1 else "~/teumi-bench/results")
WHOLE = sys.argv[2].split(",") if len(sys.argv) > 2 else []


def rows(path):
    with open(path, errors="replace") as fh:
        for line in fh:
            try:
                yield json.loads(line)
            except ValueError:
                pass


def text(said):
    return said if isinstance(said, str) else "".join(b.get("text", "") for b in said or [] if isinstance(b, dict))


def short(said, head, tail=0):
    said = re.sub(r"\s*\n\s*", " / ", said.replace(os.path.expanduser("~"), "~").strip())
    said = re.sub(r"~/teumi-bench/work/\w+/", "", said)
    return said if len(said) <= head + tail + 5 else said[:head] + " ... " + (said[-tail:] if tail else "")


def asked(name, args):
    """What the step was for: the command, or the file and the sizes of what goes in and out."""
    if args.get("command") or args.get("cmd"):
        limit = args.get("timeout_ms") or args.get("timeout")
        return "%s%s" % (args.get("command") or args.get("cmd"), " [limit %s]" % limit if limit else "")
    return " ".join("%s=%s" % (k, short(v, 90) if isinstance(v, str) else json.dumps(v)[:160]) for k, v in args.items())


def steps(run):
    """[(name, asked, failed, said, seconds or None, the words before it)] in order."""
    out, open_ = [], {}
    for f in sorted(glob.glob(os.path.join(glob.escape(run), "sessions", "**", "*.jsonl"), recursive=True)):
        for r in rows(f):
            m = r.get("message") or {}
            if r.get("type") == "tool_result":  # Teumi
                o = r.get("outcome") or {}
                call = open_.pop(r.get("call_id"), None)
                if call:
                    wall = ((o.get("meta") or {}).get("timing") or {}).get("wall_us")
                    call.update(failed=bool(o.get("is_error")), said=text(o.get("content")), secs=wall / 1e6 if wall else None)
            elif m.get("role") == "toolResult":  # oh-my-pi
                call = open_.pop(m.get("toolCallId"), None)
                if call:
                    wall = (m.get("details") or {}).get("wallTimeMs")
                    call.update(failed=bool(m.get("isError")), said=text(m.get("content")), secs=wall / 1e3 if isinstance(wall, (int, float)) else None)
            elif m.get("role") == "assistant":
                blocks = m.get("content") if isinstance(m.get("content"), list) else []
                calls = m.get("tool_calls") or [b for b in blocks if b.get("type") == "toolCall"]
                for c in calls:
                    open_[c["id"]] = {"name": c["name"], "asked": asked(c["name"], c.get("arguments") or {}), "before": text(m.get("content")), "failed": False, "said": "(no result)", "secs": None}
                    out.append(open_[c["id"]])
    return out


def main():
    runs = []
    for result in sorted(glob.glob(os.path.join(glob.escape(ROOT), "r*", "result.json"))):
        with open(result) as fh:
            row = json.load(fh)
        if not row.get("sealed"):
            runs.append((row["agent"], row["chat"], row.get("round"), steps(os.path.dirname(result))))
    for agent in sorted({r[0] for r in runs}, reverse=True):
        mine = [r for r in runs if r[0] == agent]
        per = collections.Counter(s["name"] for r in mine for s in r[3] if s["failed"])
        of = collections.Counter(s["name"] for r in mine for s in r[3])
        print("\n# %s: %d chats, failed %d of %d steps: %s" % (agent, len(mine), sum(per.values()), sum(of.values()), ", ".join("%s %d of %d" % (k, v, of[k]) for k, v in per.most_common())))
        for _, chat, rnd, done in mine:
            for at, s in enumerate(done):
                if s["failed"]:
                    after = done[at + 1] if at + 1 < len(done) else None
                    print("\n- FAILED %s r%s step %d of %d %s: %s\n    said: %s\n    next: %s" % (chat, rnd, at + 1, len(done), s["name"], short(s["asked"], 320, 60), short(s["said"], 180, 150), "%s %s" % (after["name"], short(after["asked"], 130)) if after else "nothing"))
        for _, chat, rnd, done in mine:
            for at, s in enumerate(done):
                if re.search(r"\bsleep\b", s["asked"]) and not s["failed"]:
                    last = done[at - 1] if at else None
                    print("\n- SLEEP %s r%s step %d %s: %s\n    words before: %s\n    step before: %s" % (chat, rnd, at + 1, s["name"], short(s["asked"], 300, 60), short(s["before"], 160) or "none", "%s %s" % (last["name"], short(last["asked"], 120)) if last else "none"))
        for _, chat, rnd, done in mine:
            if chat in WHOLE:
                print("\n## %s r%s, every step" % (chat, rnd))
                for at, s in enumerate(done):
                    print("%3d %s%s %s: %s\n      -> %s" % (at + 1, "FAILED " if s["failed"] else "", s["name"], "%.1fs" % s["secs"] if s["secs"] is not None else "", short(s["asked"], 700, 100), short(s["said"], 120, 120)))


if __name__ == "__main__":
    main()
