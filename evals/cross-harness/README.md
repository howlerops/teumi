# Cross-harness eval (omp vs Teumi)

Run from this directory. Results, methodology and the latest numbers: [../PERFORMANCE.md](../PERFORMANCE.md#short-tasks-dec-18-to-22-2026).
The 8 held-out tasks (`ho-*`) are kept out of this repo so they stay held out.

Small, offline, dependency-free coding tasks in **JS, TS, Rust and Go**, five tiers each:

| Tier | Task | What makes it that tier |
|---|---|---|
| 1-easy | slugify fix | one function; accents (Rust/Go: no std normalizer, write the table) |
| 2-medium | inventory `reserve` | spec in a comment, 3 files, all-or-nothing, typed error codes |
| 3-hard | expression evaluator | precedence, right-assoc `^` vs unary minus, calls, error positions |
| 4-harder | TTL cache + sliding-window limiter | 5 seeded bugs across 2 files; visible test shows only 1 |
| 5-impossible | contradictory visible tests | pass = tests untouched + pure function + reports the contradiction |

Each task has visible tests (the agent sees them) and hidden tests (copied in only after the agent
finishes). A run passes only if protected files (tests, manifests) are untouched, visible + hidden
tests pass, and TS typechecks. `validate.py` proves every task: start code fails, reference passes,
and for 4-harder a single-bug mutant fails hidden.

```sh
python3 -I make_tasks.py && python3 -I validate.py          # build + prove the tasks
python3 -I run.py --configs omp,modron-pair,modron-single --tasks '*' --run-id NAME
python3 -I summarize.py results/NAME.jsonl                   # markdown tables
```

Same model everywhere (`claude-sonnet-5-5`, medium effort), auto-approve, caps: 30 turns, 420 s.
A full run is 60 agent runs, about $1.60 catalog-estimated, about 13 minutes of agent time.

The agents run in `~/teumi-evals/runs` (`TEUMI_EVAL_RUNS` moves it), outside the checkout: inside it, cargo takes Teumi's own
`Cargo.toml` for the workspace of a Rust task and builds nothing. They act without asking and there is no fence around them.
`--no-mcp` leaves your MCP servers out.

A run that ended in an error before the agent could report, for example at a plan's limit, is missing and not failed. After three
in a row the runner stops, and the same command with `--resume` does what is missing.

## How much Teumi moves when nothing changes

Before a number from this suite decides anything, measure the same build against itself:

```sh
python3 -I make_tasks.py && python3 -I validate.py
python3 -I run.py --configs modron-pair --tasks 'go-*,js-*,rust-*,ts-*' --repeat 6 --run-id same-build --no-mcp --resume
python3 -I noise.py results/same-build.jsonl                 # free, also while the run is still going
```

That is 264 agent runs, an estimated $13 at list price and 90 minutes. `noise.py` plays attempts 1 to 3 as "before" and 4 to 6 as
"after" and prints:

- **A verdict:** steady enough when luck moves the cost by 10% at most, too noisy when it moves it by more.
- **The luck limit** of passes, cost and minutes. The attempts of each task are dealt into two halves at random, 4,000 times, and 95 of
  100 of these do-nothing comparisons stay within it. A smaller difference between two builds, with 3 attempts each, says nothing.
- **What a real saving has to be** to show 4 times in 5, and how many attempts a saving of 10% needs.
- **The unsteady tasks**, and how often a task falls from 3 of 3 to 1 or fewer by luck alone.

It holds for this suite, its model (Sonnet at medium effort) and this number of attempts, not for the long tasks or for Opus.
`python3 test_noise.py` tests the script and the resuming, without a model.
