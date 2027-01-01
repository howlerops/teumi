---
title: The command line
about: Running Teumi from a shell or a script.
art: run0
---
```sh
teumi                       # open the app
teumi "do this one thing"   # do it, print the answer, stop
teumi chat                  # a plain conversation, no full-screen app
```

If a job starts with a word that is also a command, put `--` in front: `teumi -- "report on the build"`.

## Flags

| Flag | What it does | Default |
|---|---|---|
| `--model <name>` | The model that answers | your setting |
| `--provider <name>` | `anthropic`, `openai-compat`, `openai-responses`, `chatgpt`, `zai` or `mock` | `anthropic` |
| `--effort <level>` | `low`, `medium`, `high`, `xhigh` or `max` | the provider's |
| `--approval-mode <mode>` | `yolo`, `ask` or `deny` | `yolo` |
| `--allow <tool>`, `--deny <tool>` | For this run. Can be used more than once | none |
| `--sandbox <kind>` | `off`, `seatbelt` or `bubblewrap` | `off` |
| `--attach <file>` | A picture, PDF or text file. Can be used more than once | none |
| `--goal "<what is to be true>"` | [Keep going until this is true](@long-hunts#keep-going-until-it-s-true) | none |
| `--resume` | Go on with the last session. `--resume=<id>` picks one | off |
| `--agent <name>` | Run as one of your own agents | none |
| `--max-cost <dollars>` | Stop at this estimated cost | no limit |
| `--max-turns <n>` | Stop after this many steps | no limit (40 up to v0.1.20) |
| `--working-dir <folder>` | Work in this folder | here |
| `--config <file>` | Lay this settings file on top of yours | none |

`--attach`, `--max-cost` and `--max-turns` are for one-off jobs. The app ignores them and says so.

## Commands

| Command | What it does |
|---|---|
| `teumi doctor` | Checks your setup |
| `teumi auth add` | Saves a key |
| `teumi upgrade` | Gets the newest version |
| `teumi sessions list` | Your sessions, with an estimated cost |
| `teumi rewind` | [Goes back](@rewind) |
| `teumi usage` | Tokens and cost across sessions |
| `teumi report` | How your last week went: what repeats, fails and costs |
| `teumi team "<job>"` | [A team](@packs#a-team), from the shell |
| `teumi memory list` | What it remembers about this project |
| `teumi sync` | What your [other coding agents](@rules#bring-what-you-have-elsewhere) have. `--all` brings in what is new |
| `teumi mcp list` | The project's servers, and which you trust |
| `teumi serve` | Runs sessions for [other devices](@remote) |
| `teumi pair <name>` | Lets a device in |
| `teumi acp` | For editors |

Every command takes `--help`.
