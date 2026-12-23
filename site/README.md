# Teumi's site

The front page and the docs. It is plain HTML, CSS and one script, built by a
short Node program with nothing to install, so any static host can serve it.

```sh
node site/serve.mjs --open     # on your own computer, rebuilds as you save
node site/build.mjs            # writes site/dist
node site/build.mjs --single   # also site/dist-single/index.html, all in one file
```

It needs Node 18 or newer (20 or newer on Linux, to rebuild as you save).

| File | What it is |
|---|---|
| `src/home.html` | the front page |
| `src/docs/*.md` | the docs, one file per page; the menu is `MENU` in `build.mjs` |
| `src/sprites.txt` | all the pixel art, one letter per pixel |
| `src/site.js` | the hunt on the front page, tabs, copy, search |
| `src/site.css`, `src/layout.html` | the look, and what every page shares |

In the docs, link to a page with `[text](@page)` or `[text](@page#part)`. A wrong
link stops the build. A line that starts with `> fox:` or `> hydra:` becomes a tip
or a warning.

The slash command page is read from `app/src/slash.rs` and
`crates/teumi-view/src/slash.rs`. When a command is added there, the build asks for
it to be put in one of the `GROUPS` in `build.mjs`.

Two typefaces are the only thing loaded from elsewhere (Google Fonts). Nothing here
is hosted yet, and no workflow builds it.
