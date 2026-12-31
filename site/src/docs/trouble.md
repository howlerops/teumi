---
title: Something bit you
about: The usual problems, and what to do about each.
art: chomp
---
Start here. It checks most of what can go wrong.

```sh
teumi doctor
```

## It won't start

- **"unknown argument --no-pair":** your app is older than that flag. Run `teumi upgrade`, or use `enabled = false` under `[pair]` in your [settings](@packs#a-leader-and-a-helper).
- **It names a line in config.toml:** there is a mistake in your settings file. Fix the line it names.
- **On Linux, it complains about GLIBC:** Teumi needs glibc 2.28 or newer. Up to v0.1.13 the terminal app needed 2.43: run `teumi upgrade`.
- **`teumi: command not found`:** add `~/.local/bin` to your `PATH`, then open a new terminal.

## It stopped in the middle

- **The connection broke:** Teumi asks again by itself, up to four times in about 40 seconds. After that, type `/retry`.
- **The provider said no:** type `/retry` to go on. For a rate limit, `/schedule reset` goes on when it ends.
- **Teumi itself crashed:** the window starts it again and goes on with the job. After two tries that got nowhere it waits for you: type `/retry`, or `/autoretry off` if you'd rather always decide yourself.
- **It reached a limit:** say "go on". Limits are there so a job can't run away with your money.
- **A command is stuck:** Esc stops the job. `/tasks` lists background commands, and `x` stops one.

## The answers got worse

A long conversation is often why. `/context` shows what is filling it. Try `/compact`, or `/handoff` for a fresh start that remembers the point.

Check the model at the bottom of the app too, and `/effort`.

## It did something you didn't want

1. Press Esc.
2. `/rewind` and pick the message before it happened.
3. Press Shift+Tab until it says "asks first", or add a [deny rule](@safety#rules-that-hold-in-every-mode).

## The screen looks wrong

Ctrl+L draws it again. If your terminal's own copy and paste has stopped working, hold Shift while you drag.

## Tell us

`/feedback` and a few words looks for the same problem on GitHub first, and shows you exactly what it would post. Nothing goes out until you pick. You can also [open an issue](https://github.com/howlerops/teumi/issues) yourself.
