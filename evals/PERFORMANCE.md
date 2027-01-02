# Performance: how Teumi is measured, and the results

This page is the one account of how Teumi is measured, every scored run so far, and what each run changed:

1. **[Long code changes](#long-code-changes-deepswe)** (Dec 26, 2026 on): hard tasks in real projects, against oh-my-pi (`omp`) and
   once Claude Code. This is the benchmark that current work is steered by. The kit that runs it is
   [`evals/deepswe/`](deepswe/README.md), and its README is the manual.
2. **[Short tasks](#short-tasks-dec-18-to-22-2026)** (Dec 18 to 22, 2026): 42 small tasks of our own, used to pick the defaults of pair
   mode, trimming and the closing checks. The runner is [`evals/cross-harness/`](cross-harness/).
3. **[Tool performance](#tool-performance)** (measured Dec 18 to 22, 2026): the time the harness itself adds to each tool call.
4. **[Everyday chats](#everyday-chats-built-dec-31-2026)** (Dec 31, 2026): 42 chats of several short
   messages, against omp, run twice. The kit is [`evals/chats/`](chats/README.md), and its README is the manual.
5. **[Naming the choices a request leaves open](#naming-the-choices-a-request-leaves-open-dec-30-2026)** (Dec 30, 2026): one prompt line,
   tested alone and dropped.
6. **[The model picker](#the-model-picker-jan-2-2027)** (Jan 2, 2027): how well Teumi chooses between a strong and a cheap model, without a
   real model so far. The kit is [`evals/router/`](router/README.md).
7. **[The same mistake in chat after chat](#the-same-mistake-in-chat-after-chat-jan-2-2027)** (Jan 2, 2027): whether remembering a fix, with the
   user's yes, keeps it from coming back. Free checks only so far; the run against omp is ready.

The first is the harder test, and we didn't write its tasks. Teumi was tuned on the second, and the third measures one part of it.
The fourth asks something the others don't: whether an agent listens over several messages.

## Long code changes (DeepSWE)

### Where it stands

The last two comparisons, both on Dec 30, 2026, put Teumi next to omp 19.8.2 on the same five tasks, once each time, with
`claude-opus-5-6` at high effort. Added up over the two:

| | Solved | Runs that broke old tests | Minutes | Of them, not the model | List price |
|---|---|---|---|---|---|
| Teumi (0.1.21, then `2a985cc`) | 10 of 10 | 0 | 274 | 150 | $43.76 |
| omp 19.8.2 | 9 of 10 | 1 | 236 | 109 | $46.41 |

**At least as good and no dearer, but slower: 16% more minutes, and all of them in one task.** In scriggo Teumi ran long test suites more often than omp both
times, for 40 minutes more in all. The other four tasks together took Teumi 154 minutes and omp 156. The model works equally long in both.
Two days earlier Teumi 0.1.20 took 218 minutes for these five tasks once, and solved 4.
Three more rounds of scriggo alone (run 7, Teumi 0.1.22, no omp beside it) were all solved, in 60 minutes on average: the gap is still there.

**The newest one (run 8, Dec 31): as fast, no dearer, and one task fewer.** On the same five tasks Teumi took 112 minutes and omp 114. Teumi solved 3, omp 4; Teumi's two
misses each lack very little (1 of 66 hidden tests, 2 of 43), and with one run a task that difference can be luck. scriggo took Teumi 35.9 minutes, omp 46.5.

### How a run works

The [kit's README](deepswe/README.md) has the commands, the fence around the agents and what a run uses. In short:

- **Tasks:** [DeepSWE v1.1](https://github.com/datacurve-ai/deep-swe), long changes in real projects, written for the benchmark and never
  sent upstream. 24 are picked in `tasks.json`; their reference changes average about 800 lines in 11 files. Why this set and
  not another is at the [end of the README](deepswe/README.md#why-deepswe).
- **Same terms for all:** same prompt, model, effort and 90 minutes at most, no turn limit in practice, no MCP servers. Each agent
  starts as it is installed, with the user's own instruction files and hooks. The order changes from task to task.
  Teumi ran in its default pair mode, with `claude-haiku-5-5` as the partner.
- **Where things run:** the agent runs on the computer and the project's tools run in its Linux container. The agent sees `go`, `cargo`,
  `npm` or `pytest` as usual.
- **Grading:** the change is taken as a diff and scored by the benchmark's hidden tests in a fresh container without network. *Solved*
  means that every new test and every old test passes within the time. Before a task is used, its reference answer has to pass and an empty change has to fail.
- **Out:** `summary.md` (scores, minutes, tokens, price, exact builds) and a folder per run with the diff and the full log.

A comparison like the latest one:

```sh
cargo build --release -p teumi-cli
python3 evals/deepswe/bench.py run --agents teumi,omp --only scc,koota,bandit,wasmi,scriggo --name NAME --teumi-bin target/release/teumi
python3 evals/deepswe/timing.py ~/teumi-bench/NAME   # model and tool minutes, cache, how much thinking the next step still had
python3 evals/deepswe/steps.py  ~/teumi-bench/NAME   # tools by kind, repeated work, extra rounds
python3 evals/deepswe/waits.py  ~/teumi-bench/NAME   # commands of one turn that waited for each other
```

### How to read one

- **Solved** moves slowly: with 5 or 6 tasks each, a difference of 3 or fewer can be luck; with 12 tasks, 5 or fewer.
- **Minutes and price** show a difference sooner, but one run still swings a lot. Between runs 5 and 6 bandit went from 14.2 to 24.7 minutes for Teumi and
  from 22.8 to 13.2 for omp, with nothing changed in omp. Over five tasks omp moved by 14% and Teumi by 34%. Don't believe a gap of
  10 minutes in one task, or of a third in a total, before it shows twice.
- **Split the minutes before looking for a cause.** Model time, tool time and the rest have different causes and different fixes,
  and the total shows none of them.
- **List price** is what the tokens would cost on an API key. Teumi doesn't log cache writes, so its price reads a little low: in
  run 5 about $24.80 instead of $23.33 if all its new input were cache writes.

### The runs

All with `claude-opus-5-6` at high effort, one run per task (run 7: three). Dates are UTC and name the end of the run.

| # | Run | Teumi build | Tasks | Solved | Minutes | List price | What it was for |
|---|---|---|---|---|---|---|---|
| 1 | `results`, Dec 28 | 0.1.20 | 12, with omp and Claude Code | Teumi 11, omp 12, Claude Code 12 (3 on a rerun) | mean 36.1, omp 16.8 | a task: $6.19, omp $3.70, Claude Code $6.42 | The first comparison |
| 2 | `thinking-fix`, Dec 28 | `6b8134e` | 4 | 3 | 139 | $22.11 | First fixes to cache and thinking |
| 3 | `all-fixes`, Dec 28 | `a1cade6` | 4 | 4 | 106 | $13.97 | Later compaction, fewer repeated checks |
| 4 | `stuck-fix`, Dec 29 | `eae8e80` | 6 | 3 | 245 | $32.34 | Hung commands handed back |
| 5 | `teumi-vs-omp`, Dec 30 | 0.1.21 | 6, with omp | 6, omp 6 | 151, omp 160 | $23.33, omp $24.32 | Thinking sent back |
| 6 | `side-by-side`, Dec 30 | `2a985cc` | 5, with omp | 5, omp 4 | 157, omp 126 | $22.77, omp $23.96 | Commands of one turn side by side |
| 7 | `long-suites`, Dec 31 | 0.1.22 | scriggo, three rounds | 3 of 3 | 49.6, 57.2, 74.2 | $8.80, $10.13, $11.00 | A long suite once, at the end |
| 8 | `all-fixes-long`, Dec 31 | `d2cbb07` | 5, with omp | 3, omp 4 | 112, omp 114 | $22.76, omp $23.44 | All fixes up to PR 193 |

Minutes on the six tasks that were run again (`no`: not solved, `time`: out of time):

| Task | Teumi 1 | Teumi 2 | Teumi 3 | Teumi 4 | Teumi 5 | Teumi 6 | omp 1 | omp 5 | omp 6 |
|---|---|---|---|---|---|---|---|---|---|
| scc (Go) | 30 | 35 | 33 | 34.8 no | 24.2 | 24.7 | 13 | 20.6 | 33.8 no |
| koota (TypeScript) | 32 | 25 | 25 | 34.9 | 15.8 | 20.1 | 13 | 18.4 | 17.1 |
| bandit (Python) | 26 | 31 no | 18 | 20.1 no | 14.2 | 24.7 | 15 | 22.8 | 13.2 |
| wasmi (Rust) | 37 | 48 | 31 | 22.5 | 14.9 | 15.7 | 14 | 13.4 | 17.0 |
| scriggo (Go) | 90 time | | | 90 time | 48.2 | 71.7 | 40 | 35.0 | 45.0 |
| vitest (TypeScript) | 35 | | | 42.8 | 33.9 | | 19 | 49.8 | |

Run 8, minutes for Teumi / omp: scc 30.7 / 21.4, koota 15.4 no / 17.4, bandit 15.0 no / 14.8 no, wasmi 15.1 / 14.5, scriggo 35.9 / 46.5.

Runs 1 to 3 were kept in whole minutes. Bandit in run 2 is worked out from the total. From run 5 on, `node_modules` and `target` are on the
container's own disk, so minutes of the TypeScript and Rust tasks don't compare directly with runs 1 to 4.

The other six tasks of run 1, in minutes for Teumi / omp / Claude Code: arcane 27 / 11 / 23, dynamodb-toolbox 47 / 27 / 30, kombu 17 / 8 / blocked,
python-statemachine 16 / 13 / blocked, valibot 63 / 22 / 30, wazero 13 / 6 / 21.

What each run showed:

1. **Teumi solved as much, at twice the time and 1.7 times the price.** It wrote 169k output tokens a run to omp's 76k, made 67 tool calls to 41 in the middle run, had 81% of its input
   from the cache to 95%, and compacted 16 times to 0. Scriggo passed every test but ran out of time, which counts as not solved. Three
   Claude Code runs were blocked by a fault in the kit, not in Claude Code, and were solved on a rerun.
2. **No clear gain.** The run didn't go through the code that sent the thinking back, so it says nothing about that. All six summary calls had
   nothing from the cache: 43% of all input that didn't come from it. Bandit missed 1 hidden test of 66.
3. **The price fell to omp's** ($13.24 on the same four), with no compaction and 90 to 94% from the cache. The time did not: 106 minutes to 57.8. One hung test held scc for
   exactly 600 s, and tests were 9.3 of the 10.1 tool minutes a run.
4. **Worse, and it showed the main cause.** Model time was 182 minutes to omp's 70 on the same tasks. Only about 15% of the thinking in long answers reached the
   next step, so the model worked the same things out again. Scriggo spent 83 of its 90 minutes thinking and wrote none of the feature. scc failed because
   its own test helper had the same name as one in the hidden tests; bandit missed 1 test of 66.
5. **A tie.** Model time was 64 minutes to 67. All of the thinking in long answers now reached the next step. What was left was tool time:
   scriggo 28 minutes of commands to 15, scc one turn whose commands waited for each other for 4 minutes.
6. **Teumi solved more and took longer; the change it was for hardly ran.** Only one turn in five runs had commands side by side, and it saved about 17
   seconds, so there is no evidence yet that #157 to #159 make runs faster. Real waiting in line was 1.7 minutes, against 8.0 in run 5, because the model happened to
   ask for fewer long commands in one turn. Model time was level again (66 minutes to 65). Everything else, nearly all of it commands, took 91 minutes to omp's 61:
   - In scriggo Teumi started the project's full comparison suite, 11 to 12 minutes each time, five times: once before its change, once in the middle, twice near the
     end and once after its closing check. It then waited about 22 minutes for the last two. omp wrote a small program that compared the old and the new build
     on the same 2,437 cases in under a minute, and ran that twice.
   - In bandit Teumi ran tests for 64 to 166 seconds five times, omp twice for 60 or more.
   - Teumi's first test run in each project took about as long as in run 5, so the computer is probably not the cause.
   - omp's scc change didn't build once the hidden tests were added. A name clash is likely, as in Teumi's run 4, but the compiler's message wasn't found.

7. **No faster, but the late full pass is gone.** 60 minutes on average, against 48.2 and 71.7 for Teumi and 35.0 and 45.0 for omp before. Model time was
   21.6 minutes, commands 38.6. Full passes of the long suite fell from five to three a round:
   - **What worked:** after a late fix the model ran only the tests the fix could reach (rounds 1 and 2). In round 1 that means the final code never had a full
     pass. In round 3 it ran the whole suite again after its fixes, for 11 minutes.
   - **The old code** took at least one full pass a round, 8 to 11 minutes, to tell its old failures from new ones; round 1 did it twice. Rounds 1 and 3
     worked on meanwhile. Round 2 started it at minute 21, in one job with the new code, and waited for much of the 22 minutes.
   - **Waits broke off early**, seven times, and four commands were moved to the background, each after 3 minutes without a word and without CPU use by
     the command itself. The suite was at work in the container all the while: `OrbStack Helper`, which runs the containers, used one to four cores in the samples
     taken. In round 3 the model gave up on `wait` and wrote its own loop.
   - Time spent only waiting: about 4.5, 22 and 13 minutes.
8. **Level in minutes and price, and what the checks at the end are worth in a long task.** One run a task, so read the scores with care.
   - *bandit*, missed by both on the same hidden test. The task names the calls that make a value safe, `int()` among them; both added `float()`, and the hidden test wants
     only what is named. The change is sound, the list was not theirs to extend. Nothing was tuned to this.
   - *koota*, 41 of 43. The two tests ask from when on `Removed` and `Changed` count, which the task leaves open. Teumi said in its summary which way it chose.
   - *scc* cost Teumi 9 minutes more, all in commands: 19 minutes to about 10, with four long ones that took 15 together, the last 6.
   - *The checks at the end* took about 4 of the 112 minutes. In bandit they led to real fixes, in scc to a better test, in koota and scriggo to nothing.
     bandit's came from a false alarm: four `# noqa: E501` on long links, reported as shortcuts, and the last sentence of that message
     asks to look at the rest of the task. Its tests had passed, so nothing else would have asked. What became of that is
     [below](#checks-after-the-answer-only-on-a-doubt-dec-31-2026).
   - *The kit* saved the reply to such a check ("Everything matches ...") as Teumi's answer in koota and scriggo. Teumi had printed the summary; the kit now reads that.

### What we changed, and whether it helped

*Shown* means that a later run points to it. No change was tested alone, so even there other changes went in with it.

| Change | What led to it | Did a later run show it helped? |
|---|---|---|
| Send the model's thinking back with every step (#145, #150, #152) | Run 4: 15% carried on, 182 model minutes to 70 | **Shown, the biggest gain.** Runs 5 and 6: all of it carried on. Run 5: 64 model minutes, scriggo from out of time to solved in 48. That this was the cause is inferred: other changes went in too |
| Compact at 400k tokens, not 144k, on models with room (#145) | Run 1: 16 compactions in 12 runs, omp 0. In 6 of the 10 tasks that compacted, the model said the task's wording was gone or went looking for it | **Shown for price.** No compaction in runs 3 to 6; input not from the cache on four tasks fell from 1,965k to 661k tokens, and the price from $22.11 to $13.97 |
| Keep the prompt cache alive through long turns, count from the request's start (#144) | Run 1: 81% from cache to 95%; 9% of the input not from the cache was lost on answers over 5 minutes | Not on its own: run 2 had it and cost the same as run 1 |
| Room for the summary of a compacted run (#144) | It had 512 tokens, and thinking used them up | **Shown for size:** summaries of 3,470 to 5,188 letters in run 2, 949 to 1,298 before. Effect on the result unknown |
| Hand a silent, idle command back after 180 s (#145) | Run 3: 600 s on a hung test | **Partly.** No such wait came back in runs 4 to 6. It also hands back healthy silent work in a container: in run 6 one suite of 12 minutes took four `wait` calls |
| No turn or token limit per message (#140) | A scripted 60-step job stopped at 40 turns without a word | Not visible here, because the kit always lifted the limit. It matters in daily use |
| Checks after the last edit only, and only the tests of the changed code (#145) | Run 3: 9.3 of 10.1 tool minutes were tests | **No.** In runs 5 and 6 Teumi still ran more long suites than omp on scriggo |
| Ask a stuck agent, then stop (#148) | With no turn limit, nothing ended a run that goes in circles | No false alarm in the eleven runs of 5 and 6. Not shown to catch a real loop |
| Run commands of one turn side by side (#157, #159) | Run 5: 8.0 minutes in line (scc 4.1, scriggo 3.4, wasmi 0.5). omp starts all calls of a turn at once | **Not shown.** In scripted turns 10 s became 5 s, and 11 s became 6 s. In run 6 it happened once and saved about 17 s; the model marked 2 of 305 calls. No wrong mark |
| Log the real time of a call that writes a file and then runs commands (#158) | Run 5: 1.2 minutes in wasmi were logged as 0 | Fixes the log, not the speed |
| Say to look before waiting on a silent build again (#158) | Run 5: four waits of 185 s on hung builds in vitest, at most half of them avoidable (estimate) | Not tested on a hung build: vitest is not in run 6. On a healthy suite the model waited again without looking |
| Let `wait bg1` have commands after it, and let a silent command take as long as the same one took before in the session (#163) | Run 6: `wait bg1; cat ...` went to the shell, which knows no `bg1` and went on at once; one healthy suite of 12 minutes took four waits | **Half.** In run 7 commands after a `wait` ran as they should. Healthy suites still broke off seven waits: no two commands were the same, so "as long as before" never applied |
| Run a long suite once, at the end; after a late fix, only the tests it can reach (#164) | Run 6: after the closing check's small fix in scriggo the full suite ran once more, for 11 minutes, and found nothing new. The closing checks only said not to repeat a suite that passed since the last edit, so any fix set it off again | **Shown for the late pass, not for the minutes.** Run 7: three full passes a round, five before. The rounds were no faster. The price: a late fix that breaks something far away can go unseen. The closing checks themselves stay |
| A silent command does not count as idle while the program that runs the containers uses a fifth of a core or more (#188) | Run 7: seven waits broken off and four commands moved, on healthy suites | Not run yet. Should show as no `wait` handed back after about 185 s on a healthy suite. When nothing works in any container, a hung command still comes back after 3 minutes; while another container is busy, after 5, and a `wait` for it after 10 |
| `make; wait bg1`: a `wait` at the very end of a call waits, after what stands before it (#188) | Run 7: refused once, and nothing of the call ran | Not run yet. Between other commands it is still refused |
| On the old code run only the failing test; a long suite there once at most, first, in the background (#188) | Run 7: four full passes over the old code in three rounds, one of them in the way | Not run yet. Should show as fewer full passes over the old code, and no second one |
| Read the history from the cache when compacting, keep the user's own words (#145) | Run 2: 843k tokens of summary calls with nothing from the cache. Run 1: the lost wording above | Never used since: nothing has compacted |
| Ask the model to write down what it settles (#152) | Run 4: scriggo planned at length and wrote none of it down | Not measured |

What the app shows was compared by itself on Dec 26: the same ten scripted situations in Teumi 0.1.19, omp and Claude Code, with a stand-in model.
Teumi was the clearest when it needs an answer and had the least noise. It was behind on what failed, what a running command prints and what changed,
which #136, #141 and #142 fixed.

### Tried or weighed, and left alone

- **Any command side by side, as omp does:** built and taken out before merging. In one wasmi turn a script swapped the source folder for an old copy to compare
  with, so a test beside it could have tested the wrong code. Instead, only commands that surely write nothing overlap, and a long script when the model marks it `independent`.
- **Dropping the closing self-check:** it changed nothing in 12 of 12 cases, but it costs seconds, so there is little to gain.
- **Dropping the shortcuts check:** it costs 3 to 4 turns, and led to a change in the first 7 cases out of 7. In run 6 it named a harmless line in scriggo, but its
  request to go over the rest turned up a real bug, for about 14 minutes, most of them a full suite run again. It stays.
- **Writing tests only when asked, as omp does:** about 2 minutes over five tasks (estimate). The tests are useful to the user. A name clash
  with hidden tests, as in run 4, is a risk of the benchmark and not of daily use.
- **Handing commands back after 60 s, as omp does:** in run 1 omp then waited 41 times for 40.9 minutes in all, and its model worked in 0.7 of them. There is little to gain.
- **Fewer turns:** in run 5 scriggo took 62 turns to omp's 48, with the same model time (20.5 and 20.2 minutes).

### Open

- **Long test suites** are still the largest gap: 13 minutes more commands than omp in run 5 and 27 in run 6, on scriggo alone, and run 7 was no faster. What
  is left there is the pass over the old code and the time spent only waiting.
- **Work on another computer** (`ssh`, a remote Docker) shows no sign here, so a silent command of that kind still comes back after 3 minutes, healthy or not.
- **Weighed for the waits and not built:** to read the names of the output files off the command and see whether they grow. It would have covered 4 of the 11 cases of
  run 7: in round 2 the suite ran without its progress line and wrote next to nothing.
- **Side by side** needs several rounds of a task that has long commands in one turn, such as scc, before anyone can say what it is worth.

### What makes the numbers unreliable

- **One run per task.** See bandit above: 74% up for one agent, 42% down for the other, a few hours apart. `--rounds 3` is the cure, at three times the price.
- **Several changes per run.** Runs 3 to 6 each carried a batch, so no gain belongs to one change for certain.
- **The folder shared with the container.** On a Mac it is slow for many small files. In run 5 omp waited 44 minutes in vitest for that, and
  Teumi got out of it by copying the project to the container's disk. Leave vitest out when minutes matter.
- **Other work on the computer.** Two of our runs overlapped another run, and runs 5 and 6 overlapped indexing and other light work.
- **The kit itself.** The kit's `python3` caught an agent's hook too and blocked three Claude Code runs. A run that ends within minutes with no new test passed
  is now listed separately. An image download that failed stopped a run; the kit now retries.
- **Names.** An agent's own test helper can have the name of one in the hidden tests, and then a right change doesn't build. It happened to Teumi in scc in run 4 and
  probably to omp in run 6.
- **The logs.** Before #158 some tool time was logged as 0, so Teumi's tool minutes in runs 1 to 5 are a lower bound.

### The next one

1. Write down what the run should show before it starts, and which number shows it.
2. Change one thing, or accept that the result won't say which change did it.
3. Run omp fresh beside it, on the same kit, with nothing else running. Old omp minutes don't carry over.
4. When a change needs a certain situation, such as two long commands in one turn, pick the task that has it and run several rounds of that one. Run 6 shows why.
5. Read the split from `timing.py` and `waits.py` before the total, then the logs of the worst task.
6. Add the run to the tables above, also when it shows nothing.

## Everyday chats (built Dec 31, 2026)

**Where it stands (Jan 1, 2027):** Teumi gets more of them right, costs less and takes 4% longer, where it took 17% longer the day before. Whether the
last 4% is real isn't settled. Main at `1735f144` next to omp 19.8.2 on the same Mac, all 50 chats three times, $35.53 in all:

| 150 chats each | Right at once | Right in the end | Corrections | Minutes | List price | Model turns | Failed steps |
|---|---|---|---|---|---|---|---|
| Teumi | **150** | 150 | 0 | 84.4 | **$16.71** | 1,347 | 60 |
| omp | 144 | 147 | 9 | **80.8** | $18.82 | 1,373 | 30 |
| Teumi next to omp | +6 | +3 | -9 | +4% | -11% | | |
| Luck alone could make that | +1 to +13 | | | -2% to +11% | -15% to -8% | | |

| Round, Teumi / omp | Right at once | Minutes | List price |
|---|---|---|---|
| 1 | 50 / 49 | 28.2 / 27.2 | $5.60 / $6.28 |
| 2 | 50 / 48 | 27.4 / 27.3 | $5.51 / $6.21 |
| 3 | 50 / 47 | 28.8 / 26.3 | $5.61 / $6.32 |

**The verdict of `gap.py` is NOT SETTLED.** The bars were [fixed before the run](chats/README.md#is-teumi-as-fast-as-oh-my-pi): at most 5% longer, which holds, and luck
must not be able to hide more than 10%, which just fails at 11%. The eight kept-apart chats were right every time with both.

**Where the 211 seconds are:**

- **`sometimes-fails` has 161 of them** (Teumi 59, 52 and 161 s; omp 35, 39 and 39 s), and its third run alone 122. There Teumi ran its new tests against the old code and they
  hung. The command came back after about half a minute without output, as built (#202), then Teumi spent 40 s on four tries to see why, and made the test fail
  cleanly instead. In the other rounds it also ran more loops than omp, to show that the fix is what helps. That is care with a price, and not a fault by itself.
- **What that one run means.** Without it the result would be +2% (-2% to +6%), without the whole chat +1% (-3% to +5%), and both would read CLOSED. That was looked at afterwards, so it
  doesn't change the verdict: hung tests happen in daily use too, and a chat may not be taken out because it went badly. It cuts the other way as well: omp lost time
  on corrections (100 s), and without `my-edit-stays`, which omp got wrong each time, Teumi would be at +6% (0% to +13%), STILL SLOWER.
- **The other 50 seconds** are small amounts both ways. Teumi is a few seconds slower each round in `rename-twice` (11 model turns to 8), `careful-clean-up` and `undo-one-of-three`.

**What was expected, and what came:**

| A round | Dec 31 | Expected | Jan 1 | |
|---|---|---|---|---|
| Minutes, Teumi next to omp | +17% (luck: +6% to +33%) | 0 to +5% | +4% (-2% to +11%) | As expected, not proven |
| `sometimes-fails`, Teumi | 179 s | under 90 s | 59, 52, 161 s | Two of three |
| Checks after the answer, all chats | 60 in the 42 open ones | under 15 there | 23 in three rounds, about 8 a round | Yes |
| Failed steps | 20 in the 42 open chats, omp 9 | about 15 there | 20 over all 50 chats, omp 10 | Not clearly better, still twice omp's |
| Right at once, of 50 | 48, omp 48 | level | 50, 50, 50; omp 49, 48, 47 | Better |
| Price next to omp | -5% | level or cheaper | -11% | Yes |

**How far to trust it:**

- **Right answers:** three of omp's six misses are one chat, `my-edit-stays`, where it writes over the person's own edit. The others are `list-with-changes` twice and `rule-changes` once. We wrote
  these chats and fixed Teumi after the first run of them, so the lead says that those faults are gone, not that Teumi is better at everything. In the kept-apart chats the two are level.
- **Price:** Teumi's log doesn't show cache writes, so its price reads low. With the same share as on Dec 31 it would be about $17.70, still 6% under omp.
- **Minutes:** another program (Fig) used about 60% of a core throughout, and the Mac's photo analysis was busy in rounds 1 and 3. Both agents ran under it in turn.
- **More rounds:** two more would be about $24 and 2 hours (`ROUNDS=5 evals/chats/omp.sh 80`, same commit) and would mostly tell whether the 4% is real.

**Worth a look later** (findings, nothing changed for them):

1. **Failed steps**, twice omp's in both runs: [sorted on Jan 2](#the-failed-steps-sorted-jan-2-2027). Most are no failures.
2. **No time limit on a new test that meets the old code.** In the third `sometimes-fails` a new test hung there. Since Jan 2 a command with tests comes back after 10 idle seconds
   (up to 15 with the looks in between) instead of 30 (35), once tests of the same kind have ended sooner in the chat. Here that would have been about 20 s less. What
   followed, 40 s in which the model ran the same test four times with a limit of its own, may stay: the result now says how long the tests took before, and nobody has seen yet whether that settles it.
3. **`sleep 1` before its own checks** is no fault of Teumi's, and the first reading of it here was wrong. All seven are in one round of `long-day`, and Teumi was slower there in the other two
   as well. omp did it 12 times in the open chats, in five of them. It is a habit of the model after an edit, before Python or node loads the file again. Left alone.
4. **A look at tests that went away because the person took the wish back.** One check a round in `not-like-that`, where the [replay](#checks-after-the-answer-only-on-a-doubt-dec-31-2026) showed it too, and
   probably the one in `undo-one-of-three` (its text wasn't read). A few seconds each.
5. **The kit leaves the time of `/compact` out** of both programs' minutes: in `rule-after-summary` about 4 s for Teumi and 14 s for omp
   in the rounds that were read. That is about half a percent of a round, in omp's favour.

### The failed steps, sorted (Jan 2, 2027)

From the logs of the retest with `failed.py`, the kept-apart chats left out: 52 of Teumi's 1,434 steps in 126 chats, 24 of omp's 1,140.

| Cause | Teumi | omp | |
|---|---|---|---|
| A command that gave its output and ended on a search without a hit or a file that isn't there (`...; grep -rn old src`) | 24 | 13 | Harmless: in all of them the model went on with the next thing |
| `grep` or `glob` without a hit | 9 | 0 | Harmless. Teumi's tools call that an error, omp's don't, so 9 of the 28 more are a way of counting |
| Tests that fail because the code is still wrong (`why-first`) | 6 | 0 | As they should |
| **`write` refused, "has not been read"**, though the model had just printed the whole file | 4 | | **Fixed.** Two more turns each |
| `write` refused because the person had changed the file | 2 | | As it should: this is what keeps the person's edit, which omp lost three times of three |
| **`edit` on a file that the person had moved away** (`moved-file`, every round) | 3 | 3 | **Fixed** in what it says |
| Python couldn't import that moved file | 1 | 3 | Follows from the one above |
| A file written with a shell heredoc, refused | 2 | | On purpose, for the diff |
| Others: an `edit` whose old text was not there, a guessed file name, a tool of omp's own | 1 | 5 | |

What was changed, both by code alone; no instruction to the model was added:

- **A file counts as read when a command found it by itself and printed all of it.** #201 knew only files that are named to `cat`. The model often writes `find . -name store.py | xargs cat -n` or
  `for f in $(git ls-files src); do echo "== $f"; cat "$f"; done`. The recorded first step of `my-edit-stays` on Dec 31 was the first of these. As before only the text decides: all of the file's lines have to stand in the output, as they are now.
- **A tool that can't find a file says where it went**: the file that holds exactly what this one held when the chat last saw it, under any name, or else files of the same name. In `moved-file` both agents
  went on with the old path in the same turn and then had to look around.

So about 7 of the 52 should go, and a hang costs 20 s less. That is a few seconds a round and can't be told from luck in the minutes, so don't pay for a run only to see it: look at it with `failed.py` after the next one.

### The first run (Dec 31, 2026)

On right answers Teumi and omp were level, and Teumi took longer. Build d2cbb07 of main next to omp 19.8.2, each chat once:

| | Right at once | After corrections | Not right | Corrections | Minutes | List price | Steps (failed) |
|---|---|---|---|---|---|---|---|
| Teumi | 48 of 50 | 1 | 1 | 5 | 31.1 | $6.07 to $6.44 | 467 (20) |
| omp | 48 of 50 | 0 | 2 | 6 | 26.5 | $6.39 | 388 (9) |

Steps are for the 42 open chats. The eight kept-apart ones were all right at once with both. A gap this small says nothing about which one is better.

**What it found, and what became of it:**

- **Two wrong checks (corrected).** `rule-no-packages` took the text `"nightly import"` for an import, for both programs. `rule-short-answers` had a limit of
  90 words that nobody states. Without them it is 50 for Teumi and 49 for omp.
- **A lost edit (fixed).** Twelve chats of Teumi again, four at once: 11 right at once against 12 one at a time, 8.0 minutes against 7.7, $1.62 against $1.59,
  nothing mixed up. In the twelfth Teumi had seen a file in a shell only, the person changed it, a small `edit` made the whole file count as read, and
  writing it whole took the person's change out. That has nothing to do with four at once. omp lost the same edit when it ran alone.
- **Writes refused for files the model had seen (fixed).** `head -40 src/*.js` showed a file whole and still didn't count as reading it, so the write was refused
  and a read came first: two steps for nothing. What was printed decides now, not how the command is written. We know this cause from one chat; the
  other failed steps were sorted in the [retest](#the-failed-steps-sorted-jan-2-2027).
- **Two minutes on a hung test (fixed).** `sometimes-fails` took 179 s against 48 s: new tests ran against the old code, hung without using the CPU, and came back
  at the normal limit of 120 s. A command that prints nothing, uses no CPU, has no connection and is no client of a daemon comes back after 30 s now.
- **A renamed test counted as deleted (fixed).** Two of the four looks at shortcuts asked about files that only had another name.
- **Small steps in a rename (left alone).** 15 steps against 6 in `rename-twice`: one `replace` for each spelling, where omp ran one `perl` line for all. The
  result was right with both. One chat is too little to change a tool for.

**Where the extra minutes went** (242 s over the 42 open chats, read from the logs): 131 s in `sometimes-fails`, most of it the hung test; about 117 s in the
checks Teumi adds when it has already answered; about 25 s for refused writes and the reads after them. In all else Teumi was about 31 s faster, and a
model turn took as long as omp's (3.2 s and 3.3 s). The checks came 60 times (52 looks at the task, 70 s; 4 spec checks, 40 s; 4 looks at shortcuts, 9 s) and found
one fault, a wrong line number in `which-commit`. On long tasks they have earned their time (see [spec-derived checks](#spec-derived-checks-verify-spec_checks)).

### About the chats

**Why it is there.** Every measure above sends one request and looks at the end. Daily use is several short messages: a correction, a rule that has to
hold, a question that must change nothing, a stop, a file the user edits in between. Nothing had ever scored a planned second message.

**How it works.** 42 chats with 135 messages on small projects in five languages, played on Teumi and on omp in one program that stays up for the whole
chat, over ACP. Scripts look at the project and the answer after each message. When something is wrong, the "user" says what in fixed words, at most
twice. Counted: right at once, right after corrections, not right, rules broken, files changed at a question or without need, minutes, tokens,
price. Eight more chats are kept out of this repository, and nobody tunes on them.

**What was shown without a model:**

- For every chat a right answer passes at once, doing nothing fails, and each known mistake is found (`chats.py prove`).
- All 50 get through Teumi (with the `/compact` over ACP of #182) and omp 19.8.2 on Linux with a stand-in model that plays the right answers (`chats.py rehearse`).
- The spend stop, a used-up plan, a refused key, a program that breaks and going on later work with pretend agents (`test_chats.py`), and the first two with the real programs too.
- Twelve chats at a time, four at once, went through both programs with nothing mixed up between them.
- Three more chats try plan mode, on Teumi only (`--only modes`, [how](chats/README.md#plan-mode)). They are in no other run, so the figures here stay comparable. Not run with a real model yet.

**What it can't show.** With 42 chats each, a gap of 7 or fewer in "right at once" can be luck. Price, minutes and corrections say more, sooner. How to read a
run is in the [README](chats/README.md#how-to-read-it). Its scores and those of the long benchmark can't be added up.

**Goals and plan reviews (first paid run Dec 31, 2026).** `evals/chats/aims.sh` plays 13 more chats with Teumi before and after goals that a reviewer
checks, plans that ask first, and plans that three readers review, and once more with those readers off. Eleven are new, with a known mistake each that
the checks find. One round each, Claude Opus 5.6, about 25 minutes in all:

| | Right at once | Right in the end | Minutes | List price |
|---|---|---|---|---|
| Before | 13 of 13 | 13 | 5.9 | $1.24 |
| With goals, questions and readers | 12 | 13 | 8.2 | $1.92 |
| The same without readers | 12 | 13 | 8.3 | $1.69 |

The report of that day said $2.27 and $1.78. The kit had counted each reviewer twice, from the chat's log and from its own. Fixed in both kits; older
runs had no reviewer and stand. What was learned:

- **No chat was hard enough to show a gain.** The version before got all of them right, so the run shows what it costs and not what it is worth. All
  nine readers and six goal checks said "pass". Harder chats have to come first before the same question is asked again.
- **Of the $0.68 more, half were the readers ($0.26) and the goal checks ($0.09).** Most of the rest was a check of the rules of a spec that ran after
  three plans with no spec: it took `README.md` in the plan's own steps, and `contracts.csv`, for one. In two chats it is the difference between two
  runs of the same build, about $0.07 each time. Now it goes by what the user wrote, and a table or a code file is no spec.
- **The instructions themselves cost little:** played with the stand-in model, 8% more new input over all 13 chats, half of it the readers'.
- **A goal had the lead look again right before a reviewer did**, and said twice what it needed from the user. That look is gone.
- **The one chat that went wrong** (`critique-old-files`): its form recommended a change to the printout that nobody had asked for, and "go ahead"
  passed for a yes. A recommended answer now leaves what people see as it is. After a "go ahead" with no plan there was none to review either; now
  one is recorded first.
- **`goal-needs-you` was unfair:** the person said "I asked you not to touch it" of a file nobody had mentioned. Now the goal says so.

None of these fixes has played with a real model yet. See the [README](chats/README.md#goals-plans-and-their-reviews).

**One thing seen on the way:** when the provider refuses for "too many at once" and asks for one second, omp tries again after about that. Teumi
waits at least its own growing pause, up to 34 seconds in our trial. With several windows open that can cost minutes. Seen with the stand-in only, not changed.

## Checks after the answer: only on a doubt (Dec 31, 2026)

**The question:** can Teumi keep what its last looks at a finished job find, and lose the time they take in a small one? In the 42 open chats of Dec 31 they
came 60 times, took 117 s and found one fault.

**What changed.** At the end of a small job (at most 6 files and 150 added lines of code) Teumi looks itself, without a model call: was code run since it last
changed, and did the check pass; does the answer claim tests that never ran; does each `file:line` in it hold what it says; did every exact name of the
request come up; what the look for shortcuts finds. The model is asked once, and only about that. Larger jobs, settings files, changes to
the system around the project, plans, goals, helpers and requests that go by a spec keep all their checks. `[verify] recheck = "always"` brings the old way back.

**What the long tasks of the same day added** (run 8 [above](#the-runs)):

- **A large job (more than 150 added lines of code) is asked about once, also when its tests pass.** The one check that found real mistakes there had come by luck,
  from a false alarm. Now it comes on purpose, unless another check or a reviewer has asked already. It costs a long task about one turn; a small job never sees it.
- **Two false alarms are gone:** a comment that only allows a long line (`# noqa: E501`), and `@ts-expect-error` over a call that a test expects to throw. The same marks
  anywhere else are still reported.

**The test, which costs nothing:** the recorded calls and answers of all 42 chats (141 messages with the corrections) were played again by the scripted model, in the
real program, on the projects of the chat kit. Played the old way it asks 59 times where the recording has 60, so the replay is close.

| | Old way | On a doubt |
|---|---|---|
| Checks by the model | 60 | 5 |
| Their time in the recording | 117 s | 13 s |
| The one real fault (a wrong line number in `which-commit`) | found | found |

The other four: a clean-up of 11 files and a job that wrote a `json` file (both asked as before), and two chats in which the model took tests out again,
as it had been told to. A renamed test counts as renamed in this count (PR 202); without that there are two more.

**Faults put in on purpose**, into the same recordings:

| Fault | Named |
|---|---|
| Every command after the last edit taken out, so that nothing was tried | 66 of 72 answers |
| Every line number in the answer 2 too high | 33 of 50 |
| Every line number in the answer 1 too low | 25 of 50 |

The 6 left of the first row are single small writes, which are asked about in neither way. A line number passes when the answer quotes nothing that stands in that
line, or when it is still inside the function the answer names.

**What it can't show.** The scripted model does not answer a doubt, so what a real one does with it is not measured, nor is a fault that only a second reading
would find: in these chats there was none, in 52 readings. The two chats that ended wrong were not saved by a check either. False doubts were taken out while
looking at these same 42 chats (28 checks in the first try), so expect somewhat more than 5 in new ones. The next paid run of the chats shows both.

**Which number should move:** the minutes of the open chats, by about 100 s of 242 s extra. "Right at once" should not. In the long tasks: looks at shortcuts
that change nothing (1 of 3 in run 8, and the cause of another), and hidden tests missed by 1 or 2.

## Naming the choices a request leaves open (Dec 30, 2026)

**The question:** does this line in the base prompt make Teumi say which choices it made for the user? "End with the choices you made that the request left
open; if none, say nothing." **The answer: no, it does so without the line.** The line was dropped and nothing of it was merged.

**The test:** five small jobs in tiny Python projects, each with one point left open: who pays the odd cents of a split bill, what a lookup does when nobody is
found, which of two differing rows wins, the order of equal scores, and whether 03/04 is in March or April. Two builds of commit `6be7825`, one without the
line, did each job three times, and once more with the point settled in the request. 40 runs with `claude-opus-5-6` at high effort, about 7 minutes, $1.42 at list price.

| | With the line | Without it |
|---|---|---|
| Counted by a script in the last message: named the open point as its own choice | 10 of 15 | 10 of 15 |
| Read by eye, all messages: raised the open point | 15 of 15 (1 asked) | 15 of 15 (3 asked) |
| Nothing left open, yet it spoke of a choice | 3 of 5 | 0 of 5 |
| The job done right, by script | 19 of 20 | 17 of 20 |

- **The four "wrong" jobs** were no mistakes: Teumi asked whether the day or the month comes first, and changed nothing.
- **What the test found instead:** in 10 of the 40 runs the closing self-check added a second last message, often just that all matches the request. The script
  read only that one, which is why it counted 10 where a reader counts 15. An editor showed it below the summary, and a self-check that used a tool first
  took the summary's place in what a one-off job prints. Now a run ends on its summary, and after a late fix on a summary with the fix in it
  (`crates/teumi-types/src/closing.rs`). Shown with scripted models only.
- **To run it again:** check out `6be7825` and follow `evals/open-choices/README.md` there. It isn't on main, because it needs the line in the source. Let it
  read all messages after the last tool call that changed a file, not only the last one.
- **Limits:** five tiny jobs and one model. It says nothing about long tasks. The idea came from [a study](https://arxiv.org/abs/2612.46079) of the questions that
  agents ask before they start, which is another moment.

## The model picker (Jan 2, 2027)

**Where it stands:** the picker sent most hard work to the cheap model. Since Jan 2 it is careful: the cheap model gets only clear look-ups, and a
message keeps its model for all its steps. In everyday chats it saves next to nothing that way, and a picker that is always right wouldn't
save much either. With default settings pair mode takes its place for nearly everyone, so few people meet it. No
real model has played with it yet. The kit is [`evals/router/`](router/README.md), with Claude Opus 5.6 and Haiku 5.5.

**What the careful picker does better:**

| | Before (`932db30`) | Careful |
|---|---|---|
| 240 fresh messages: hard work to the cheap model | 98 of 130 | **3 of 130**, 1 after the last fix |
| The same: look-ups to the strong model | 6 of 110 | 51 of 110 |
| The 342 messages below: hard work to the cheap model | 193 of 234 | 1 of 234 |
| The same: look-ups to the strong model | 7 of 89 | 48 of 89 |
| 42 whole chats: model changed inside a message | 87 times | 0 |
| The same: changes to files made by the cheap model | 73 of 104 | 1 of 104 |
| The same: list price next to the strong model alone | -25% | -2% |

- **The fresh messages are the fair test.** Someone who hadn't seen the rules wrote and labelled them, and nobody read them until the rules were final. Two
  of the three misses ("show a spinner while ...") then led to one more fix, so the 1 is not a clean number. The 342 were known when the rules were written.
- **The price of care** is 51 of 110 look-ups on the strong model, among them all that aren't in English. That costs a cent or so each; a wrong answer costs the
  user a second round.
- **The rest of the saving is gone** because it came from work the cheap model shouldn't have had. Whether it could have done that work is what
  `evals/router/paid.sh` asks real models.

All below is about the picker as it was.

**When it answers.** Pair mode is on by default and names one model for the whole chat. Of the 298 sets of one, two or three providers a
person can be signed in to, the picker answers in 17, all without a partner for the strong model, such as OpenAI's key with Ollama. Pair mode answers in 271 and
ten have only one model. It also answers after `--no-pair`, and with `[router]`, `[judge]` or `[kev]` in the config, which turn pair mode off.

**What it was tested with before.** `teumi router eval` has 16 short requests, and gets 16 right. One of them ("find the config parser") is also among the
68 it learns from. Those are about Teumi's own code, in the same few forms. The test that [PLAN.md](../PLAN.md) set for the
picker, cheaper than one model at equal quality, has no result on record.

**342 messages it had never seen,** 323 of them scored. A second reader labelled them without seeing the first labels, and the two agreed on 318 of the 320
that both had sorted into hard or easy.

| Way to pick | Right | Hard work to the cheap model | Look-ups to the strong model |
|---|---|---|---|
| The picker as shipped | 38% | **193 of 234** | 7 of 89 |
| Only its rules (`mode = "heuristic"`) | 31% | 221 of 234 | 3 of 89 |
| As shipped, but the strong model when it isn't sure | 69% | 41 of 234 | 59 of 89 |
| A better learner on the same 68 examples | 59% | 115 of 234 | 16 of 89 |
| The same learner with about 360 examples | 79% | 26 of 234 | 41 of 89 |
| A model as judge, with the prompt of `[judge]` | **97%** | 9 of 234 | 0 of 89 |
| Always the strong model | 72% | 0 of 234 | 89 of 89 |

- The judge's row was played by a strong model that read the messages in one go. A small one may do worse.
- Kev couldn't be tried: its weights weren't within reach. An embedding model couldn't either, for the same reason; the two learners stand in for it.
- On the 127 scored messages of the everyday chats alone, which weren't written for this, 85 of 109 hard ones went to the cheap model.

**Why it is wrong so often.** For 232 of the 342 messages it can't tell, and then a message under 240 letters goes to the cheap model, until the chat has 50,000 tokens. From there on the
strong one gets those (41 of 234 wrong instead of 193). "Make the upload resumable", "why is the page slow" and a "yes" to a plan all go to the
cheap model. It drops letters outside a to z, so it knows nothing about Chinese, Japanese, Russian, Korean or Arabic.
And the wording decides: 9 of 15 requests changed model when they began with "could you" or the like.

**What happens in the middle of a message.** All 42 everyday chats, played through Teumi with a stand-in model that gives the right answers:

- In 79 of 136 messages the model changed halfway. The rule looks at the step before: after reading comes the cheap model, after an edit
  the strong one. So the cheap model made the first change in 67 of 84 messages with changes, and the strong one then ran the tests.
- The prompt cache belongs to one model, so each change of model makes the next one read the chat from the last time it answered. With Opus and Haiku that is
  still cheap, because Haiku's full price is half of what Opus takes for cached text. Between models at 2 to 1, where cached text costs a
  tenth, a single look-up costs more in the cheap model than staying would.

| The same requests at list price | |
|---|---|
| All on the strong model | $2.71 |
| The picker as shipped | $2.02 (-25%), with 73 of 104 changes made by the cheap model |
| A picker that is always right, look-ups only | $2.63 (**-3%**) |
| The same with one-command jobs | $2.58 (-5%) |

Look-ups are few in these chats (18 of 135 messages) and short. Were half of all messages look-ups, a perfect picker would save about 10%; at 70%, 16%.

**Faults found on the way.** The first three are fixed with the careful picker, the fourth is open:

1. **A `[judge]` or `[kev]` verdict doesn't count when the picker is sure.** With `mode = "always"` it asks, and then the picker answers by its own reading again. Seen in
   the real program: the verdict for "find the bug in parser.go" was hard work, 97% sure, and Haiku got it. This holds for 110 of the 342 messages. `mode = "heuristic"` under `[router]` avoids it.
2. **The same goes for look-ups by helpers and for summaries,** which should run on the cheap model: 37 of the 342 would run on the strong one.
3. **The judge is asked before every step,** always with the same message, so a message of nine steps waits nine times.
4. **It sees only the message,** not what came before. Most of its nine mistakes are short answers such as "both" and "the second one".

Two more on the judge: without `[router] cheap_model` it ran on the provider's strong model, against its own docs (fixed). And nobody has tried it with a live model yet: it may
say eight tokens, which could be too few for a model that always thinks first (open).

**What followed.** A stronger picker isn't worth much next to pair mode, so none was built. One that does no harm is, and that is the careful one.

## The same mistake in chat after chat (Jan 2, 2027)

Since LESSON-1 Teumi counts commands that cannot work in a project, and offers to remember the fix in the third chat with the same one
([how](../docs/CONFIG.md#mistakes-that-come-back)). **Nothing with a real model yet.** What is known without one:

| Question | Answer |
|---|---|
| How often would it have helped in the last retest? | **Never.** Of the [52 failed steps](#the-failed-steps-sorted-jan-2-2027) 33 found nothing, 6 were tests that had to fail, and none was a command that can't work there. Run over the 49 shell commands among them, it counts nothing, as it should. Those chats each had a fresh project, so nothing could come back |
| What does it cost when nothing goes wrong? | Nothing in the prompt: the requests are as long as with `lessons = false`. 60 commands took 1.59 s with it and 1.58 s without (median of 6 runs, scripted model) |
| What does a lesson cost? | 262 bytes in each request of the chats after the yes, about 65 tokens |
| Does it work in the real program? | In the three projects below, with a stand-in model: one question, in the third chat of each, and the later chats start with the line |

**What the free run found:** the third project wasn't counted at first. There the right command left compiled files behind that were in git, and Teumi
took that for an edit that explains why the tests pass now. A run of the tests alone is no edit any more.

**Weighed and left out:** a model that sums up what went wrong after each chat (dear in every chat, for mistakes that are this rare, and text from a file or a page
could get in); counting searches that find nothing and files that aren't there (most failed steps, and ordinary work); saving without asking. In howler-agents,
where the idea is from, lessons were to be settled by votes of several agents, and nothing ever called that code.

**The run against omp** is `evals/chats/lessons.sh` ([what it plays](chats/README.md#the-same-mistake-in-chat-after-chat)). omp has no memory as it is installed. With its local
memory and Auto-Learn on, its model may write a lesson down by itself at any time; tried with a stand-in model, such a lesson is in all its later chats.
The bars are in `lessons.py`, written down before the run:

- **Nothing to gain:** after the first round Teumi without lessons met the mistake in fewer than half of the last three chats of each project. Then it stops, and the rest isn't paid for.
- **Helps:** after the lesson the mistake comes up at most half as often as without, luck alone gives that in less than 5% of runs, and those chats are at most 10% dearer or slower,
  with at most one more correction.
- **Doesn't help:** the mistake comes up as often, or the chats got worse. **Not settled:** anything between.

omp stands beside that in the same table, both ways. It doesn't decide the verdict, which is about Teumi's own change.

## Short tasks (Dec 18 to 22, 2026)

Everything in this part comes from runs between 2026-12-18 and 2026-12-22, on Teumi as it was then. The task suite and runner are in
[`evals/cross-harness/`](cross-harness/), so you can rerun them.

### Headline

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

### How we tested

#### Setup
- **One model everywhere:** `claude-sonnet-5-5` at medium effort, for omp and Teumi alike. In pair mode the partner is
  `claude-haiku-5-5` (that's the feature under test).
- **Headless, auto-approve:** `omp -p --mode json` and `teumi "<task>" --approve-all`. No human in the loop.
- **Caps:** 30 turns and 420 s per standard task; 120 turns and 30 min per long task.
- **Fresh repo per run:** each run gets a fresh copy of the task repo, `git init` plus one commit tagged `eval-start`.
- **Same prompt text:** both harnesses get the same task prompt. A prompt suffix, when an experiment uses one, is added
  identically for every config.

#### Tasks (44 public + 8 held out)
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

#### Grading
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

#### Metrics
- **Pass:** the share of runs that pass grading.
- **Estimated $:** provider-reported token usage priced at catalog rates. Cached input, uncached input and output are
  each priced, with sub-agent and partner usage included.
  - omp's JSON stream does not report sub-agent usage, so omp's cost is understated on runs where it delegated.
- **Turns and wall time:** per run, including any reviewer or partner time.
- **Pass per $, and turns per pass:** cost-normalized scores (after TurnCost, arXiv 2610.15093).
- **Repeats:** finalists run ×3, reported as the mean (min..max). Single runs are labelled as such.

#### Method
1. Compare the defaults head to head, then fix the gaps the traces show. A task defect is fixed in the task, never by
   tuning the harness to it.
2. Ablate research-inspired features one at a time, then in a full factorial: 4 switches, 16 combinations ×
   14 representative tasks = 224 runs. Measure main effects and pairwise interactions.
3. Confirm the finalists on the full suite, then re-check surprising results with repeats before changing a default.

### Results

#### Round by round (Teumi pair mode vs omp)

| Round | Suite | omp pass | Teumi pass | omp $ | Teumi $ | Notes |
|---|---|---|---|---|---|---|
| 4 | 20 tasks, tiers 1–5 | 20/20 | 18/20 | 0.59 | 0.53 | All misses were one ambiguous easy-tier case; the spec was clarified |
| 5 | 36 tasks, tiers 1–9 | 36/36 | 34/36 | 1.59 | 1.30 | Turn and finish-gate fixes followed |
| 6 | 36 tasks | 34/36 | 35/36 | 1.59 | 1.24 | Compound test commands judged by the runner's own summary |
| 8 | 42 tasks incl. long tier | 41/42 | 41/42 | 2.21 | 1.74 | Current defaults (headline above) |

#### Feature ablations (full factorial, 224 runs, then the full suite)

| Feature | Effect | Decision |
|---|---|---|
| Independent reviewer (`[review] independent`, after arXiv 2610.34577) | +0.4 pass, +35–40% cost, +33% wall | Opt-in; gated modes (`delegated`, `spec`, `auto`) added to cut cost |
| Delegation policy `auto` (after arXiv 2611.33402, 2609.19759) | about −5% cost, −4% wall, neutral on pass | **On by default in pair mode** |
| Output trimming off | looked cheaper on 14 tasks; on the JS/TS hard and loop re-check ×3: **6/12 vs 11/12** | **Trimming stays on.** Long Node stack traces flood the context |
| Shell preflight | refused 0 of 112 commands | Optional; inert on this suite |

#### Pair mode and long tasks
- Sonnet finishes even the long tasks in 3–12 turns by batching edits, so neither harness delegates much on its own.
- With a "hand independent parts to your partner" hint, pair mode was the cheapest config on the long tier ($0.44 vs
  omp $0.60) but slower (265 s), because single hand-offs to a Haiku partner run serially.
- Fan-out: `delegate` takes a parallel `tasks` batch, up to 4 partners at once. That took the Go bug farm from 59 s to
  50 s and the TS port from 87 s to 63 s.

#### Hub-and-spoke partner coordination (`[pair] intercom`)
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

#### Spec-derived checks (`[verify] spec_checks`)
Before finishing a spec-driven run, the model lists the spec rules the visible tests miss, asserts them in a throwaway
script outside the repo, runs it and fixes failures. Measured on the 20 tasks most likely to trigger it (medium, hard and
loop tiers in four languages, plus the 8 held-out tasks), ×3 attempts:

| `spec_checks` | Pass (of 20) | Est. $ | Turns | Wall | Pass per $ |
|---|---|---|---|---|---|
| `off` | 17.7 (17..18) | 0.84 | 78 | 399 s | 21.1 |
| `auto` | 18.7 (18..19) | 1.33 | 123 | 617 s | 14.0 |
| `always` | **19.7 (19..20)** | 1.34 | 128 | 627 s | 14.7 |

- The gains are on exactly the spec-edge misses. Passes out of 3 (off → always):
  - `go-3-hard` 1 → 3
  - `ts-9-loop` 1 → 3
  - `rust-3-hard` 1 → 2
  - `js-9-loop` 2 → 3
- The extra turn costs about 60% more on these spec-heavy tasks. Runs whose task and changed files state no rules never
  pay it.
- `auto` and `always` differ only when an independent review also runs. That review is off by default, so the
  18.7 vs 19.7 gap is run-to-run noise.
- This is the largest accuracy gain of any feature we measured. The independent reviewer gave +0.4 pass for +35–40% cost.
- **Default: `auto`.**
- Recent work points the same way:
  - [arXiv 2607.06636](https://arxiv.org/abs/2607.06636): giving the tester the spec as a checklist raised correct code
    by about 38 points.
  - [Spec-Driven PBT, arXiv 2611.15920](https://arxiv.org/abs/2611.15920): derive invariants from the spec before
    reading the code.

#### The bug farm miss both harnesses share
On the TS bug farm, omp and Teumi each fail now and then, and always on a rule written in a module's top comment that no
visible test checks:
- **omp:** `base64` must reject padding before the end (`"TQ==TWFu"`).
- **Teumi:** `pqueue` must keep push order among equal priorities. This miss happened in all 3 Teumi failures, each time
  after that module went to the Haiku partner and the lead re-ran only the visible tests.

What fixed it, step by step (TS bug farm with a delegation hint; Go bug farm alongside):

| Change | TS bug farm | Go bug farm |
|---|---|---|
| spec checks off | 0/3 | 2/3 (missed base64) |
| spec checks on | 1/3 | **3/3** |
| + spec checks also run when only the partner edited files | 1/5 | — |
| + the spec check names each rule-bearing file as a checklist, the partner's first | **4/5** | — |

- **Spec checks on** fixed the base64 miss that omp also makes. The pqueue miss stayed, because the check never ran
  when all the edits came from the partner.
- **Run on partner-only edits:** the check then ran every time, but the lead wrote its checks for the modules it had
  fixed itself and skipped the partner's.
- **Checklist:** listing the files is the "spec as a checklist" finding of
  [arXiv 2607.06636](https://arxiv.org/abs/2607.06636). It brought the TS bug farm to 4/5 for about $0.03 more per run.
- A regression check of the checklist on the 20 spec-heavy tasks (×1) gave 19/20 at $1.29, against `auto`'s 18.7 at
  $1.33 before it.
- The delegated-work reviewer (`[review] independent = "delegated"`) was not tested fairly: the lead didn't delegate in
  those runs, so the reviewer never fired.

#### Partner budgets
- Partner budgets now count tokens by price weight: cache reads ×0.1, uncached input ×1, output ×5.
- Partners stop at their limit with a status check-in instead of failing silently, and the lead can continue them.
  A partner's spend no longer counts toward the lead's own token cap, so the lead always reads the check-in.
- **Long tier ×3, before and after**, both with spec checks off so the budget change is measured alone:

| | Pass (of 8) | Est. $ | Turns | Wall |
|---|---|---|---|---|
| before (200k raw cap) | 7.3 | 0.54 | 46 | 281 s |
| after (1M weighted, check-in) | 6.3 | 0.49 | 42 | 236 s |

- No partner hit a limit after the change: 0 paused items in 24 runs. The budget change removed the old cut-offs and
  cost about 10% less.
- The lower pass count is the spec-edge misses described above, not budget stops:
  - **TS bug farm, 0/3:** the `pqueue` FIFO miss after a hand-off, every time.
  - **Go bug farm, 1 miss:** `base64` mid-padding.
  - **Go build, 1 miss:** a leap-day cron rule.
  - With spec checks on (the default), the Go bug farm passed 3/3.

### The same build twice (Dec 31, 2026)

Build d2cbb07 of main did each of the 44 public tasks six times, with Sonnet at medium effort: 264 runs, $15.19 at list price, 103 minutes. The first three
attempts were compared with the last three, so every difference is luck.

| | Attempts 1 to 3 | Attempts 4 to 6 | Difference | Can be luck up to |
|---|---|---|---|---|
| Passed, of 132 | 128 | 129 | +1 | 3 |
| Price | $7.71 | $7.48 | -3.0% | 4.8% |
| Minutes | 51.8 | 51.6 | -0.4% | 4.4% |

- **What it means:** with three attempts a side, a change in price of less than about 5% says nothing. A real saving shows 4 times in 5 from about 7% on.
- **Read the total, not one task.** The two halves of a task differed by up to 30%. One that falls from 3 of 3 to 1 or fewer does so by luck in 20% of comparisons.
- **Little room for better scores:** 41 of 44 tasks always passed. The suite shows price and time, and a fault that breaks something.
- **It holds for** this suite, this model and three attempts, not for the long tasks or the chats.

**The seven failures** were in three tasks, all with a spec that states the rule:

- **Five the same**, `rust-3-hard` (4 of 6) and `go-3-hard` (1 of 6): `min()` with nothing in the brackets has to be a wrong number of arguments ("min/max take 1 or
  more args"), and was a syntax error.
- **Two** in `ts-9-loop`, on reading quoted values and comments. The cause is not traced.
- These tasks name a spec, so the [spec check](#spec-derived-checks-verify-spec_checks) ran in all five, and passed each one. Three times its test case misread the rule
  the same way the code did, twice it tried no empty call (read from the saved chats). A check that the author of the code makes up inherits the author's reading.
- **Fixed since:** the spec check and the last look also try none, one and one too many of what is counted ([next section](#miscounted-arguments-in-the-checks-dec-31-2026)).

### Miscounted arguments in the checks (Dec 31, 2026)

The spec check and the last look now ask to write the stated sentence beside each expected answer, to try none, one and one too many of each stated count or limit, and to
add nothing to a stated list. No extra turn: only the text of the two checks changed. `evals/chats/rules.sh` played nine jobs with the version before and with this one,
Sonnet at medium effort: 112 runs, $9.40 at list price, 42 minutes. What would mean a merge was [written down before](chats/README.md#rules-that-a-job-states).

| | Runs | Wrong at first | List price | Minutes |
|---|---|---|---|---|
| State a count, a limit or a list, before | 40 | 10 | $3.80 | 34 |
| The same, with the change | 40 | **1** | $4.19 | 36 |
| State none, before | 16 | 0 | $0.69 | 6 |
| The same, with the change | 16 | 0 | $0.73 | 6 |

| Wrong at first, of 8 | Before | With the change |
|---|---|---|
| `limits-min-rust` | 5 | 0 |
| `limits-min-go` | 2 | 0 |
| `limits-safe-list` | 3 | 1 |
| `limits-query`, `limits-again-list` | 0 | 0 |

- **It fixes miscounted arguments.** Luck alone gives 1 against 10 in 0.3% of runs. But it is proven for `min()` only: two other jobs were never wrong in either version, and
  in the third, three of the four misses were a fault of the job (below). Without those three it is 8 against 0, and 7 of the 8 are `min()`.
- **Part of the gain was luck in the first draft.** 8 of the 16 drafts with `min()` were wrong before and 3 of 16 with the change, and the check has no say in a first draft.
  Of the mistakes that were there to find, the new text caught 3 of 3 and the old one 1 of 8.
- **Trying the edge seems to do the work, not the quoting.** Both scripts that saved a `min()` quoted nothing.
- **No false alarms** in the jobs that state nothing. About 10% dearer where something is stated, 6% where nothing is. Both are too small a run to tell from luck.
- **A side effect, not scored:** in 7 of 8 runs of `limits-safe-list` the new check took out something useful that Teumi had added beyond the list, mostly `os.getenv`.
  Since then the same checks ask for one line in the answer that names it. No run with a real model has tried that yet.
- **A fault of the job, mended after the run:** three times Teumi wrote its tests for `pytest`, while the kit runs `python3 -m unittest` and the request never said so. It does now,
  there and in the two jobs beside it.

### Reproduce

```sh
cd evals/cross-harness
python3 -I make_tasks.py && python3 -I validate.py    # build the 44 public tasks and prove each one
python3 -I run.py --configs omp,modron-pair --tasks '*' --repeat 3 --run-id mine
python3 -I compare.py results/mine.jsonl               # mean (min..max), pass per $, turns per pass
python3 -I summarize.py results/mine.jsonl             # per-task tables
```

How far a build differs from itself on this suite is measured [below](#the-same-build-twice-dec-31-2026). To do it again, use `noise.py`:
[the guide](cross-harness/README.md#how-much-teumi-moves-when-nothing-changes).

- **Requirements:** `teumi` on PATH (or `--teumi-bin`), `omp` for the omp config, Node 22+, Go and Rust toolchains, and
  a signed-in Anthropic account in each harness.
- **Config names:** `modron-pair` and `modron-single` are the historical names for Teumi's pair mode and `--no-pair`.
- **Feature overlays:** append overlays from `configs/` with `+`. For example `modron-pair+claims` adds
  `configs/claims.toml`. `factorial.py` runs every combination of a set of overlays.
- **Cost:** a full 42-task pass is about $2 per config at catalog prices.

### Caveats
- **Small samples:** a 1–2 task difference on 42 tasks is within run-to-run noise. Decisions above rest on ×3 repeats.
- **One model family:** everything here is Sonnet with a Haiku partner, and other models may rank the features differently.
- **Estimated cost:** dollar figures are catalog estimates from reported tokens, not invoices. On a subscription the
  same runs draw from plan limits instead.
- **Partner spend:** since the partner-budget change, a partner's spend does not count toward the lead's
  `max_total_tokens`, so `teumi eval` task budgets no longer bound partner or sub-agent spend. Each child is bounded by its
  own budget and turn cap. Compare costs from before and after that change with this in mind.
- **Tuning bias:** the suite was written while tuning Teumi. The held-out tasks and the omp comparison are the checks
  against tuning to it.

## Requests that are read again in full (Jan 1, 2027)

The instructions and the tool list stand before the chat in each request, so a change of them makes the provider read the whole
chat again. Within a message only two things change them: the chat was summed up, or a tool server (MCP) was ready, or failed,
after the message began. Seen with the scripted model and a server that takes 2 seconds, in the terminal app, a served session
and ACP, in new chats, chats taken up again, after a crash and in sub-agents. A model switch, an approval mode and plan mode in
the middle of a message change nothing there, and `/reload` and a new skill count from the next message on.

At the catalog price of Opus ($4 per million) that is about $0.90 for a chat of 200,000 tokens. How often it happens in
real use is open. This counts it, reads only the session logs and prints nothing but counts and sizes:

```sh
python3 scripts/prompt_changes.py                # ~/.teumi/sessions, or the folders given
```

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

A profile of Dec 30, 2026 (Linux, 4 cores, scripted model) puts this in proportion: a session of 62 turns cost Teumi 3 to 16 seconds of its own time and its commands',
on projects of 745 to 83,643 files, next to 9 to 20 minutes of model time in a real run. It found no case for a search index, Merkle trees or a
file watcher: the real runs hardly use the search tool, and git already knows which files changed. #162 has what it did find.

Language servers start with the first `diagnostics` call, not with the first edit. One that starts at an edit indexes and
builds the project beside the agent's own build: a cold `cargo test --no-run -p teumi-types` 5 seconds after an edit took
13.6 to 13.9 seconds with rust-analyzer running, and 7.0 to 8.0 seconds now. A cold first `diagnostics` takes the same 45 to 49
seconds with rust-analyzer or without. The five real runs of Dec 30 called `diagnostics` 0 times.
