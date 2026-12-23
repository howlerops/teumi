---
name: simplify
description: Make the changed code smaller and clearer without changing what it does, then check it still works
disable-model-invocation: true
---

# Simplify

Make a change easier to read and own. What it does stays the same.

## What to look at

Without arguments: the uncommitted changes (`git diff HEAD` and new files), or,
when there are none, what this branch adds to the one it started from. With a
path, a commit or a branch: that. Leave code the change did not touch alone,
unless the change duplicates it.

## Look for, in this order

1. **Already there.** A helper, type or pattern in this repo, its standard
   library or a dependency it has does this. Search before you decide; use it
   and delete the copy.
2. **Not needed.** Dead code, options nobody sets, layers with one caller,
   checks for what cannot happen, state that can be computed.
3. **Harder than it is.** Deep nesting, flags that steer a function, the same
   lines twice, a clever line where a plain one works.
4. **Wasted work.** The same thing read or computed twice, a scan inside a
   loop, a copy that a borrow would save. Only where it is plain to see.
5. **Comments and names.** A comment that repeats the code goes. A name that
   needs a comment gets better.

## How

- Run the tests that cover the code first, so you know they pass now. When
  nothing covers it, say so and stay with changes you can see are safe.
- One kind of change at a time, the repo's own style, no new dependency.
- Do not change behavior, public interfaces, stored formats or messages. When
  something looks like a bug, report it instead of fixing it here.
- Fewer lines is a result, not the goal: stop where the next step would make
  it shorter but not clearer.
- Run the same tests again, and the formatter and linter the repo uses.

## Report

What got simpler, in a few lines, with the line count before and after. Then
what you left alone on purpose, and any bug you noticed. If the code is fine
as it is, say that and change nothing.
