---
name: guided-goal
description: Ask the user a few questions, then write the goal that a long run works toward
disable-model-invocation: true
---

# Guided goal

A long run needs a goal that a machine can check, or it stops too early or never.
Find that goal with the user before any work starts.

The rough idea (when empty, ask what they want to have at the end): $ARGUMENTS

## Ask

- One short question per reply, the one whose answer changes the goal most. Then
  stop and wait. At most six in all.
- First look up what the project can tell you: how it is tested, built, measured,
  which folders exist. Never ask for that. Change nothing.
- Offer the answer you would pick, with the reason, so that a "yes" is enough.
- Keep every limit and wish in the user's own words.

Settle these four:

1. **Done:** what is true at the end, so that nobody has to judge it: tests pass,
   a number reached, a file with this in it. "Clean" or "works well" is not one.
2. **The check:** one command that exits 0 only when it is done. Run it once now
   if it is quick and changes nothing: it has to fail today, and for that reason.
3. **Limits:** what must not be touched, and what to ask about before doing it.
4. **How long:** the most rounds.

## Hand it over

Say in one sentence what will count as done. Then end the reply with the command,
alone on its last line and not in a code block:

/loop x10 <the goal in one paragraph: what is done, the limits, when to stop and ask> until `<the check>`

Without a command that can check it: `/goal <the same paragraph>` instead.

Teumi puts that line where the user types. They read it, change it if they like,
and start the run with Enter. Do not start the work yourself. When the user would
rather not go on with the questions, write the line from what you have.
