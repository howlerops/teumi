// Which pages `launch.mjs --go` puts up. Run: node --test site/launch.test.mjs
// GitHub, Cloudflare and the live site are stand-ins: "deployed" means copied into a folder, which
// then answers for the live site. Nothing leaves this machine.
import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { appendFileSync, chmodSync, cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { delimiter, dirname, join } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
const NEEDS = readFileSync(join(root, 'site/launch.mjs'), 'utf8').match(/const NEEDS = '([^']+)'/)[1], TAG = `v${NEEDS}`;
const DOC = 'site/src/docs/safety.md', SLASH = 'app/src/slash.rs', VIEW = 'crates/teumi-view/src/slash.rs';

function project(t) {
  const top = mkdtempSync(join(tmpdir(), 'teumi-launch-test-')), repo = join(top, 'repo'), live = join(top, 'live');
  t.after(() => rmSync(top, { recursive: true, force: true }));
  for (const f of ['site', 'LICENSE', SLASH, VIEW]) cpSync(join(root, f), join(repo, f), { recursive: true, filter: (p) => !/\/site\/(dist|dist-single|\.wrangler)$/.test(p) });
  writeFileSync(join(repo, '.gitignore'), 'dist/\n');
  mkdirSync(join(top, 'bin'));
  writeFileSync(join(top, 'bin/npx'), '#!/bin/sh\necho "$@" >> "$TOP/npx.log"\nrm -rf "$TOP/live"\ncp -R dist "$TOP/live"\n');
  chmodSync(join(top, 'bin/npx'), 0o755);
  writeFileSync(join(top, 'fetch.mjs'), `import { existsSync, readFileSync, statSync } from 'node:fs';
globalThis.fetch = async (url) => {
  const { host, pathname } = new URL(url), live = process.env.TOP + '/live';
  if (host === 'api.github.com') return new Response(JSON.stringify({ tag_name: process.env.LATEST }));
  if (process.env.DOWN) return new Response('', { status: 503 });
  let f = live + pathname; if (existsSync(f) && statSync(f).isDirectory()) f += '/index.html';
  return new Response(existsSync(f) ? readFileSync(f) : '', { status: existsSync(f) ? 200 : 404, headers: { 'content-security-policy': 'x' } });
};`);
  const git = (...a) => execFileSync('git', ['-c', 'user.name=t', '-c', 'user.email=t@example.com', '-c', 'commit.gpgsign=false', ...a], { cwd: repo, encoding: 'utf8' }).trim();
  const p = {
    git, live,
    commit(files, message) { for (const [f, text] of Object.entries(files)) appendFileSync(join(repo, f), text); git('add', '.'); git('commit', '-qm', message); return git('rev-parse', 'HEAD'); },
    launch(env = {}, ...args) {
      const r = spawnSync(process.execPath, ['--import', join(top, 'fetch.mjs'), 'site/launch.mjs', ...args], { cwd: repo, encoding: 'utf8', env: { ...process.env, GITHUB_ACTIONS: '', TOP: top, LATEST: TAG, PATH: join(top, 'bin') + delimiter + process.env.PATH, ...env } });
      return { ok: r.status === 0, out: r.stdout + r.stderr };
    },
    page: () => readFileSync(join(live, 'docs/safety/index.html'), 'utf8'),
    commitLive: () => JSON.parse(readFileSync(join(live, 'version.json'), 'utf8')).commit,
    deploys: () => existsSync(join(top, 'npx.log')) ? readFileSync(join(top, 'npx.log'), 'utf8').trim().split('\n').length : 0,
  };
  git('init', '-q', '-b', 'main');
  p.release = p.commit({}, 'Release');
  git('tag', TAG);
  return p;
}

test('a release, then a fix to the docs, then docs for something new', (t) => {
  const p = project(t);
  let r = p.launch({}, '--go');
  assert.ok(r.ok, r.out); assert.equal(p.commitLive(), p.release);

  const fix = p.commit({ [DOC]: '\nA fixed line.\n' }, 'Docs fix');
  r = p.launch({}, '--go');
  assert.ok(r.ok, r.out); assert.equal(p.commitLive(), fix); assert.match(p.page(), /A fixed line/);

  // The fix stays up, and the new thing does not show.
  p.commit({ [DOC]: '\nA new thing.\n', [VIEW]: '\n// new\n' }, 'New thing');
  r = p.launch({}, '--go');
  assert.ok(r.ok, r.out); assert.match(r.out, /nothing to do/); assert.equal(p.deploys(), 2);
  assert.match(p.page(), /A fixed line/); assert.doesNotMatch(p.page(), /A new thing/);

  // Another docs fix comes on top of the new thing, so it waits too.
  p.commit({ [DOC]: '\nAnother fix.\n' }, 'Docs fix 2');
  assert.match(p.launch({}, '--go').out, /nothing to do/);

  // The next release brings all of it.
  const next = p.commit({ LICENSE: '\n' }, 'Next release');
  p.git('tag', 'v999.0.0');
  r = p.launch({ LATEST: 'v999.0.0' }, '--go');
  assert.ok(r.ok, r.out); assert.equal(p.commitLive(), next); assert.match(p.page(), /A new thing/);
});

test('main moved on before the release was up: the release\'s own pages go up', (t) => {
  const p = project(t);
  p.git('checkout', '-qb', 'work');
  p.commit({ [DOC]: '\nA new thing.\n' }, 'Docs'); p.commit({ [VIEW]: '\n// new\n' }, 'Program');
  p.git('checkout', '-q', 'main'); p.git('merge', '-q', '--no-ff', '-m', 'Merge the new thing', 'work');
  const r = p.launch({}, '--go');
  assert.ok(r.ok, r.out); assert.match(r.out, /changed the site and the program/);
  assert.equal(p.commitLive(), p.release); assert.doesNotMatch(p.page(), /A new thing/);
  assert.equal(p.git('worktree', 'list').split('\n').length, 1);
});

test('docs written after the program change wait when NEEDS says so', (t) => {
  const p = project(t);
  const f = 'site/launch.mjs', path = join(p.git('rev-parse', '--show-toplevel'), f);
  writeFileSync(path, readFileSync(path, 'utf8').replace(`const NEEDS = '${NEEDS}'`, "const NEEDS = '999.0.0'"));
  p.commit({ [DOC]: '\nA new thing.\n' }, 'Docs for the next version');
  const r = p.launch({}, '--go');
  assert.ok(r.ok, r.out); assert.match(r.out, /the pages describe v999\.0\.0/); assert.equal(p.commitLive(), p.release);
});

test('it deploys nothing when it cannot tell', (t) => {
  const p = project(t);
  let r = p.launch({ LATEST: 'v999.0.0' }, '--go');
  assert.ok(!r.ok); assert.match(r.out, /doesn't have v999\.0\.0/);
  p.commit({ [DOC]: '\nA new thing.\n', [VIEW]: '\n// new\n' }, 'New thing');
  r = p.launch({ DOWN: '1' }, '--go');
  assert.ok(!r.ok); assert.match(r.out, /couldn't see which pages are live/);
  p.commit({ [DOC]: '\n[nowhere](@nowhere)\n' }, 'Broken link');
  assert.ok(!p.launch().ok);
  assert.equal(p.deploys(), 0);
});
