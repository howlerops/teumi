---
title: More tools
about: Connect other programs, a browser, your screen and web search.
art: run2
---
## MCP servers

MCP is a common way for agents to talk to other programs, like your issue tracker. Add a server to your settings, as a program to start or as a web address.

```toml ~/.config/teumi/config.toml
[mcp.servers.docs]
command = "docs-server"
args = ["--stdio"]

[mcp.servers.tracker]
url = "https://example.test/mcp"
headers = { Authorization = "Bearer ${TRACKER_TOKEN}" }
```

`/mcp` shows which ones are running, and why one isn't. `/mcp login tracker` signs in through your browser. After you change the settings, `/reload` picks them up.

If another coding agent of yours already has servers, [`/sync`](@rules#bring-what-you-have-elsewhere) can use them.

## Servers a project brings along

A project can list servers in `.mcp.json`. Teumi doesn't start those until you say you trust them, because they run on your computer.

```sh
teumi mcp list
teumi mcp trust docs
```

If the project changes a server later, you're asked to trust it again.

## A browser

```text In Teumi
/browser on
```

This lets Teumi use the Chrome you have open. It needs Node, and Chrome 144 or newer. Allow remote debugging once at `chrome://inspect/#remote-debugging`. `/browser playwright` gives it a separate browser instead, and `/browser off` takes it away.

> hydra: Your own Chrome comes with your sign-ins. Teumi can act as you on every site you're signed in to, so use the separate browser when it doesn't need them.

## Your whole screen

```text In Teumi
/computer on
```

Now Teumi can ask to look at your screen, move the mouse, click and type. It uses [DeskDive](https://github.com/lymvista/DeskDive), a separate open source program that you install first. On a Mac it needs the Screen Recording and Accessibility permissions, and `deskdive doctor` tells you which one is missing.

Teumi asks you in each job before it first looks or clicks, in yolo mode too. The status line says `using your screen` while it has it. Esc stops it. `/computer off` takes it away.

> hydra: It clicks and types as you, in every program you have open, and going back with `/rewind` doesn't undo that. The model sees everything on the screen, so close what it shouldn't see.

## Searching the web

Teumi searches through a service you have a key for. It uses the first one it finds: Brave, Tavily, then Exa.

```sh
teumi auth set brave
```

Without a key, search is off. Teumi can still open a page if you give it the address.

## Your own scripts around it

Hooks run a command of yours at set moments: `pre_tool`, `post_tool`, `session_start` and `turn_end`. If `pre_tool` fails, the step doesn't happen.

```toml ~/.config/teumi/config.toml
[hooks]
pre_tool = "./scripts/check-step.sh"
```

## Your editor

`teumi acp` speaks the Agent Client Protocol, so an editor that supports it, like Zed, can run Teumi inside. Sessions in an editor always ask before they act, unless you chose yolo yourself. MCP servers that the editor sets up for a session work in Teumi too, for that session.
