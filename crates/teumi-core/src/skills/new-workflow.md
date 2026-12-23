---
name: new-workflow
description: Write a workflow, a script that drives many agents, which the user runs with /workflow
disable-model-invocation: true
---

# New workflow

Write a script that does this with many agents: $ARGUMENTS

A workflow pays off when the same work repeats over a list (every module, every
open issue), when parts can run side by side, or when a second agent should
check the first. For anything else say that one agent does it better, and stop.

## How one works

Any script, named after what it does (`audit.sh`, `triage.py`). The user starts
it with `/workflow <path> <arguments>`; it runs in the project's folder, in the
background, and what it prints last is what you and the user hear of it. Its
first comment line says what it does.

    teumi agent "<task>"             runs one agent, waits, prints its answer
      --name <label>                 what its row is called
      --agent <name>                 explore, plan, reviewer or the user's own
      --tools read,grep              only these tools; "" for none
      --with <file>                  a file it reads ahead of the task
      --budget <tokens>              the most it may use (100000 unless set)

The exit code is 1 when there is no answer. Side by side is `&` and `wait` in a
shell, a thread pool in Python. At most 8 work at once, the rest wait their
turn, and one run may start 200.

## What makes a good one

- The script does the bookkeeping: lists, loops, sorting, files. Agents do only
  what needs judgment.
- An agent knows nothing but its task: name the files, say what to look for and
  the exact form of the answer (one line each, "NONE" when there is nothing).
- Agents that work side by side must not edit the same files. Give the reading
  ones `--agent explore` or a short `--tools` list.
- Have what matters checked by a fresh agent that is asked to prove it wrong.
- Go on when one agent fails, and say at the end which ones did.
- Print a line per step, long results into a file, and last the short answer
  with that file's path.
- Quote every variable. Stop with a usage line when an argument is missing.

## Then

Write it into the project's folder for scripts (`scripts/` when there is none).
You cannot write into `.teumi/`. Check it (`sh -n`, `python3 -m py_compile`) and
try its list step without agents. Do not run the whole thing: agents cost
tokens, so that is the user's to start. End with the line to type
(`/workflow scripts/audit.sh src`) and how many agents it will start, and say
that in `.teumi/workflows/` it would be listed and run by its name.
