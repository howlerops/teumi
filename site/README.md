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

The site isn't hosted yet, and no workflow builds or deploys it. It is set up for
`teumi.howlerops.com` on Cloudflare, as plain files with no code behind them.

```sh
node site/launch.mjs         # build and check, nothing goes public
npx wrangler login           # once, with the account that has howlerops.com
node site/launch.mjs --go    # deploy, then check the live site
```

- Every later change goes out the same way. `npx wrangler rollback`, run in `site/`,
  brings back the version before.
- For another address, change `SITE` in `build.mjs` and the route in `wrangler.jsonc`.
- It stops while the pages carry "Next version" labels, or before the release they
  describe is out (`NEEDS` in `launch.mjs`).
- `src/card.png` is the picture people see when they share a link.
