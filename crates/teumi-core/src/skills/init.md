---
name: init
description: Write AGENTS.md for this repo, or bring the one it has up to date
disable-model-invocation: true
---

# Init

Write the file that every later session in this repo starts with. Its reader is
an agent that can read the code but does not know what is unusual here. Each
line costs tokens in every session, so it has to change what that agent does.

The user typed: $ARGUMENTS

## Which file

`AGENTS.md` in the repo's root. When there is only a `CLAUDE.md`, work on that
one instead of adding a second. When the file exists, improve it: correct what
is no longer true, add what is missing, keep the user's own rules word for word.

## Look before you write

- The README, the manifests, the CI files, and the scripts they call.
- The other instruction files: `CLAUDE.md`, `.cursorrules`, `.cursor/rules`,
  `.github/copilot-instructions.md`. Carry their rules over; do not repeat them
  next to a file that is read anyway.
- `git log` for the message style and for what changes together.
- Run the build, test and lint commands you are about to name, when that takes
  a minute or two. A command you could not run is marked as not tried.

## What belongs in it

1. **Commands:** build, all tests, one single test, lint, run. Exact, with the
   folder they run in.
2. **How it fits together:** what one cannot see from one file. The parts, what
   may depend on what, where a request or an event goes.
3. **Rules and traps:** conventions that differ from the usual, generated files
   that must not be edited, things that break without a sign.

Leave out what a look at the tree shows, general advice ("write tests"), and
anything you did not see in the repo. About 60 lines is a good size; past 8 KB
Teumi cuts it off.

## Write it

Use `write` for a new file and `edit` for an existing one. The user is asked
before each write, so do it in one, or few. When they say no, show the text in
your answer instead and do not try another way.

Then say in two or three lines what it holds and what you were not sure of.
