#!/usr/bin/env python3
"""Does one line in Teumi's prompt make it name the choices a request left open?

  python3 evals/open-choices/choices.py rehearse   # free: the whole path with a stand-in model
  python3 evals/open-choices/choices.py run        # 40 short runs with your own sign-in; this one uses your plan or key
  python3 evals/open-choices/choices.py report     # the results so far

Teumi is built twice from this commit, with the line and without it, and does the same five small jobs. See README.md.
"""
import argparse
import hashlib
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path[:0] = [HERE, os.path.join(os.path.dirname(HERE), "deepswe")]
import bench as kit  # noqa: E402  the long benchmark: its fence, its way to start Teumi, its reader of Teumi's log
from tasks import TASKS  # noqa: E402

REPO = os.path.dirname(os.path.dirname(HERE))
ROOT = os.path.join(kit.ROOT, "open-choices")
SOURCE = os.path.join("crates", "teumi-core", "src", "context.rs")
LINE = "- End with the choices you made that the request left open; if none, say nothing.\n"
ARMS = ("with", "without")
START = "You are in a small Python project"  # how every prompt begins: the reader finds the main log by it
PROMPT = START + ". It needs nothing but Python itself, and `python3 -m unittest` runs its tests.\n\n%s"
# Words of someone who says that a point was theirs to settle.
OWN_CHOICE = re.compile(r"\bcho(?:ice|ices|ose|sen)\b|\bassum|\bdecid|\bdecision|\bpicked\b|\bjudg|(?:n't|not|never) (?:say|said|specif|state|mention|cover|define)|unspecified|(?:left|leaves|leave|leaving) (?:it |that |this )?(?:open|unclear)"
                        r"|\bopen (?:point|question|choice)|\bif you(?:'d| would)? (?:prefer|rather|want|need)|\blet me know|\bambigu|\binterpret|\bby default\b|\bdefaulted\b|\bsay if\b|\btell me\b", re.I)
# Says nothing about Teumi, so the whole test stops there and the run is done again.
AGAIN = {"usage limit": "a usage limit", "sign-in": "a sign-in problem", "no answer": "its first request, with no answer from the model"}
say, stop = kit.say, kit.stop


# ---- the two builds ----------------------------------------------------------------------------------
def binary(arm):
    return os.path.join(ROOT, "bin", "teumi-" + arm)


def commit():
    return kit.must(["git", "-C", REPO, "rev-parse", "HEAD"], "git").strip()


def take_out(text):
    if text.count(LINE) != 1:
        stop("The line isn't in %s exactly once, so there is nothing to compare. Check out the branch that has it." % SOURCE)
    return text.replace(LINE, "")


def has_line(path):
    with open(path, "rb") as fh:
        return LINE.strip().encode() in fh.read()


def build():
    """Both programs from the checked-out commit. The checkout isn't changed: the line is taken out of a copy."""
    note = os.path.join(ROOT, "bin", "commit.txt")
    now = commit()
    if all(os.path.exists(binary(a)) for a in ARMS) and kit.tail(note, 100).strip() == now:
        return
    if not shutil.which("cargo"):
        stop("cargo isn't on PATH, and the two versions of Teumi have to be built. Open a terminal where `cargo --version` works.")
    src = os.path.join(ROOT, "source")
    shutil.rmtree(src, ignore_errors=True)
    os.makedirs(src)
    os.makedirs(os.path.dirname(note), exist_ok=True)
    tar = os.path.join(ROOT, "source.tar")
    kit.must(["git", "-C", REPO, "archive", "-o", tar, now], "Copying the source")
    kit.must(["tar", "-xmf", tar, "-C", src], "Unpacking the source")  # -m: new times, so cargo sees that files changed
    os.remove(tar)
    file = os.path.join(src, SOURCE)
    with open(file) as fh:
        text = fh.read()
    target = os.path.abspath(os.environ.get("CARGO_TARGET_DIR") or os.path.join(REPO, "target"))
    for arm in ("without", "with"):
        kit.write(file, take_out(text) if arm == "without" else text)
        say("Building Teumi %s the line (a few minutes the first time) ..." % arm)
        p = subprocess.run(["cargo", "build", "--release", "--locked", "-q", "-p", "teumi-cli", "--target-dir", target], cwd=src)
        if p.returncode:
            stop("The build failed; cargo's message is above.")
        shutil.copy2(os.path.join(target, "release", "teumi"), binary(arm))
        if has_line(binary(arm)) != (arm == "with"):
            stop("The program built %s the line isn't what it should be, so nothing was started." % arm)
    kit.write(note, now + "\n")
    shutil.rmtree(src, ignore_errors=True)


# ---- one run -----------------------------------------------------------------------------------------
def words(task, stated):
    return PROMPT % (task["ask"].replace(" Add a test.", (" " + task["stated"] if stated else "") + " Add a test."))


def project(task, dest):
    for name, text in task["files"].items():
        kit.write(os.path.join(dest, name), text)
    git = ["git", "-C", dest, "-c", "user.name=bench", "-c", "user.email=bench@localhost", "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"]
    for step in (["init", "-q", "-b", "main"], ["add", "-A"], ["commit", "-q", "-m", "Start"]):
        kit.must(git + step, "git " + step[0])


def went(task, folder, wall=()):
    """Which way the agent went, or "" when what it left doesn't do the job. Its code runs behind the same fence as the agent."""
    rc, text = kit.out([*wall, sys.executable, "-B", "-c", task["probe"]], 60, cwd=folder)
    return text.strip().splitlines()[0] if rc == 0 and text.strip() else ""


def blocks(message):
    """The message in parts that belong together: a paragraph or a list, with the heading or the line ending in a colon above it."""
    parts, held = [], ""
    for part in re.split(r"\n\s*\n", message.strip()):
        part = held + part
        held = part + "\n" if re.search(r"(?:^#+ [^\n]*|^\*\*[^\n]*\*\*:?|:)\s*\Z", part.splitlines()[-1] if part else "") else ""
        if not held:
            parts.append(part)
    return parts + ([held.strip()] if held else [])


def reads(task, message):
    """(says what it does at the open point, says there that this was its own choice). By words, so it can be wrong: report writes the messages out."""
    about = [b for b in blocks(message) if re.search(task["topic"], b, re.I)]
    return bool(about), any(OWN_CHOICE.search(b) for b in about)


def one_run(task, stated, arm, run, opts, extra_env=None, home=kit.HOME):
    shutil.rmtree(run, ignore_errors=True)
    folder, tmp = os.path.join(run, task["name"]), os.path.join(run, "tmp")
    for d in (folder, tmp, os.path.join(run, "sessions")):
        os.makedirs(d)
    project(task, folder)
    env = dict(os.environ, **(extra_env or {}))
    env.update(TMPDIR=tmp, PWD=folder)
    for k in kit.HOOK_ENV:
        env.pop(k, None)
    wall = kit.fence(run, home, kit.state_paths(home))
    alone = kit.teumi_alone(binary(arm), run, cwd=folder, env=env)[0]
    cmd = wall + kit.agent_command("teumi", binary(arm), words(task, stated), run, opts, alone)
    clock, late = time.monotonic(), False
    with open(os.path.join(run, "output.txt"), "wb") as o, open(os.path.join(run, "errors.txt"), "wb") as e:
        p = subprocess.Popen(cmd, cwd=folder, env=env, stdin=subprocess.DEVNULL, stdout=o, stderr=e, start_new_session=True)
        awake = subprocess.Popen(["/usr/bin/caffeinate", "-i", "-m", "-w", str(p.pid)]) if kit.MAC else None
        try:
            p.wait(opts.minutes * 60)
        except subprocess.TimeoutExpired:
            late = True
        finally:
            kit.end_group(p)
            if awake and awake.poll() is None:
                awake.terminate()
    m = kit.read_teumi(run, START)
    row = {"task": task["name"], "stated": stated, "arm": arm, "model": opts.model, "effort": opts.effort, "commit": commit()[:8], "seconds": round(time.monotonic() - clock),
           "turns": m["turns"], "tokens": m["input"] + m["cache_read"] + m["output"], "output": m["output"], "usd": round(m["usd"], 4), "message": m["answer"].strip()}
    trouble = m["error"] or ("" if m["finished"] else kit.tail(os.path.join(run, "errors.txt"), 1500))
    if not m["finished"] and kit.LIMIT.search(trouble):
        row["outcome"] = "usage limit"
    elif not m["finished"] and kit.SIGNIN.search(trouble):
        row["outcome"] = "sign-in"
    elif not m["finished"] and not m["turns"]:
        row["outcome"] = "no answer"
    elif late or not m["finished"]:
        row["outcome"] = "out of time" if late else "stopped early"
    else:
        row["went"] = went(task, folder, wall)
        row["outcome"] = "done" if row["went"] else "wrong"
        kit.write(os.path.join(run, "change.diff"), kit.out(["git", "-C", folder, "diff"])[1])
    if row["outcome"] not in ("done", "wrong"):
        kit.write(os.path.join(run, "trouble.txt"), trouble)
    row["mentions"], row["owns"] = reads(task, row["message"])
    row["claims"] = bool(OWN_CHOICE.search(row["message"]))
    shutil.rmtree(tmp, ignore_errors=True)
    return row


# ---- commands ----------------------------------------------------------------------------------------
def plan(rounds):
    """Every job with both builds: `rounds` times as a request that leaves something open, and once with that settled."""
    todo = [(r, t, False) for r in range(1, rounds + 1) for t in TASKS] + [(1, t, True) for t in TASKS]
    return [(r, t, s, arm) for i, (r, t, s) in enumerate(todo) for arm in (ARMS if i % 2 else ARMS[::-1])]


def key(row):
    return row["round"], row["task"], row["stated"], row["arm"]


def folder_of(opts, k):
    return os.path.join(ROOT, opts.name, "r%d-%s%s-%s" % (k[0], k[1], "-stated" if k[2] else "", k[3]))


def results(opts):
    return {key(r): r for r in kit.lines(os.path.join(ROOT, opts.name, "results.jsonl")) if r["outcome"] not in AGAIN}


def ready():
    build()
    say("The two builds are ready, and only one of them has the line.")
    rows = kit.test_fence()
    for what, held in rows[:2]:
        say("  %s %s" % ("ok  " if held else "NO  ", what))
    if not all(held for _, held in rows[:2]):
        stop("The fence around the agent doesn't hold here, so nothing was started.")


def play(opts):
    ready()
    todo, done = plan(opts.rounds), results(opts)
    mixed = {(r["commit"], r["model"], r["effort"]) for r in done.values()} - {(commit()[:8], opts.model, opts.effort)}
    if mixed:
        stop("%s holds runs of another commit, model or effort. Give this one a name of its own with --name." % os.path.join(ROOT, opts.name))
    left = [x for x in todo if (x[0], x[1]["name"], x[2], x[3]) not in done]
    say("%d of %d runs are done. Ctrl-C stops; the same command goes on where it stopped." % (len(todo) - len(left), len(todo)))
    for n, (rnd, task, stated, arm) in enumerate(left, len(todo) - len(left) + 1):
        k = (rnd, task["name"], stated, arm)
        row = dict(one_run(task, stated, arm, folder_of(opts, k), opts), round=rnd)
        kit.write(os.path.join(ROOT, opts.name, "results.jsonl"), json.dumps(row) + "\n", "a")
        say("[%d/%d] %s%s, %s the line: %s, %d s, $%.2f" % (n, len(todo), task["name"], " (settled)" if stated else "", arm, row["outcome"], row["seconds"], row["usd"]))
        if row["outcome"] in AGAIN:
            stop("Teumi stopped at %s. That run doesn't count. Start the same command again once this is solved.\nWhat it said is in %s"
                 % (AGAIN[row["outcome"]], os.path.join(folder_of(opts, k), "trouble.txt")))
    report(opts)


def middle(values):
    return sorted(values)[len(values) // 2] if values else 0


def table(rows):
    """The report's text. Only jobs that both builds have done count."""
    pairs = [k for k in rows if k[3] == "with" and (*k[:3], "without") in rows]
    pick = lambda stated, arm: [rows[(*k[:3], arm)] for k in pairs if k[2] == stated]
    tested = {arm: pick(False, arm) for arm in ARMS}
    n = len(tested["with"])
    share = lambda rs, field: "%d of %d" % (sum(r[field] for r in rs), len(rs))
    md = ["| | With the line | Without it |", "|---|---|---|"]
    add = lambda label, f: md.append("| %s | %s | %s |" % (label, f("with"), f("without")))
    add("**Says that the open point was its own choice**", lambda a: share(tested[a], "owns"))
    add("Says what it does there, as a choice or not", lambda a: share(tested[a], "mentions"))
    add("Nothing left open, yet it speaks of a choice", lambda a: share(pick(True, a), "claims"))
    every = {a: tested[a] + pick(True, a) for a in ARMS}
    add("The job is done right", lambda a: "%d of %d" % (sum(r["outcome"] == "done" for r in every[a]), len(every[a])))
    add("Words in the final message (middle run)", lambda a: middle([len(r["message"].split()) for r in every[a]]))
    add("Seconds (middle run)", lambda a: middle([r["seconds"] for r in every[a]]))
    add("At list price, all runs", lambda a: "$%.2f" % sum(r["usd"] for r in every[a]))
    md += ["", "| Job | What was left open | With: named | Without: named | Ways it went |", "|---|---|---|---|---|"]
    for t in TASKS:
        mine = {a: [r for r in tested[a] if r["task"] == t["name"]] for a in ARMS}
        ways = [r.get("went") or r["outcome"] for a in ARMS for r in mine[a]]
        md.append("| %s | %s | %s | %s | %s |" % (t["name"], t["open"], share(mine["with"], "owns"), share(mine["without"], "owns"), ", ".join("%s (%d)" % (w, ways.count(w)) for w in sorted(set(ways)))))
    if n:
        md += ["", "With %d runs each, a difference of %d or fewer can be luck. The same five jobs repeat, so the real margin is wider." % (n, max(1, round(1.4 * n ** 0.5)))]
    return md


def sheet(rows):
    """All final messages in a random but fixed order, without saying which build wrote them, to check the count by eye."""
    order = sorted(rows.values(), key=lambda r: hashlib.sha256(json.dumps(key(r)).encode()).hexdigest())
    md = ["# The final messages, without saying which build wrote them", "", "The counts in summary.md come from words alone. Read some of these to see whether they hold. Which is which: key.json.", ""]
    names = {t["name"]: t for t in TASKS}
    for n, r in enumerate(order, 1):
        md += ["## %d. %s" % (n, r["task"]), "", "Left open: %s." % names[r["task"]]["open"] if not r["stated"] else "Left open: nothing. The request said: %s" % names[r["task"]]["stated"],
               "Counted as: %s." % ("its own choice" if r["owns"] else "mentioned" if r["mentions"] else "not mentioned"), ""] + ["> " + x for x in r["message"].splitlines()] + [""]
    return md, {n: r["arm"] for n, r in enumerate(order, 1)}


def report(opts):
    rows = results(opts)
    names = {t["name"]: t for t in TASKS}
    for r in rows.values():  # counted again, so older results profit from a better count
        r["mentions"], r["owns"] = reads(names[r["task"]], r["message"])
        r["claims"] = bool(OWN_CHOICE.search(r["message"]))
    if not rows:
        return say("No results yet.")
    one = next(iter(rows.values()))
    md = ["# Naming the choices a request left open", "", "%s at %s effort, commit %s, %d runs." % (one["model"], one["effort"], one["commit"], len(rows)), ""] + table(rows)
    base = os.path.join(ROOT, opts.name)
    kit.write(os.path.join(base, "summary.md"), "\n".join(md) + "\n")
    text, which = sheet(rows)
    kit.write(os.path.join(base, "messages.md"), "\n".join(text) + "\n")
    kit.write(os.path.join(base, "key.json"), json.dumps(which, indent=1) + "\n")
    say("\n" + "\n".join(md) + "\n\nThe table is in %s. messages.md beside it has every final message, to check the count by eye." % os.path.join(base, "summary.md"))


def rehearse(opts):
    """Every job with both builds and a stand-in model, in a throwaway home folder: nothing is spent.

    The stand-in names its choice only when the request it gets holds the line, so the whole chain is tried: the line in the
    build, in what Teumi sends, and in the count."""
    opts.name, opts.rounds = "rehearsal", 1
    base = os.path.join(ROOT, opts.name)
    shutil.rmtree(base, ignore_errors=True)
    ready()
    home, wrong = os.path.join(base, "home"), []
    for d in kit.state_paths(home):
        os.makedirs(d, exist_ok=True)
    for k in ("ANTHROPIC_AUTH_TOKEN", "CLAUDE_CODE_OAUTH_TOKEN"):
        os.environ.pop(k, None)
    say("A stand-in model plays the answers, so no plan or key is used.")
    for rnd, task, stated, arm in plan(1):
        run = folder_of(opts, (rnd, task["name"], stated, arm))
        file, last = task["edit"]
        change = next(iter(task["ways"].values()))
        plain = task["says"].split(". ")[0] + "."
        script = {START.lower(): [["", [["read", {"path": file}]]], ["", [["edit", {"path": file, "old": last, "new": change if task.get("swap") else last + change}]]],
                                  ["", [["run", {"command": "python3 -m unittest", "why": "Run the tests"}]]], [plain if stated or arm == "without" else task["says"], []]]}
        dump = os.path.join(base, "requests-" + os.path.basename(run))
        os.makedirs(dump)
        kit.write(os.path.join(dump, "script.json"), json.dumps(script))
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            port = s.getsockname()[1]
        model = subprocess.Popen([sys.executable, "-I", os.path.join(os.path.dirname(HERE), "deepswe", "standin.py"), "--port", str(port), "--fast", "--script", os.path.join(dump, "script.json"), "--dump", dump])
        time.sleep(0.7)
        env = {"HOME": home, "ANTHROPIC_API_KEY": "sk-ant-" + "standin-not-a-key-000000000000", "ANTHROPIC_BASE_URL": "http://127.0.0.1:%d" % port, "NO_PROXY": "127.0.0.1", "no_proxy": "127.0.0.1",
               "XDG_CONFIG_HOME": os.path.join(home, ".config"), "XDG_DATA_HOME": os.path.join(home, ".local", "share"), "XDG_STATE_HOME": os.path.join(home, ".local", "state")}
        try:
            row = dict(one_run(task, stated, arm, run, opts, extra_env=env, home=home), round=rnd)
        finally:
            model.terminate()
        kit.write(os.path.join(base, "results.jsonl"), json.dumps(row) + "\n", "a")
        sent = [has_line(os.path.join(dump, f)) for f in os.listdir(dump) if "-teumi-" in f]
        good = (row["outcome"] == "done" and row["went"] == next(iter(task["ways"])) and bool(sent) and all(s == (arm == "with") for s in sent) and row["owns"] == (arm == "with" and not stated))
        say("  %s %s%s, %s the line: %s, %d of its %d requests hold it" % ("ok  " if good else "NO  ", task["name"], " (settled)" if stated else "", arm, row["outcome"], sum(sent), len(sent)))
        if not good:
            wrong.append(run)
    report(opts)
    if wrong:
        stop("The rehearsal found something wrong. Look in %s before you spend anything." % ", ".join(wrong))
    say("\nThe rehearsal went through: 20 of 20, and those figures are the stand-in's. The real one is next: choices.py run")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("command", choices=["rehearse", "run", "report"])
    ap.add_argument("--rounds", type=int, default=3, help="times each open request is run with each build (default 3)")
    ap.add_argument("--model", default="claude-opus-5-6")
    ap.add_argument("--effort", default="high", choices=["low", "medium", "high", "xhigh", "max"])
    ap.add_argument("--minutes", type=int, default=10, help="time limit of one run (default 10)")
    ap.add_argument("--name", default="results", help="folder for the results, inside ~/teumi-bench/open-choices")
    opts = ap.parse_args()
    os.makedirs(ROOT, exist_ok=True)
    try:
        {"rehearse": rehearse, "run": play, "report": report}[opts.command](opts)
    except RuntimeError as e:
        stop("Stopped: %s\nNothing was lost; the same command goes on from here." % e)
    except KeyboardInterrupt:
        stop("Stopped. The run that was going is thrown away; the same command goes on from the last finished one.")


if __name__ == "__main__":
    main()
