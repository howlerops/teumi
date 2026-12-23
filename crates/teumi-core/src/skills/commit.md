---
name: commit
description: Commit your work, one commit per change, with messages in the repo's own style
disable-model-invocation: true
---

# Commit

The user typed `/commit`. What they wrote after it says what to commit or what
the message should say. Commit; do not push, and do not run tests for it.

## What goes in

1. Look: `git status --short`, `git diff --cached --stat`, `git diff --stat`,
   and `git log -12 --format=%s` for the style.
2. When something is staged already, the user chose it: commit exactly that,
   and leave the rest alone.
3. Otherwise commit what you changed in this conversation, or, when that is
   nothing, everything that is changed. Files or lines you did not change
   belong to the user or to another agent: leave them out and name them.
4. Never add secrets, `.env` files, build output, logs or scratch files. Name
   the files you add; no `git add -A` and no `git add .`.

## One change, one commit

Read the diff before you group it. Changes that would be reverted or explained
separately are separate commits: a fix, a feature, a rename, formatting. A
change and its tests and docs belong together. Order them so that each commit
builds. One concern is one commit: do not split for its own sake.

When one file holds two of them, stage part of it, hunk by hunk:

    git diff -- path/to/file > "$(git rev-parse --git-dir)/part.patch"
    # delete the hunks that belong elsewhere; keep the header lines and whole hunks
    git apply --cached --recount "$(git rev-parse --git-dir)/part.patch"

`git diff --cached` shows what the commit will hold. Check it each time. This
leaves the files themselves as they are: never use `stash`, `checkout`,
`restore` or `reset --hard` to split a change.

## The message

Follow the repo's last commits: prefix or none, case, tense, length. With no
style to follow: an imperative subject of at most 72 characters that says what
is different now, no full stop. Add a body only for what the diff does not
show, mostly the reason. Say what the change does, not which files it touches,
and do not mention yourself unless the repo's instructions ask for it. For a
message of more than one line use `git commit -F -` with a quoted heredoc.

When a hook refuses the commit, fix what it found and commit again; never
`--no-verify`. When a hook rewrites files, stage those files again. Do not
amend or rewrite commits that exist unless the user asked.

## Report

One line per commit: its short hash and subject. Then what you left out, and
why. Nothing to commit: say that.
