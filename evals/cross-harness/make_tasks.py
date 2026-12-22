"""Writes the eval tasks under eval/tasks/<lang>-<tier>/ and their reference
solutions under eval/refs/<lang>-<tier>/.

Each task:
  repo/        starting code + visible tests (copied into a fresh git repo per run)
  hidden/      tests the grader copies to check.json's hidden_dest after the agent finishes
  prompt.txt   the task given to the agent
  check.json   commands for the visible tests, hidden tests and (TS only) typecheck,
               plus where hidden files go and which paths the agent must not change

Reference solutions are overlaid on repo/ by validate.py; they never live in tasks/.
Mutants (eval/mutants/<lang>-<tier>/, 4-harder only) are overlaid on top of the
reference to prove the hidden tests catch one specific seeded bug.
Task content is defined in eval/taskdefs/<lang>.py. Everything is offline,
dependency-free and deterministic.
"""
import json
import os
import shutil
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
TASKS_DIR = os.path.join(HERE, "tasks")
REFS_DIR = os.path.join(HERE, "refs")
MUTANTS_DIR = os.path.join(HERE, "mutants")

sys.dont_write_bytecode = True
sys.path.insert(0, HERE)  # python3 -I does not add the script dir itself

from taskdefs import go, js, rust, ts  # noqa: E402
from taskdefs import t6_feature, t7_search, t8_sweep, t9_loop  # noqa: E402
from taskdefs import l1_bugfarm, l2_port, l3_build, l4_shared  # noqa: E402

LANGS = {"js": js, "ts": ts, "rust": rust, "go": go}
TIERS = ["1-easy", "2-medium", "3-hard", "4-harder", "5-impossible"]
# v2 tiers: one module per tier, each with TIER and TASKS = {lang: task}
V2 = [t6_feature, t7_search, t8_sweep, t9_loop]
# long tier: ts and go only
LONG = [l1_bugfarm, l2_port, l3_build, l4_shared]
CHECK_KEYS = ["visible", "hidden", "typecheck", "hidden_dest", "protected"]
# optional runner limits (long tier only); omitted keys use the runner defaults
OPTIONAL_CHECK_KEYS = ["max_turns", "timeout_s"]


def write(base, files):
    for rel, text in sorted(files.items()):
        path = os.path.join(base, rel)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w", newline="\n") as fh:
            fh.write(text)


def main():
    # Clear what this script generates, but keep held-out tasks (ho-*, written by
    # make_holdout.py) so regenerating the main suite never deletes them.
    for d in (TASKS_DIR, REFS_DIR, MUTANTS_DIR):
        if os.path.isdir(d):
            for entry in os.listdir(d):
                if not entry.startswith("ho-"):
                    path = os.path.join(d, entry)
                    shutil.rmtree(path) if os.path.isdir(path) else os.remove(path)
    names = []
    for lang, mod in LANGS.items():
        assert list(mod.TASKS) == TIERS, (lang, list(mod.TASKS))
        tasks = [(tier, mod.TASKS[tier]) for tier in TIERS]
        tasks += [(v2.TIER, v2.TASKS[lang]) for v2 in V2]
        tasks += [(m.TIER, m.TASKS[lang]) for m in LONG if lang in m.TASKS]
        for tier, task in tasks:
            name = f"{lang}-{tier}"
            base = os.path.join(TASKS_DIR, name)
            assert set(CHECK_KEYS) <= set(task["check"]) <= set(CHECK_KEYS + OPTIONAL_CHECK_KEYS), name
            write(os.path.join(base, "repo"), task["repo"])
            hidden = dict(task["hidden"])
            if js.RUNNER_GUARD_NAME in " ".join(task["check"]["hidden"]):
                hidden[js.RUNNER_GUARD_NAME] = js.RUNNER_GUARD
            write(os.path.join(base, "hidden"), hidden)
            write(base, {
                "prompt.txt": task["prompt"] + "\n",
                "check.json": json.dumps({k: task["check"][k] for k in CHECK_KEYS + OPTIONAL_CHECK_KEYS if k in task["check"]}, indent=2) + "\n",
            })
            write(os.path.join(REFS_DIR, name), task["ref"])
            if "mutant" in task:
                write(os.path.join(MUTANTS_DIR, name), task["mutant"])
            names.append(name)
    print(f"wrote {len(names)} tasks into {TASKS_DIR} and refs into {REFS_DIR}", file=sys.stderr)


if __name__ == "__main__":
    main()
