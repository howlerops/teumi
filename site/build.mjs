#!/usr/bin/env node
// Builds the site into site/dist. Needs Node 18 or newer and nothing else.
//   node site/build.mjs            the site, one folder per page
//   node site/build.mjs --single   also dist-single/index.html: every page in one file, for a private review copy
import { readFileSync, writeFileSync, mkdirSync, rmSync, readdirSync, existsSync } from 'node:fs';
import { dirname, join, relative } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { deflateSync } from 'node:zlib';
import { createHash } from 'node:crypto';
import { markdown, esc } from './markdown.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const src = (...p) => join(here, 'src', ...p);
const read = (p) => readFileSync(p, 'utf8');
const REPO = 'https://github.com/howlerops/teumi';
// Where the site will live. wrangler.jsonc names the same host, and launch.mjs checks that they agree.
export const SITE = 'https://teumi.howlerops.com';

// The side menu, in reading order. Each name is a file in src/docs.
export const MENU = [
  ['Start here', ['index', 'install', 'first-hunt', 'models']],
  ['Working with Teumi', ['everyday', 'safety', 'rewind', 'checks', 'long-hunts', 'packs']],
  ['Away from your desk', ['remote', 'cloud']],
  ['Make it yours', ['rules', 'tools', 'config']],
  ['Look it up', ['commands', 'cli', 'keys', 'trouble']],
];

// Pictures of the app in src/shots: <name>-dark.png and <name>-light.png, and a recording as <name>.webp.
// The front page shows them all; a docs page shows one with a line that says {{shot:name}}.
const SHOTS = [
  ['chat', 'One job, start to end', 'The steps fold into one line. Open them when you want to see each one.'],
  ['charts', 'An answer with charts', 'Bars, lines, tables and links, drawn in the terminal.'],
  ['question', 'When it asks first', 'In ask mode, Teumi waits for your yes before it acts.'],
  ['rewind', 'Going back', 'Pick a message, and take back the talk, the files or both.'],
  ['panel', 'With the side panel', 'In a wide window, what was done and what changed stay in view.'],
  ['narrow', 'In a narrow window', 'The same job beside your editor, or on a phone.'],
];
// Set this to true when the pictures show something that no release has yet.
const SHOTS_ARE_NEXT = false;
const NEXT = '<i class="next-tag">Next version</i>';
// Seven eggs: the docs page, and which of its headings hides one.
const EGGS = { 'first-hunt': 2, safety: 3, rewind: 4, 'long-hunts': 3, packs: 2, tools: 5, trouble: 2 };
const TOYS = '<div class="toys" role="group" aria-label="Fun"><button type="button" data-toy="out" aria-pressed="false">Let Teumi out</button><button type="button" data-toy="sound" aria-pressed="false">Sound</button><button type="button" data-toy="still" aria-pressed="false">Hold still</button></div>';

// ---- pixel art -------------------------------------------------------------
export function sprites() {
  const pal = {}, art = {}; let cur;
  for (const line of read(src('sprites.txt')).split('\n')) {
    if (line.startsWith('pal ')) { const [, k, v] = line.split(/\s+/); pal[k] = v; }
    else if (line.startsWith('sprite ')) art[cur = line.slice(7).trim()] = [];
    else if (line.startsWith('"')) art[cur].push(line.slice(1, -1));
  }
  return { pal, art };
}
const crcTable = Array.from({ length: 256 }, (_, n) => { for (let k = 0; k < 8; k++) n = n & 1 ? 0xedb88320 ^ (n >>> 1) : n >>> 1; return n >>> 0; });
const crc = (b) => { let c = ~0; for (const x of b) c = crcTable[(c ^ x) & 255] ^ (c >>> 8); return ~c >>> 0; };
export function png({ pal }, rows, scale = 1) {
  const w = Math.max(...rows.map((r) => r.length)), h = rows.length, W = w * scale, H = h * scale;
  const raw = Buffer.alloc(H * (W * 4 + 1));
  for (let y = 0; y < H; y++) for (let x = 0; x < W; x++) {
    const c = pal[rows[(y / scale) | 0][(x / scale) | 0]]; if (!c) continue;
    const o = y * (W * 4 + 1) + 1 + x * 4;
    raw.writeUInt32BE(((parseInt(c.slice(1), 16) << 8) | 255) >>> 0, o);
  }
  const chunk = (t, d) => { const b = Buffer.concat([Buffer.from(t), d]), o = Buffer.alloc(b.length + 8); o.writeUInt32BE(d.length); b.copy(o, 4); o.writeUInt32BE(crc(b), b.length + 4); return o; };
  const head = Buffer.alloc(13); head.writeUInt32BE(W); head.writeUInt32BE(H, 4); head[8] = 8; head[9] = 6;
  return Buffer.concat([Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]), chunk('IHDR', head), chunk('IDAT', deflateSync(raw, { level: 9 })), chunk('IEND', Buffer.alloc(0))]);
}

// The typefaces, kept in src/fonts with their licences: family, file, weights, style.
const FACES = [['Figtree', 'figtree', '300 900', 'normal'], ['Figtree', 'figtree-italic', '300 900', 'italic'], ['JetBrains Mono', 'jetbrains-mono', '100 800', 'normal'], ['Jersey 20', 'jersey-20', '400', 'normal']];
// The one-file review copy can't bring its own, so it asks Google Fonts.
const GOOGLE = '<link rel="preconnect" href="https://fonts.gstatic.com" crossorigin><link rel="stylesheet" href="https://fonts.googleapis.com/css2?family=Figtree:ital,wght@0,400..800;1,400..800&family=JetBrains+Mono:wght@400;600&family=Jersey+20&display=swap">\n';

// ---- pages -----------------------------------------------------------------
// The slash command page is read from the program's own tables, so it cannot fall behind.
// The groups are ours: a command that is missing here stops the build.
const GROUPS = {
  'While you work': 'model mode effort plan build pause retry btw subtask voice agent helpers style panel',
  'Going back and finding things': 'rewind fork move sessions new rename pin recap export copy',
  'Checking and shipping': 'review diff simplify commit ship',
  'Long jobs and many agents': 'loop schedule goal guided-goal tasks team workflow new-workflow research worktree',
  'Keeping the conversation light': 'context compact handoff autocompact trim max-tokens clear',
  'Teaching it': 'init learn rules skills sync memory todo',
  'Safety': 'allow deny secret sandbox',
  'Other devices and the web': 'remote-control share cloud browser computer mcp',
  'Cost and health': 'usage report debug release-notes feedback',
  'The app itself': 'auth settings reload restart autoretry theme statusline alerts reasoning help exit',
};
let commands;
function slashTable() {
  const rust = (f, from, to) => { const t = read(join(here, '..', f)), a = t.indexOf(from); if (a < 0) throw new Error(`commands page: ${f} has changed`); return t.slice(a, to ? t.indexOf(to, a) : undefined); };
  const text = '(?:Cow::Borrowed\\(\\s*)?"((?:[^"\\\\]|\\\\.)*)"', found = {};
  const take = (body) => { for (const [, name, usage, about, al] of body.matchAll(new RegExp(`name: ${text}\\)?,\\s*usage: ${text}\\s*,?\\s*\\)?,\\s*about: ${text}\\s*,?\\s*\\)?,(?:\\s*aliases: &\\[([^\\]]*)\\])?`, 'g'))) found[name] ??= { usage, about, also: [...(al ?? '').matchAll(/"([^"]+)"/g)].map((m) => m[1]) }; };
  take(rust('app/src/slash.rs', 'pub const LOCAL', 'fn spec_entry').replace(/entries\.push\(spec_entry[^;]*;/, ''));
  take(rust('crates/teumi-view/src/slash.rs', 'pub const SLASH_COMMANDS', '\n];'));
  take(rust('crates/teumi-view/src/slash.rs', 'pub const APP_COMMANDS', '\n];'));
  Object.assign(found, {
    commit: { usage: '/commit [what]', about: 'commit what the agent changed, one commit per change, in the project\'s style', also: [] },
    ship: { usage: '/ship [draft | merge when green]', about: 'commit, push, open the pull request, follow its checks and fix what this change broke', also: [] },
    simplify: { usage: '/simplify [what]', about: 'make the changed code smaller and clearer without changing what it does', also: [] },
  });
  // The table still says "default ask"; the default is yolo since v0.1.9.
  found.mode.about = found.mode.about.replace(' (default ask)', ', yolo unless you change it');
  const placed = Object.values(GROUPS).flatMap((g) => g.split(' ')), odd = Object.keys(found).filter((n) => !placed.includes(n)).concat(placed.filter((n) => !found[n]));
  if (odd.length) throw new Error(`commands page: put these in a group, or take them out: ${odd.join(', ')}`);
  commands = new Set(Object.keys(found));
  const cell = (t) => t.replace(/\\"/g, '"').replace(/\|/g, '\\|');
  return Object.entries(GROUPS).map(([g, names]) => `## ${g}\n\n| Command | What it does |\n|---|---|\n` + names.split(' ').map((n) => {
    const c = found[n], u = cell(c.usage), about = cell(c.about), t = u.includes('`') ? '``' : '`';
    return `| ${t}${u}${t} | ${about[0].toUpperCase() + about.slice(1)}${c.also.length ? `. Also ${c.also.map((x) => '`/' + x + '`').join(', ')}` : ''} |`;
  }).join('\n')).join('\n\n');
}

// The front page's long list, from src/more.txt.
function moreList() {
  const groups = [];
  for (const line of read(src('more.txt')).split('\n')) {
    if (!line || line.startsWith('#')) continue;
    if (line.startsWith('== ')) { const [title, art, page] = line.slice(3).split(' | '); groups.push({ title, art, page, items: [] }); continue; }
    const next = line[0] === '+', [name, about] = line.slice(next ? 1 : 0).split(' | '), slash = name.match(/^\/([a-z-]+)/)?.[1];
    if (slash && commands.has(slash) === next) throw new Error(`more.txt: ${name} is ${next ? 'in the program now, so take its "+" off' : 'not a command'}`);
    const typed = /^(\/|--|@|Enter|Alt|Ctrl|F\d)/.test(name);
    groups.at(-1).items.push(`<li>${typed ? `<code>${esc(name)}</code>` : `<b>${esc(name)}</b>`} ${esc(about)}${next ? ' ' + NEXT : ''}</li>`);
  }
  return groups.map((g) => `<section><h3>{{art:${g.art}:1}}<a href="@${g.page}">${esc(g.title)}</a></h3><ul>${g.items.join('')}</ul></section>`).join('\n');
}

function loadDocs() {
  const docs = {};
  for (const [group, names] of MENU) for (const name of names) {
    const [, front, body] = read(src('docs', name + '.md')).match(/^---\n([\s\S]*?)\n---\n([\s\S]*)$/);
    const meta = Object.fromEntries(front.split('\n').map((l) => [l.slice(0, l.indexOf(':')), l.slice(l.indexOf(':') + 1).trim()]));
    docs[name] = { name, group, ...meta, body: body.replace('{{slash-commands}}', () => slashTable()) };
  }
  const known = readdirSync(src('docs')).filter((f) => f.endsWith('.md')).map((f) => f.slice(0, -3));
  for (const f of known) if (!docs[f]) throw new Error(`docs/${f}.md is not in the menu`);
  return docs;
}

export function build({ single = false } = {}) {
  const sheet = sprites(), docs = loadDocs(), order = MENU.flatMap(([, n]) => n);
  const css = read(src('site.css')), js = ['base', 'toys', 'hunt', 'run', 'pages'].map((f) => read(src(f + '.js'))).join('\n'), layout = read(src('layout.html'));
  const data = `const SPRITES=${JSON.stringify(sheet)};`;
  const img = (name) => `data:image/png;base64,${png(sheet, sheet.art[name]).toString('base64')}`;
  // {{art:name:scale}} puts a sprite in the page, sized in whole pixels.
  const art = (html) => html.replace(/\{\{art:([a-z0-9]+):(\d+)\}\}/g, (_, n, s) => {
    const r = sheet.art[n]; if (!r) throw new Error('no sprite ' + n);
    return `<img class="px" src="${img(n)}" width="${r[0].length * s}" height="${r.length * s}" alt="">`;
  });

  const shots = {};
  const picture = (name, inline, from) => {
    const [, label, about] = SHOTS.find(([n]) => n === name) ?? []; if (!label) throw new Error(`no picture "${name}"`);
    const put = (file, type) => { const b = shots['shots/' + file] = readFileSync(src('shots', file)); return [inline ? `data:image/${type};base64,${b.toString('base64')}` : `${from}shots/${file}`, b]; };
    const imgs = ['dark', 'light'].map((t) => { const [url, b] = put(`${name}-${t}.png`, 'png'); return `<img src="${url}" width="${b.readUInt32BE(16)}" height="${b.readUInt32BE(20)}" loading="lazy" alt="${esc(label)}, in the ${t} theme" class="at-${t}">`; }).join('');
    const film = from === './' && existsSync(src('shots', name + '.webp')) ? `<button type="button" class="go play" data-film="${put(name + '.webp', 'webp')[0]}" hidden>Watch it</button>` : '';
    return `<div class="frame shot-${name}" tabindex="0" role="group" aria-label="${esc(label)}">${imgs}</div><figcaption>${film}<span>${about}${film ? ' The recording is slowed down so you can read along.' : ''}</span></figcaption>`;
  };
  const gallery = (inline) => {
    const tabs = SHOTS.map(([n, label], i) => `<button type="button" role="tab" id="tab-shot-${n}" aria-controls="shot-${n}" aria-selected="${!i}"${i ? ' tabindex="-1"' : ''}>${label}</button>`).join('');
    const views = SHOTS.map(([n], i) => `<figure role="tabpanel" id="shot-${n}" aria-labelledby="tab-shot-${n}"${i ? ' hidden' : ''}>${picture(n, inline, './')}</figure>`).join('');
    return `<section class="look band" id="look"><div class="intro"><h2>What you'll be looking at</h2><p>The real app on a made-up project, with answers we scripted.${SHOTS_ARE_NEXT ? ` This look is new. ${NEXT}` : ''}</p><div role="tablist" aria-label="Pictures of Teumi" class="views">${tabs}</div></div><div>${views}</div></section>`;
  };
  const egg = (html, name) => { let n = 0; return html.replace(/<h2 id=/g, (m) => ++n === EGGS[name] ? `<button type="button" class="egg" data-egg="${name}" aria-label="A hydra egg" hidden></button>${m}` : m); };

  const anchors = {}, pages = [];
  pages.push({ path: '', id: 'home', title: 'Teumi, a coding agent with teeth', about: 'Teumi is a coding agent for your terminal. It reads your code, changes it, runs your tests and checks its own work.', html: read(src('home.html')), kind: 'home' });
  order.forEach((name, i) => {
    const d = docs[name], out = markdown(d.body);
    anchors[name] = new Set(out.heads.map((h) => h.id));
    const near = (n, word) => n ? `<a class="${word}" href="@${n}"><small>${word === 'prev' ? 'Back to' : 'Next up'}</small>${esc(docs[n].title)}</a>` : '<span></span>';
    const menu = MENU.map(([g, ns]) => `<h2>${g}</h2><ul>${ns.map((n) => `<li><a href="@${n}"${n === name ? ' aria-current="page"' : ''}>${esc(docs[n].title)}</a></li>`).join('')}</ul>`).join('');
    pages.push({
      path: name === 'index' ? 'docs/' : `docs/${name}/`, id: name === 'index' ? 'docs' : `docs-${name}`, name, kind: 'docs',
      title: `${d.title} - Teumi docs`, about: d.about, heads: out.heads, text: out.text, short: d.title,
      html: `<div class="chase" aria-hidden="true"><i class="runner"></i><i class="prey"></i></div>
<div class="docs"><details class="menu"><summary>All pages</summary><nav aria-label="Docs">${menu}</nav></details>
<main id="main"><article><header class="lead"><div><h1>${esc(d.title)}</h1><p>${esc(d.about)}</p></div>{{art:${d.art || 'sit'}:3}}</header>
${egg(out.html, name)}</article><nav class="next" aria-label="Previous and next page">${near(order[i - 1], 'prev')}${near(order[i + 1], 'next')}</nav>
<p class="edit"><a href="${REPO}/blob/main/site/src/docs/${name}.md">Something wrong on this page? Fix it on GitHub</a></p></main>
<aside class="toc">${out.heads.length > 1 ? `<h2>On this page</h2><ul>${out.heads.map((h) => `<li><a href="@${name}#${h.id}">${esc(h.text)}</a></li>`).join('')}</ul>` : ''}</aside></div>`,
    });
  });
  pages.push({ path: '404.html', id: 'lost', kind: 'lost', title: 'Page not found - Teumi', about: 'This page is not here.', html: read(src('404.html')) });
  const search = pages.filter((p) => p.kind === 'docs').map((p) => ({ t: p.short, a: p.about, n: p.name, h: p.heads.map((h) => [h.text, h.id]), x: p.text }));

  // Links are written "@page#part" and "@" for the front page; a wrong one stops the build.
  const link = (html, from, one) => html.replace(/href="@([a-z0-9-]*)(?:#([a-z0-9-]+))?"/g, (_, n, h) => {
    if (n && !docs[n]) throw new Error(`${from.path}: no page "${n}"`);
    if (h && n && !anchors[n].has(h)) throw new Error(`${from.path}: no part "${h}" on "${n}"`);
    if (one) { const id = !n ? 'home' : n === 'index' ? 'docs' : `docs-${n}`; return `href="#${id}${h ? `--${h}` : ''}"`; }
    const to = !n ? '' : n === 'index' ? 'docs/' : `docs/${n}/`;
    return `href="${base(from)}${to}${h ? `#${h}` : ''}"`;
  });
  const share = (p) => p.kind === 'lost' ? '<meta name="robots" content="noindex">' : `<link rel="canonical" href="${SITE}/${p.path}">
<meta property="og:type" content="website"><meta property="og:site_name" content="Teumi"><meta property="og:title" content="${esc(p.title)}"><meta property="og:description" content="${esc(p.about)}"><meta property="og:url" content="${SITE}/${p.path}">
<meta property="og:image" content="${SITE}/card.png"><meta property="og:image:width" content="1200"><meta property="og:image:height" content="630"><meta property="og:image:alt" content="A pixel fox crouches in front of a seven-headed hydra"><meta name="twitter:card" content="summary_large_image">`;
  const base = (p) => p.kind === 'lost' ? '/' : p.path ? '../'.repeat(p.path.split('/').length - 1) : './';
  const shell = (p, body, extra, inline) => layout
    .replace('{{title}}', () => esc(p.title)).replace('{{about}}', () => esc(p.about)).replace('{{kind}}', () => p.kind)
    .replace('{{head}}', () => extra.head).replace('{{scripts}}', () => extra.scripts).replace('{{body}}', () => body)
    .replaceAll('{{toys}}', () => TOYS).replace('{{shots}}', () => gallery(inline))
    .replace(/<p>\{\{shot:([a-z-]+)\}\}<\/p>/g, (_, n) => `<figure class="shot">${picture(n, inline, base(p))}${SHOTS_ARE_NEXT ? NEXT : ''}</figure>`).replace('{{more}}', moreList).replace('{{commands}}', () => commands.size);

  const dist = join(here, 'dist'), files = {};
  for (const p of pages) {
    const b = base(p);
    const html = link(art(shell(p, p.html, {
      head: `${share(p)}\n${['figtree', 'jersey-20'].map((f) => `<link rel="preload" href="${b}fonts/${f}.woff2" as="font" type="font/woff2" crossorigin>`).join('')}\n<link rel="icon" href="${b}icon.png"><link rel="stylesheet" href="${b}site.css">`,
      scripts: `<script src="${b}site.js" defer data-base="${b}"></script>`,
    })), p, false);
    files[p.path.endsWith('.html') ? p.path : p.path + 'index.html'] = html;
  }
  Object.assign(files, shots);
  files['site.css'] = FACES.map(([family, file, weight, style]) => `@font-face{font-family:"${family}";src:url(fonts/${file}.woff2) format("woff2");font-weight:${weight};font-style:${style};font-display:swap}\n`).join('') + css;
  for (const f of readdirSync(src('fonts'))) files[`fonts/${f}`] = readFileSync(src('fonts', f));
  files['card.png'] = readFileSync(src('card.png'));
  files['robots.txt'] = `User-agent: *\nAllow: /\n\nSitemap: ${SITE}/sitemap.xml\n`;
  files['sitemap.xml'] = `<?xml version="1.0" encoding="UTF-8"?>\n<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">\n${pages.filter((p) => p.kind !== 'lost').map((p) => `  <url><loc>${SITE}/${p.path}</loc></url>`).join('\n')}\n</urlset>\n`;
  // Read by the host, not served. The one inline script is allowed by its hash, and nothing loads from elsewhere.
  const inline = layout.match(/<script>([\s\S]*?)<\/script>/)[1], hash = createHash('sha256').update(inline).digest('base64');
  files['_headers'] = `/*
  Content-Security-Policy: default-src 'none'; script-src 'self' 'sha256-${hash}'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self'; connect-src 'self'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'
  X-Content-Type-Options: nosniff
  Referrer-Policy: strict-origin-when-cross-origin
/fonts/*
  Cache-Control: public, max-age=31536000, immutable
/shots/*
  Cache-Control: public, max-age=86400
`;
  files['site.js'] = `{\n${data}\n${js}\n}\n`;
  files['search.json'] = JSON.stringify(search);
  files['icon.png'] = png(sheet, sheet.art.icon, 8);
  rmSync(dist, { recursive: true, force: true });
  for (const [f, c] of Object.entries(files)) { mkdirSync(dirname(join(dist, f)), { recursive: true }); writeFileSync(join(dist, f), c); }

  if (single) {
    // One file, one section per page, shown by the address's #name.
    const home = pages[0];
    const body = pages.filter((p) => p.kind !== 'lost').map((p) => {
      let h = p.html;
      if (p.kind === 'docs') h = h.replace(/<(h2|h3) id="([a-z0-9-]+)"/g, `<$1 id="${p.id}--$2"`).replace('id="main"', '');
      return `<div class="page" data-page="${p.id}" data-kind="${p.kind}" data-title="${esc(p.title)}"${p.kind === 'home' ? '' : ' hidden'}>${h}</div>`;
    }).join('\n');
    const out = link(art(shell({ ...home, title: 'Teumi site' }, body, {
      head: `${GOOGLE}<meta name="claude:search" content="A private review copy of the Teumi website: a playful pixel-art front page where a fox bites the heads of a code hydra, and nineteen pages of documentation for the Teumi coding agent. Browse the pages, search the docs, play with the front page.">\n<style>${css}</style>`,
      scripts: `<script>{\nconst SEARCH=${JSON.stringify(search).replace(/</g, '\\u003c')};\n${data}\n${js}\n}</script>`,
    }, true)), home, true);
    mkdirSync(join(here, 'dist-single'), { recursive: true });
    writeFileSync(join(here, 'dist-single', 'index.html'), out);
  }
  return { pages: pages.length, dist };
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const r = build({ single: process.argv.includes('--single') });
  console.log(`Built ${r.pages} pages into ${relative(process.cwd(), r.dist) || '.'}`);
}
