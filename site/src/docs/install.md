---
title: Install Teumi
about: Three ways to get it, how it updates, and how to remove it.
art: run0
---
Teumi runs on Macs with Apple silicon and on 64-bit Intel or AMD Linux.

## With the script

```sh
curl -fsSL https://raw.githubusercontent.com/howlerops/teumi/main/install.sh | bash
```

This puts `teumi` and `teumi-app-tui` (the terminal app) in `~/.local/bin`. To put them somewhere else, set `TEUMI_INSTALL_DIR` first. If there is no ready-made version for your computer, the script builds one from source, which needs Rust.

## With Homebrew

```sh
brew tap howlerops/tap
brew trust --formula howlerops/tap/teumi
brew install howlerops/tap/teumi
```

Homebrew 7 and newer want the `trust` line once. On older versions, leave it out.

## From source

```sh
cargo install --locked --git https://github.com/howlerops/teumi teumi-cli
```

This gives you `teumi` without the terminal app. One-off jobs and `teumi chat` work. For the full app, use the script or Homebrew.

> hydra: On Linux Teumi needs glibc 2.28 or newer (Debian 10, RHEL 8, Ubuntu 20.04). On an older system it won't start. `ldd --version` shows yours.

## Check that it works

```sh
teumi --version
teumi doctor
```

`teumi doctor` looks at your keys, settings, git and storage, and says what is missing.

## Updates

Teumi gets new versions by itself while you work. It looks for one at most once an hour, checks its signature, and has it ready. With Homebrew, Homebrew installs it beside the version you have open. The bottom line says when it's there: type `/restart` to go on with your session in the new version, or open a new window.

- **Update now:** `teumi upgrade`
- **See what changed:** `/release-notes`
- **Turn automatic updates off:** set `auto = false` under `[update]` in your [settings](@config)

`teumi upgrade` gets it at once, with Homebrew too. If you ran `brew pin teumi`, Teumi stays at that version.

## Remove it

Delete `teumi`, `teumi-app-tui` and `modron` from `~/.local/bin`, or run `brew uninstall teumi`. Your sessions and memory are in `~/.teumi`, and your settings and saved keys are in `~/.config/teumi`. Delete those too if you want nothing left.
