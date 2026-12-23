---
title: Meet Teumi
about: What Teumi is, what it does with a job, and where to go next.
art: sit
---
Teumi is a coding agent that runs in your terminal, inside your project. You say what you want in plain words. Teumi reads the code, makes the change, runs commands, and checks the result.

It works with the model you choose. The model decides how clever the answers are. Teumi looks after the rest: what the model gets to see, what it may touch, what it costs, and whether the work is really finished.

## How a job goes

{{shot:chat}}

1. **You ask.** One sentence is enough. Name a file with `@` if you know which one.
2. **Teumi looks around.** It searches and reads before it changes anything.
3. **It makes the change** and runs your tests, or whatever command proves the work.
4. **It checks itself.** Before it stops, it runs your checks again and reads the lines it added. See [Checks and reviews](@checks).
5. **You decide.** Keep it, ask for more, or [go back](@rewind) as if it never happened.

> hydra: Teumi doesn't ask before it runs commands or changes files, unless you tell it to. If you'd rather be asked, read [Staying safe](@safety) before your first job.

## Where to go next

| You want to | Read |
|---|---|
| Get it running | [Install](@install), then [Your first hunt](@first-hunt) |
| Pick a model or use a local one | [Models and keys](@models) |
| Learn the everyday moves | [Everyday moves](@everyday) |
| Leave it working while you do something else | [Long hunts](@long-hunts) |
| Use it from your phone | [From your phone](@remote) |
| Teach it how your team works | [House rules](@rules) |
| Bring your setup from another agent | [`/sync`](@rules#bring-what-you-have-elsewhere) |
| Find one command | [Every slash command](@commands) |

## It used to be called Modron

Teumi was Modron until December 2026. The `modron` command still works, old settings move over on the first run, and `MODRON_` variables are still read.
