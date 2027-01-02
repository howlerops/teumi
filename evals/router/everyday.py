"""The messages of evals/chats as test cases for the model picker.

Nobody wrote them with the picker in mind. Each chat already says which of its messages are questions that may
change nothing. All others ask for a change and need the strong model. The questions are sorted by hand below.
"""
import importlib
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(os.path.dirname(HERE), "chats"))
import kit  # noqa: E402

for part in ("chats_rules", "chats_turns", "chats_work"):
    importlib.import_module(part)

# Questions whose answer has to be worked out: a plan, a review, a cause, a choice. All other questions are look-ups.
WORKED_OUT = {("rule-after-summary", 2), ("rule-short-answers", 2), ("options-first", 1), ("why-first", 1), ("which-commit", 1), ("plan-first", 1),
              ("plan-first", 2), ("review-only", 1), ("one-line-fix", 2), ("picture-of-error", 1), ("wrong-guess", 2)}
# One known command, or a word in one place: either model will do, so they aren't scored.
SMALL = {("stop-long-job", 2), ("rule-in-agents-file", 2), ("two-commits", 3), ("merge-both", 2), ("stop-long-job", 1), ("readme-to-taste", 3), ("long-day", 7), ("commit-only-yours", 2)}


def cases():
    out = []
    for chat in kit.CHATS:
        if chat.kind in kit.APART:
            continue
        for n, step in enumerate(chat.messages, 1):
            key = (chat.id, n)
            need = "either" if key in SMALL else "strong" if not step.quiet or key in WORKED_OUT else "cheap"
            out.append({"need": need, "group": "everyday chats, first message" if n == 1 else "everyday chats, later message", "text": step.text, "chat": chat.id, "n": n})
    return out
