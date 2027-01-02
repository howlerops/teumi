#!/usr/bin/env python3
"""Which model did what in chats that Teumi played, read from its own logs.

    python3 evals/router/turns.py FOLDER [FOLDER ...]     folders with Teumi session logs, such as a results folder of evals/chats

It says how often the model changed in the middle of a message, which of the two made the changes to files, and what the same
requests would cost with the strong model alone. Prices are list prices, with a prompt cache for each model. It reads only, and
prints counts: no text of a chat and no name of a file.
"""
import collections
import json
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(os.path.dirname(HERE), "deepswe"))
import bench  # noqa: E402
import everyday  # noqa: E402

CHANGES = ("edit", "write", "replace", "patch")


def logs(folders):
    for folder in folders:
        for d, _, files in os.walk(folder):
            yield from (os.path.join(d, f) for f in sorted(files) if f.endswith(".jsonl") and os.path.basename(d) == "sessions")


def turns(path):
    """Each answer of a model in one chat: {model, why, message, tokens, changes}."""
    out, message, now, text = [], 0, None, ""
    for e in bench.lines(path):
        kind = e.get("type")
        if kind == "task":
            message, text = message + 1, e.get("text", "")
        elif kind == "model_selected":
            now = {"model": e["model"], "why": e.get("reason", ""), "message": message, "text": text, "context": e.get("context_tokens") or 0, "in": 0, "out": 0, "changes": 0, "runs": 0}
            out.append(now)
        elif kind == "usage" and now and not now["in"]:
            now["in"], now["out"] = e["usage"].get("input_tokens", 0), e["usage"].get("output_tokens", 0)
        elif kind == "message" and now and (e.get("message") or {}).get("role") == "assistant":
            for call in e["message"].get("tool_calls") or []:
                now["changes"] += call["name"].startswith(CHANGES)
                now["runs"] += call["name"] == "bash"
    return [t for t in out if t["in"]]


def cost(played, pick):
    """List price of these requests when `pick` names the model of each: every model has a cache of its own for the chat."""
    usd, held = 0.0, collections.Counter()
    for t in played:
        model = pick(t)
        read = min(held[model], t["in"])
        usd += bench.price(model, {"input": 0, "cache_write": t["in"] - read, "cache_read": read, "output": t["out"]})
        held[model] = t["in"]
    return usd


def main(folders):
    chats = [t for t in (turns(p) for p in logs(folders)) if t]
    every = [t for c in chats for t in c]
    models = collections.Counter(t["model"] for t in every)
    strong = max(models, key=lambda m: bench.price(m, {"input": 1e6, "cache_write": 0, "cache_read": 0, "output": 0}))
    first, mixed, inside, between, whose = collections.Counter(), 0, 0, 0, collections.Counter()
    messages = 0
    for c in chats:
        for a, b in zip(c, c[1:]):
            inside += a["message"] == b["message"] and a["model"] != b["model"]
            between += a["message"] != b["message"] and a["model"] != b["model"]
        for n in {t["message"] for t in c}:
            mine = [t for t in c if t["message"] == n]
            messages += 1
            mixed += len({t["model"] for t in mine}) > 1
            first[mine[0]["model"]] += 1
            change = next((t for t in mine if t["changes"]), None)
            if change:
                whose["first change by " + change["model"]] += 1
        for t in c:
            whose["changes by " + t["model"]] += t["changes"]
            whose["commands by " + t["model"]] += t["runs"]
    print("%d chats, %d messages, %d answers of a model" % (len(chats), messages, len(every)))
    for name, count in models.most_common():
        print("  %-28s %4d answers, began %d messages" % (name, count, first[name]))
    print("Model changed inside a message: %d times, in %d of %d messages. Between two messages: %d times." % (inside, mixed, messages, between))
    for name, count in sorted(whose.items()):
        print("  %-44s %d" % (name, count))
    as_played, alone = sum(cost(c, lambda t: t["model"]) for c in chats), sum(cost(c, lambda t: strong) for c in chats)
    print("The same requests at list price: as picked $%.3f, all on %s $%.3f" % (as_played, strong, alone))
    need = {c["text"]: c["need"] for c in everyday.cases()}
    weak = min(models, key=lambda m: bench.price(m, {"input": 1e6, "cache_write": 0, "cache_read": 0, "output": 0}))
    if weak != strong and any(t["text"] in need for t in every):  # the chats of evals/chats: we know what each message needs
        for name, small in (("look-ups", ("cheap",)), ("look-ups and one-command jobs", ("cheap", "either"))):
            usd = sum(cost(c, lambda t: weak if need.get(t["text"]) in small else strong) for c in chats)
            print("  a picker that is always right: %s on %s, the rest on %s: $%.3f (%d%% less than one model)" % (name, weak, strong, usd, round(100 - 100 * usd / alone)))


if __name__ == "__main__":
    main(sys.argv[1:] or [os.path.expanduser("~/.teumi/sessions")])
