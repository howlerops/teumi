---
title: Long hunts
about: Loops, schedules and background work, for jobs you don't want to watch.
art: sleep
---
## Again until it passes

`/loop` does a job over and over. Put a command in backticks after `until`, and the loop ends when that command succeeds.

```text In Teumi
/loop x10 port the date helpers until `npm test`
/loop 5m check the deploy and tell me if anything failed
```

- `x10` is the most rounds it may take. Without a time, the limit is 25.
- `5m` waits that long between rounds.
- It also ends when you press Esc, or when three rounds in a row fail.
- `/loop` shows it, and `/loop off` stops it.

## At a set time

```text In Teumi
/schedule tomorrow 9:00 run the tests on main and sum up what broke
/schedule every fri 16:00 write the changelog for this week
/schedule reset
```

`/schedule reset` picks the work up again when a provider's rate limit ends.

> fox: I can only wake up if Teumi is open in that folder. What I missed once, I do at the next start. For work that goes on while your computer is off, see [In the cloud](@cloud).

## Keep going until it's true

`/goal` and what is to be true starts the work. When Teumi says it is done, a reviewer who has not seen the work looks for itself, and what it finds open goes back to Teumi.

```text In Teumi
/goal every endpoint in api/ checks its input, and cargo test passes
```

It ends earlier when only you can go on, after ten rounds, after three that changed no file, or when you press Esc. The goal stays until it is met, so say what to do and the work goes on. `/goal` shows it, and `/goal off` ends it.

Not sure how to word it? `/guided-goal` asks you a few short questions and writes it for you to send.

## Slow commands

A command that takes more than two minutes moves to the background. Teumi carries on, and hears about it when the command ends. One that prints nothing and does nothing moves there after half a minute.

`/tasks` is the page for all that runs beside the chat: these commands with their output, the loop or schedule, work in its own copy of the folder, and automations. `x` stops the one you pick.

`/alerts on` rings the bell or shows a desktop notice when a job ends, or needs you, while you're in another window.

## Keep the cost down

```sh
teumi --max-cost 2 "upgrade the test runner"
```

This stops a one-off job at about two dollars, going by list prices. A model without a known price counts as free, so check that yours has one. In the app, `/usage` shows what a session has cost so far.
