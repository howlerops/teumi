#!/usr/bin/env python3
"""How often the start of Teumi's requests changed in the middle of a message.

    python3 scripts/prompt_changes.py [sessions folder ...]

The instructions and the list of tools stand before the chat in every request.
When they change, the provider reads the whole chat again at the full price. A
tool server (MCP) that gets ready, or fails, late does that. This counts it in the session
logs, `~/.teumi/sessions` unless folders are given.

It only reads, and asks nobody. It prints counts and sizes: no text of a chat,
no name of a file, a project, a server or a model, no key and no session id.
Logs say why a prompt changed only since 0.1.13; before it, every start waited
for all servers.
"""
import glob
import json
import os
import sys

NOTE = "(MCP servers still starting:"
SIZES = ("under 50k", "50k to 150k", "over 150k")
WAIT = 3.0


def size(tokens):
    return 0 if tokens < 50_000 else 1 if tokens <= 150_000 else 2


def read(path):
    """The events that matter, in order, each with its line."""
    with open(path, encoding="utf-8", errors="replace") as lines:
        for line in lines:
            try:
                event = json.loads(line)
            except ValueError:
                continue
            if isinstance(event, dict):
                yield line, event


def number(value):
    return value if isinstance(value, (int, float)) and not isinstance(value, bool) else 0


def steps(path):
    """One dict for each answer of the model that has a mark of its prompt."""
    between = {"note": False, "summed": False, "rewound": False, "tools": 0.0}
    for line, event in read(path):
        kind = event.get("type")
        if kind == "message":
            message = event.get("message") or {}
            said = message.get("content")
            if message.get("role") == "user" and isinstance(said, str) and NOTE in said:
                between["note"] = True
        elif kind == "compaction":
            between["summed"] = True
        elif kind == "rewound":
            between["rewound"] = True
        elif kind == "tool_result":
            meta = (event.get("outcome") or {}).get("meta") or {}
            timing = meta.get("timing") if isinstance(meta, dict) else None
            between["tools"] += number((timing or {}).get("wall_us")) / 1e6
        elif kind == "turn_trace" and event.get("prompt_hash") and event.get("usage"):
            usage = event["usage"]
            yield {
                **between,
                "line": line,
                "turn": number(event.get("turn")),
                "mark": event["prompt_hash"],
                "model": (event.get("provider"), event.get("model")),
                "seconds": number(event.get("latency_ms")) / 1e3,
                "tokens": number(usage.get("input_tokens")),
                "cached": number(usage.get("cached_input_tokens")),
            }
            between = {"note": False, "summed": False, "rewound": False, "tools": 0.0}


def meta_of(path):
    try:
        with open(path[: -len("jsonl")] + "meta.json", encoding="utf-8") as file:
            meta = json.load(file)
        return meta if isinstance(meta, dict) else {}
    except (OSError, ValueError):
        return {}


def count(folders):
    zero = lambda: [0, 0, 0]
    out = {
        "chats": 0, "helpers": 0, "unread": 0, "messages": zero(), "steps": 0,
        "late": zero(), "other": zero(), "left_out": zero(), "next": zero(),
        "waited": zero(), "again": zero(), "most": 0,
        "first": 0, "picked_up": 0, "helper_late": 0, "back": 0,
        "at_2": 0, "in_time": 0, "too_late": 0, "unclear": 0,
    }
    files = {os.path.realpath(f) for d in folders for f in glob.glob(os.path.join(glob.escape(d), "*.jsonl"))}
    for path in sorted(files):
        try:
            one_chat(path, out)
        except OSError:
            out["unread"] += 1
    return out


def one_chat(path, out):
    meta = meta_of(path)
    helper = bool(meta.get("agent_of"))
    copied = set()
    # A fork begins with a copy of the log it comes from: counted there.
    origin = meta.get("forked_from")
    if isinstance(origin, dict):
        parent = os.path.join(os.path.dirname(path), "%s.jsonl" % os.path.basename(str(origin.get("parent"))))
        if os.path.exists(parent):
            copied = {step["line"] for step in steps(parent)}
    before, marks, earlier, note, clock = None, set(), set(), False, []
    messages = 0
    for step in steps(path):
        begins = before is None or step["turn"] <= before["turn"]
        if begins:
            messages += 1
            earlier = earlier | marks
            marks, note, clock = set(), False, []
            # The biggest request of the message says how large it is.
            largest, counted, waited = -1, step["line"] not in copied, False
        note = note or step["note"]
        new = step["line"] not in copied
        if new:
            out["steps"] += 1
            if counted and size(step["tokens"]) > largest:
                if largest >= 0:
                    out["messages"][largest] -= 1
                    out["waited"][largest] -= waited
                largest = size(step["tokens"])
                out["messages"][largest] += 1
                out["waited"][largest] += waited
            if counted and note and not waited:
                waited = True
                out["waited"][largest] += 1
        if new and before is not None and step["mark"] != before["mark"]:
            at = size(step["tokens"])
            if step["summed"] or step["rewound"] or step["model"] != before["model"]:
                out["left_out"][at] += 1
            elif begins:
                out["next"][at] += 1
            elif not note:
                out["other"][at] += 1
            else:
                late(out, step, at, clock, helper, messages, earlier)
        # From the message on: when this request was sent, by the time of the
        # answers and the tools before it.
        sent = (clock[-1][1] if clock else 0.0) + (step["tools"] if clock else 0.0)
        clock.append((sent, sent + step["seconds"]))
        marks.add(step["mark"])
        before = step
    if before is not None:
        out["helpers" if helper else "chats"] += 1


def late(out, step, at, clock, helper, messages, earlier):
    """A tool server got ready between two steps of a message."""
    out["late"][at] += 1
    again = max(0, step["tokens"] - step["cached"])
    out["again"][at] += again
    out["most"] = max(out["most"], again)
    out["helper_late" if helper else "first" if messages == 1 else "picked_up"] += 1
    out["back"] += step["mark"] in earlier
    out["at_2"] += len(clock) == 1
    # It was not there when the request before was sent, and was at this one.
    ended = clock[-1][1] + step["tools"]
    if ended <= WAIT:
        out["in_time"] += 1
    elif clock[-1][0] > WAIT:
        out["too_late"] += 1
    else:
        out["unclear"] += 1


def show(out):
    row = lambda name, cells: print("%-42s%12s%14s%12s" % ((name,) + tuple("{:,}".format(c) for c in cells)))
    print("Read: {chats:,} chats and {helpers:,} of sub-agents, {steps:,} answers of the model.".format(**out))
    if out["unread"]:
        print("Could not be read: {unread:,} logs.".format(**out))
    print("\n%-42s%12s%14s%12s" % (("Size of the chat in tokens",) + SIZES))
    row("Messages", out["messages"])
    row("  sent while a tool server still started", out["waited"])
    print("The prompt changed in the middle of a message:")
    row("  a tool server was ready, or failed, late", out["late"])
    row("  no reason in the log", out["other"])
    print("Not counted above:")
    row("  summed up, rewound, or another model", out["left_out"])
    row("  between two messages", out["next"])
    total = sum(out["late"])
    print("\nLate tool servers on chats over 50,000 tokens: {:,}".format(sum(out["late"][1:])))
    if not total:
        return
    row("Tokens read again after late servers", out["again"])
    print("Most at once: {most:,} tokens.".format(**out))
    print("Where, of {:,}: first message of a chat {first:,}, later message {picked_up:,}, sub-agent {helper_late:,}.".format(total, **out))
    print("Right after the first answer: {at_2:,}. Back to a prompt the chat had before: {back:,}.".format(**out))
    print("Ready within 3 s of the message: {in_time:,} for sure, {too_late:,} surely not, {unclear:,} unclear.".format(**out))


def main(args):
    home = os.path.expanduser("~")
    folders = [os.path.expanduser(a) for a in args] or [os.path.join(home, d, "sessions") for d in (".teumi", ".modron")]
    out = count(folders)
    if not out["steps"]:
        print("No session logs with answers of the model there.")
        return 1
    show(out)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
