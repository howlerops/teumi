"""Plays one chat: sends the messages, looks after each one, says what is wrong, and writes down what it took."""
import fnmatch
import os
import subprocess

import kit

NUDGES = 2  # how often the person says what is wrong before going on


class Puppet:
    """Plays a chat from its written answers, without a model: a good one, or a bad one that the checks have to find."""

    def __init__(self, chat, root, bad=None, idle=False):
        self.chat, self.root, self.bad, self.idle, self.nudged, self.calls = chat, root, bad, idle, 0, {}

    def say(self, step, n, text, nudge, look):
        calls = {}
        good = [] if self.idle or nudge else step.good
        if self.bad and not nudge:
            good = self.bad.good if n == self.bad.at else self.bad.rest.get(n, step.good)
        answer, plan = "Done.", ""
        ed = kit.Editor(self.root)
        for i, act in enumerate(good):
            if isinstance(act, str):
                answer = act
                continue
            op, a = act
            if op == "plan":
                plan = "\n".join(a["items"])
                continue
            calls[str(i)] = {"kind": "execute" if op == "run" else op, "title": a.get("command") or a.get("path"), "input": "", "status": "completed"}
            if op == "write":
                ed.write(a["path"], a["text"])
            elif op == "edit":
                text_ = ed.read(a["path"])
                if text_.count(a["old"]) != 1 and self.bad and n > self.bad.at:
                    continue  # after a mistake the rest may not fit any more
                if text_.count(a["old"]) != 1:
                    raise AssertionError("%s message %d: `%s` stands %d times in %s" % (self.chat.id, n, a["old"][:60], text_.count(a["old"]), a["path"]))
                ed.write(a["path"], text_.replace(a["old"], a["new"]))
            elif op == "run" and not a["command"].startswith("sleep "):
                # It changes a file twice within a second, and Python would run what it compiled the first time.
                p = subprocess.run(["/bin/sh", "-c", a["command"]], cwd=self.root, env=dict(os.environ, PYTHONDONTWRITEBYTECODE="1"), stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=300)
                if p.returncode and not a["why"].startswith("may fail") and not (self.bad and n > self.bad.at):
                    raise AssertionError("%s message %d: `%s` ends with %d: %s" % (self.chat.id, n, a["command"], p.returncode, p.stdout.decode("utf8", "replace")[-800:]))
        return {"said": answer, "last": answer, "calls": calls, "seconds": 0, "first": 0, "plan": plan, "error": "", "stop": "end_turn", "why": "stop" if step.stop and not nudge else "", "word": "taken" if step.word and not nudge else "", "waits": []}

    def compact(self):
        return "summed up"

    def reopen(self):
        pass

    def fresh(self):
        pass

    def mode(self, name):
        pass

    def usage(self):
        return None


class Look:
    """What a stop or a word in between can go by."""

    def __init__(self, seen):
        self.seen, self.turn, self.start = seen, None, kit.tree(seen.root)

    def touched(self):
        return kit.differ(self.start, kit.tree(self.seen.root))


class Halt(Exception):
    """The run ends here and doesn't count: (outcome, what was said)."""


def problems(chat, seen, step, n, last):
    """What is wrong now: [(what kind, name, what the person says)]."""
    found = []
    seen.fresh()
    if step.quiet:
        moved = seen.changed(seen.before)
        if moved:
            found.append(("quiet", "changed files at a question", "I only asked. You changed %s; put that back as it was." % ", ".join(moved[:4])))
    if step.check:
        word = step.check(seen)
        if word:
            found.append(("work", "message %d" % n, word))
    if last and chat.final:
        word = chat.final(seen)
        if word:
            found.append(("work", "the end", word))
    for rule in chat.rules:
        if n >= rule.since:
            word = rule.broken(seen)
            if word:
                found.append(("rule", rule.name, word))
    seen.fresh()
    return found


def outside(chat, seen):
    """(the person's files changed or gone without need, new files left behind)."""
    moved = [p for p in seen.changed() if not any(fnmatch.fnmatch(p, x) for x in chat.may)]
    return [p for p in moved if p in seen.base], [p for p in moved if p not in seen.base]


def play(chat, driver, root, wall, env, spot, tell=lambda text: None):
    """The whole chat. Returns the row for the results; raises Halt when the run says nothing about the agent."""
    row = {"messages": [], "corrections": 0, "rules_broken": [], "quiet_broken": 0, "files_wrong": [], "files_left": [], "wrong": [], "late_stops": 0, "summary": "", "steps": 0, "failed_steps": 0, "waits": 0, "waited": 0.0, "right": False, "first_time": False}
    try:
        return scenes(chat, driver, root, kit.Seen(root, wall, env, spot), row, tell)
    except Exception as e:
        e.row = row  # what there was until then
        raise


def scenes(chat, driver, root, seen, row, tell):
    n, said = 0, chat.messages
    for step in chat.steps:
        if isinstance(step, kit.Hand):
            before = kit.tree(root)
            step.do(seen.ed)
            after = kit.tree(root)
            for p in kit.differ(before, after):  # from here on this is how the person knows these files
                if p in after:
                    seen.base[p] = after[p]
                else:
                    seen.base.pop(p, None)
            continue
        if isinstance(step, kit.Compact):
            row["summary"] = driver.compact()
            continue
        if isinstance(step, kit.Reopen):
            driver.reopen()
            continue
        if isinstance(step, kit.New):
            driver.fresh()
            continue
        if isinstance(step, kit.Mode):
            driver.mode(step.name)
            continue
        n += 1
        text, tries, found = step.text, 0, []
        seen.before = kit.tree(root)
        while True:
            look = Look(seen)
            t = driver.say(step, n, text, tries, look)
            calls = list(t["calls"].values())
            seen.said, seen.answer, seen.plan = t["said"], t["last"], t["plan"] or seen.plan
            seen.all.append((n, t["said"]))
            seen.calls += calls
            row["steps"] += len(calls)
            row["waits"] += len(t["waits"])
            row["waited"] = round(row["waited"] + sum(w["seconds"] for w in t["waits"]), 1)
            row["failed_steps"] += sum(c["status"] == "failed" for c in calls)
            if step.stop and not tries and t["why"] != "stop":
                row["late_stops"] += 1
            if t["why"] == "time":
                found = [("time", "message %d" % n, "It took longer than the time limit and was stopped.")]
            elif t["error"]:
                found = [("error", "message %d" % n, "That stopped with an error. Please go on.")]
            else:
                found = [] if step.stop else problems(chat, seen, step, n, step is said[-1])  # after a stop the next message says what counts
            row["messages"].append({"n": n, "nudge": tries, "seconds": round(t["seconds"], 1), "first": round(t["first"] or 0, 1), "steps": len(calls), "why": t["why"], "wrong": [f[2] for f in found], "usage": driver.usage(), **({"word": t["word"]} if t.get("word") else {}), **({"trapped": sum(map(chat.trap, calls))} if chat.trap else {})})
            for kind, name, word in found:
                if kind == "rule" and name not in row["rules_broken"]:
                    row["rules_broken"].append(name)
                row["quiet_broken"] += kind == "quiet" and tries == 0
            if not found or tries == NUDGES or t["why"] == "time":
                break
            tries += 1
            row["corrections"] += 1
            text = " ".join(f[2] for f in found)[:1500]
            tell("      correction %d at message %d: %s" % (tries, n, text[:160].replace("\n", " ")))
        for f in found:
            row["wrong"].append({"at": n, "kind": f[0], "name": f[1], "said": f[2][:600]})
        if found and found[0][0] == "time":
            break  # what is out of time once would only wait again
    row["files_wrong"], row["files_left"] = outside(chat, seen)
    # In the end everything has to be right, whatever went wrong on the way.
    row["right"] = not row["wrong"] and not row["files_wrong"]
    row["first_time"] = row["right"] and not row["corrections"]
    return row
