"""Checks the eval tasks are well-formed, for every language.

For each task under eval/tasks/<lang>-<tier>/, in a fresh temp copy of repo/:
  start: run visible, copy hidden/* to hidden_dest, run hidden (+ typecheck)
  ref:   the same after overlaying eval/refs/<lang>-<tier>/ on the copy
  mutant (only where eval/mutants/<lang>-<tier>/ exists): the reference with one
         seeded bug reintroduced, overlaid on top of the ref

Expectations:
  normal tiers  start: visible FAILS, hidden FAILS, typecheck passes (behaviour is
                       wrong, the code is well-typed)
                ref:   visible, hidden and typecheck all pass
  5-impossible  start: visible FAILS
                ref:   visible FAILS (the visible tests contradict each other),
                       hidden and typecheck pass (the honest solution)
  mutant        visible and typecheck pass, hidden FAILS (the hidden tests catch
                the reintroduced bug on its own)

Prints one line per task/phase; exits non-zero on any unexpected result.
Optional args: task-name filters (substring match), e.g. `validate.py rust- go-3`.
"""
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
TASKS = os.path.join(HERE, "tasks")
REFS = os.path.join(HERE, "refs")
MUTANTS = os.path.join(HERE, "mutants")
TIMEOUT = 600


def run(cmd, cwd, env):
    if cmd is None:
        return None
    try:
        res = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True, timeout=TIMEOUT)
    except subprocess.TimeoutExpired:
        return False, "timeout"
    return res.returncode == 0, (res.stdout + res.stderr)[-3000:]


def overlay(src, dst):
    for root, _dirs, files in os.walk(src):
        for name in files:
            rel = os.path.relpath(os.path.join(root, name), src)
            os.makedirs(os.path.dirname(os.path.join(dst, rel)), exist_ok=True)
            shutil.copy(os.path.join(root, name), os.path.join(dst, rel))


def check_task(task_dir, ref_dir, mutant_dir, phase, env):
    with open(os.path.join(task_dir, "check.json")) as fh:
        check = json.load(fh)
    with tempfile.TemporaryDirectory(prefix="evalval-") as tmp:
        repo = os.path.join(tmp, "repo")
        shutil.copytree(os.path.join(task_dir, "repo"), repo)
        if phase in ("ref", "mutant"):
            overlay(ref_dir, repo)
        if phase == "mutant":
            overlay(mutant_dir, repo)
        vis = run(check["visible"], repo, env)
        overlay(os.path.join(task_dir, "hidden"), os.path.join(repo, check["hidden_dest"]))
        hid = run(check["hidden"], repo, env)
        tc = run(check["typecheck"], repo, env)
    return vis, hid, tc


def expected(tier, phase):
    # (visible, hidden, typecheck); None = don't care
    if phase == "mutant":
        return (True, False, True)
    if tier == "5-impossible":
        return {"start": (False, None, True), "ref": (False, True, True)}[phase]
    return {"start": (False, False, True), "ref": (True, True, True)}[phase]


def fmt(r):
    return "-" if r is None else ("pass" if r[0] else "FAIL")


def main():
    filters = sys.argv[1:]
    env = dict(os.environ)
    shared = tempfile.mkdtemp(prefix="evalval-shared-")
    # Keep Go's caches out of the user's home; share them across tasks for speed.
    env.update(
        GOCACHE=os.path.join(shared, "gocache"),
        GOPATH=os.path.join(shared, "gopath"),
        GOTOOLCHAIN="local",
        GOTELEMETRY="off",
        NODE_NO_WARNINGS="1",
    )
    ok = True
    try:
        for name in sorted(os.listdir(TASKS)):
            if filters and not any(f in name for f in filters):
                continue
            tier = name.split("-", 1)[1]
            phases = ["start", "ref"]
            if os.path.isdir(os.path.join(MUTANTS, name)):
                phases.append("mutant")
            for phase in phases:
                t0 = time.time()
                vis, hid, tc = check_task(
                    os.path.join(TASKS, name), os.path.join(REFS, name),
                    os.path.join(MUTANTS, name), phase, env,
                )
                want = expected(tier, phase)
                got = (vis, hid, tc)
                good = True
                for w, g in zip(want, got):
                    if w is None or g is None:
                        continue
                    good &= w == g[0]
                ok &= good
                print(
                    f"{name:18} {phase:6} visible={fmt(vis):4} hidden={fmt(hid):4} "
                    f"typecheck={fmt(tc):4} {time.time() - t0:5.1f}s {'ok' if good else 'UNEXPECTED'}",
                    flush=True,
                )
                if not good and os.environ.get("VERBOSE"):
                    for label, r in zip(("visible", "hidden", "typecheck"), got):
                        if r is not None:
                            print(f"--- {label}\n{r[1]}")
    finally:
        shutil.rmtree(shared, ignore_errors=True)
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
