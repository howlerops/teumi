---
name: web-page
description: Make a page to look at or share (a report, a dashboard, a demo) as one HTML file, to open or publish with /share
disable-model-invocation: true
---

# Web page

The page to make: $ARGUMENTS

Make one HTML file, `pages/<name>.html` unless the user names a place. They open
it from there, or publish it with `/share pages/<name>.html`. For a table or a
chart inside your answer use generative-ui instead; for plain writing a `.md`
file will do, which `/share` renders too.

## What a shared page can do

It is sealed off: everything has to be in the file, up to 1 MB.

- Scripts, styles and SVG inline. No CDN, no web fonts, no request to anywhere:
  they are blocked.
- Pictures as `data:` addresses, small ones only.
- No cookies and no `localStorage`; what the reader changes is gone on reload.
- Links out open in a new tab (`target="_blank"`).

## Make it good

- The first screen carries the answer: the finding or the numbers that matter,
  then what backs them up. No cover, no filler.
- A `<title>`, `lang`, a viewport tag, real headings, text that stays readable
  on a phone. Wide tables scroll inside their own box.
- Light and dark both: `color-scheme: light dark` and `light-dark()` colors.
- One accent color, system fonts, one spacing step used throughout. Leave out
  gradients, shadows and emoji that say nothing.
- Charts as inline SVG drawn from data in the page, by the rules of the
  generative-ui skill: the title states the finding, axes name their unit, the
  exact value shows on hover and in a table below.
- Only data you have. Leave out secrets, tokens, private addresses and names the
  page does not need: whoever has the link can read it.

Then check it: open it with the browser tools when you have them, at a phone's
width too, and fix what you see. End with the path and the `/share` line.
Changing it later means editing the same file; sharing it again in this session
keeps its address, and pages expire a week after the last share.
