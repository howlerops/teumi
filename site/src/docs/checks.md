---
title: Checks and reviews
about: How Teumi makes sure a job is done, and how to get a second opinion.
art: chomp
---
## Tell it what done means

Give Teumi the command that proves your project works. It can run it at any time, and it always runs it again before a job that changed files can end. If it fails, Teumi goes back to work, up to twice.

```toml ~/.config/teumi/config.toml
[verify]
command = "cargo test --quiet"
```

With no command set, Teumi reads your request again at the end and goes through each thing you named.

## It reads its own lines

Before it finishes, Teumi looks through the lines it added for the usual signs of a job half done. This costs nothing, because no model is involved. It looks for:

- unfinished code, like `todo!()` or "placeholder"
- tests that were skipped or removed
- checks that were switched off, like `eslint-disable` or `--no-verify`
- errors that were thrown away

If it finds any, it goes back once and either does the thing properly or tells you why it stays.

## A second pair of eyes

`/review` gives the change to a reviewer that has not seen the conversation. It brings back what is wrong, numbered, worst first. You say which ones to fix.

```text In Teumi
/review
/review security
/review #42
/review my-branch
```

On its own it reads your uncommitted changes, or the branch if there are none. Put standing advice for reviewers in `.teumi/review.md`.

## Read the change yourself

`/diff` shows the same change. `]` and `[` jump between files. Press `n` on a line to pin a note, and `s` to send your notes to Teumi.

## From change to pull request

| Command | What it does |
|---|---|
| `/simplify` | Makes the changed code smaller and clearer, with the same behavior |
| `/commit` | Commits what Teumi changed, one commit per change, in your project's style |
| `/ship` | Commits, pushes, opens the pull request, then watches its checks and fixes what this change broke |
| `/ship draft` | The same, as a draft |
| `/ship merge when green` | The same, and merges when the checks pass |
