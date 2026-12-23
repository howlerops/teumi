---
title: In the cloud
about: Send a job to a container of your own and close the laptop.
art: sleep
---
`/cloud` runs a job in a container in your own Cloudflare account. It goes on while your computer is off. The container costs money while it runs, on your account, and stops ten minutes after its last work.

## What you need first

- [Your bridge](@remote), with [its cloud container](https://github.com/howlerops/teumi/tree/main/cloud/container)
- its address in your settings, and `TEUMI_HOST_TOKEN` in `~/.config/teumi/env`
- in the bridge's portal, a GitHub token that may write to the project, and a key for your model

```toml ~/.config/teumi/config.toml
[cloud]
bridge = "wss://your-bridge.example.com"
```

## Send and fetch

| Command | What it does |
|---|---|
| `/cloud fix the flaky upload test` | Starts a new run on this project |
| `/cloud` | Lists your runs, with links to follow them |
| `/cloud move` | Sends this session there, with your changes |
| `/cloud back` | Brings the session home: conversation, files and commits |
| `/cloud wake <run>` | Goes on with a run that stopped |
| `/cloud schedule daily 9:00 <job>` | Starts a new run by itself |

`/cloud back` won't write over changes that exist only on your computer.

> hydra: A run saves its work, conversation included, on branches in your GitHub project. If the project is public, anyone can read them. Teumi makes you add `--public` before it will do that.
