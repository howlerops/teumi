"""Re-grade an existing run with the current tasks/ (no agent calls).

  python3 -I eval/regrade.py <run-id>   -> eval/results/<run-id>.regraded.jsonl

Copies the current hidden/ files over the old ones in each run's repo, re-runs the
check.json commands, re-reads the agent's answer from the saved log, and keeps the
original metrics (wall time, turns, tokens).
"""
import json
import os
import shutil
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import run  # noqa: E402


def main():
    run_id = sys.argv[1]
    src = os.path.join(HERE, "results", f"{run_id}.jsonl")
    out = os.path.join(HERE, "results", f"{run_id}.regraded.jsonl")
    changed = 0
    with open(out, "w") as fh:
        for line in open(src):
            row = json.loads(line)
            task, config = row["task"], row["config"]
            repo = os.path.join(run.RUNS, run_id, config, task)
            check = json.load(open(os.path.join(run.TASKS, task, "check.json")))
            dest = os.path.join(repo, check["hidden_dest"])
            # Drop previously copied hidden files, then grade with today's.
            for name in os.listdir(os.path.join(run.TASKS, task, "hidden")):
                path = os.path.join(dest, name)
                if os.path.exists(path):
                    os.remove(path)
            log = os.path.join(HERE, "results", run_id, f"{config}.{task}.out")
            stdout = open(log).read() if os.path.exists(log) else ""
            metrics = run.parse_omp(stdout) if config == "omp" else run.parse_modron(stdout)
            g = run.grade(task, repo, check, metrics.get("answer", ""))
            if g["pass"] != row["pass"]:
                changed += 1
                print(f"CHANGED {task} {config}: {row['pass']} -> {g['pass']}")
            row.update(g)
            fh.write(json.dumps(row) + "\n")
    print(f"regraded -> {out}; {changed} verdicts changed")


if __name__ == "__main__":
    main()
