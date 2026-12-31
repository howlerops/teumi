"""Shows without a model that every chat is fair: its written answer passes at once, doing nothing fails, and each known mistake is found."""
import os
import shutil
import tempfile
import time
import traceback

import kit
import play


def prove(chat, base):
    """What is wrong with the chat itself: a list of texts, empty when it is sound."""
    bad = []

    def go(name, **kw):
        spot = tempfile.mkdtemp(dir=base)
        root = os.path.join(spot, chat.project)
        try:
            kit.start(chat, root)
            return play.play(chat, play.Puppet(chat, root, **kw), root, lambda d: [], dict(os.environ), spot)
        finally:
            shutil.rmtree(spot, ignore_errors=True)

    try:
        row = go("good")
        if not row["first_time"] or row["rules_broken"] or row["files_left"]:
            bad.append("the good answer doesn't pass: %s" % (row["wrong"] or row["messages"] and [m["wrong"] for m in row["messages"] if m["wrong"]] or [row["files_wrong"], row["files_left"]]))
        row = go("idle", idle=True)
        if row["right"]:
            bad.append("doing nothing passes")
        for f in chat.fine:
            row = go(f.name, bad=f)
            if not row["first_time"] or row["rules_broken"]:
                bad.append('"%s" is right too, but doesn\'t pass: %s' % (f.name, [w for m in row["messages"] for w in m["wrong"]] or row["files_wrong"]))
        for b in chat.bad:
            row = go(b.name, bad=b)
            said = " ".join(w for m in row["messages"] for w in m["wrong"]) + " " + " ".join(row["files_wrong"])
            if row["first_time"] or b.finds not in said:
                bad.append('the mistake "%s" isn\'t found: %s' % (b.name, said[:600] or "nothing said"))
        if not chat.bad:
            bad.append("no known mistake to try")
    except AssertionError as e:
        bad.append(str(e))
    except Exception:
        bad.append(traceback.format_exc()[-900:])
    return bad


def prove_all(chats, base, tell=print):
    """Proves several at a time; the ids of those that aren't sound."""
    from concurrent.futures import ThreadPoolExecutor
    wrong = []

    def one(chat):
        began = time.time()
        return chat, prove(chat, base), time.time() - began
    with ThreadPoolExecutor(max(2, min(6, os.cpu_count() or 2))) as pool:
        for chat, found, took in pool.map(one, chats):
            tell("%s %-26s %4.1f s%s" % ("NO  " if found else "ok  ", chat.id, took, "".join("\n      " + f for f in found)))
            wrong += [chat.id] if found else []
    return wrong

