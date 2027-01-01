---
title: Settings
about: One file, a handful of keys worth knowing, and what wins when two disagree.
art: sit
---
Everything is optional. Teumi reads `~/.config/teumi/config.toml`, and with no file it uses sensible defaults.

```toml ~/.config/teumi/config.toml
default_provider = "anthropic"
default_model = "claude-sonnet-5-6"
effort = "medium"

[verify]
command = "cargo test --quiet"

[permissions]
mode = "ask"
allow = ["bash(cargo test*)"]
deny  = ["read(.env*)"]

[update]
auto = true
```

After a change, type `/reload`, or start Teumi again.

> hydra: A file with a mistake in it stops Teumi from starting, and the message says where the mistake is. That's on purpose, so a broken rule can't quietly stop protecting you.

## What wins

A flag beats an environment variable, a variable beats the file, and the file beats the default. For one run with different settings, lay a second file on top:

```sh
teumi --config strict.toml "..."
```

## Keys worth knowing

| Key | Default | What it does |
|---|---|---|
| `default_provider` | `anthropic` | Who runs your model |
| `default_model` | picked for you | The model that answers |
| `effort` | the provider's | How hard it thinks |
| `output_style` | none | The style every session starts with |
| `[verify] command` | none | The command that proves the work |
| `[review] plan` | `auto` | When readers look at a plan first: `auto` for longer ones, `always` or `off` |
| `[permissions] mode` | `yolo` | `yolo`, `ask` or `deny` |
| `[pair] enabled` | automatic | A strong model leads, a cheap one helps |
| `[tools] compress_output` | `true` | Trims noisy command output before the model reads it |
| `[compaction] threshold_frac` | `0.8` | How full the context gets before it is summed up |
| `[sessions] ttl_days` | never | Deletes sessions older than this |
| `[update] auto` | `true` | Downloads new versions by itself |
| `[cloud] bridge` | none | The address of your bridge |

The [full list](https://github.com/howlerops/teumi/blob/main/docs/CONFIG.md) has every key and variable.

## Where things are kept

| Place | What is there |
|---|---|
| `~/.config/teumi/config.toml` | Your settings |
| `~/.config/teumi/env` | Your saved keys |
| `~/.teumi/sessions` | Your sessions |
| `~/.teumi/memory` | What Teumi remembers, by project |
| `.teumi/` in a project | Rules, skills, agents and workflows for that project |
