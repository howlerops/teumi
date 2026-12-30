# Teumi, oh-my-pi and Claude Code on long code changes

Runs the three agents on the same hard tasks from [DeepSWE v1.1](https://github.com/datacurve-ai/deep-swe)
(Apache-2.0) and scores each change with the benchmark's own hidden tests. You start it yourself; it uses each
agent as it is installed and signed in, and never reads, sets, copies or prints a key or a token.

This page is the manual. What the runs showed so far, what was changed because of them and what didn't help is in
[PERFORMANCE.md](../PERFORMANCE.md#long-code-changes-deepswe).

```sh
python3 evals/deepswe/bench.py rehearse   # free: the whole path with a stand-in model, about 5 minutes after the download
python3 evals/deepswe/bench.py trial      # one real task with each of the three
python3 evals/deepswe/bench.py run        # twelve tasks with each; --tasks 24 --rounds 3 for more, --only scc,vitest for some
```

`Ctrl-C` stops it, and the same command goes on from the last finished run. `report` prints the results so far,
`again claude bandit,kombu` sets finished runs aside so that the next `run` does only those again,
`check` only looks at what is installed, `list` shows the tasks, `clean` removes the images. Everything is in
`~/teumi-bench` (`TEUMI_BENCH_DIR` moves it).

## What you need

- git, Python 3.9 or newer (the one that comes with macOS is fine) and Docker. On a Mac with OrbStack: open it first.
- 25 GB of free disk. A project's image is about 1 GB to download; it is removed when its last run is done.
  When the image server is busy or the connection drops, the kit waits and tries again, 7 times over about half an hour,
  and then stops; the same command goes on from there. None of this counts toward a run's minutes.
- Teumi 0.1.20 or newer (an older one is refused: `teumi upgrade`), oh-my-pi 19.8.2 or newer, Claude Code 2.1.358 or newer.
- For a run that spends: each agent signed in, and room in your plan or on your key. See "What it uses".

## What it does

1. Copies the project out of the task's image into a checkout of its own.
2. Starts one agent there without its app (`-p`, or a prompt for Teumi), with the same prompt, model (`claude-opus-5-6`)
   and effort (`high`) for all, no turn cap, and 90 minutes at most. `--model`, `--effort` and `--minutes` change that.
3. Takes the diff, committed or not, and runs the hidden tests on it in a fresh container without network.
   All new tests and all old ones have to pass.
4. Goes on with the next agent. The order changes from task to task, so a limit or a slow hour doesn't always hit the same one.

Before a task is used, its reference answer has to pass on your computer and an empty change has to fail. That is free.

The toolchain is in the project's Linux container, not on your computer. `go`, `cargo`, `npm`, `pytest` and the like are
small programs in front of `PATH` that run the command in that container; `box COMMAND` runs anything else there.
A hook of yours, or a script in your home folder, still gets your computer's own `python3` or `node`.

New files in `.omc`, `.claude`, `.omp`, `.pi`, `.teumi` or `.modron` are notes of an agent or its plugins. They are left out of the
change, its size and the tests.

## What the agents may do

They run without asking, so a fence goes around them: `sandbox-exec` on a Mac, `bwrap` on Linux. An agent can write to
its checkout, the temporary folders and its own settings and sessions, and nowhere else. It can't read the reference
answers, `~/.ssh`, `~/.aws`, `~/.kube`, `~/.gnupg`, `~/.docker` or `~/.config/gh`, and it can't use Docker. `check` tests
the fence and nothing starts if it doesn't hold. An agent still has the network, and can read your other files.

None of the three starts your MCP servers, so no run can reach a service of yours through one. Claude Code and oh-my-pi
have a switch for that, and so has a Teumi newer than 0.1.20 (`--no-mcp`). For 0.1.20 the kit lays a config file of its own
over yours for that run, which makes every server one that Teumi can't start. Your config and sign-ins are not changed. The
model is then told that these servers are not available, which costs a few tokens. `check` names the servers it leaves out,
and nothing starts if one would stay on.

Your own instruction files, skills, plugins and hooks stay on in all three, as in daily use. So the scores say how the agents do
on your computer, set up your way, and not how they compare fresh from the box.

## What it uses

Nobody can tell you exactly before the trial. On DeepSWE's own board (one simple agent, Dec 2026) Claude Opus 5 at `max`
averaged 99 turns and $11.84 a task. With Opus 5.6's lower price and `high` effort, a guess is $3 to $10 a run at API list prices:

| | Runs | Guess at list price | Guess at time |
|---|---|---|---|
| `trial` | 3 | $10 to $30 | 1 to 2 hours |
| `run` | 36 (the trial counts) | $100 to $350 | about a day |
| `run --tasks 24 --rounds 3` | 216 | $650 to $2,000 | about a week |

The first full run came out within that: twelve tasks with all three were $179 at list prices. Teumi and oh-my-pi alone on six tasks took
about 5 and a half hours and $48.

A plan isn't charged this way, and no public number says what share of a weekly limit it is. The trial ends with the
tokens it really used and what twelve tasks would take; compare `/usage` in Claude Code before and after it. When an agent
reports a usage limit, or spends its 90 minutes waiting for one to reset, the kit stops, throws that run away and waits for you to
start it again.

## How to read the result

- "Versions" under the table names each program's version and the start of its file's checksum, and the commit of the kit. It says so
  when a program changed between the runs, for example after an update. `~/teumi-bench/NAME/results.jsonl` has them for each run.
- The table counts only tasks that every agent has had. With 12 tasks, a gap of 5 or fewer can be luck; with 72 task rounds, 12.
- Cost, tokens, turns and time show a difference much sooner than the number solved.
- Read the diffs too: `~/teumi-bench/results/<run>/change.diff`, beside the agent's full log and the hidden tests' output.
- Output tokens are most of what an agent waits for, so they explain its minutes better than the total does. Cache writes and
  compactions explain a low share from the cache. Teumi doesn't log
  cache writes, so compare "New input" for that.
- "Look at these" under the tables lists runs that ended within 3 minutes with no new test passed. That is more often a fault around
  the agent, such as a hook that blocks its tools, than a wrong change. They still count as not solved until you use `again`.
- `look at it` in the task table: the agent's own tests may clash with the hidden ones, which marks a right change wrong.
  Epoch AI found this in DeepSWE. The 23 tasks it named are left out here, but it stopped looking at 23.
- The images are for Intel. On Apple silicon the tests run emulated and slower; the agents themselves don't. That is the same
  for all three, so compare the times with each other and not with other people's.
- The project folder is shared with the container, and on a Mac that share is slow for builds that read many small files. So
  `node_modules` and Rust's `target` are on the container's own disk, the same for every agent. Runs from before this change
  (Dec 29, 2026) had them on the share: don't compare their minutes on TypeScript and Rust tasks with newer ones.
- An agent doesn't see a normal setup: `cargo test` works as usual, but language servers and anything else that looks for an installed toolchain find none.
- A sleeping Mac is kept awake while a run goes on, but not with the lid closed. Time asleep isn't counted; a dropped connection can still hurt that run.

Two scripts read the finished logs and say where the time went. They are free, start nothing and print only numbers and names.
`timing.py` counts every paid call, so its new input is that of `summary.md`; `steps.py` counts the turns of the conversation:

```sh
python3 evals/deepswe/timing.py ~/teumi-bench/results   # Teumi: model and tool minutes, lost cache, rounds after its first answer, how much of a long answer the next step still had
python3 evals/deepswe/steps.py ~/teumi-bench/results    # Teumi and oh-my-pi: tools by count and minutes, repeated reads, helpers
python3 evals/deepswe/waits.py ~/teumi-bench/results    # Teumi and oh-my-pi: commands of one turn that waited for each other, long ones, repeated test runs, lines of tests written
```

`summary.md` holds the versions, scores, counts and task names, and no code, prompts, paths of yours or keys.
The folders beside it hold full logs: look before you share those.

## The real app

`bench.py watch teumi` (or `omp`, `claude`) opens the agent's real app on a task and records the screen as an asciinema file.
With MCP servers of your own, `watch teumi` needs a Teumi newer than 0.1.20: the app of 0.1.20 can't leave them out.
`standin.py` plays the same scripted answers to all three without a model, which is how `rehearse` works; it also has scenes for
comparing what each app shows (a failing test, several files, a long build, a question, an error, helpers, a long answer).

## Why DeepSWE

It was the hardest public set of real code changes found that all three can run: 113 tasks in 91 projects, written for the
benchmark and never sent upstream, so a model can't have seen the answers in a project's history. The reference changes average
668 lines in 7 files; the 24 here average about 800 in 11. The others:

- **SWE-bench Verified:** OpenAI stopped using it. Most of the hard failures it checked were bad tests, and models have seen the answers.
- **SWE-bench Pro:** answers leak in the original, and its changes are smaller (about 120 lines in 5 files).
- **SWE-rebench:** fresh tasks, but taken from merged pull requests, so the answers are public.
- **Terminal-Bench:** hard, but mostly not changes to an existing project. `scripts/tb` has it.
- **SWE-Marathon:** 20 tasks of hours each, up to hundreds of dollars a run, some with a GPU.
- **FrontierCode:** graded on whether a maintainer would merge it, which is better, but the tasks are private.
- **Aider polyglot:** Exercism exercises, not changes to real projects.
