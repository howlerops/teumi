---
title: House rules
about: Teach Teumi how your project works, and make it stick.
art: sit
---
## Start with AGENTS.md

`/init` reads your project and writes an `AGENTS.md`: how to build it, how to test it, and what to watch out for. Teumi reads that file at the start of every chat, so a change to it counts from the next chat on, or after `/compact`. `/init` asks before each write, in every mode.

If you have a `CLAUDE.md` and no `AGENTS.md`, that is read. Rules written for Cursor, Copilot, Gemini and Windsurf are read too.

## Rules that wait

Everything in `AGENTS.md` is sent to the model every time, so keep it short. Put the rest in house rules. A rule there costs nothing until Teumi is about to break it. Say it in your own words:

```text In Teumi
/rules no unwrap outside tests
```

A model writes the pattern that would catch it. The pattern is tried on an example that breaks the rule and one that keeps it. Then you see it, with the places in your project that break it today. Nothing is saved until you pick one:

- **For this project:** a file in `.teumi/rules`, which you can commit for your team.
- **For all projects:** a file in `~/.teumi/rules`.

`/rules` on its own lists your rules. Press Enter on one to change or remove it.

The edit that breaks a rule doesn't happen, and Teumi reads your words instead. Each rule speaks once per job, so one that doesn't fit can't block the work. For things that must never happen, use a [deny rule](@safety#rules-that-hold-in-every-mode).

## What a rule looks like

You can write or fix the file by hand too.

```markdown .teumi/rules/no-unwrap.md
---
match: \.unwrap\(\)
on: edit
files: src/**/*.rs
---
No unwrap outside tests: return the error with `?`.
```

- `match` is the pattern that breaks the rule.
- `on` is where to look: `edit`, `command` or `answer`.
- `files` keeps an edit rule to certain files.

## Teach it a skill

When a session went well, `/learn` turns what worked into a skill in `.teumi/skills`. Next time, run it by name: `/release-checklist`. `/skills` lists them and shows what each one costs.

Skills made for Claude Code, in `.claude/skills`, work too.

## Bring what you have elsewhere

`/sync` lists what your other coding agents have in your home folder: skills, commands, agents and MCP servers. Pick what you want, or everything that's new. It looks at Claude Code, Codex, opencode, pi, oh my pi, Cursor, Gemini CLI, Copilot CLI and Windsurf.

```sh
teumi sync         # see what's there
teumi sync --all   # bring in everything new
```

- Skills, commands and agents become links, so a change over there counts here too. Your own ones with the same name stay.
- MCP servers stay in the other tool's file, with their keys. If one is later started in another way, it waits for a new yes from you.
- `teumi sync --sign-ins on` lets Teumi use the MCP sign-ins that Claude Code and oh my pi saved. It only reads them, so neither gets signed out.
- Taking something out removes only the link.

What only the other tool can run is left out, and its row says why. Claude Code plugins aren't part of "everything new", so pick those one by one.

## What it remembers

Teumi can note a fact about your project and know it in the next chat. Nothing about this is hidden.

```sh
teumi memory list
teumi memory show "build order"
teumi memory forget "build order"
```

When the same mistake comes up in three chats, like a test command that the project doesn't have, Teumi offers to remember the fix. Nothing is saved without your yes. `lessons = false` in your config turns that off.

In the app, `/memory` shows the same, along with everything Teumi is told at the start.

## How it talks

`/style` changes how answers are written: `concise`, `explanatory`, `learning`, or one of your own from `.teumi/output-styles`.
