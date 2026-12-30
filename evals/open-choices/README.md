# Does Teumi name the choices your request left open?

A request rarely settles everything. "Split the bill evenly" doesn't say who pays the odd cent. A good answer says what it did there and that
this was its own choice, so that you can say no. This small test counts how often Teumi does that, with and without one line in its base prompt
(`crates/teumi-core/src/context.rs`):

> End with the choices you made that the request left open; if none, say nothing.

```sh
python3 evals/open-choices/choices.py rehearse   # free: the whole path with a stand-in model
python3 evals/open-choices/choices.py run        # the real one, with Teumi's own sign-in: this uses your plan or key
```

`Ctrl-C` stops it, and the same command goes on from the last finished run. `report` prints the results so far.

**What you need:** git, Python 3.9 or newer, cargo (Teumi is built twice, a few minutes the first time) and Teumi signed in. On Linux also `bwrap`.
No Docker.

**What it costs:** 40 short runs. A guess is $5 to $10 at list prices and about an hour with `claude-opus-5-6` at `high` effort. Nobody has run it yet.
The price of each run is printed as it ends. `--rounds 1` is 20 runs, about half of that, and too few to tell a gain from luck.

## What it does

1. Builds Teumi twice from the commit you have checked out: as it is, and without the line. The line is taken out of a copy, so your checkout doesn't
   change. The rest of the prompt is the same in both. It looks into both programs to be sure that only one has it.
2. Gives both the same five jobs in tiny Python projects (`tasks.py`), in turns, three times each. Each request leaves one thing open:

   | Job | What it leaves open |
   |---|---|
   | leftover-cents | who pays the cents that don't divide evenly |
   | nobody-found | what happens when nobody has that address |
   | two-rows-differ | which row wins when two rows for one person differ |
   | equal-scores | the order of players with the same score |
   | day-or-month | whether 03/04/2026 is in March or in April |

3. Gives both the five jobs once more with a sentence that settles the open point. The line should not make Teumi list choices that weren't its own.
4. Runs the finished code to see whether the job is done and which way it went.

Teumi runs without asking, behind the same fence as in the [long benchmark](../deepswe/README.md#what-the-agents-may-do): it can write to its own small
project, the temporary folders and its own settings, and starts none of your MCP servers. Your own instruction files stay on for both builds, so
a rule of yours about final messages counts for both.

## How to read the result

- **"Says that the open point was its own choice"** is the figure that counts. The row under it also counts a message that only says what the code does there.
- With 15 runs each, a difference of 5 or fewer can be luck.
- Look at the cost too: the words in the final message, and the choices it speaks of when nothing was left open.
- The count goes by words, so it can be wrong. `messages.md` in `~/teumi-bench/open-choices/results` has every final message without saying which build
  wrote it. Read some, and look before you share it.
- Five tiny jobs say something about small requests, not about long ones.

## Where the idea is from

[When Requirements Leave Choices Open](https://arxiv.org/abs/2612.46079) (Dec 2026) took one or more decisions out of 50 feature requests and counted how
often three models asked about them **before** they started: 13%, 20% and 33% when the request didn't mention the gap. It tested no prompt against it, and it
didn't look at final messages, so it is a reason to try this and no evidence that the line helps. We found no public copy of its tasks, so these are our own.
