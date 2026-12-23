---
title: Going back
about: Undo the files, the conversation, or both, to before any message.
art: run2
---
## In the app

{{shot:rewind}}

Type `/rewind` and pick one of your messages. If files changed since then, choose what goes back:

- the conversation
- the files
- both

Your message comes back to the box, so you can word it better. The path you left isn't deleted. It stays in the same list, and you can return to it.

`/undo` and `/tree` open the same list.

## From the shell

```sh
teumi rewind                 # undo the last step that changed files
teumi rewind --list          # your messages, numbered
teumi rewind --turn 3        # go back to just before message 3
teumi rewind --turn 3 --files-only
```

## What it can't put back

> hydra: Rewind is not a backup. Commit what you care about.

- Commits and branches. Git has its own ways to undo those.
- Files that git ignores.
- Files over 256 KB.
- What a background command changes later on.
- In projects with more than about 20,000 files, some edits made by shell commands.

When it knows of a file it could not put back, it names it.

## Try something without losing your place

`/fork` starts a second session from this point and leaves the first as it is.
