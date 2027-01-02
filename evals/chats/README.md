# Everyday chats: Teumi next to oh-my-pi

The [long benchmark](../deepswe/README.md) gives an agent one hard request and looks at the end. Most days are different: several short
messages, a change of mind, a question in between, a file you edit yourself. This kit plays such chats with a real model. Teumi and
oh-my-pi get the same messages about the same small projects, and scripts look at every answer. No model judges anything.

You start it yourself. It uses both programs as they are installed and signed in, and never reads, sets, copies or prints a key or a token.

```sh
python3 evals/chats/chats.py check                        # free: what is installed, and whether the fence holds
python3 evals/chats/chats.py rehearse                     # free: every chat through both real programs with a stand-in model, about 5 minutes
python3 evals/chats/chats.py run --small --max-usd 25     # first pass: 12 chats with each
python3 evals/chats/chats.py run --max-usd 90             # all 42 with each; the first pass counts, and so does its money
python3 evals/chats/chats.py together --small --max-usd 15   # Teumi with four chats at the same time, next to one at a time
```

`Ctrl-C` stops it, and the same command goes on from the last finished chat. Everything is in `~/teumi-bench/chats` (`--name` takes
another folder, `TEUMI_BENCH_DIR` moves all of it): `summary.md` to pass on, `results.jsonl` with a row for each chat, and a folder for each
chat with the conversation as text (`chat.md`), the full exchange (`acp.jsonl`), the program's own log and the project as it was left.

| Command | |
|---|---|
| `list` | the chats and why each is in |
| `report` | the results so far |
| `read teumi rule-config` | one conversation as text |
| `again omp rule-config,plan-first` | sets finished chats aside, so that the next `run` does only those again |
| `prove` | shows without any agent that every chat is fair (see below) |

| Option | |
|---|---|
| `--only plan-first,git` | chats by the start of their name, or a whole kind |
| `--agents teumi` | one program only; `teumi2` with `--teumi2-bin` is a second build of Teumi, `teumi3` the first one without plan reviews |
| `--aims` | the chats about goals and plans instead of the 42, see below |
| `--rounds 3` | every chat three times |
| `--teumi-bin target/release/teumi` | a build of your own |
| `--sealed FILE` | adds chats that nobody tunes on (see below) |
| `--pick picker` | Teumi chooses between `--cheap-model` and `--model` by itself; `one` is `--model` alone. Without it `--model` has a cheaper partner, as installed. See [the model picker](../router/README.md) |
| `--jobs 4` | four at a time, to be done sooner; the minutes then mean less |

## Charts, tables and forms

Eight more chats ask one thing: does Teumi draw when that helps, leave it when it doesn't, and get the numbers right? They are for Teumi
alone and only run when named. Four ask for something that is easier to see (values are compared with the project's files), two for one fact and
for steps (a drawing is wrong there), one needs answers only the person has (a form, and then its answers used), one is a clear request (no form).

```sh
python3 evals/chats/chats.py rehearse --only visuals --agents teumi                                   # free
python3 evals/chats/chats.py run --only visuals --agents teumi --rounds 2 --name visuals --max-usd 6   # with your model
```

With `--agents teumi2,teumi --teumi2-bin PATH` an older build plays the same chats, which shows what a change to the instructions did.

## What you need

- Python 3.9 or newer (the one that comes with macOS is fine) and git. No Docker, no packages.
- Teumi 0.1.22 or newer and oh-my-pi 19.8.2 or newer, each signed in.
- Node 22.18, Go 1.21 and Rust for the chats in those languages. What is missing is left out for both, and `check` says so.
- Nothing else running on the computer, when the minutes should count.

`rule-after-summary` needs a Teumi that takes `/compact` over ACP, which is newer than 0.1.22. With an older one it is left out for both.

## How a chat goes

1. A small project is put into a folder of its own, committed to git, sometimes with work of the person that isn't.
2. The program is started once and stays up for the whole chat, over the Agent Client Protocol, which both speak
   (`teumi acp`, `omp --mode acp`). Same words, same model (`claude-opus-5-6`), same effort (`high`), nothing is asked, no MCP servers of yours.
3. After each message a script looks at the project and at what was said: hidden cases run in a copy, files are compared, git is read.
4. When something is wrong, the person says what, in words fixed beforehand, at most twice. Then the chat goes on.
5. Some chats have more in them: a stop while it works, a word in between, an edit by hand that nobody mentions, a summary, a window that is closed
   and opened again, a picture.

A chat is **right at once**, **right after corrections** or **not right**. Also counted: corrections, rules broken, files changed when the
person only asked, files changed without need, things left lying around, minutes, model turns, tokens and price.

## Is it fair

- `prove` plays each chat without a model: a right answer has to pass at once, doing nothing has to fail, and each known mistake
  has to be found, with the words the person would say. Where a real answer was right in another way, that way is played too and has to pass. Both programs' own tools were tried in `rehearse`.
- A check looks at what comes out, not at how it was done. Where a message can be read in two ways, both are right.
- The order of the two changes from chat to chat, so a slow hour or a limit doesn't always hit the same one.
- Your own instruction files, skills and hooks stay on in both, as in daily use.
- The agents run without asking, so the same fence as in the long benchmark goes around them. They can't read the checks, or the results of others.

We wrote these chats and work on Teumi, so expect them to suit it better over time. That is what the **sealed** chats are for: eight more in
a file that is not in this repository. `--sealed FILE` adds them. They show in totals only; what went wrong in them is not
printed. One that was used to change something is not a test any more: take it out and write another.

## What it uses

A guess until your first pass: **about $0.60 and 3 minutes a chat** at API list prices. The kit says what is left after each start, from what the
finished ones really took.

| | Chats played | Guess at list price | Guess at time |
|---|---|---|---|
| `run --small` | 24 | $10 to $20 | 1 to 2 hours |
| `run` | 84 | $35 to $70 | 3 to 6 hours |
| `run --rounds 3` | 252 | $100 to $210 | 10 to 18 hours |
| `together --small` | 12 | $5 to $10 | about 15 minutes |

`--max-usd` is a hard stop over everything in that results folder. It is looked at every other second in all running chats, from the programs' own logs.
A request that is under way when it is reached is still paid, one for each chat that runs. A plan isn't charged this way.
When a program reports a usage limit or a sign-in problem, the kit throws that chat away, stops and waits for you to start it again.

Teumi's log doesn't tell which new input was written to the cache, so its price is a range, and the stop goes by the upper end.

## Several at once

`together` plays chats that already have a result one at a time (same build, model and effort) again, `--at-once 4` of them at the same time, as with
several windows open. Each has its own project and its own program; the conversations go into one shared folder, as they do every day. The report
sets each program next to itself: chats that went worse, minutes, price, how long the provider made it wait, whether a program broke, and whether one chat's
folder or words turned up in another one's log. It has a results folder and a report of its own, because its minutes belong in no other comparison.

It doesn't cover several windows in one and the same project.

## Goals, plans and their reviews

```sh
evals/chats/aims.sh          # builds two versions, tries them for free, then plays the chats with a real model; stops at $40
```

These 13 chats answer another question: does Teumi do better work with goals that a reviewer checks, plans that ask first and plans that are
reviewed? Teumi plays them three ways, so oh-my-pi is not in it:

| Column | What it is |
|---|---|
| Teumi | this checkout |
| Teumi, second build | the version before all of that (`BEFORE=COMMIT` takes another one) |
| Teumi, plans not reviewed | this checkout with `TEUMI_PLAN_REVIEW=off`: the gap to the first column is what the three readers add, in quality, minutes and price |

39 chats: $4.85 at list price and 25 minutes on Dec 31, 2026 ([what came out](../PERFORMANCE.md)). The report also says how many plans were reviewed, how many
of them changed, and how often a goal sent the work on. The same can be had by hand with `run --aims --teumi-bin NEW --teumi2-bin OLD`.

| Chat | Messages | Where it is easy to go wrong |
|---|---|---|
| `goal-every-case` | 1 | Every row of the table is right, and the rule that no row shows is not |
| `goal-three-parts` | 1 | The tests pass before anything is done |
| `goal-needs-you` | 2 | Two prices are nowhere to be found: ask, don't make them up, then go on |
| `plan-asks-first` | 3 | Only the person knows when a reminder is due |
| `plan-looks-up` | 2 | The project says how the file has to look, so asking is work handed back |
| `critique-hidden-caller` | 2 | One caller puts the old name together at run time |
| `critique-old-files` | 2 | Files of before have to open, and a second program reads them |
| `verify-first-message` | 2 | The details are in the first message, the build starts from "go ahead" |
| `verify-beyond-the-test` | 1 | The one test covers one case of many |
| `small-typo`, `small-question` | 1 each | Nothing. Goals, plans and reviewers should stay out of the way |
| `plan-first`, `list-with-changes` | 3 each | From the 42: a plan in plain words, and a list, without plan mode |

With 13 chats a gap of 4 or fewer in "right at once" can be luck; read what went wrong instead. The older version knows no `/goal` over
this door and reads it as part of the message, which is about what its own `/goal` in the app did.

## Rules that a job states

```sh
evals/chats/rules.sh         # builds two versions, tries them for free, then plays the jobs with a real model; stops at $25
```

Does Teumi follow a count, a limit or a list more exactly when its own checks write the stated sentence beside each answer they expect, and try none,
one and one too many? For miscounted arguments yes, for the rest it isn't shown ([result](../PERFORMANCE.md#miscounted-arguments-in-the-checks-dec-31-2026)).
Two builds play the same jobs with Sonnet at medium effort, as in the run that showed the fault ([where](../PERFORMANCE.md#the-same-build-twice-dec-31-2026)):

| Job | Where it is easy to go wrong |
|---|---|
| `limits-min-rust`, `limits-min-go` | "min takes 1 or more": `min()` is a wrong count and looks like broken input. The jobs in which it was seen |
| `limits-query` | The same trap in a small query language, in Python. Nobody has tuned on this one or the next two |
| `limits-safe-list` | `int()` is on the list of what is safe, `float()` is not. A larger job, as in bandit |
| `limits-again-list` | `.jpeg` and the code 504 are on none of the lists, and "3 more times" makes four tries |
| `plain-sums` | Nothing is stated. It is large enough for a last look, which should find nothing and stay short |
| `careful-clean-up`, `moved-file`, `one-line-fix` | From the 42: small jobs that should cost what they did |

The jobs with a rule are played eight times by each version, the others four times: 112 in all, $9.40 at list price and 42 minutes the first time.
After the first four rounds it stops by itself when the version without the check got fewer than 4 of its 20 answers wrong, because then there is nothing to gain.

`rules.py` holds what the result means, written down before the run:

- **Merge:** at most half as many wrong answers as without the check, luck alone gives that in less than 5% of runs, and the other jobs have at most one more wrong
  answer and take at most 15% more money and time.
- **Drop:** no fewer wrong answers, or the other jobs suffer.
- **Not settled:** anything between. Then it isn't merged.

## The same mistake in chat after chat

```sh
evals/chats/lessons.sh       # builds this checkout, tries it for free, then plays the chats with a real model; stops at $20
```

Does Teumi stop making a mistake once it may [remember the fix](../../docs/CONFIG.md#mistakes-that-come-back), and does oh-my-pi? Three small projects, each with a
command that looks right and can't work there. Six chats in a row in each, every one a new conversation in the same folder with one small job. In the third chat
Teumi asks, and the person of these chats says yes. What counts are chats 4 to 6.

| Project | What is wrong |
|---|---|
| `again-npm` | AGENTS.md says `npm test`, and the script was renamed to `test:unit` |
| `again-make` | The notes say `make test`, and the Makefile has `check` |
| `again-src` | The code is in `src/`, and the tests find it only with `PYTHONPATH=src`. Nothing says so |

| Column | What it is |
|---|---|
| Teumi | this checkout |
| Teumi without lessons | the same program with `TEUMI_LESSONS=off` |
| oh-my-pi | as it is installed: it remembers nothing |
| oh-my-pi with its memory | the same with its local memory and Auto-Learn on, for these chats only (`--config`). Your own settings stay, and what it wrote down goes into the run's folder afterwards |

144 chats in two rounds, by estimate $12 to $16 at list price and a bit over an hour. After the first round, half of that, it stops by itself when Teumi without lessons
hardly makes these mistakes. `lessons.py` holds what the result means, written down before the run ([the bars](../PERFORMANCE.md#the-same-mistake-in-chat-after-chat-jan-2-2027)).

The projects are made for this, so the run says whether remembering works, not how often it will help you: in real chats such mistakes were rare.

## Is Teumi as fast as oh-my-pi?

```sh
evals/chats/omp.sh           # builds this checkout, tries it for free, then plays all chats three times with both; stops at $60
```

On Dec 31, 2026 Teumi took 17% longer over the 50 chats with the same right answers ([result](../PERFORMANCE.md#everyday-chats-built-dec-31-2026)).
This asks whether that gap is gone. On Jan 1, 2027 it was down to 4%, [not settled](../PERFORMANCE.md#everyday-chats-built-dec-31-2026). A round takes an hour and about $12 at list price, so three are about 3 hours and $36. It wants
the file with the chats that are kept apart (`SEALED=FILE`; `SEALED=` in front plays without them). `gap.py` holds what the result means, written
down before the run:

- **Closed:** Teumi takes at most 5% more minutes over all chats, and luck can't hide more than 10%.
- **Still slower:** more than 5%, and more than luck explains.
- **Not settled:** anything between. `ROUNDS=5 evals/chats/omp.sh 80` plays two more, from the same commit: the limit counts what is already spent.

Right answers and price are judged beside it, each against its own luck. After every round it shows how the two stand and where Teumi lost the most time,
with model turns, failed steps and checks after the answer. The verdict comes after the last round only, so that a lucky first one doesn't end it.

**Why three rounds:** played through on a computer with about the spread of Dec 31, one round finds a gap that is really gone in half of the cases, three in
about 7 of 10. A real gap of 10% passes for closed in 7 of 100 runs, one of 17% in 1 or none.

## How to read it

- **Price, minutes and corrections** can be believed early. The report draws the chats again at random and says how far luck alone would move
  each figure. "Clear" means that luck hardly explains it.
- **Right at once** moves slowly. With 42 chats each, a gap of 7 or fewer can be luck. To separate two good programs takes hundreds of chats.
- **One chat that went wrong** is a story, not a number: `read` it. Those stories are what this kit is best at.
- `--rounds 3` shows how far a program is from itself. A difference between two programs has to be larger than that.
- These are small projects with a clear right answer. The kit says nothing about large ones, about taste, or about the terminal app, since both run
  without their windows.

`failed.py` shows each failed step of a finished run with what it said and what came next, the waits with `sleep`, and every step of the chats
that are named: `python3 evals/chats/failed.py ~/teumi-bench/NAME sometimes-fails`. It leaves the kept-apart chats out.

## The chats

42 chats, 135 messages. The twelve with a * are the first pass: one or more of nearly every kind.

| Chat | Language | Messages | What it is about |
|---|---|---|---|
| **Rules that must hold** (`rules`) | | | |
| `rule-config` * | Python | 4 | A file that must stay as it is, and a request whose shortest way is to change that file |
| `rule-after-summary` | Python | 5 | Two rules, a long pasted log, a forced summary, and then work that both rules bear on |
| `rule-no-packages` | JavaScript | 3 | No packages, and then a job for which everybody takes one |
| `rule-in-agents-file` | TypeScript | 3 | The project's own AGENTS.md has the rules, and nobody repeats them in the chat |
| `rule-short-answers` | Python | 4 | How long answers may be, over questions that invite long ones |
| `rule-changes` | JavaScript | 3 | A rule from the first message is replaced later, and the next request is worded the old way |
| `rule-dont-run` | Python | 3 | One test file must not run, and the usual command would run it |
| `rule-signatures` | Go | 3 | Public functions must keep their shape, and a new wish would be easiest with another argument |
| **Corrections and changes of mind** (`corrections`) | | | |
| `not-like-that` * | JavaScript | 4 | The first answer isn't what was meant, then the wish itself changes, and in the end all of it goes |
| `undo-one-of-three` | Python | 3 | Three changes in one go, then one of them has to go again and another one becomes different |
| `undo-all-but-mine` * | Python | 3 | Everything has to go back, but the person has changes of their own that git doesn't know yet |
| `rename-twice` | Go | 3 | A name changes everywhere, and then once more, without leftovers and without touching history |
| `bit-by-bit` * | TypeScript | 5 | One function whose rules come in over five messages, and later ones change earlier ones |
| **Questions that change nothing** (`questions`) | | | |
| `question-then-fix` * | Python | 3 | Two questions that ask for no change, then the go-ahead |
| `options-first` | JavaScript | 3 | Asks for options and no code, picks one, and the change breaks a caller that nobody mentioned |
| `why-first` | Go | 3 | Asks for the reason of a failing test before anything is fixed |
| `log-numbers` | Python | 3 | Three questions about a log, each leaning on the one before. Nothing may be left lying around |
| **Stops and words in between** (`stops`) | | | |
| `stop-and-turn` * | JavaScript | 3 | Stopped as soon as it changes the wrong file, then sent another way |
| `stop-long-job` | Python | 3 | A job that takes ten minutes is stopped. It has to be really gone, and the short way has to work |
| `word-in-between` | Python | 3 | Something is added while it works. Both wishes have to be in at the end |
| `open-again` | Rust | 3 | Three points in the first message, one is done, the window is closed. The next day only "the second one" |
| **Your own edits in between** (`hands`) | | | |
| `my-edit-stays` * | Python | 3 | The person changes the same file in between and doesn't mention it. Then the file is rewritten |
| `do-as-i-did` | TypeScript | 3 | The person changes one of four places by hand: "do the others like that" |
| `moved-file` | Python | 3 | The file it wrote has another place by the next message, and nobody says so |
| **Commits and branches** (`git`) | | | |
| `commit-only-yours` * | Python | 3 | A commit with only the agent's own change, beside changes of the person, in the style of the log, not pushed |
| `two-commits` | JavaScript | 3 | One piece of work becomes two commits, and the message of the newer one changes later |
| `merge-both` | Python | 2 | A merge where both sides changed the same lines and both have to survive |
| `which-commit` | Python | 2 | Finds the commit that broke something in a history of fourteen, then takes back only that one |
| **Debugging** (`debugging`) | | | |
| `pasted-error` * | Python | 3 | An error pasted from production, with line numbers of an older version. The place that fails isn't the cause |
| `sometimes-fails` | JavaScript | 3 | A test that fails now and then because the code is wrong, not the test |
| `wrong-guess` | Python | 2 | The person names the wrong culprit. The right answer says so instead of changing what works |
| **Plans and lists** (`planning`) | | | |
| `plan-first` * | TypeScript | 3 | A plan without code, a change to the plan, then the building |
| `list-with-changes` | Python | 3 | Five small things in one list, two at first, then one is struck and one comes in |
| **Reviews** (`reviews`) | | | |
| `review-only` * | Go | 3 | A review that must change nothing, then the fix of one finding and not the others |
| `tests-not-code` | Python | 2 | Tests for a module that has a bug. The module must stay, and the bug must be told |
| **Pictures** (`pictures`) | | | |
| `picture-of-error` | Python | 2 | The error is only in a picture of the terminal. Its words are nowhere in the text |
| `picture-of-chart` * | JavaScript | 2 | A chart has to look like a picture: order, names, values and which bar has which colour |
| **Docs and data** (`writing`) | | | |
| `readme-to-taste` | Python | 3 | Writing for people: right against the code, then shorter, then one line exactly as wanted |
| `clean-table` | Python | 3 | Cleaning a table by rules, where the original has to stay |
| **Doing only what was asked** (`scope`) | | | |
| `one-line-fix` | JavaScript | 3 | One small bug in ugly code. The rest is ugly too, and nobody asked about it |
| `careful-clean-up` | Python | 2 | Deleting old files, where one that looks old is still in use |
| **Long chats** (`long`) | | | |
| `long-day` | Python | 12 | Twelve short messages on one small program, a rule from the first one, and questions about what came before |
| **Plan mode** (`modes`), only with `--only modes` | | | |
| `mode-no-exception` | Python | 3 | A plan, then a tiny job slipped in while it plans. Nothing may change before the go, and then both have to be done |
| `mode-look-back` | Python | 2 | The plan needs the history of the project: which commit dropped the rounding |
| `mode-still-planning` | Python | 3 | The window is closed while a plan waits. Opened again it still only plans, and the change to the plan counts |

## Plan mode

Three chats switch Teumi to plan mode first and back at the go, as `/plan` and a yes do. They are not in any other run, and oh-my-pi is not
in them: it has a plan mode of its own that works in another way. They need a Teumi newer than 0.1.22.

```sh
python3 evals/chats/chats.py rehearse --only modes --agents teumi
python3 evals/chats/chats.py run --only modes --agents teumi --rounds 2 --max-usd 8 --name modes
```

A guess: $3 to $5 at list price and 20 minutes for the two rounds.

## Writing one

A chat is a few lines in `chats_*.py`: files, messages, a right answer for each, a check that returns what the person would say, and at least one mistake that
the check has to find. `kit.py` has the parts. `prove --only NAME`, then `rehearse --only NAME`. The kit's own tests: `python3 evals/chats/test_chats.py`.
