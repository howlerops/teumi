# Teumi's site

The front page and the docs. It is plain HTML, CSS and one script, built by a
short Node program with nothing to install, so any static host can serve it.

```sh
node site/serve.mjs --open     # on your own computer, rebuilds as you save
node site/build.mjs            # writes site/dist
node site/build.mjs --single   # also site/dist-single/index.html, all in one file
node site/launch.mjs           # is it ready for the web?
```

It needs Node 18 or newer (20 or newer on Linux, to rebuild as you save).

| File | What it is |
|---|---|
| `src/home.html` | the front page |
| `src/more.txt` | the front page's list of everything else Teumi can do; `+` marks the next version |
| `src/docs/*.md` | the docs, one file per page; the menu is `MENU` in `build.mjs` |
| `src/sprites.txt` | all the pixel art, one letter per pixel |
| `src/base.js` | what the other scripts share: sprites, day and night, tabs, copy |
| `src/toys.js` | sound, the fox that follows the pointer, the seven eggs |
| `src/hunt.js`, `src/run.js` | the scene and the small game on the front page |
| `src/pages.js` | the fox above the docs, the typed-out jobs, search |
| `src/shots/` | pictures of the app, dark and light, and one recording; see `SHOTS` in `build.mjs` |
| `src/site.css`, `src/layout.html` | the look, and what every page shares |

In the docs, link to a page with `[text](@page)` or `[text](@page#part)`. A wrong
link stops the build. A line that starts with `> fox:` or `> hydra:` becomes a tip
or a warning.

The slash command page is read from `app/src/slash.rs` and
`crates/teumi-view/src/slash.rs`. When a command is added there, the build asks for
it to be put in one of the `GROUPS` in `build.mjs`.

Everything that moves stops when the system asks for less motion, or with the
"Hold still" switch. Sound is off until someone turns it on. Eggs are placed by `EGGS`
in `build.mjs`.

The typefaces are in `src/fonts`, with their licences. The pages load nothing from
anywhere else. (The one-file copy asks Google Fonts instead.)

## Putting it on the web

It updates itself. After every release, and when a change to `site/` reaches main,
`.github/workflows/site.yml` runs `node site/launch.mjs --go`, which builds, checks,
deploys and looks at the live site. The site is plain files on Cloudflare, with no code
behind them.

It never shows what no release has yet. A fix to the docs goes live on merge; docs that
came with a change to the program wait for the release. **When you write docs for
something unreleased in a pull request of their own, raise `NEEDS` in `launch.mjs` to the
next version.** The rules and the Cloudflare token are in
[docs/RELEASING.md](../docs/RELEASING.md), "The site".

```sh
node site/launch.mjs                  # build and check, and say what would wait
node --test site/launch.test.mjs      # which pages go live, with stand-ins for GitHub and Cloudflare
```

- By hand, from a clean checkout of main with its tags: `npx wrangler login` once, then
  `node site/launch.mjs --go`.
- For another address, change `SITE` in `build.mjs` and the route in `wrangler.jsonc`.
- `src/card.png` is the picture people see when they share a link.
