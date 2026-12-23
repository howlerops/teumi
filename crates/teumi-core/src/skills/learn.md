---
name: learn
description: Turn what worked in this session into a skill for next time
disable-model-invocation: true
---

# Learn

Turn what was worked out in this conversation into a skill, so the next session
does not have to find it out again.

The title, if the user gave one: $ARGUMENTS

## Is there something to keep

Something a fresh agent would get wrong or take long to find: the steps that
worked in the end, the command with the right flags, the order that matters,
the error that looks like something else. When the conversation holds nothing
like that, say so and write nothing.

One fact that every session needs belongs in `AGENTS.md`; tell the user, who
can add it or run `/init`.

## The file

`.teumi/skills/<name>/SKILL.md`, the name from the title (or from what it does),
in lower case with hyphens. Look in `.teumi/skills` first: when a skill there
covers this, extend it instead.

    ---
    name: <name>
    description: <when to use it, in one line: this line alone decides whether it is read>
    ---

Then the steps, short and in order, as instructions: real commands, real paths,
what to check after each one, and the traps with how to notice them. Leave out
the story of how you got there, names of people, secrets, and what is only true
today (a branch, a ticket, a port someone picked). A long command sequence goes
into a script next to it, named in the steps.

Use `write` for a new file and `edit` for an existing one. The user is asked
before each write, so keep it to one or two files. When they say no, show the
text in your answer instead and do not try another way.

Then give the path, and what will make the skill apply.
