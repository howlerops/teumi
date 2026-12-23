// The page works without this file. It adds the moving scene, the tabs, copy buttons and search.
const $ = (s, r = document) => r.querySelector(s), $$ = (s, r = document) => [...r.querySelectorAll(s)];
const base = document.currentScript?.dataset.base ?? './';
const single = typeof SEARCH !== 'undefined';
const calm = matchMedia('(prefers-reduced-motion: reduce)');
const root = document.documentElement;
const { pal, art } = SPRITES;

// ---- sprites ---------------------------------------------------------------
const drawn = {};
function sprite(name, flip) {
  const key = name + (flip ? '<' : '');
  if (drawn[key]) return drawn[key];
  const rows = art[name], c = document.createElement('canvas'); c.width = rows[0].length; c.height = rows.length;
  const g = c.getContext('2d');
  rows.forEach((r, y) => [...r].forEach((ch, x) => { if (ch !== '.') { g.fillStyle = pal[ch]; g.fillRect(flip ? c.width - 1 - x : x, y, 1, 1); } }));
  return drawn[key] = c;
}
{
  const strip = document.createElement('canvas'); strip.width = 208; strip.height = 32;
  for (let i = 0; i < 4; i++) { const s = sprite('run' + i); strip.getContext('2d').drawImage(s, i * 52 + 52 - s.width, 32 - s.height); }
  root.style.setProperty('--run', `url(${strip.toDataURL()})`);
  root.style.setProperty('--prey', `url(${sprite('bug').toDataURL()})`);
  root.style.setProperty('--gone', `url(${sprite('bugdead').toDataURL()})`);
}

// ---- day and night ---------------------------------------------------------
const isNight = () => root.dataset.theme ? root.dataset.theme === 'dark' : matchMedia('(prefers-color-scheme: dark)').matches;
const flipSky = () => { root.dataset.theme = isNight() ? 'light' : 'dark'; try { localStorage.setItem('teumi-theme', root.dataset.theme); } catch {} };
$('#night').onclick = flipSky;

// ---- tabs and copy ---------------------------------------------------------
$$('[role=tablist]').forEach((list) => {
  const tabs = $$('[role=tab]', list);
  const pick = (t, focus) => { tabs.forEach((o) => { const on = o === t; o.setAttribute('aria-selected', on); o.tabIndex = on ? 0 : -1; $('#' + o.getAttribute('aria-controls')).hidden = !on; }); if (focus) t.focus(); };
  list.onclick = (e) => { const t = e.target.closest('[role=tab]'); if (t) pick(t); };
  list.onkeydown = (e) => { const d = { ArrowRight: 1, ArrowDown: 1, ArrowLeft: -1, ArrowUp: -1 }[e.key]; if (!d) return; e.preventDefault(); pick(tabs[(tabs.indexOf(document.activeElement) + d + tabs.length) % tabs.length], true); };
});
document.addEventListener('click', async (e) => {
  const b = e.target.closest('.copy'); if (!b) return;
  const text = $('code', b.parentElement).textContent;
  try { await navigator.clipboard.writeText(text); b.textContent = 'Got it'; }
  catch { const r = document.createRange(); r.selectNodeContents($('code', b.parentElement)); const s = getSelection(); s.removeAllRanges(); s.addRange(r); b.textContent = 'Selected'; }
  setTimeout(() => { b.textContent = 'Copy'; }, 1600);
});

// ---- the hunt --------------------------------------------------------------
const hero = $('#hero');
if (hero) {
  const cv = $('#scene'), g = cv.getContext('2d'), say = $('#say'), tray = $('#heads'), talk = $('.talk'), pitch = $('.pitch');
  const items = $$('#hunt li'), N = items.length, first = say.innerHTML;
  // Where each head sits: share of the hunting ground's width and height.
  const SEAT = [[.2, .6], [.27, .3], [.47, .1], [.46, .52], [.66, .31], [.86, .1], [.9, .47]];
  const heads = SEAT.map(([fx, fy], i) => ({ fx, fy, i, alive: true, neck: 1 }));
  const fox = { pose: 'crouch', t: 0, goal: null, queue: [], hold: 0 };
  let W, H, px, back, land, ground, tick = 0, seen = true;

  heads.forEach((h) => {
    const b = document.createElement('button'), li = items[h.i]; b.type = 'button'; b.setAttribute('aria-pressed', 'false');
    b.setAttribute('aria-label', `Bite head ${h.i + 1}: ${li.dataset.short}`); b.title = li.dataset.short;
    h.b = b; b.onclick = () => bite(h); tray.append(b); face(h);
    const icon = $('.who img', li); icon.style.cursor = 'pointer'; icon.onclick = () => bite(h);
  });
  function face(h) {
    const c = document.createElement('canvas'), s = sprite(h.alive ? 'bug' : 'bugdead'); c.width = s.width; c.height = s.height; c.style.width = Math.min(44, s.width * 2) + 'px'; c.getContext('2d').drawImage(s, 0, 0); h.b.replaceChildren(c);
  }
  function tell(h) {
    const li = items[h.i], left = heads.filter((x) => x.alive).length;
    heads.forEach((x) => x.b.setAttribute('aria-pressed', x === h));
    say.innerHTML = '<strong></strong> <span></span> <a></a>';
    $('strong', say).textContent = `\u201c${li.dataset.short}\u201d`;
    $('span', say).textContent = left ? `Got it. ${left} to go.` : 'That was the last one. All quiet, for now.';
    const a = $('a', say); a.href = '#' + li.id; a.textContent = 'What Teumi does about it';
    if (!left) { const again = document.createElement('button'); again.type = 'button'; again.className = 'link'; again.textContent = 'Let them grow back'; again.onclick = regrow; say.append(' ', again); }
  }
  function bite(h) {
    if (!h.alive) return tell(h);
    if (calm.matches) { fall(h); h.neck = .3; fox.hold = 1; fox.pose = 'chomp'; paint(); return; }
    if (fox.goal !== h && !fox.queue.includes(h)) fox.queue.push(h);
    go();
  }
  function fall(h) {
    h.alive = false; face(h); const li = items[h.i]; li.classList.add('bitten');
    const s = sprite('bugdead'), i = $('.who img', li); i.src = s.toDataURL(); i.width = s.width * 3; i.height = s.height * 3; tell(h);
  }
  function regrow() {
    heads.forEach((h) => { h.alive = true; h.neck = calm.matches ? 1 : .3; face(h); h.b.setAttribute('aria-pressed', 'false'); const li = items[h.i], s = sprite('bug'), i = $('.who img', li); li.classList.remove('bitten'); i.src = s.toDataURL(); i.width = s.width * 3; i.height = s.height * 3; });
    fox.pose = 'crouch'; fox.hold = 0; say.innerHTML = first; heads[0].b.focus(); paint(); go();
  }

  // Everything is drawn small, one canvas dot per art pixel, and scaled up whole.
  function size() {
    const r = hero.getBoundingClientRect(); if (!r.width) return;
    px = r.width < 700 ? 2 : r.width < 981 ? 3 : r.width < 1300 ? 4 : r.width < 1900 ? 5 : 6;
    W = Math.ceil(r.width / px); H = Math.ceil(r.height / px); cv.width = W; cv.height = H; cv.style.width = W * px + 'px'; cv.style.height = H * px + 'px';
    const wide = r.width > 980;
    ground = Math.round(talk.offsetTop / px) + 3;
    const x0 = wide ? Math.round((pitch.offsetLeft + pitch.offsetWidth) / px) - 4 : 4;
    const y0 = wide ? 8 : Math.round((pitch.offsetTop + pitch.offsetHeight) / px) + 4;
    land = { x: x0, y: y0, w: W - x0 - 6, h: ground - y0 };
    backdrop(); paint();
  }
  const hex = (s) => [1, 3, 5].map((i) => parseInt(s.slice(i, i + 2), 16));
  function backdrop() {
    const night = isNight(), d = g.createImageData(W, H), p = d.data;
    const set = (x, y, c) => { if (x < 0 || y < 0 || x >= W || y >= H) return; const o = (y * W + x) * 4; p[o] = c[0]; p[o + 1] = c[1]; p[o + 2] = c[2]; p[o + 3] = 255; };
    const sky = (night ? ['#120d26', '#1a1338', '#2a1c54', '#4a2a68', '#7a3a6c'] : ['#b3a4ff', '#bdb0ff', '#d3c0ff', '#f0ccf0', '#ffd6c9']).map(hex);
    const bayer = [0, 8, 2, 10, 12, 4, 14, 6, 3, 11, 1, 9, 15, 7, 13, 5];
    for (let y = 0; y < H; y++) for (let x = 0; x < W; x++) {
      const v = Math.min(.999, (y / ground) ** 1.5) * (sky.length - 1), i = v | 0;
      set(x, y, sky[Math.min(sky.length - 1, i + (v - i > (bayer[(y % 4) * 4 + x % 4] + .5) / 16 ? 1 : 0))]);
    }
    // stars, or small clouds
    let seed = 7; const rnd = () => (seed = (seed * 16807) % 2147483647) / 2147483647;
    if (night) for (let i = 0; i < W * H / 420; i++) { const x = rnd() * W | 0, y = rnd() * ground * .8 | 0, c = hex(rnd() > .8 ? '#f6d774' : '#cfc3ff'); if (x * px < pitch.offsetLeft + pitch.offsetWidth && y * px < pitch.offsetTop + pitch.offsetHeight) continue; set(x, y, c); if (rnd() > .93) for (const [a, b] of [[1, 0], [-1, 0], [0, 1], [0, -1]]) set(x + a, y + b, hex('#7463b5')); }
    // the big sun or moon behind the heads
    const R = Math.round(Math.min(land.w * .33, land.h * .4)), cx = Math.round(land.x + land.w * .58), cy = Math.round(land.y + land.h * .4), disc = hex(night ? '#e9e0ff' : '#fff1b8'), dim = hex(night ? '#cabdf0' : '#ffe48f');
    for (let y = -R; y <= R; y++) for (let x = -R; x <= R; x++) if (x * x + y * y <= R * R + R * .6) {
      const crater = night && [[-.4, -.3, .2], [.3, .35, .26], [.1, -.55, .12], [-.35, .45, .14]].some(([a, b, c]) => (x - a * R) ** 2 + (y - b * R) ** 2 < (c * R) ** 2);
      const rim = !night && y > R * .2 && (y & 3) === 0; set(cx + x, cy + y, crater || rim ? dim : disc);
    }
    // two rows of hills with broken columns between them, then the ground
    const hill = (f, c, lit) => { for (let x = 0; x < W; x++) { const t = Math.round(f(x)); for (let y = t; y < H; y++) set(x, y, y < t + 2 ? lit : c); } };
    const c1 = hex(night ? '#33235f' : '#a98ff0'), l1 = hex(night ? '#463278' : '#c0abfa'), c2 = hex(night ? '#231747' : '#7c5ecb'), l2 = hex(night ? '#33235f' : '#9377dd'), c3 = hex(night ? '#0f0a1f' : '#3a2768'), l3 = hex(night ? '#2c1f55' : '#5a3f99');
    hill((x) => ground - 26 - Math.sin(x / 31 + 1) * 8 - Math.sin(x / 13) * 3, c1, l1);
    const col = hex(night ? '#6a55a8' : '#e9defe'), shade = hex(night ? '#4a3a80' : '#bda9ec');
    const column = (x, h) => { const b = ground - 8; for (let y = b - h; y < b; y++) for (let i = 0; i < 9; i++) if (y > b - h + ((i * 5) % 4)) set(x + i, y, i === 2 || i === 5 || i > 7 ? shade : col); for (let i = -2; i < 11; i++) for (let y = 0; y < 3; y++) set(x + i, b - y, y ? col : shade); };
    if (W > 220) { column(Math.round(W * .06), 24); column(Math.round(W * .15), 13); column(Math.round(W * .41), 18); } else column(8, 26);
    hill((x) => ground - 9 - Math.sin(x / 22 + 4) * 4 - Math.sin(x / 9) * 1.5, c2, l2);
    hill(() => ground, c3, l3);
    for (let i = 0; i < W / 5; i++) { const x = rnd() * W | 0; for (let y = 1; y < 2 + rnd() * 4; y++) set(x, ground - y, y === 1 ? l3 : c3); }
    back = d;
  }
  const seat = (h) => {
    const w = calm.matches ? 0 : 1, a = tick / 9 + h.i * 1.7;
    return { x: Math.round(land.x + 12 + h.fx * (land.w - 28) + Math.sin(a) * 1.6 * w), y: Math.round(land.y + 12 + h.fy * (land.h - 34) + Math.cos(a * .8) * 1.4 * w) };
  };
  function neck(h) {
    const s = seat(h), body = land.x + land.w * .72, x0 = body + (h.i - 3) * 6, y0 = ground - 16, x3 = s.x + 6, y3 = s.y + 5;
    const pts = [], n = 70, stop = h.neck;
    for (let k = 0; k <= n * stop; k++) {
      const t = k / n, u = 1 - t, x1 = x0 + (h.i < 3 ? 4 : 10), y1 = y0 - (y0 - y3) * .75, x2 = x3 + 20, y2 = y3 + 10;
      pts.push([u * u * u * x0 + 3 * u * u * t * x1 + 3 * u * t * t * x2 + t * t * t * x3, u * u * u * y0 + 3 * u * u * t * y1 + 3 * u * t * t * y2 + t * t * t * y3]);
    }
    const dot = (x, y, r) => { for (let j = -r; j <= r; j++) { const w = Math.round(Math.sqrt(r * r + .8 - j * j)); g.fillRect(Math.round(x) - w, Math.round(y) + j, w * 2 + 1, 1); } };
    g.fillStyle = pal.k; pts.forEach(([x, y]) => dot(x, y, 4));
    pts.forEach(([x, y], k) => { g.fillStyle = (k >> 2) % 3 ? pal.g : pal.G; dot(x, y, 3); });
    pts.forEach(([x, y], k) => { if (k % 2) { g.fillStyle = pal.d; g.fillRect(Math.round(x) + 2, Math.round(y) + 1, 1, 1); } });
    if (h.alive) { const b = sprite('bug'); h.at = { x: s.x - 12, y: s.y - 10 }; g.drawImage(b, h.at.x, h.at.y); }
    else { const [x, y] = pts[pts.length - 1]; g.fillStyle = pal.k; dot(x, y, 4); g.fillStyle = pal.m; dot(x, y, 3); g.fillStyle = pal.p; dot(x, y, 1); }
  }
  const den = () => ({ x: Math.max(2, land.x - (W > 220 ? 6 : 0)), y: ground + 1 });
  function paint() {
    if (!back) return;
    g.putImageData(back, 0, 0);
    [5, 2, 4, 6, 1, 3, 0].forEach((i) => neck(heads[i]));
    const dome = sprite('dome'); g.drawImage(dome, Math.round(land.x + land.w * .72 - dome.width / 2), ground - 24);
    // the ground covers the hydra's lower half
    g.fillStyle = isNight() ? '#0f0a1f' : '#3a2768'; g.fillRect(0, ground + 1, W, H - ground);
    const home = den(); let s, x = home.x, y = home.y;
    if (fox.goal) {
      const h = fox.goal, to = { x: seat(h).x - 40, y: seat(h).y + 16 }, out = fox.t <= 1, t = out ? fox.t : 2 - fox.t;
      s = sprite(out ? (t < .75 ? 'run0' : 'run1') : 'run2', !out);
      x = Math.round(home.x + (to.x - home.x) * t); y = Math.round(home.y + (to.y - home.y) * t - Math.sin(t * Math.PI) * 14);
      if (!out) g.drawImage(sprite('bugdead'), x - 13, y - 22);
    } else s = sprite(fox.pose);
    g.drawImage(s, x, y - s.height);
  }
  let timer = 0, still = 0;
  const go = () => { if (!timer && seen && !document.hidden && !calm.matches) timer = setInterval(step, 66); };
  const halt = () => { clearInterval(timer); timer = 0; };
  function step() {
    if (!seen || document.hidden || calm.matches || !hero.offsetWidth) return halt();
    tick++;
    if (!fox.goal && fox.queue.length && !(fox.hold > 6)) { fox.goal = fox.queue.shift(); fox.t = 0; fox.hold = 0; if (!fox.goal.alive) fox.goal = null; }
    if (fox.goal) {
      const before = fox.t; fox.t += .15;
      if (before < 1 && fox.t >= 1) fall(fox.goal);
      if (fox.t >= 2) { fox.goal = null; fox.pose = 'chomp'; fox.hold = 26; }
    } else if (fox.hold && !--fox.hold) fox.pose = heads.some((h) => h.alive) ? 'crouch' : 'sit';
    heads.forEach((h) => { const want = h.alive ? 1 : .3; h.neck += (want - h.neck) * .25; if (Math.abs(want - h.neck) < .01) h.neck = want; });
    if (fox.goal || tick % 2 || heads.some((h) => h.neck !== 1 && h.neck !== .3)) paint();
  }
  const hit = (e) => { const r = cv.getBoundingClientRect(), x = (e.clientX - r.left) / px, y = (e.clientY - r.top) / px; return heads.find((h) => h.alive && h.at && x > h.at.x - 2 && x < h.at.x + 26 && y > h.at.y - 2 && y < h.at.y + 24); };
  hero.addEventListener('click', (e) => { if (e.target.closest('.pitch > *, .talk')) return; const h = hit(e); if (h) bite(h); });
  hero.addEventListener('pointermove', (e) => { hero.style.cursor = !e.target.closest('.pitch > *, .talk') && hit(e) ? 'pointer' : ''; });
  new ResizeObserver(size).observe(hero);
  new MutationObserver(size).observe(root, { attributeFilter: ['data-theme'] });
  matchMedia('(prefers-color-scheme: dark)').addEventListener('change', size);
  new IntersectionObserver(([e]) => { seen = e.isIntersecting; seen ? go() : halt(); }).observe(hero);
  document.addEventListener('visibilitychange', go); calm.addEventListener('change', () => { paint(); go(); });
  document.fonts?.ready.then(size);
  go();
}

// ---- docs: the fox runs along the top as you read ----------------------------
function chase() {
  const c = $$('.chase').find((x) => x.offsetParent); if (!c) return;
  const long = root.scrollHeight - innerHeight, at = long > 40 ? Math.min(1, scrollY / long) : 1;
  c.style.setProperty('--at', at.toFixed(4)); c.style.setProperty('--f', calm.matches ? 0 : Math.floor(scrollY / 28) % 4); c.classList.toggle('caught', at > .985);
}
addEventListener('scroll', chase, { passive: true }); addEventListener('resize', chase);
const openMenu = matchMedia('(min-width: 981px)'), setMenu = () => $$('.menu').forEach((m) => { m.open = openMenu.matches; });
openMenu.addEventListener('change', setMenu); setMenu();

// ---- search ----------------------------------------------------------------
const box = $('#search'), q = $('#q'), hits = $('#hits'); let index;
const where = (n, h) => single ? `#${n === 'index' ? 'docs' : 'docs-' + n}${h ? '--' + h : ''}` : `${base}docs/${n === 'index' ? '' : n + '/'}${h ? '#' + h : ''}`;
async function openSearch() { box.showModal(); q.select(); index ??= single ? SEARCH : await (await fetch(base + 'search.json')).json(); look(); }
function look() {
  const words = q.value.toLowerCase().split(/\s+/).filter(Boolean), rows = [];
  if (!words.length) index.slice(0, 6).forEach((p) => rows.push([p.t, p.a, where(p.n)]));
  else {
    const all = (s) => words.every((w) => s.toLowerCase().includes(w)), found = [];
    index.forEach((p) => {
      const part = p.h.find(([t]) => all(t));
      if (all(p.t)) found.push([3, p.t, p.a, where(p.n)]);
      if (part) found.push([2, part[0], 'On ' + p.t, where(p.n, part[1])]);
      else if (!all(p.t) && all(p.x)) { const i = Math.max(0, p.x.toLowerCase().indexOf(words[0]) - 50); found.push([1 + Math.min(.9, p.x.toLowerCase().split(words[0]).length / 40), p.t, (i ? '\u2026' : '') + p.x.slice(i, i + 140) + '\u2026', where(p.n)]); }
    });
    found.sort((a, b) => b[0] - a[0]).slice(0, 12).forEach(([, ...r]) => rows.push(r));
  }
  hits.replaceChildren(...rows.map(([t, d, href], i) => { const li = document.createElement('li'), a = document.createElement('a'), b = document.createElement('b'), s = document.createElement('span'); a.href = href; b.textContent = t; s.textContent = d; if (!i) a.className = 'on'; a.append(b, s); li.append(a); return li; }));
  if (!rows.length) { const li = document.createElement('li'); li.textContent = 'No tracks. Try another word.'; li.style.padding = '12px 14px'; hits.append(li); }
}
$('#find').onclick = openSearch; q.oninput = () => index && look();
hits.onclick = (e) => { if (e.target.closest('a')) box.close(); };
box.onclick = (e) => { if (e.target === box) box.close(); };
q.onkeydown = (e) => {
  const list = $$('a', hits), at = list.findIndex((a) => a.classList.contains('on')), d = { ArrowDown: 1, ArrowUp: -1 }[e.key];
  if (d && list.length) { e.preventDefault(); list[at]?.classList.remove('on'); const n = list[(at + d + list.length) % list.length]; n.classList.add('on'); n.scrollIntoView({ block: 'nearest' }); }
  if (e.key === 'Enter') { e.preventDefault(); list[at]?.click(); }
};
addEventListener('keydown', (e) => { if ((e.key === '/' && !e.metaKey && !e.ctrlKey && !/INPUT|TEXTAREA/.test(document.activeElement.tagName)) || (e.key === 'k' && (e.metaKey || e.ctrlKey))) { e.preventDefault(); if (!box.open) openSearch(); } });

// ---- the one-file copy: show the page named after the # ------------------------
if (single) {
  const pages = $$('.page');
  const route = () => {
    if (location.hash === '#main') return;
    const [id, part] = decodeURIComponent(location.hash.slice(1)).split('--');
    let page = pages.find((p) => p.dataset.page === id); const inside = !page && id && document.getElementById(id);
    page ??= inside ? inside.closest('.page') ?? pages[0] : pages[0];
    pages.forEach((p) => { p.hidden = p !== page; }); document.body.dataset.kind = page.dataset.kind;
    if (!openMenu.matches) setMenu();
    const target = part ? document.getElementById(`${id}--${part}`) : inside; target ? target.scrollIntoView() : scrollTo(0, 0); chase();
  };
  addEventListener('hashchange', route); route();
}
chase();
