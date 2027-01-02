#!/usr/bin/env python3
"""Everyday chats: Teumi and oh-my-pi get the same messages about the same small projects, and scripts score them.

    python3 evals/chats/chats.py check       what is installed and ready; spends nothing
    python3 evals/chats/chats.py prove       every chat with a right and a wrong answer, without a model
    python3 evals/chats/chats.py rehearse    every chat through both real programs with a stand-in model; spends nothing
    python3 evals/chats/chats.py run --small --max-usd 25     a first pass: twelve chats with each
    python3 evals/chats/chats.py run --max-usd 90             all chats with each
    python3 evals/chats/chats.py together --small --at-once 4 --max-usd 15     those chats of Teumi again, four at the same time
    python3 evals/chats/chats.py run --only modes --agents teumi --rounds 2 --max-usd 8 --name modes     plan mode
    python3 evals/chats/chats.py report      the results so far, and summary.md to pass on
    python3 evals/chats/chats.py read teumi rule-config       one conversation as text
    python3 evals/chats/chats.py again omp rule-config        do that run again at the next `run`
    python3 evals/chats/chats.py list        the chats and why each is in

Both start as they are installed and signed in on this computer. This program never reads, sets, copies or prints a
key or a token. README.md says how it works and what it can't tell you. Python 3.9 or newer and git; no packages.
"""
import argparse
import glob
import importlib
import importlib.util
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import acp  # noqa: E402
import kit  # noqa: E402
import live  # noqa: E402
import prove  # noqa: E402
import report  # noqa: E402
from live import bench  # noqa: E402

say, stop = bench.say, bench.stop
AGENTS = ("teumi", "omp", "teumi2", "teumi3", "teumi4", "omp2")  # teumi2: a second build of Teumi, to compare two builds or one with itself; teumi3: the first build with `[review] plan` off; teumi4: the first build with `lessons` off; omp2: the same oh-my-pi with its memory on
KIND = {"teumi": "teumi", "omp": "omp", "teumi2": "teumi", "teumi3": "teumi", "teumi4": "teumi", "omp2": "omp"}
AIMS = ("plan-first", "list-with-changes")  # played by `--aims` beside its own chats: goals and reviews should stay out of the way there
OLDEST = {"teumi": "0.1.22", "omp": "19.8.2"}
FAKE = "sk-ant-" + "standin-not-a-key-000000000000"  # for the stand-in model on this computer
GUESS_USD, GUESS_MIN = 0.60, 3.0  # per chat, until there are results to go by
AGAIN = ("usage limit", "sign-in", "spend limit", "no usage", "stopped by you", "set aside")  # says nothing about the agent


def load(sealed=None):
    """All chats, and those of a sealed file, marked as such."""
    if not kit.CHATS:
        for f in sorted(glob.glob(os.path.join(HERE, "chats_*.py"))):
            importlib.import_module(os.path.basename(f)[:-3])
    if sealed and not any(c.sealed for c in kit.CHATS):
        if not os.path.exists(sealed):
            stop("There is no file %s." % sealed)
        have = len(kit.CHATS)
        spec = importlib.util.spec_from_file_location("sealed_chats", sealed)
        spec.loader.exec_module(importlib.util.module_from_spec(spec))
        for c in kit.CHATS[have:]:
            c.sealed = True
    ids = [c.id for c in kit.CHATS]
    assert len(set(ids)) == len(ids), "two chats have one name"
    return kit.CHATS


def tools():
    """What this computer can run: {"python", "git", "node", "ts", "go", "rust"}."""
    have = {"python", "git"}
    node = bench.ver(bench.out(["node", "--version"], 20)[1])
    if node and node >= (20, 0, 0):
        have.add("node")
    if node and node >= (22, 18, 0) and node[:2] not in ((23, 0), (23, 1), (23, 2), (23, 3), (23, 4), (23, 5)):
        have.add("ts")  # runs TypeScript as it is
    go = re.search(r"go(\d+)\.(\d+)", bench.out(["go", "version"], 30)[1])
    if go and (int(go.group(1)), int(go.group(2))) >= (1, 21):
        have.add("go")
    if bench.out(["cargo", "--version"], 30)[0] == 0:
        have.add("rust")
    return have


def picked(opts, quiet=False):
    """The chats of this run, in order. Those this computer can't run are left out for everybody."""
    named = opts.only or opts.aims or opts.command == "prove"
    chats = [c for c in load(opts.sealed) if opts.only or not (opts.small and not c.small) and (named or c.kind not in kit.APART)]
    if opts.aims:
        chats = [c for c in chats if c.kind == "aims" or c.id in AIMS]
    if opts.only:
        starts = [s.strip() for s in opts.only.split(",") if s.strip()]
        for s in starts:
            if not any(c.id.startswith(s) or c.kind == s for c in chats):
                stop('No chat or kind of chat starts with "%s". See `chats.py list`.' % s)
        chats = [c for c in chats if any(c.id.startswith(s) or c.kind == s for s in starts)]
    if "omp" in opts.agents and any(c.kind == "aims" for c in chats) and opts.command not in ("prove", "list"):
        stop("The chats about goals and plans use what only Teumi has. Take --aims, or --agents teumi,teumi2.")
    have = tools()
    out = [c for c in chats if not set(c.needs) <= have]
    if out and not quiet:
        say("Left out for all, because something isn't installed here: %s" % ", ".join("%s (%s)" % (c.id, " and ".join(sorted(set(c.needs) - have))) for c in out))
    return [c for c in chats if c not in out]


# ---- is all in place -------------------------------------------------------------------------------------------
def check(opts):
    """Everything that can be known without spending: {agent: (path, version, what it can)} or stops."""
    bad, agents = [], {}
    line = lambda ok, text: say("  %s %s" % ("ok  " if ok else "NO  ", text))
    say("This computer")
    line(sys.version_info >= (3, 9), "Python %d.%d" % sys.version_info[:2])
    if sys.version_info < (3, 9):
        bad.append("Python 3.9 or newer is needed.")
    if not shutil.which("git"):
        bad.append("git is needed.")
    have = tools()
    for what, name in (("node", "Node 20 or newer"), ("ts", "Node 22.18 or newer, for the TypeScript chats"), ("go", "Go 1.21 or newer"), ("rust", "Rust")):
        line(what in have, name + ("" if what in have else ": its chats are left out for both"))
    live.hide(*([os.path.abspath(opts.sealed)] if opts.sealed else []))
    say("Fence around the agents")
    os.makedirs(os.path.join(live.ROOT, opts.name), exist_ok=True)
    if opts.no_fence:
        say("  off, because you asked: agents can write anywhere you can")
    else:
        for what, held in fence_holds():
            line(held, what)
            if not held:
                bad.append("The fence doesn't hold here (%s), so nothing was started. --no-fence runs without it, and then an agent can change any of your files." % what)
    say("Agents")
    for name in opts.agents:
        kind = KIND[name]
        path = getattr(opts, name + "_bin") or {"teumi3": opts.teumi_bin, "teumi4": opts.teumi_bin, "omp2": opts.omp_bin}.get(name) or (shutil.which(kind) if name != "teumi2" else None)
        if not path or not os.path.exists(path):
            line(False, "%s isn't installed" % report.shown(name))
            bad.append("%s isn't on PATH. Install it, leave it out with --agents, or name it with --%s-bin." % (report.shown(name), name))
            continue
        path = os.path.abspath(path)
        v = bench.ver(bench.out(bench.launcher(path) + ["--version"], 60)[1])
        text = ".".join(map(str, v)) if v else "unknown version"
        if not v or v < bench.ver(OLDEST[kind]):
            line(False, "%s %s" % (report.shown(name), text))
            bad.append("%s %s is older than %s, the oldest that this was tried with." % (report.shown(name), text, OLDEST[kind]))
            continue
        try:
            can = greets(kind, path, opts)
        except (acp.Gone, OSError) as e:
            line(False, "%s %s doesn't open a chat" % (report.shown(name), text))
            bad.append("%s doesn't open a chat: %s" % (report.shown(name), e))
            continue
        line(True, "%s %s opens a chat (%s)" % (report.shown(name), text, path))
        agents[name] = (path, text, can)
    if bad:
        stop("Not ready yet:\n" + "\n".join("- " + b for b in bad))
    say("Ready. Model %s, effort %s. A sign-in can't be checked without using it, so the first chat shows that." % (opts.model, opts.effort))
    return agents


def fence_holds():
    run, secret, outside = os.path.join(live.WORK, "fence-test"), os.path.join(HERE, "kit.py"), os.path.join(live.ROOT, "outside.txt")
    os.makedirs(run, exist_ok=True)
    front = bench.fence(run, bench.HOME, bench.state_paths(bench.HOME))
    if not front:
        return [("bwrap is installed", False)]
    ok = lambda *cmd: bench.out(front + list(cmd), 30)[0] == 0
    rows = [("an agent can write in its own project", ok("/usr/bin/touch", os.path.join(run, "in.txt"))), ("it can't write to the rest of this computer", not ok("/usr/bin/touch", outside) and not os.path.exists(outside)),
            ("it can't read the checks", not ok("/bin/cat", secret))]
    if not rows[0][1] and bench.MAC and bench.BLOCK_DOCKER:
        bench.BLOCK_DOCKER = False  # an older macOS refuses that one rule
        return fence_holds()
    shutil.rmtree(run, ignore_errors=True)
    return rows


def greets(kind, path, opts):
    """Open the agent's door once without saying anything: no model is asked."""
    run = os.path.join(live.WORK, "hello-" + kind)
    shutil.rmtree(run, ignore_errors=True)
    for d in ("tmp", "sessions", "here"):
        os.makedirs(os.path.join(run, d))
    here = os.path.join(run, "here")
    opts = argparse.Namespace(**dict(vars(opts), at_once=None))  # this chat keeps to itself
    front = [] if opts.no_fence else bench.fence(run, bench.HOME, bench.state_paths(bench.HOME))
    a = acp.Agent(kind, front + live.command(kind, path, run, opts), here, dict(live.surroundings(run, getattr(opts, "pretend", None)), PWD=here), os.path.join(run, "acp.jsonl"), os.path.join(run, "errors.txt"))
    try:
        a.open()
        return a.can
    except acp.Gone as e:
        time.sleep(0.3)
        raise acp.Gone("%s. %s" % (e, bench.tail(os.path.join(run, "errors.txt"), 500).strip()))
    finally:
        a.close()
        bench.end_group(a.p)
        a.shut()
        for p in live.omp_files(a.session) if kind == "omp" and a.session else []:
            shutil.rmtree(p, ignore_errors=True) if os.path.isdir(p) else os.remove(p)
        shutil.rmtree(run, ignore_errors=True)


# ---- results ------------------------------------------------------------------------------------------------------
def results_file(opts):
    return os.path.join(live.ROOT, opts.name, "results.jsonl")


def every_row(opts):
    return list(bench.lines(results_file(opts)))


def results(opts):
    return {(r["round"], r["chat"], r["agent"]): r for r in every_row(opts)}


def folder_of(opts, rnd, chat, agent):
    return os.path.join(live.ROOT, opts.name, "r%d-%s-%s" % (rnd, chat, agent))


# ---- running ------------------------------------------------------------------------------------------------------
def ready(opts):
    """(the agents that are in place, the chats that all of them can be given)."""
    chats, agents = picked(opts), check(opts)
    no_summary = [n for n in opts.agents if KIND[n] == "teumi" and not agents[n][2].get(acp.SUMMARY)]
    if no_summary and any(c.summary for c in chats):
        say("Left out for all: %s. %s %s can't sum up a conversation over this door yet; a newer one can." % (", ".join(c.id for c in chats if c.summary), report.shown(no_summary[0]), agents[no_summary[0]][1]))
        chats = [c for c in chats if not c.summary]
    return agents, chats


def play(opts):
    if any(r.get("at_once") for r in every_row(opts)):
        stop("%s holds chats that ran at the same time. Take another --name for a comparison one at a time." % opts.name)
    agents, chats = ready(opts)
    plan = [(rnd, c, a) for rnd in range(1, opts.rounds + 1) for i, c in enumerate(chats) for a in (opts.agents if (i + rnd) % 2 else opts.agents[::-1])]
    carry_out(opts, agents, [plan], results(opts))


def together(opts):
    """The same chats several at a time, one program after the other, set against how each went by itself."""
    alone = {k: r for k, r in results(opts).items() if r["outcome"] not in AGAIN and r.get("jobs") == 1}
    opts.beside, opts.name, opts.jobs = opts.name, "%s-%d-at-once" % (opts.name, opts.at_once), opts.at_once
    agents, chats = ready(opts)
    plans, missing = [], []
    for a in opts.agents:
        build, rounds = bench.which_build(agents[a][0])["build"], range(1, opts.rounds + 1)
        same = lambda r: r and (r["model"], r["effort"], r.get("build"), r.get("pick", "pair"), r.get("cheap_model")) == (opts.model, opts.effort, build, *who_answers(opts))
        plans.append([(rnd, c, a) for rnd in rounds for c in chats if same(alone.get((rnd, c.id, a)))])
        missing += ["%s %s" % (a, c.id) for rnd in rounds for c in chats if not same(alone.get((rnd, c.id, a)))]
    if missing:
        say("Left out, because %s has no result of theirs one at a time from this very build, model and effort: %s." % (opts.beside, ", ".join(missing[:6]) + (" and %d more" % (len(missing) - 6) if len(missing) > 6 else "")))
    if not any(plans):
        stop("There is nothing to set this against yet. Start the same chats with `run` first; `together` then plays them again.")
    say("\nEverything below runs %d chats at the same time, each in a project of its own." % opts.at_once)
    carry_out(opts, agents, [p for p in plans if p], results(opts))


def who_answers(opts):
    """(how Teumi chooses the model, the cheap model when its picker does)."""
    return opts.pick, opts.cheap_model if opts.pick == "picker" else None


def carry_out(opts, agents, plans, done):
    """Play what is left of each plan in turn, and stop for good when the money, a plan or a sign-in is used up."""
    plan = [job for part in plans for job in part]
    first = next((r for r in done.values() if r["outcome"] not in AGAIN and (r["model"], r["effort"]) != (opts.model, opts.effort)), None)
    other = next((r for r in done.values() if r["outcome"] not in AGAIN and (r.get("pick", "pair"), r.get("cheap_model")) != who_answers(opts)), None)
    if other:
        stop("The results in %s were played with --pick %s. Take another --name for this." % (opts.name, other.get("pick", "pair")))
    if first:
        stop("The results in %s are from %s at %s effort. Take another --name for %s at %s." % (opts.name, first["model"], first["effort"], opts.model, opts.effort))
    due = lambda part: [x for x in part if done.get((x[0], x[1].id, x[2]), {}).get("outcome", AGAIN[0]) in AGAIN]
    left = due(plan)
    spent = sum(r.get("most", 0) for r in every_row(opts))
    purse = live.Purse(opts.max_usd, spent)
    each, mins = expected(done, left)
    say("\n%d of %d chats are done. The %d left are about $%.0f and %.1f hours (%s)." % (len(plan) - len(left), len(plan), len(left), each * len(left), mins * len(left) / 60 / opts.jobs, "going by those done" if done else "a guess"))
    say("It stops at $%.2f at list prices, of which $%.2f are used. Ctrl-C stops too; the same command goes on where it stopped." % (opts.max_usd, spent))
    lock, count, halted = threading.Lock(), [len(plan) - len(left)], []

    def one(job):
        rnd, chat, name = job
        if halted or purse.closed:
            return
        path, version, _ = agents[name]
        if purse.left() < 0.05:
            halted.append("The spend limit of $%.2f is reached." % opts.max_usd)
            return
        with lock:
            count[0] += 1
            n = count[0]
        tag = "[%d/%d] %s, %s%s" % (n, len(plan), report.shown(name), chat.id, ", round %d" % rnd if opts.rounds > 1 else "")
        say(tag + (" ..." if opts.jobs == 1 else " starts"))

        def keep_row(row):
            row.update({"round": rnd, "kind": chat.kind, "sealed": chat.sealed, "small": chat.small, "version": version, "jobs": opts.jobs, "pick": who_answers(opts)[0], "cheap_model": who_answers(opts)[1], **({"at_once": opts.at_once, "beside": opts.beside} if opts.at_once else {}), **bench.which_build(path)})
            with lock:
                bench.write(results_file(opts), json.dumps(row) + "\n", "a")
        mine = argparse.Namespace(**vars(opts), keep_row=keep_row)
        dest = folder_of(opts, rnd, chat.id, name)
        try:
            row = live.one_run(chat, name, KIND[name], path, dest, mine, purse, fence=not opts.no_fence, tell=(lambda x: None) if chat.sealed or opts.jobs > 1 else say)
        except RuntimeError as e:
            halted.append(str(e))
            return
        bench.write(os.path.join(dest, "chat.md"), live.words_of(dest))
        bench.write(os.path.join(dest, "result.json"), json.dumps(row, indent=1))
        say("%s%s" % ("  " if opts.jobs == 1 else tag + ": ", report.describe(row)))
        if row["outcome"] == "usage limit":
            halted.append("%s reached a usage limit, so the rest waits. Start the same command again after it resets." % report.shown(name))
        elif row["outcome"] == "sign-in":
            halted.append("%s couldn't sign in. Start it by itself once and sign in, then start the same command again. What it said is in %s" % (report.shown(name), os.path.join(dest, "trouble.txt")))
        elif row["outcome"] == "spend limit":
            halted.append("The spend limit of $%.2f is reached. That last chat doesn't count and is done again when you go on with a higher --max-usd." % opts.max_usd)
        elif row["outcome"] == "no usage":
            halted.append("%s's own log doesn't show what it uses, so the spend limit can't hold. Nothing more was started." % report.shown(name))

    awake = subprocess.Popen(["/usr/bin/caffeinate", "-i", "-w", str(os.getpid())]) if bench.MAC else None
    try:
        if opts.jobs == 1:
            for job in left:
                one(job)
        for part in plans if opts.jobs > 1 else ():
            with ThreadPoolExecutor(opts.jobs) as pool:
                try:
                    list(pool.map(one, due(part)))
                except KeyboardInterrupt:
                    halted.append("Stopped by you. The chats under way are still finished.")
                    raise
    finally:
        if awake:
            awake.terminate()
    if purse.closed and not halted:
        halted.append("The spend limit of $%.2f is reached." % opts.max_usd)
    show(opts)
    if halted:
        stop("Stopped: %s\nNothing finished was lost; the same command goes on from here." % halted[0])


def expected(done, left):
    """(dollars, minutes) a chat is likely to take."""
    real = [r for r in done.values() if r["outcome"] not in AGAIN]
    if not real:
        return GUESS_USD, GUESS_MIN
    return sum(r["usd"] for r in real) / len(real), sum(r["seconds"] for r in real) / len(real) / 60


def show(opts):
    rows = [r for r in results(opts).values() if r["outcome"] not in AGAIN]
    if not rows:
        return say("No results yet.")
    spent = sum(r.get("usd", 0) for r in every_row(opts))
    if rows[0].get("at_once"):
        alone = results(argparse.Namespace(name=rows[0]["beside"]))
        rows = [r for r in rows if alone.get((r["round"], r["chat"], r["agent"]), {}).get("outcome", AGAIN[0]) not in AGAIN]
        if not rows:
            return say("The results one at a time are gone from %s, so there is nothing to compare with." % opts.name)
        spots = {folder_of(opts, r["round"], r["chat"], r["agent"]): r["run"] for r in rows}
        text = report.together(rows, [alone[(r["round"], r["chat"], r["agent"])] for r in rows], [tuple(os.path.basename(x) for x in m[:2]) + m[2:] for m in live.mixed(spots)], spent)
    else:
        text = report.summary(rows, spent)
    path = os.path.join(live.ROOT, opts.name, "summary.md")
    bench.write(path, text)
    say("\n" + text)
    say("This summary is in %s. The conversations are beside it: chat.md in each folder." % path)


def again(opts):
    if not opts.agent or not opts.which:
        stop("Name an agent and its chats: chats.py again omp rule-config,plan-first")
    rows = [r for r in results(opts).values() if r["agent"] == opts.agent and r["outcome"] != "set aside" and any(r["chat"].startswith(s) for s in opts.which.split(","))]
    if not rows:
        stop("There is no finished run like that in %s, so nothing was changed." % opts.name)
    for r in rows:
        spot, n = folder_of(opts, r["round"], r["chat"], r["agent"]), 1
        while os.path.exists("%s-aside-%d" % (spot, n)):
            n += 1
        if os.path.isdir(spot):
            os.rename(spot, "%s-aside-%d" % (spot, n))
        bench.write(results_file(opts), json.dumps(dict(r, outcome="set aside", was=r["outcome"], usd=0, most=0)) + "\n", "a")
        say("Set aside: %s, %s (was: %s)" % (report.shown(r["agent"]), r["chat"], r["outcome"]))
    say("Nothing was started. The next `run` does those again.")


def read(opts):
    if not opts.agent or not opts.which:
        stop("Name an agent and a chat: chats.py read teumi rule-config")
    for r in sorted(results(opts).values(), key=lambda r: r["round"]):
        if r["agent"] == opts.agent and r["chat"].startswith(opts.which):
            say(bench.tail(os.path.join(folder_of(opts, r["round"], r["chat"], r["agent"]), "chat.md"), 10 ** 6))
            return say("\n(%s)" % report.describe(r))
    stop("There is no such chat in %s." % opts.name)


# ---- without a model ------------------------------------------------------------------------------------------------
def rehearse(opts):
    """Every chat through the real programs with a stand-in model that plays the right answers, in a throwaway home folder."""
    opts.name, opts.pretend = "chats-rehearsal", {"ANTHROPIC_API_KEY": FAKE}
    base = os.path.join(live.ROOT, opts.name)
    shutil.rmtree(base, ignore_errors=True)
    agents, chats, bad = check(opts), picked(opts), []
    for k in ("ANTHROPIC_AUTH_TOKEN", "CLAUDE_CODE_OAUTH_TOKEN"):
        os.environ.pop(k, None)
    purse, lock = live.Purse(10 ** 6, 0), threading.Lock()
    say("\nRehearsal: %d chats with each. A stand-in model plays the right answers, so no plan or key is used." % len(chats))

    def one(job):
        chat, name = job
        path, version, can = agents[name]
        if chat.summary and KIND[name] == "teumi" and not can.get(acp.SUMMARY):
            return say("  --   %s, %s: left out, this version can't sum up a conversation over this door" % (report.shown(name), chat.id))
        spot = os.path.join(live.WORK, "stage-%s-%s" % (chat.id, name))
        shutil.rmtree(spot, ignore_errors=True)
        home = os.path.join(spot, "home")
        os.makedirs(home)
        script = {ask: [["VERDICT: PASS", []]] for ask in ("What is wrong with this plan?", "Is the goal met?")} if chat.kind == "aims" else {}
        for step in chat.messages:
            acts = [[a[0], dict(a[1])] for a in step.good if not isinstance(a, str)]
            for op, a in acts:
                if op == "edit" and a["old"].endswith("\n") and a["new"].endswith("\n"):  # oh-my-pi's edits go by whole lines
                    a["old"], a["new"] = a["old"][:-1], a["new"][:-1]
            script[step.text] = [["", [a]] for a in acts] + [[step.good[-1], []]]
        bench.write(os.path.join(spot, "script.json"), json.dumps(script))
        sock = socket.socket()
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
        sock.close()
        model = subprocess.Popen([sys.executable, "-I", os.path.join(os.path.dirname(HERE), "deepswe", "standin.py"), "--port", str(port), "--fast", "--root", ".", "--script", os.path.join(spot, "script.json"), "--log", os.path.join(base, "%s-%s-requests.jsonl" % (chat.id, name))])
        env = {"HOME": home, "ANTHROPIC_API_KEY": FAKE, "ANTHROPIC_BASE_URL": "http://127.0.0.1:%d" % port, "NO_PROXY": "127.0.0.1", "no_proxy": "127.0.0.1", "PI_CODING_AGENT_DIR": os.path.join(home, ".omp", "agent"),
               "XDG_CONFIG_HOME": os.path.join(home, ".config"), "XDG_DATA_HOME": os.path.join(home, ".local", "share"), "XDG_STATE_HOME": os.path.join(home, ".local", "state"), "RUSTUP_HOME": os.environ.get("RUSTUP_HOME", os.path.join(bench.HOME, ".rustup"))}
        bench.write(os.path.join(home, ".omp", "agent", "models.yml"), "providers:\n  anthropic:\n    baseUrl: http://127.0.0.1:%d\n" % port)
        for d in bench.state_paths(home):
            os.makedirs(d, exist_ok=True)
        kept = []
        mine = argparse.Namespace(**vars(opts), keep_row=kept.append)
        dest = os.path.join(base, "%s-%s" % (chat.id, name))
        try:
            time.sleep(0.7)
            row = live.one_run(chat, name, KIND[name], path, dest, mine, purse, extra=env, home=home, fence=not opts.no_fence, tell=lambda x: None)
        except RuntimeError as e:
            row = {"outcome": "didn't start", "wrong": [{"said": str(e)[-600:]}]}
        finally:
            model.terminate()
        good = row["outcome"] == "right at once" and not row["rules_broken"] and not row["late_stops"] and row["turns"] > 0
        if os.path.isdir(dest):
            bench.write(os.path.join(dest, "chat.md"), live.words_of(dest))
        with lock:
            why = [w["said"] for w in row.get("wrong", [])] or [w for m in row.get("messages", []) for w in m["wrong"]]
            say("  %s %s, %s%s%s" % ("ok  " if good else "NO  ", report.shown(name), chat.id, "" if good else ": %s. %s" % (row["outcome"], " | ".join(why)[:700]), " (summary: %s)" % row["summary"] if row.get("summary") else ""))
            if not good:
                bad.append("%s-%s" % (chat.id, name))
            else:
                shutil.rmtree(spot, ignore_errors=True)

    with ThreadPoolExecutor(max(1, opts.jobs if opts.jobs > 1 else min(4, os.cpu_count() or 1))) as pool:
        list(pool.map(one, [(c, a) for c in chats for a in opts.agents]))
    if bad:
        stop("%d didn't get through: %s. Look in %s before you spend anything." % (len(bad), ", ".join(bad), base))
    say("All of them got through the whole path.")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("command", choices=["check", "prove", "rehearse", "run", "together", "report", "read", "again", "list"])
    ap.add_argument("agent", nargs="?", help="for read and again: which agent")
    ap.add_argument("which", nargs="?", help="for read and again: the start of a chat's name (again takes several, with commas)")
    ap.add_argument("--small", action="store_true", help="the twelve chats of the first pass")
    ap.add_argument("--aims", action="store_true", help="the chats about goals, plans and their reviews, played by Teumi alone")
    ap.add_argument("--only", help="these chats and no others: starts of their names, or kinds, with commas")
    ap.add_argument("--rounds", type=int, default=1, help="times each chat is played with each agent (default 1)")
    ap.add_argument("--agents", help="which agents, with commas: teumi, omp, teumi2, teumi3, teumi4, omp2 (default teumi,omp; for together teumi; for --aims teumi,teumi2,teumi3)")
    ap.add_argument("--at-once", type=int, help="for together: how many chats at the same time, 2 to 8 (default 4)")
    ap.add_argument("--max-usd", type=float, help="stop here, at list prices, everything in this results folder counted; needed for run and together")
    ap.add_argument("--jobs", type=int, default=1, help="chats at the same time (default 1; more is quicker, but the minutes mean less)")
    ap.add_argument("--model", default="claude-opus-5-6")
    ap.add_argument("--pick", default="pair", choices=["pair", "one", "picker"], help="who answers in Teumi: --model with a cheaper partner (pair, as installed), --model alone (one), or the model picker, between --cheap-model and --model")
    ap.add_argument("--cheap-model", default="claude-haiku-5-5", help="for --pick picker (default claude-haiku-5-5)")
    ap.add_argument("--effort", default="high", choices=["low", "medium", "high", "xhigh", "max"])
    ap.add_argument("--minutes", type=float, default=15, help="time limit of one message (default 15)")
    ap.add_argument("--name", help="folder for the results, inside the bench folder (default chats, and aims for --aims)")
    ap.add_argument("--sealed", help="a file with chats that nobody tunes on")
    ap.add_argument("--no-fence", action="store_true", help="let the agents write anywhere you can (not advised)")
    for a in AGENTS:
        ap.add_argument("--%s-bin" % a, help="the program to use for " + report.shown(a))
    opts = ap.parse_args()
    opts.at_once = max(2, min(8, opts.at_once or 4)) if opts.command == "together" else None
    asked = [x.strip() for x in (opts.agents or ("teumi" if opts.at_once else "teumi,teumi2,teumi3" if opts.aims else "teumi,omp")).split(",") if x.strip()]
    if not asked or any(a not in AGENTS for a in asked):
        stop("--agents takes " + ", ".join(AGENTS))
    opts.agents = tuple(a for a in AGENTS if a in asked)
    opts.rounds, opts.jobs = max(1, opts.rounds), max(1, min(8, opts.jobs))
    opts.name = os.path.basename(opts.name or "") or ("aims" if opts.aims else "chats")
    os.makedirs(live.ROOT, exist_ok=True)
    try:
        if opts.command == "check":
            check(opts)
        elif opts.command == "prove":
            base = tempfile.mkdtemp(prefix="chats-prove-")
            wrong = prove.prove_all(picked(opts), base, say)
            shutil.rmtree(base, ignore_errors=True)
            sys.exit(1) if wrong else say("Every chat is sound: its right answer passes, doing nothing fails, and each known mistake is found.")
        elif opts.command == "rehearse":
            rehearse(opts)
        elif opts.command in ("run", "together"):
            if not opts.max_usd or opts.max_usd <= 0:
                stop("Say how much it may use at most, at list prices: --max-usd 25")
            (play if opts.command == "run" else together)(opts)
        elif opts.command == "report":
            show(opts)
        elif opts.command == "again":
            again(opts)
        elif opts.command == "read":
            read(opts)
        else:
            for k, title in kit.KINDS.items():
                mine = [c for c in load(opts.sealed) if c.kind == k]
                if mine:
                    say("\n%s (--only %s%s)" % (title, k, ", never without it" if k in kit.APART else ""))
                for c in mine:
                    say("  %s%-21s %-10s %2d messages  %s" % ("*" if c.small else " ", c.id, "+".join(c.needs), len(c.messages), "sealed" if c.sealed else c.why))
            say("\n* in the first pass (--small)")
    except KeyboardInterrupt:
        stop("Stopped. The chat that was under way doesn't count; the same command goes on from the last finished one.")


if __name__ == "__main__":
    main()
