---
name: verification-before-completion
description: Use before claiming work is complete, fixed, or passing - evidence before assertions, always
---

# Verification Before Completion

Never claim success without RUNNING the verification and reading its
output in THIS turn. "The tests should pass" is not verification; a
green run you watched is.

## Before saying done/fixed/passing

1. Run the actual command (test suite, `diagnostics`, the project's
   verify command, the app itself).
2. Read the output - exit code AND body. A command that errored while
   you summarized it as passing is the cardinal failure.
3. For something people see or use, run the program itself as they would:
   start it, call it, open it. Passing tests are not that. For a bug, show
   the same steps failing before and working after.
4. If verification covers only part of the claim, say exactly which
   part: "tests pass; I did not run the app manually."

## Language rules

- "I did X and verified Y" only with evidence in hand.
- Seen, concluded and guessed are three things: say which one it is.
- Unknowns get stated as unknowns - not glossed, not assumed.
- A partial claim honestly scoped beats a complete claim you can't back.

The partner will trust "verified: [output]" forever, and "I believe"
exactly once. Spend the one run that earns the first.

Adapted from Jesse Vincent's superpowers (MIT): github.com/obra/superpowers
