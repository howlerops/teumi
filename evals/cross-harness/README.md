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
