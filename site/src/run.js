// ---- the long hunt: a small game under the front page's screenshots -------------------
const strip = $('#run');
if (strip) {
  const cv = $('canvas', strip), g = cv.getContext('2d'), key = $('#play'), line = $('#tally'), SIGNS = ['TODO!()', 'FIXME', 'SKIP', 'ANY', 'UNWRAP', 'SLEEP(5)'];
  const SAID = { 'TODO!()': 'Tripped over a todo!().', FIXME: 'Somebody left a FIXME.', SKIP: 'A skipped test got you.', ANY: 'Typed as any. It could have been anything.', UNWRAP: 'That unwrap() was never safe.', 'SLEEP(5)': 'You ran into a sleep(5).' };
  let W, H, px, floor, timer = 0, seen = false, mode = 'show', best = +keep.get('best') || 0, s;
  const fresh = () => ({ x: 0, y: 0, vy: 0, v: 3.2, held: false, things: [], next: 60, heads: 0, bits: [], words: [], over: 0, tick: 0 });
  s = fresh();
  function size() {
    const r = strip.getBoundingClientRect(); if (!r.width) return;
    px = r.width < 700 ? 2 : 3; W = Math.ceil(r.width / px); H = Math.ceil((r.height - 8) / px); cv.width = W; cv.height = H; cv.style.width = W * px + 'px'; cv.style.height = H * px + 'px'; floor = H - 12;
    if (quiet() && !s.things.length) s.things = [{ x: Math.min(150, W * .62), head: true, up: 36 }];
    paint();
  }
  const pick = (list) => list[Math.random() * list.length | 0];
  const foxX = () => W < 260 ? 14 : 60;
  const jump = () => { if (s.y >= 0) { s.vy = -6.4; s.y = -.01; if (mode === 'play') sfx('jump'); } };
  function start() {
    if (mode === 'over' && s.over < 14) return;
    s = fresh(); mode = 'play'; key.textContent = 'Jump'; tally(); go();
  }
  function tally(text) { line.textContent = text ?? `Heads: ${s.heads}${best ? `. Your best: ${best}` : ''}`; }
  function lose(word) {
    mode = 'over'; s.over = 0; sfx('lose'); const top = s.heads > best; if (top) { best = s.heads; keep.set('best', best); }
    tally(`${SAID[word]} ${s.heads === 1 ? 'One head' : `${s.heads} heads`}${top ? ', your best yet.' : `. Your best is ${best}.`}`); key.textContent = 'Go again';
  }
  const go = () => { if (!timer && W && !document.hidden && (mode === 'play' || (seen && !quiet() && mode !== 'done'))) timer = setInterval(step, 33); };
  const halt = () => { clearInterval(timer); timer = 0; };
  function step() {
    if (document.hidden || !strip.offsetWidth || (mode !== 'play' && (!seen || quiet()))) return halt();
    s.tick++;
    if (mode === 'over') { if (++s.over === 1) s.words.push({ s: 'OOF', x: foxX() + 34, y: floor - 44, life: 40 }); }
    else {
      s.x += s.v; if (mode === 'play') s.v = Math.min(6.4, s.v + .0022);
      if ((s.next -= s.v) <= 0) {
        const head = Math.random() < .5;
        s.things.push(head ? { x: W + 10, head, up: Math.random() < .6 ? 38 : 16 } : { x: W + 10, word: pick(s.v < 4 ? SIGNS.filter((w) => w.length < 6) : SIGNS) });
        s.next = 96 + s.v * 10 + Math.random() * 90;
      }
      for (const t of s.things) t.x -= s.v;
      const lead = s.things.find((t) => t.x + 24 > foxX() + 8 && !t.dead);
      if (mode === 'show' && lead && (lead.word || lead.up > 20) && lead.x - foxX() - 36 < s.v * 5) { jump(); s.held = lead.head; }
      if (s.y < 0) { s.vy += s.held && s.vy < 0 ? .4 : .58; s.y += s.vy; if (s.y >= 0) { s.y = 0; s.vy = 0; s.held = false; puff(foxX() + 16, floor, 5, 'Rwy'); } }
      const x0 = foxX() + 14, x1 = foxX() + 42, y1 = floor + s.y, y0 = y1 - 24;
      for (const t of s.things) {
        if (t.dead) continue;
        if (t.head) { const b = floor - t.up; if (t.x < x1 + 4 && t.x + 20 > x0 && b > y0 && b - 18 < y1) { t.dead = true; s.heads++; puff(t.x + 10, b - 8, 16, 'gGd'); s.words.push({ s: '+1', x: t.x + 6, y: b - 26, life: 20 }); if (mode === 'play') { sfx('bite'); tally(); } } }
        else if (mode === 'play' && t.x + 2 < x1 - 4 && t.x + wide(t.word) + 2 > x0 + 4 && y1 > floor - 12) { lose(t.word); break; }
      }
      s.things = s.things.filter((t) => t.x > -50);
    }
    s.bits = s.bits.filter((b) => { b.x += b.vx - (mode === 'over' ? 0 : s.v * .4); b.y += b.vy; b.vy += .3; return --b.life > 0; });
    s.words = s.words.filter((w) => { w.y -= .6; return --w.life > 0; });
    paint();
    if (mode === 'over' && s.over > 60) halt();
  }
  const puff = (x, y, n, c) => { for (let i = 0; i < n; i++) s.bits.push({ x, y, vx: (Math.random() - .4) * 4, vy: -Math.random() * 3, c: pal[c[i % c.length]], life: 10 + Math.random() * 12 }); };
  function paint() {
    if (!W) return;
    g.fillStyle = '#ffc56e'; g.fillRect(0, 0, W, H);
    // hills and broken columns, sliding by at their own speeds
    g.fillStyle = '#ffb751'; for (let x = 0; x < W; x++) { const u = x + s.x * .15, t = floor - 20 - Math.round(Math.sin(u / 34) * 9 + Math.sin(u / 15) * 3); g.fillRect(x, t, 1, floor - t); }
    for (let i = Math.floor(s.x * .35 / 120); i * 120 - s.x * .35 < W; i++) { const x = Math.round(i * 120 + 30 - s.x * .35), h = 14 + (i * 37 % 5 + 5) % 5 * 5; g.fillStyle = '#ffdc9c'; g.fillRect(x, floor - h, 10, h); g.fillRect(x - 2, floor - 3, 14, 3); g.fillStyle = '#eea043'; g.fillRect(x + 3, floor - h + 2, 1, h - 5); g.fillRect(x + 7, floor - h + 3, 1, h - 6); }
    g.fillStyle = '#c96f1e'; g.fillRect(0, floor, W, H); g.fillStyle = '#8f4a12'; for (let i = 0; i < W / 9; i++) { const x = Math.round((((i * 53 - s.x) % W) + W) % W); g.fillRect(x, floor + 3 + i % 3 * 3, 2 + i % 3, 1); } g.fillStyle = pal.k; g.fillRect(0, floor, W, 1);
    for (const t of s.things) {
      const x = Math.round(t.x);
      if (t.head) {
        const b = floor - t.up, dead = t.dead; g.fillStyle = pal.k; g.fillRect(x + 11, b - (dead ? -6 : 2), 7, floor - b + (dead ? -6 : 2)); g.fillStyle = pal.g; g.fillRect(x + 12, b - (dead ? -7 : 2), 5, floor - b + (dead ? -7 : 2)); g.fillStyle = pal.G; for (let y = b + (dead ? 8 : 0); y < floor; y += 4) g.fillRect(x + 12, y, 5, 1);
        if (!dead) g.drawImage(sprite((s.tick >> 3) % 3 ? 'bug' : 'bugshut'), x, b - 19 + (s.tick >> 4) % 2);
      } else { const w = wide(t.word) + 6; g.fillStyle = pal.k; g.fillRect(x + 4, floor - 8, 3, 8); g.fillRect(x + w - 7, floor - 8, 3, 8); g.fillRect(x, floor - 17, w, 11); g.fillStyle = pal.w; g.fillRect(x + 1, floor - 16, w - 2, 9); write(g, t.word, x + 3, floor - 14, '#a8201f'); }
    }
    const pose = mode === 'over' ? 'blink' : s.y < 0 ? (s.vy < 0 ? 'run0' : 'run1') : 'run' + (s.tick >> 1) % 4, f = sprite(pose); g.drawImage(f, foxX(), Math.round(floor + 1 + s.y) - f.height);
    if (mode === 'over') { g.fillStyle = pal.w; for (let i = 0; i < 3; i++) { const a = s.tick / 5 + i * 2.1; g.fillRect(Math.round(foxX() + 13 + Math.cos(a) * 12), Math.round(floor - 36 + Math.sin(a) * 3), 2, 2); } }
    for (const b of s.bits) { g.fillStyle = b.c; g.fillRect(Math.round(b.x), Math.round(b.y), 2, 2); }
    for (const w of s.words) { write(g, w.s, Math.round(w.x) + 1, Math.round(w.y) + 1, pal.w, 2); write(g, w.s, Math.round(w.x), Math.round(w.y), pal.k, 2); }
  }
  const press = () => { if (mode !== 'play') start(); else { jump(); s.held = true; } }, let_go = () => { s.held = false; };
  key.addEventListener('pointerdown', (e) => { if (mode === 'play') { e.preventDefault(); press(); } });
  key.addEventListener('click', (e) => { if (mode !== 'play') start(); else if (!e.detail) { press(); let_go(); } });
  cv.addEventListener('pointerdown', (e) => { if (mode === 'play') { e.preventDefault(); press(); } });
  addEventListener('pointerup', let_go); addEventListener('pointercancel', let_go);
  // While a game runs the space bar and the up arrow jump, and Escape ends it. Otherwise the keys are the page's.
  const mine = (e) => mode === 'play' && [' ', 'ArrowUp'].includes(e.key) && !/INPUT|TEXTAREA/.test(document.activeElement.tagName);
  addEventListener('keydown', (e) => { if (mine(e)) { e.preventDefault(); if (!e.repeat) press(); } else if (mode === 'play' && e.key === 'Escape') { mode = 'show'; s = fresh(); key.textContent = 'Play'; tally(best ? undefined : ''); if (quiet()) { halt(); size(); } } });
  addEventListener('keyup', (e) => { if (mine(e)) { e.preventDefault(); let_go(); } });
  if (best) tally(`Your best: ${best} heads`);
  new ResizeObserver(size).observe(strip);
  new IntersectionObserver(([e]) => { seen = e.isIntersecting; if (!seen && mode === 'play') { mode = 'show'; s = fresh(); key.textContent = 'Play'; } seen ? go() : halt(); }).observe(strip);
  document.addEventListener('visibilitychange', go); calm.addEventListener('change', go); addEventListener('still', go);
}
