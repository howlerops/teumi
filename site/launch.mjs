#!/usr/bin/env node
// Gets the site ready for the web, and puts it there only when told to.
//   node site/launch.mjs         build and check, change nothing outside this folder
//   node site/launch.mjs --go    the same, then deploy and check the live site
// .github/workflows/site.yml runs --go after every release and when site/ changes on main. By hand it
// uses your own Cloudflare sign-in.
// --go never shows what people can't install yet: while these pages describe more than the latest
// release (due.mjs, NEEDS, "Next version" labels), it puts up the pages of that release instead, or
// nothing when they are live already. --with-labels allows the labels.
import { execFileSync } from 'node:child_process';
import { existsSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, posix } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { git, has, waits } from './due.mjs';

const root = join(dirname(fileURLToPath(import.meta.url)), '..'), args = process.argv.slice(2), go = args.includes('--go');
const odd = args.filter((a) => !['--go', '--with-labels'].includes(a));
if (odd.length) { console.error(`launch: I don't know ${odd.join(' ')}`); process.exit(2); }
// The release the pages describe. Raise it when a change to the docs alone describes something that isn't out.
const NEEDS = '0.1.15';
// The one version that gets to see the Cloudflare token.
const WRANGLER = 'wrangler@4.177.0';

// GitHub shows these on the run's page.
const tell = (kind, text) => console.log(process.env.GITHUB_ACTIONS ? `::${kind === 'stop' ? 'error' : 'notice'}::${text}` : `${kind}: ${text}`);
const quit = (...why) => { for (const w of why) tell('stop', w); console.log('Not ready.'); process.exit(1); };

// Builds and checks the site of a checkout.
async function prepare(top) {
  const here = join(top, 'site'), dist = join(here, 'dist'), stop = [];
  const { build, SITE } = await import(pathToFileURL(join(here, 'build.mjs')));
  build();
  const files = readdirSync(dist, { recursive: true }).map((f) => f.split('\\').join('/')).filter((f) => statSync(join(dist, f)).isFile());
  const html = Object.fromEntries(files.filter((f) => f.endsWith('.html')).map((f) => [f, readFileSync(join(dist, f), 'utf8')]));

  // Every link and file inside the site has to lead somewhere.
  let links = 0;
  for (const [file, text] of Object.entries(html)) for (const [, url] of text.matchAll(/(?:href|src|data-film)="([^"]+)"/g)) {
    if (/^(https?:|data:|mailto:)/.test(url)) continue;
    const [path, part] = url.split('#'); links++;
    let to = path ? (path.startsWith('/') ? path.slice(1) : posix.join(posix.dirname(file), path)) : file;
    if (to === '.' || to === './') to = ''; if (to === '' || to.endsWith('/')) to += 'index.html';
    if (!files.includes(to)) stop.push(`${file} links to ${url}, which isn't there`);
    else if (part && html[to] && !html[to].includes(`id="${part}"`)) stop.push(`${file} links to ${url}, but that part is missing`);
  }
  const abroad = new Set(Object.values(html).flatMap((t) => [...t.matchAll(/<(?:script|img|link rel="(?:stylesheet|preload|icon)")[^>]*(?:src|href)="(https?:[^"]+)"/g)].map((m) => m[1])));
  for (const u of abroad) stop.push(`a page loads ${u} from somewhere else`);

  const host = new URL(SITE).host, routes = [...readFileSync(join(here, 'wrangler.jsonc'), 'utf8').matchAll(/"pattern": "([^"]+)"/g)].map((m) => m[1]);
  if (routes.join() !== host) stop.push(`wrangler.jsonc says ${routes.join() || 'nothing'}, build.mjs says ${host}`);
  if (!['LICENSE', 'LICENSE.md', 'LICENSE-MIT'].some((f) => existsSync(join(top, f)))) tell('note', 'the project has no licence file, though Cargo.toml says MIT');
  const size = files.reduce((n, f) => n + statSync(join(dist, f)).size, 0);
  console.log(`${Object.keys(html).length} pages, ${links} links, ${(size / 1e6).toFixed(1)} MB, for ${SITE}`);
  if (stop.length) quit(...stop);
  return { top, here, dist, SITE, labels: Object.values(html).join('').split('class="next-tag"').length - 1 };
}
const LABELS = (n) => `${n} "Next version" labels are up. Take them off once that release is out: SHOTS_ARE_NEXT in build.mjs, "+" in src/more.txt, and home.html`;
const labelsWait = (s) => s.labels && !args.includes('--with-labels') ? [LABELS(s.labels)] : [];

// The latest release's tag, when this checkout knows it.
async function latest() {
  const token = process.env.GH_TOKEN;
  const r = await fetch('https://api.github.com/repos/howlerops/teumi/releases/latest', { headers: { 'user-agent': 'teumi-site', ...(token && { authorization: `Bearer ${token}` }) } });
  if (!r.ok) throw new Error(`GitHub answered ${r.status}`);
  const tag = (await r.json()).tag_name;
  try { git(root, 'rev-parse', '--verify', '--quiet', `refs/tags/${tag}^{commit}`); } catch { throw new Error(`this checkout doesn't have ${tag}: git fetch --tags --unshallow`); }
  if (!has(root, `refs/tags/${tag}`)) throw new Error(`this checkout is older than ${tag}`);
  return tag;
}
let tag, why = [];
try { tag = await latest(); why = waits(root, tag, NEEDS); } catch (e) {
  if (go) quit(`couldn't compare the pages with the latest release: ${e.message}`);
  tell('note', `couldn't compare the pages with the latest release: ${e.message}`);
}
const dirty = git(root, 'status', '--porcelain', '--', 'site');

if (!go) {
  const site = await prepare(root);
  if (dirty) tell('note', 'site/ has changes that are not committed');
  for (const w of [...why, ...labelsWait(site)]) tell('note', `waits for the next release: ${w}`);
  console.log('Ready. Nothing is public yet. --go puts it on the web.');
  process.exit(0);
}
if (dirty) quit('site/ has changes that are not committed');

// These pages, or those of the latest release.
let site = why.length ? null : await prepare(root), copy;
if (site) why = labelsWait(site);
const read = async (url) => { const r = await fetch(url, { cache: 'no-store' }); return [r.status, await r.text(), r.headers]; };
if (why.length) {
  for (const w of why) tell('note', `these pages wait for the next release: ${w}`);
  const { SITE } = await import('./build.mjs');
  let live;
  try {
    const [status, text] = await read(`${SITE}/version.json?${Date.now()}`);
    if (status !== 200 && status !== 404) throw new Error(`it answered ${status}`);
    live = status === 200 ? JSON.parse(text).commit : '';
  } catch (e) { quit(`couldn't see which pages are live: ${e.message}`); }
  // A fix to the docs may be live already that the release's own pages don't have.
  if (/^[0-9a-f]{40}$/.test(live) && has(root, `refs/tags/${tag}`, live)) { tell('note', `the pages of ${tag} are live, nothing to do`); process.exit(0); }
  copy = mkdtempSync(join(tmpdir(), 'teumi-site-'));
  process.on('exit', () => { try { git(root, 'worktree', 'remove', '--force', copy); } catch { rmSync(copy, { recursive: true, force: true }); } });
  git(root, 'worktree', 'add', '--detach', copy, `refs/tags/${tag}`);
  site = await prepare(copy);
  if (site.labels) tell('note', LABELS(site.labels));
}

const { SITE, here, dist } = site, commit = git(site.top, 'rev-parse', 'HEAD');
writeFileSync(join(dist, 'version.json'), JSON.stringify({ release: tag, commit }) + '\n');
execFileSync('npx', ['--yes', WRANGLER, 'deploy'], { cwd: here, stdio: 'inherit' });
// A new address needs a moment for its certificate.
for (let n = 1; ; n++) {
  try {
    const [v, version] = await read(`${SITE}/version.json?${Date.now()}`), [a, home, head] = await read(`${SITE}/`), [b] = await read(`${SITE}/docs/safety/`), [c] = await read(`${SITE}/no-such-page`);
    if (v === 200 && JSON.parse(version).commit === commit && a === 200 && home.includes('data-kind="home"') && b === 200 && c === 404 && head.get('content-security-policy')) { tell('note', `live and checked: ${SITE}, ${copy ? `the pages of ${tag}` : `${tag} and later fixes to the docs`} (${commit.slice(0, 7)})`); break; }
    throw new Error(`front page ${a}, docs ${b}, missing page ${c}, version ${v === 200 ? version.trim() : v}`);
  } catch (e) {
    if (n === 20) { tell('stop', `deployed, but ${SITE} doesn't look right yet: ${e.message}`); process.exit(1); }
    await new Promise((r) => setTimeout(r, 15000));
  }
}
