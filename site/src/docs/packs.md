---
title: Working in a pack
about: Pairs, sub-agents, teams and workflows, from the smallest to the largest.
art: run0
---
## A leader and a helper

If your keys reach a strong model and a cheap one, Teumi uses both. The strong one leads. It hands long, dull work to the cheap one, like searching a large project or making the same edit in many places. Then it checks what came back.

This is on by default when you have a fitting pair, and Teumi says which two it picked. To turn it off, or choose them yourself:

```toml ~/.config/teumi/config.toml
[pair]
enabled = false
# or
# lead = "claude-opus-5-6"
# partner = "claude-haiku-5-5"
```

To turn it off for one run only, start with `teumi --no-pair`. An app that calls that an "unknown argument" is older than the flag: use the setting above, or run `teumi upgrade`.

## Sub-agents

Teumi can give part of a job to a sub-agent with a clean head and its own budget. Four come with it: `general`, `explore`, `plan` and `reviewer`. `/helpers` (or Ctrl+A) lists them all: what each one does now, how long it has worked and what it used. The finished ones stay in the list.

- Up and Down choose one. Enter shows its steps, and there Left and Right go from one to the next.
- Type to tell a running one something. `k` stops it.
- `o` opens a finished one as a session of its own, so you can go on from there.

Make your own with a file. The text under the line is its job.

```markdown .teumi/agents/docs.md
---
name: docs
description: Writes and fixes the documentation.
tools: [read, glob, grep, edit]
model: haiku
---
You write documentation. Short sentences, one example for each idea.
```

Agent files made for Claude Code, in `.claude/agents`, work as they are.

## A team

`/team` splits a job into parts that don't touch each other. Each worker gets its own copy of the project, up to five side by side. The parts are merged on a branch of their own, your checks run, and what fails goes back for another round.

```text In Teumi
/team 5 add input checks to every endpoint in api/
```

Your branch only changes if everything comes out clean. Otherwise the work waits on its own branch, and Teumi gives you the command to merge it.

A team won't start while you have uncommitted changes.

## Workflows

A workflow is a script that sends out many agents. Any script in `.teumi/workflows` is one, in any language.

```sh .teumi/workflows/missing-tests.sh
# Look for missing tests, one agent per folder
for dir in "$@"; do
  teumi agent --name "$dir" --agent explore \
    "Which public functions in $dir have no test?" > "/tmp/$$.${dir##*/}" &
done
wait
cat /tmp/$$.* | teumi agent --tools "" --with - "Which five matter most?"
```

```text In Teumi
/workflow missing-tests src/api src/db
```

`/new-workflow` has Teumi write one for you. One comes built in: `/research` looks a question up from several sides, checks the sources against each other, and writes a report. It needs a [web search key](@tools#searching-the-web).
