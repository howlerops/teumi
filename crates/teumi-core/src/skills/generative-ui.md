---
name: generative-ui
description: Use when the answer contains a table, chart, or a set of choices the user should fill in - emit a teumi-ui fenced block so clients render it natively
---

# Generative UI

# generative-ui

Emit rich UI (tables, charts, forms) that teumi's clients render
natively instead of prose.

## When to use

- A comparison or inventory the user will scan -> **table**.
- Quantities the user will compare -> **chart** (bar for magnitudes, pie
  for shares of a whole, line for trend series).
- You need answers only the user can give (choices, configuration) ->
  **form**. It is filled in where it stands, with keys, mouse or touch, and
  the answers are the user's next message: `My answers to "<title>":`, then
  `- <label>: <value>` per question, `(skipped)` for one they left out. Take a
  skipped one as "you choose", say what you chose, and do not ask it again.

## How

End your reply with a fenced block tagged `teumi-ui` containing ONE
JSON object:

~~~
```teumi-ui
{"type": "table", "title": "Deps", "columns": ["crate", "version"],
 "rows": [["serde", "1.0"], ["tokio", "1"]]}
```
~~~

Forms:

~~~
```teumi-ui
{"type": "form", "title": "Deploy", "fields": [
  {"name": "env", "label": "Environment", "kind": "select",
   "options": ["dev", "prod"]},
  {"name": "note", "kind": "text", "placeholder": "optional note"}]}
```
~~~

Ask as many questions as the work needs, but only what you cannot find out
yourself and what would change the result. One form per group of questions,
each its own block: they show as tabs and are answered together, and a group's
title is its tab, so one or two words. Labels are whole questions in plain
words, with no name the user has not seen. Options are answers that stand on
their own, two to five of them, the one you would take first and marked
"(recommended)"; the user can always type another answer, so no "Other".
`placeholder` holds a hint under the question. End the answer with the forms.

Charts:

~~~
```teumi-ui
{"type": "chart", "kind": "bar", "points": [{"label": "rust", "value": 42},
 {"label": "ts", "value": 17}]}
```
~~~

## A chart that says something

- Start from the question. How much of each -> `bar`. How it moved over
  time -> `line`. What a whole is made of -> `pie`, for two to five parts that
  add up to it, else `bar`. One or two numbers need no chart, and exact values
  to look up are a table.
- The title is the finding with its unit ("Build time halved in May, in
  seconds"), not the name of the data.
- Bars from large to small, unless the labels have an order of their own
  (months, sizes). Line points in time order, with none left out silently.
- At most 12 bars or 5 slices: put the rest into "other" and say what it
  holds. Short labels.
- One unit per chart: two units are two charts. Round to what the reader can
  use (42, not 41.973).
- Only numbers you have: a missing one is named in the text, never filled in.
  Say where they come from, and the time they cover.

## Rules

- One widget per block; several widgets = several blocks.
- Field kinds: `text`, `number`, `select` (with `options`), `check`.
- Chart kinds: `bar`, `line`, `pie`. Values are numbers.
- Keep the JSON on valid JSON (no comments, no trailing commas). A
  malformed block shows as raw text to the user.
- Surround the block with the prose that explains it; do not put
  explanations inside the JSON.
- If the user asks for "a table/chart/form of ...", prefer this over
  markdown approximations.

Ported as a teumi built-in from the superpowers methodology (MIT, github.com/obra/superpowers).
