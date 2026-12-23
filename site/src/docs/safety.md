---
title: Staying safe
about: What Teumi may do without asking, and how to change that.
art: crouch
---
Out of the box Teumi runs in yolo mode. It runs commands and changes files without asking, with the same reach your own account has. It says so the first time, and the bottom of the app always shows what it may do.

> hydra: Yolo is quick, and it means a bad command runs too. Commit your own work before you start, and switch to ask mode anywhere a mistake would hurt.

## The three modes

| Mode | What happens | What the app shows |
|---|---|---|
| `yolo` | Commands and edits run without asking. This is the default | runs without asking |
| `ask` | Teumi shows each command or edit and waits for you | asks first |
| `deny` | Commands and edits are refused. Reading still works | only reads |

- **Now:** press Shift+Tab to step through them, or type `/mode ask`.
- **For one job:** `teumi --approval-mode ask "..."`
- **Always:** put this in your [settings](@config).

```toml ~/.config/teumi/config.toml
[permissions]
mode = "ask"
```

## When it asks

{{shot:question}}

Pick with the arrows and Enter, click, or press a letter.

| Key | Answer |
|---|---|
| `y` | Yes, this once |
| `a` | Yes, for the rest of this job |
| `s` | Yes, this tool, for the session |
| `c` | Always allow this command in this project, when it's offered |
| `n` | No |

You can also type a message instead. That refuses the step and tells Teumi what to do.

## Rules that hold in every mode

A rule names a tool, and if you like, a pattern. A deny rule always wins, then ask, then allow. Deny and ask rules hold in yolo mode too.

```toml ~/.config/teumi/config.toml
[permissions]
allow = ["bash(cargo test*)"]
ask   = ["bash(git push*)"]
deny  = ["read(.env*)", "bash(rm -rf*)"]
```

Teumi's file tools never write to `AGENTS.md`, `CLAUDE.md`, `.git`, `.teumi` or `.claude`. The exceptions are `/init` and `/learn`, and those ask before each write. A shell command isn't held back by this, so add a deny rule for anything that must not happen.

## A fence around commands

The sandbox is off unless you turn it on. With it, commands have no network and can only write inside your project and the temporary folders.

```sh
teumi --sandbox seatbelt "..."     # macOS
teumi --sandbox bubblewrap "..."   # Linux
```

## Passwords and keys

`/secret NAME` gives commands a value that the model never sees. You paste it into a hidden field, commands get it as `$NAME`, and everything sent or saved shows `[secret NAME]`. It is gone when Teumi stops.

This keeps honest work from leaking a value. It can't stop a command that sets out to send it somewhere.

## Other people

When someone acts through a share link or a paired phone, the session goes back to asking. The exception is a yolo mode you chose yourself. More in [From your phone](@remote).
