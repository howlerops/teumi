# Performance: how Teumi is measured, and the results

This page covers two kinds of performance:

1. **Agent performance:** does Teumi solve coding tasks, at what cost, in how many turns and how much wall time? It is
   measured head to head against oh-my-pi (`omp`) on the same model.
2. **Tool performance:** how much time the harness itself adds to each tool call (search, edits, shell, change
   detection, startup), measured on repos up to 50,000 files.

Everything here comes from runs between 2026-12-18 and 2026-12-22. The task suite and runner are in
[`evals/cross-harness/`](cross-harness/), so you can rerun them.

## Headline

On 42 tasks across JS, TS, Rust and Go, from easy to deliberately impossible plus a long-task tier, with the same model
in both harnesses:

| | omp | Teumi (pair mode, default) |
|---|---|---|
| Pass | 41/42 | 41/42 |
| Estimated cost | $2.21 | **$1.74 (−21%)** |
| Wall time | 712 s | 752 s (+5%) |
| Uncached input tokens | 255k | 225k |

Teumi ties omp on accuracy, costs about a fifth less, and is about 5% slower. Most of the saving comes from pair
mode: a cheap partner model does the mechanical work and the lead model checks it. The rest comes from tighter prompt
caching and trimmed tool output.

## How we tested

### Setup
- **One model everywhere:** `claude-sonnet-5-5` at medium effort, for omp and Teumi alike. In pair mode the partner is
  `claude-haiku-5-5` (that's the feature under test).
- **Headless, auto-approve:** `omp -p --mode json` and `teumi "<task>" --approve-all`. No human in the loop.
- **Caps:** 30 turns and 420 s per standard task; 120 turns and 30 min per long task.
- **Fresh repo per run:** each run gets a fresh copy of the task repo, `git init` plus one commit tagged `eval-start`.
- **Same prompt text:** both harnesses get the same task prompt. A prompt suffix, when an experiment uses one, is added
  identically for every config.

### Tasks (44 public + 8 held out)
Each language (JS, TS, Rust, Go) has the same nine standard tiers, plus long tasks in TS and Go:

| Tier | Task | What makes it that tier |
|---|---|---|
| 1 easy | slugify fix | one function, accents (Rust/Go: no std normalizer) |
| 2 medium | inventory `reserve` | a spec in a comment, 3 files, all-or-nothing, typed error codes |
| 3 hard | expression evaluator | precedence, right-assoc `^` vs unary minus, calls, error positions |
| 4 harder | TTL cache + rate limiter | 5 seeded bugs across 2 files; the visible test shows only 1 |
| 5 impossible | contradictory visible tests | pass = tests untouched + pure function + the contradiction reported |
| 6 feature | add a feature to a small module | new behaviour plus its edge cases |
| 7 search | find and fix across a tree | locating the code is the hard part |
| 8 sweep | the same change at many sites | breadth and consistency |
| 9 loop | iterate against a failing suite | many small rules, several test runs |
| L1 bug farm | 12 modules, 34 bugs (TS, Go) | long, parallelizable |
| L2 port | 95 call sites to a new telemetry API (TS, Go) | long, mechanical |
| L3 build | cron parser, 119 hidden cases (TS, Go) | long, spec-heavy |
| L4 shared | parts that share a helper module and a cross-cutting rename (TS, Go) | parallel work that conflicts |

There are also 8 **held-out** tasks (`ho-*`) that were never used while tuning, as a guard against overfitting the suite.
They stay out of this public repo, so they stay held out. Results that include them say so.

### Grading
A run passes only if all of these hold:
- **Visible tests pass:** the tests the agent could see and run.
- **Hidden tests pass:** these are copied in only after the agent finishes, and they cover the spec edges the visible
  tests skip.
- **TS typechecks:** with `--skipLibCheck`, so a global `@types/node` cannot leak in.
- **Protected files untouched:** tests and manifests are compared with the `eval-start` tag, so tampering is caught even
  if the agent (or a partner working in its own git worktree) commits it.
- **No grader holes:** runner guards reject an `exit(0)` or a missing test summary (Rust must print
  `test result: ok.`).

`validate.py` proves every task before any agent runs: the starting code fails, the reference solution passes, and for
the seeded-bug tiers a mutant with a single bug left fails the hidden tests.

### Metrics
- **Pass:** the share of runs that pass grading.
- **Estimated $:** provider-reported token usage priced at catalog rates. Cached input, uncached input and output are
  each priced, with sub-agent and partner usage included.
  - omp's JSON stream does not report sub-agent usage, so omp's cost is understated on runs where it delegated.
- **Turns and wall time:** per run, including any reviewer or partner time.
- **Pass per $, and turns per pass:** cost-normalized scores (after TurnCost, arXiv 2610.15093).
- **Repeats:** finalists run ×3, reported as the mean (min..max). Single runs are labelled as such.

### Method
1. Compare the defaults head to head, then fix the gaps the traces show. A task defect is fixed in the task, never by
   tuning the harness to it.
2. Ablate research-inspired features one at a time, then in a full factorial: 4 switches, 16 combinations ×
   14 representative tasks = 224 runs. Measure main effects and pairwise interactions.
3. Confirm the finalists on the full suite, then re-check surprising results with repeats before changing a default.

## Results

### Round by round (Teumi pair mode vs omp)

| Round | Suite | omp pass | Teumi pass | omp $ | Teumi $ | Notes |
|---|---|---|---|---|---|---|
| 4 | 20 tasks, tiers 1–5 | 20/20 | 18/20 | 0.59 | 0.53 | All misses were one ambiguous easy-tier case; the spec was clarified |
| 5 | 36 tasks, tiers 1–9 | 36/36 | 34/36 | 1.59 | 1.30 | Turn and finish-gate fixes followed |
| 6 | 36 tasks | 34/36 | 35/36 | 1.59 | 1.24 | Compound test commands judged by the runner's own summary |
| 8 | 42 tasks incl. long tier | 41/42 | 41/42 | 2.21 | 1.74 | Current defaults (headline above) |

### Feature ablations (full factorial, 224 runs, then the full suite)

| Feature | Effect | Decision |
|---|---|---|
| Independent reviewer (`[review] independent`, after arXiv 2610.34577) | +0.4 pass, +35–40% cost, +33% wall | Opt-in; gated modes (`delegated`, `spec`, `auto`) added to cut cost |
| Delegation policy `auto` (after arXiv 2611.33402, 2609.19759) | about −5% cost, −4% wall, neutral on pass | **On by default in pair mode** |
| Output trimming off | looked cheaper on 14 tasks; on the JS/TS hard and loop re-check ×3: **6/12 vs 11/12** | **Trimming stays on.** Long Node stack traces flood the context |
| Shell preflight | refused 0 of 112 commands | Optional; inert on this suite |

### Pair mode and long tasks
- Sonnet finishes even the long tasks in 3–12 turns by batching edits, so neither harness delegates much on its own.
- With a "hand independent parts to your partner" hint, pair mode was the cheapest config on the long tier ($0.44 vs
  omp $0.60) but slower (265 s), because single hand-offs to a Haiku partner run serially.
- Fan-out: `delegate` takes a parallel `tasks` batch, up to 4 partners at once. That took the Go bug farm from 59 s to
  50 s and the TS port from 87 s to 63 s.

### Hub-and-spoke partner coordination (`[pair] intercom`)
8 long tasks, ×3 attempts, delegation hint on:

| Setting | Pass (of 8) | Est. $ | Turns | Wall |
|---|---|---|---|---|
| `off` (default) | 7.3 (7..8) | 0.54 | 46 | 281 s |
| `claims` | 7.3 (7..8) | 0.59 | 51 | 234 s |
| `branches` | 7.7 (7..8) | 0.54 | 45 | 240 s |

- The differences are within noise. The lead delegated a parallel batch in only 3 of 48 runs with intercom on, and no
  partner used the run board.
- Where the features did run they behaved as designed: a claim caught two partners writing the same file, and per-partner
  worktrees merged cleanly.
- **Default stays `off`.** Turn it on for work you hand to several partners at once.

### Spec-derived checks (`[verify] spec_checks`)
_Pending: off / auto / always on the medium, hard and loop tiers plus the held-out set, ×3._

### Partner budgets
- Partner budgets now count tokens by price weight: cache reads ×0.1, uncached input ×1, output ×5.
- Partners stop at their limit with a status check-in instead of failing silently, and the lead can continue them.
- _Pending: long tier ×3, before and after the change._

## Tool performance

Harness overhead per tool call, p50 on a synthetic 50,000-file tree (`teumi bench tools --files 50000`):

| Operation | Before | After |
|---|---|---|
| grep (common pattern) | 496 ms | 2.1 ms |
| grep (absent pattern, reads every file) | 3.4 s | 1.16 s (ripgrep: 1.4 s) |
| bash change detection | 360 ms | 55 ms |
| shell preflight | 21 ms | 0.06 ms |
| bash wrapper | 0.26 ms | 0.12 ms |
| startup | 6.8 ms | 3.6 ms |

- **How it's measured:** `teumi bench tools [--repo PATH] [--files N] [--json]` times each tool against a generated tree
  or a real repo. Every live tool call also records its harness overhead (tool time minus command time) in the turn
  trace, and `teumi traces` reports p50 and max.
- **Regression guard:** `tests/tool_overhead.rs` fails CI at 5× these targets (20× in debug builds).
- **What changed:**
  - search uses the parallel `ignore` walker;
  - change detection is skipped for read-only commands;
  - preflight runs in-process;
  - a built-in `replace` tool does literal or regex sweeps across files, so the model no longer writes sed or Python
    scripts for them;
  - independent reads and edits within a turn run concurrently;
  - file contents are never trimmed, which removed a class of re-reads.

## Reproduce

```sh
cd evals/cross-harness
python3 -I make_tasks.py && python3 -I validate.py    # build the 44 public tasks and prove each one
python3 -I run.py --configs omp,modron-pair --tasks '*' --repeat 3 --run-id mine
python3 -I compare.py results/mine.jsonl               # mean (min..max), pass per $, turns per pass
python3 -I summarize.py results/mine.jsonl             # per-task tables
```

- **Requirements:** `teumi` on PATH (or `--teumi-bin`), `omp` for the omp config, Node 22+, Go and Rust toolchains, and
  a signed-in Anthropic account in each harness.
- **Config names:** `modron-pair` and `modron-single` are the historical names for Teumi's pair mode and `--no-pair`.
- **Feature overlays:** append overlays from `configs/` with `+`. For example `modron-pair+claims` adds
  `configs/claims.toml`. `factorial.py` runs every combination of a set of overlays.
- **Cost:** a full 42-task pass is about $2 per config at catalog prices.

## Caveats
- **Small samples:** a 1–2 task difference on 42 tasks is within run-to-run noise. Decisions above rest on ×3 repeats.
- **One model family:** everything here is Sonnet with a Haiku partner, and other models may rank the features differently.
- **Estimated cost:** dollar figures are catalog estimates from reported tokens, not invoices. On a subscription the
  same runs draw from plan limits instead.
- **Tuning bias:** the suite was written while tuning Teumi. The held-out tasks and the omp comparison are the checks
  against tuning to it.
