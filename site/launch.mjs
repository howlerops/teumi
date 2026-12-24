#!/usr/bin/env node
// Gets the site ready for the web, and puts it there only when told to.
//   node site/launch.mjs         build and check, change nothing outside this folder
//   node site/launch.mjs --go    the same, then deploy with your own Cloudflare sign-in and check the live site
// It won't go live before the release that the pages describe is out, or while "Next version" labels
// are up, because the page would promise what people can't install yet. --with-labels allows the labels.
import { execFileSync } from 'node:child_process';
import { existsSync, readFileSync, readdirSync, statSync } from 'node:fs';
import { dirname, join, posix } from 'node:path';
import { fileURLToPath } from 'node:url';
import { build, SITE } from './build.mjs';

const here = dirname(fileURLToPath(import.meta.url)), dist = join(here, 'dist'), args = process.argv.slice(2);
const odd = args.filter((a) => !['--go', '--with-labels'].includes(a));
if (odd.length) { console.error(`launch: I don't know ${odd.join(' ')}`); process.exit(2); }
const stop = [], warn = [];
// The release the pages describe. Raise it when the docs move on to a newer one.
const NEEDS = '0.1.15';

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
const labels = Object.values(html).join('').split('class="next-tag"').length - 1;
if (labels) (args.includes('--with-labels') ? warn : stop).push(`${labels} "Next version" labels are still up. Take them off once that release is out: SHOTS_ARE_NEXT in build.mjs, "+" in src/more.txt, and home.html`);
if (!['LICENSE', 'LICENSE.md', 'LICENSE-MIT'].some((f) => existsSync(join(here, '..', f)))) warn.push('the project has no licence file, though Cargo.toml says MIT');
const dirty = () => { try { return execFileSync('git', ['status', '--porcelain', '--', here], { cwd: here, encoding: 'utf8' }).trim(); } catch { return ''; } };
if (dirty()) (args.includes('--go') ? stop : warn).push('site/ has changes that are not committed');

try {
  const r = await fetch('https://api.github.com/repos/howlerops/teumi/releases/latest', { headers: { 'user-agent': 'teumi-site' } });
  if (!r.ok) throw new Error(`GitHub answered ${r.status}`);
  const out = (await r.json()).tag_name.replace(/^v/, '');
  if (out.localeCompare(NEEDS, 'en', { numeric: true }) < 0) (args.includes('--go') ? stop : warn).push(`the pages describe v${NEEDS}, and the newest release is v${out}`);
} catch (e) { (args.includes('--go') ? stop : warn).push(`couldn't check that v${NEEDS} is out: ${e.message}`); }

const size = files.reduce((n, f) => n + statSync(join(dist, f)).size, 0);
console.log(`${Object.keys(html).length} pages, ${links} links, ${(size / 1e6).toFixed(1)} MB, for ${SITE}`);
for (const w of warn) console.log(`note: ${w}`);
for (const s of stop) console.log(`stop: ${s}`);
if (stop.length) { console.log('Not ready.'); process.exit(1); }
if (!args.includes('--go')) { console.log('Ready. Nothing is public yet. --go puts it on the web.'); process.exit(0); }

const wrangler = (...a) => execFileSync('npx', ['--yes', 'wrangler@4', ...a], { cwd: here, stdio: 'inherit' });
wrangler('deploy');
// A new address needs a moment for its certificate.
const look = async (path) => { const r = await fetch(SITE + path, { redirect: 'follow' }); return [r.status, await r.text(), r.headers]; };
for (let n = 1; ; n++) {
  try {
    const [a, home, head] = await look('/'), [b] = await look('/docs/safety/'), [c] = await look('/no-such-page');
    if (a === 200 && home.includes('data-kind="home"') && b === 200 && c === 404 && head.get('content-security-policy')) { console.log(`Live and checked: ${SITE}`); break; }
    throw new Error(`front page ${a}, docs ${b}, missing page ${c}`);
  } catch (e) {
    if (n === 20) { console.error(`Deployed, but ${SITE} doesn't look right yet: ${e.message}`); process.exit(1); }
    await new Promise((r) => setTimeout(r, 15000));
  }
}
