// ---- the hunt: the moving scene behind the front page's first screen ----------------
const hero = $('#hero');
if (hero) {
  const cv = $('#scene'), g = cv.getContext('2d'), say = $('#say'), tray = $('#heads'), talk = $('.talk'), pitch = $('.pitch');
  const items = $$('#hunt li'), first = say.innerHTML;
  // Where each head sits: share of the hunting ground's width and height.
  const SEAT = [[.2, .6], [.27, .3], [.47, .1], [.46, .52], [.66, .31], [.86, .1], [.9, .47]];
  const heads = SEAT.map(([fx, fy], i) => ({ fx, fy, i, alive: true, neck: 0, pull: 0, wait: 10 + [3, 1, 4, 0, 5, 2, 6][i] * 3, lx: 0, ly: 0, snap: 0, fear: 0 }));
  const fox = { pose: 'crouch', t: 0, goal: null, queue: [], hold: 0, idle: 0, come: 0, stop: 0 };
  let W, H, px, land, ground, layers, tick = 0, seen = true, eye = null, shake = 0, party = 0, drift = 0;
  let bits = [], words = [], stars = [], clouds = [], motes = [], comet = null;

  heads.forEach((h) => {
    const b = document.createElement('button'), li = items[h.i]; b.type = 'button'; b.setAttribute('aria-pressed', 'false');
    b.setAttribute('aria-label', `Bite head ${h.i + 1}: ${li.dataset.short}`); b.title = li.dataset.short;
    h.b = b; b.onclick = () => bite(h); tray.append(b); face(h);
    const icon = $('.who img', li); icon.classList.add('bob'); icon.style.animationDelay = -h.i * .31 + 's'; icon.onclick = () => seen ? bite(h) : snack(h, li, icon);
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
    fox.idle = 0;
    if (!h.alive) return tell(h);
    if (quiet()) { fall(h); h.neck = .3; fox.hold = 1; fox.pose = 'chomp'; paint(); return; }
    if (fox.goal !== h && !fox.queue.includes(h)) { fox.queue.push(h); sfx('jump'); }
    go();
  }
  // A head bitten further down the page, where the scene is out of sight.
  function snack(h, li, icon) {
    if (!h.alive) return;
    if (quiet() || !icon.animate) return fall(h);
    const f = document.createElement('i'), who = $('.who', li), at = icon.offsetLeft; f.className = 'runner'; f.style.bottom = '0'; who.append(f); sfx('jump');
    const run = (from, to, ms, opacity) => f.animate([{ left: from + 'px', opacity: 1 }, { left: to + 'px', opacity }], { duration: ms, fill: 'forwards' });
    run(at + 260, at + 20, 420, 1).onfinish = () => { fall(h); burstAt(icon, { n: 20 }); run(at + 20, at - 160, 420, 0).onfinish = () => f.remove(); };
  }
  function redraw(h, name) { const s = sprite(name), i = $('.who img', items[h.i]); i.src = s.toDataURL(); i.width = s.width * 3; i.height = s.height * 3; }
  function fall(h) {
    if (!h.alive) return;
    h.alive = false; face(h); items[h.i].classList.add('bitten'); redraw(h, 'bugdead'); tell(h); sfx('bite');
    if (!heads.some((x) => x.alive)) { party = 90; sfx('win'); }
  }
  function regrow() {
    heads.forEach((h, k) => { h.alive = true; h.wait = k * 3; h.pull = 0; if (quiet()) h.neck = 1; face(h); h.b.setAttribute('aria-pressed', 'false'); items[h.i].classList.remove('bitten'); redraw(h, 'bug'); });
    party = 0; fox.pose = 'crouch'; fox.hold = 0; say.innerHTML = first; sfx('hiss'); heads[0].b.focus(); paint(); go();
  }

  // Everything is drawn small, one canvas dot per art pixel, and scaled up whole.
  function size() {
    const r = hero.getBoundingClientRect(); if (!r.width) return;
    px = r.width < 700 ? 2 : r.width < 981 ? 3 : r.width < 1300 ? 4 : r.width < 1900 ? 5 : 6;
    W = Math.ceil(r.width / px); H = Math.ceil(r.height / px); cv.width = W; cv.height = H; cv.style.width = W * px + 'px'; cv.style.height = H * px + 'px';
    const broad = r.width > 980;
    ground = Math.round(talk.offsetTop / px) + 3;
    const x0 = broad ? Math.round((pitch.offsetLeft + pitch.offsetWidth) / px) - 4 : 4;
    const y0 = broad ? 8 : Math.round((pitch.offsetTop + pitch.offsetHeight) / px) + 4;
    land = { x: x0, y: y0, w: W - x0 - 6, h: ground - y0 };
    backdrop(); paint();
  }
  const hex = (s) => [1, 3, 5].map((i) => parseInt(s.slice(i, i + 2), 16));
  function layer(w, h, draw) {
    const c = document.createElement('canvas'); c.width = w; c.height = h; const k = c.getContext('2d'), d = k.createImageData(w, h), p = d.data;
    draw((x, y, v) => { if (x < 0 || y < 0 || x >= w || y >= h) return; const o = (y * w + x) * 4; p[o] = v[0]; p[o + 1] = v[1]; p[o + 2] = v[2]; p[o + 3] = 255; });
    k.putImageData(d, 0, 0); return c;
  }
  const FAR = 6, NEAR = 12;
  function backdrop() {
    const night = isNight();
    let seed = 7; const rnd = () => (seed = (seed * 16807) % 2147483647) / 2147483647;
    const behindText = (x, y) => x * px < pitch.offsetLeft + pitch.offsetWidth && y * px < pitch.offsetTop + pitch.offsetHeight;
    stars = []; clouds = []; motes = []; comet = null;
    const sky = layer(W, H, (set) => {
      const bands = (night ? ['#120d26', '#1a1338', '#2a1c54', '#4a2a68', '#7a3a6c'] : ['#b3a4ff', '#bdb0ff', '#d3c0ff', '#f0ccf0', '#ffd6c9']).map(hex);
      const bayer = [0, 8, 2, 10, 12, 4, 14, 6, 3, 11, 1, 9, 15, 7, 13, 5];
      for (let y = 0; y < H; y++) for (let x = 0; x < W; x++) {
        const v = Math.min(.999, (y / ground) ** 1.5) * (bands.length - 1), i = v | 0;
        set(x, y, bands[Math.min(bands.length - 1, i + (v - i > (bayer[(y % 4) * 4 + x % 4] + .5) / 16 ? 1 : 0))]);
      }
      if (night) for (let i = 0; i < W * H / 420; i++) { const x = rnd() * W | 0, y = rnd() * ground * .8 | 0, c = hex(rnd() > .8 ? '#f6d774' : '#cfc3ff'), big = rnd() > .9; if (behindText(x, y)) continue; set(x, y, c); if (big) stars.push([x, y, rnd() * 60 | 0]); }
      // the big sun or moon behind the heads
      const R = Math.round(Math.min(land.w * .33, land.h * .4)), cx = Math.round(land.x + land.w * .58), cy = Math.round(land.y + land.h * .4), disc = hex(night ? '#e9e0ff' : '#fff1b8'), dim = hex(night ? '#cabdf0' : '#ffe48f');
      land.disc = { x: cx, y: cy, r: R };
      stars = stars.filter(([x, y]) => (x - cx) ** 2 + (y - cy) ** 2 > (R + 3) ** 2);
      for (let y = -R; y <= R; y++) for (let x = -R; x <= R; x++) if (x * x + y * y <= R * R + R * .6) {
        const crater = night && [[-.4, -.3, .2], [.3, .35, .26], [.1, -.55, .12], [-.35, .45, .14]].some(([a, b, c]) => (x - a * R) ** 2 + (y - b * R) ** 2 < (c * R) ** 2);
        const rim = !night && y > R * .2 && (y & 3) === 0; set(cx + x, cy + y, crater || rim ? dim : disc);
      }
    });
    // two rows of hills with broken columns between them; both slide a little with the pointer
    const hill = (set, w, f, c, lit) => { for (let x = 0; x < w; x++) { const t = Math.round(f(x)); for (let y = t; y < H; y++) set(x, y, y < t + 2 ? lit : c); } };
    const c1 = hex(night ? '#33235f' : '#a98ff0'), l1 = hex(night ? '#463278' : '#c0abfa'), c2 = hex(night ? '#231747' : '#7c5ecb'), l2 = hex(night ? '#33235f' : '#9377dd');
    const far = layer(W + FAR * 2, H, (set) => {
      hill(set, W + FAR * 2, (x) => ground - 26 - Math.sin(x / 31 + 1) * 8 - Math.sin(x / 13) * 3, c1, l1);
      const col = hex(night ? '#6a55a8' : '#e9defe'), shade = hex(night ? '#4a3a80' : '#bda9ec');
      const column = (x, h) => { const b = ground - 8; for (let y = b - h; y < b; y++) for (let i = 0; i < 9; i++) if (y > b - h + ((i * 5) % 4)) set(x + i, y, i === 2 || i === 5 || i > 7 ? shade : col); for (let i = -2; i < 11; i++) for (let y = 0; y < 3; y++) set(x + i, b - y, y ? col : shade); };
      if (W > 220) { column(Math.round(W * .06), 24); column(Math.round(W * .15), 13); column(Math.round(W * .41), 18); } else column(8 + FAR, 26);
    });
    const near = layer(W + NEAR * 2, H, (set) => {
      hill(set, W + NEAR * 2, (x) => ground - 9 - Math.sin(x / 22 + 4) * 4 - Math.sin(x / 9) * 1.5, c2, l2);
      for (let i = 0; i < W / 5; i++) { const x = rnd() * (W + NEAR * 2) | 0; for (let y = 1; y < 2 + rnd() * 4; y++) set(x, ground - y, hex(night ? '#2c1f55' : '#5a3f99')); }
    });
    if (!night) for (let i = 0; i < 4; i++) {
      const w = 26 + rnd() * 26 | 0, puffs = [[.25, .62, .2], [.48, .42, .28], [.74, .6, .2], [.5, .72, .4]];
      const c = layer(w, 16, (set) => { for (let y = 0; y < 13; y++) for (let x = 0; x < w; x++) if (puffs.some(([a, b, r]) => ((x - a * w) / (r * w)) ** 2 + ((y - b * 13) / (r * 20)) ** 2 < 1)) set(x, y, hex(y > 9 ? '#cbbdfb' : '#dbd0ff')); });
      clouds.push({ c, x: rnd() * W, y: (W > 220 ? 4 : land.y) + rnd() * land.h * .5 | 0, v: .05 + rnd() * .1 });
    }
    for (let i = 0; i < 10; i++) motes.push({ x: rnd() * W, y: ground - 4 - rnd() * 34, a: rnd() * 6 });
    layers = { sky, far, near };
  }
  const seat = (h) => {
    const w = quiet() ? 0 : 1, a = tick / 9 + h.i * 1.7;
    return { x: Math.round(land.x + 12 + h.fx * (land.w - 28) + (Math.sin(a) * 1.6 + h.lx) * w), y: Math.round(land.y + 12 + h.fy * (land.h - 34) + (Math.cos(a * .8) * 1.4 + h.ly) * w) };
  };
  function neck(h) {
    const s = seat(h), body = land.x + land.w * .72, x0 = body + (h.i - 3) * 6, y0 = ground - 16, x3 = s.x + 6, y3 = s.y + 5;
    const pts = [], n = 70, stop = Math.min(1, h.neck);
    if (stop < .03) return;
    for (let k = 0; k <= n * stop; k++) {
      const t = k / n, u = 1 - t, x1 = x0 + (h.i < 3 ? 4 : 10), y1 = y0 - (y0 - y3) * .75, x2 = x3 + 20, y2 = y3 + 10;
      pts.push([u * u * u * x0 + 3 * u * u * t * x1 + 3 * u * t * t * x2 + t * t * t * x3, u * u * u * y0 + 3 * u * u * t * y1 + 3 * u * t * t * y2 + t * t * t * y3]);
    }
    const dot = (x, y, r) => { for (let j = -r; j <= r; j++) { const w = Math.round(Math.sqrt(r * r + .8 - j * j)); g.fillRect(Math.round(x) - w, Math.round(y) + j, w * 2 + 1, 1); } };
    g.fillStyle = pal.k; pts.forEach(([x, y], k) => { if (k % 2 === 0 || k === pts.length - 1) dot(x, y, 4); });
    pts.forEach(([x, y], k) => { g.fillStyle = (k >> 2) % 3 ? pal.g : pal.G; dot(x, y, 3); });
    pts.forEach(([x, y], k) => { if (k % 2) { g.fillStyle = pal.d; g.fillRect(Math.round(x) + 2, Math.round(y) + 1, 1, 1); } });
    const [x, y] = pts[pts.length - 1];
    if (h.alive) {
      const turned = !quiet() && eye && eye.x > s.x + 14, b = sprite(h.snap && (h.snap >> 1) % 2 ? 'bugshut' : 'bug', turned);
      h.at = { x: Math.round(x) - (turned ? 8 : 18), y: Math.round(y) - 15 }; g.drawImage(b, h.at.x, h.at.y);
    } else { g.fillStyle = pal.k; dot(x, y, 4); g.fillStyle = pal.m; dot(x, y, 3); g.fillStyle = pal.p; dot(x, y, 1); }
  }
  const den = () => ({ x: Math.max(2, land.x - (W > 220 ? 6 : 0)), y: ground + 1 });
  // Out and back: a run along the ground, then a leap. t goes from 0 to 1 at the bite, and to 2 at home.
  function leap() {
    const home = den(), h = fox.goal, to = { x: (h.at?.x ?? seat(h).x) - 28, y: (h.at?.y ?? seat(h).y) + 26 }, out = fox.t <= 1, t = out ? fox.t : 2 - fox.t, off = home.x + (to.x - home.x) * .45;
    if (t < .4) return { x: home.x + (off - home.x) * t / .4, y: home.y, s: 'run' + tick % 4, out };
    const u = (t - .4) / .6; return { x: off + (to.x - off) * u, y: home.y + (to.y - home.y) * Math.sin(u * 1.57), s: out ? (u < .75 ? 'run0' : 'run1') : 'run2', out };
  }
  const spray = (x, y, n, colors, up = 2.4) => { for (let i = 0; i < n; i++) bits.push({ x, y, vx: (Math.random() - .5) * 5, vy: -Math.random() * up - .4, c: pal[colors[i % colors.length]], life: 10 + Math.random() * 14 }); };
  function paint() {
    if (!layers) return;
    const night = isNight(), move = !quiet();
    g.setTransform(1, 0, 0, 1, 0, 0); g.drawImage(layers.sky, 0, 0);
    if (night) for (const [x, y, p] of stars) { const k = (tick + p) % 60; g.fillStyle = k < 6 && move ? '#fff8e7' : '#7463b5'; const r = k < 6 && move ? 2 : 1; g.fillRect(x - r, y, r * 2 + 1, 1); g.fillRect(x, y - r, 1, r * 2 + 1); g.fillStyle = '#fff8e7'; g.fillRect(x, y, 1, 1); }
    if (comet) for (let i = 0; i < 9; i++) { g.fillStyle = i < 3 ? '#fff8e7' : i < 6 ? '#cfc3ff' : '#7463b5'; g.fillRect(Math.round(comet.x - i * 2), Math.round(comet.y - i), 2, 1); }
    for (const c of clouds) g.drawImage(c.c, Math.round(c.x), c.y);
    if (shake && move) g.translate(shake % 2 ? 1 : -1, shake % 3 ? 0 : 1);
    g.drawImage(layers.far, -FAR + Math.round(drift * FAR / 2), 0); g.drawImage(layers.near, -NEAR + Math.round(drift * NEAR), 0);
    [5, 2, 4, 6, 1, 3, 0].forEach((i) => neck(heads[i]));
    const dome = sprite('dome'), up = quiet() ? 24 : Math.min(24, tick * 3); g.drawImage(dome, Math.round(land.x + land.w * .72 - dome.width / 2), ground - up);
    // the ground covers the hydra's lower half
    g.fillStyle = night ? '#0f0a1f' : '#3a2768'; g.fillRect(-2, ground, W + 4, H - ground); g.fillStyle = night ? '#2c1f55' : '#5a3f99'; g.fillRect(-2, ground, W + 4, 2);
    if (move) motes.forEach((m) => { const lit = Math.sin(tick / 9 + m.a) > (night ? .1 : -.4); if (lit) { g.fillStyle = night ? pal.Y : '#fdfcff'; g.fillRect(Math.round(m.x), Math.round(m.y), 1, 1); } });
    const home = den(); let s, x = home.x, y = home.y;
    if (fox.goal) { const at = leap(); s = sprite(at.s, !at.out); x = Math.round(at.x); y = Math.round(at.y); if (!at.out) g.drawImage(sprite('bugdead'), x - 13, y - 22); }
    else if (move && fox.come < 1) { s = sprite('run' + tick % 4); x = Math.round(-56 + (home.x + 56) * fox.come); }
    else { s = sprite(fox.pose); if (party && move) y -= Math.round(Math.abs(Math.sin(tick / 2.2)) * 7); }
    fox.at = { x, y: y - s.height, w: s.width, h: s.height }; g.drawImage(s, x, y - s.height);
    if (fox.pose === 'sleep' && !fox.goal) for (let i = 0; i < 3; i++) if ((tick >> 3) % 4 > i) write(g, 'Z', x + 12 + i * 5, y - 26 - i * 7, night ? '#f3eefb' : pal.k);
    for (const b of bits) { g.fillStyle = b.c; g.fillRect(Math.round(b.x), Math.round(b.y), b.life > 12 ? 2 : 1, b.life > 12 ? 2 : 1); }
    for (const w of words) { const wx = Math.round(Math.min(W - wide(w.s, w.z) - 3, Math.max(2, w.x - wide(w.s, w.z) / 2))), wy = Math.round(w.y); for (const [a, b] of [[-1, 0], [1, 0], [0, -1], [0, 1], [1, 1]]) write(g, w.s, wx + a, wy + b, pal.k, w.z); write(g, w.s, wx, wy, w.c, w.z); }
  }
  let timer = 0;
  const go = () => { if (!timer && seen && !document.hidden && !quiet() && layers) timer = setInterval(step, 66); };
  const halt = () => { clearInterval(timer); timer = 0; };
  function step() {
    if (!seen || document.hidden || quiet() || !hero.offsetWidth) return halt();
    tick++;
    if (shake) shake--;
    if (fox.stop) { fox.stop--; return paint(); }
    // Teumi
    if (fox.come < 1) { fox.come += .07; if (fox.come >= 1) spray(den().x + 40, ground, 8, 'Rwy', 1.4); }
    else if (!fox.goal && fox.queue.length && !(fox.hold > 6)) { fox.goal = fox.queue.shift(); fox.t = 0; fox.hold = 0; if (!fox.goal.alive) fox.goal = null; }
    if (fox.goal) {
      const before = fox.t; fox.t += .1;
      if (before < .4 && fox.t >= .4) spray(leap().x + 14, ground, 6, 'Rwy', 1.6);
      if (before < 1 && fox.t >= 1) {
        const h = fox.goal, at = h.at ?? seat(h); fox.t = 1; fall(h); fox.stop = 2; shake = 7; spray(at.x + 10, at.y + 10, 26, 'gGdG', 4);
        words.push({ s: ['CHOMP!', 'CRUNCH!', 'SNAP!', 'GULP!'][h.i % 4], x: at.x + 10, y: at.y - 6, c: pal.Y, z: 2, life: 16 });
        heads.forEach((x) => { if (x.alive) x.fear = 14; });
      }
      if (before < 1.6 && fox.t >= 1.6) spray(leap().x + 30, ground, 6, 'Rwy', 1.6);
      if (fox.t >= 2) { fox.goal = null; fox.pose = 'chomp'; fox.hold = 26; }
    } else if (fox.hold) { if (!--fox.hold) fox.pose = 'crouch'; }
    else {
      fox.idle++; const all = !heads.some((h) => h.alive), beat = fox.idle % 52;
      fox.pose = fox.glad ? 'happy' : party ? 'happy' : fox.idle > 380 ? 'sleep' : all ? (beat > 49 ? 'blink' : (tick >> 3) % 4 === 1 ? 'wag' : 'sit') : beat > 49 ? 'wink' : (tick >> 3) % 3 === 1 ? 'low' : 'crouch';
      if (fox.glad) fox.glad--;
    }
    // the heads look at the pointer, snap when it comes close, and duck when one of them is eaten
    heads.forEach((h) => {
      if (h.wait) return void h.wait--;
      const want = h.alive ? 1 : .3; h.pull = (h.pull + (want - h.neck) * .2) * .66; h.neck += h.pull; if (Math.abs(want - h.neck) < .005 && Math.abs(h.pull) < .005) { h.neck = want; h.pull = 0; }
      const s = seat(h); let gx = 0, gy = 0;
      if (h.fear) { h.fear--; gx = 6 + (h.fear % 2) * 2; gy = -4; }
      else if (eye) { const dx = eye.x - s.x, dy = eye.y - s.y, d = Math.hypot(dx, dy) || 1, r = Math.min(7, d / 9); gx = dx / d * r; gy = dy / d * r; if (d < 26 && !h.snap && h.alive) h.snap = 8; }
      h.lx += (gx - h.lx) * .3; h.ly += (gy - h.ly) * .3;
      if (h.snap) h.snap--; else if (Math.random() < .006) h.snap = 6;
    });
    drift += ((eye ? 1 - eye.x / W * 2 : 0) - drift) * .12;
    // sky, dust and confetti
    clouds.forEach((c) => { c.x += c.v; if (c.x > W) c.x = -c.c.width; });
    motes.forEach((m) => { m.x += Math.sin(tick / 20 + m.a) * .4; m.y += Math.cos(tick / 27 + m.a * 2) * .2; });
    if (comet) { comet.x += 5; comet.y += 2.5; if (comet.x > W + 20 || comet.y > ground * .7) comet = null; }
    else if (isNight() && Math.random() < .006) comet = { x: land.x + Math.random() * land.w * .5, y: land.y + Math.random() * 14 };
    if (party) { party--; if (party > 20) for (let i = 0; i < 3; i++) bits.push({ x: land.x + Math.random() * land.w, y: land.y, vx: (Math.random() - .5) * .8, vy: 1 + Math.random(), c: pal['gGYFrw'[Math.random() * 6 | 0]], life: 46, light: true }); if (party === 80) words.push({ s: 'ALL SEVEN!', x: land.disc.x, y: land.disc.y, c: pal.Y, z: W > 220 ? 3 : 2, life: 60, slow: true }); }
    bits = bits.filter((b) => { b.x += b.vx; b.y += b.vy; if (!b.light) b.vy += .35; if (b.y > ground) { b.y = ground; b.vx *= .6; b.vy *= -.4; } return --b.life > 0; });
    words = words.filter((w) => { w.y -= w.slow ? .15 : .7; return --w.life > 0; });
    paint();
  }
  const place = (e) => { const r = cv.getBoundingClientRect(); return { x: (e.clientX - r.left) / px, y: (e.clientY - r.top) / px }; };
  const hit = ({ x, y }) => heads.find((h) => h.alive && h.at && x > h.at.x - 2 && x < h.at.x + 26 && y > h.at.y - 2 && y < h.at.y + 24);
  const onFox = ({ x, y }) => !fox.goal && fox.at && x > fox.at.x && x < fox.at.x + fox.at.w && y > fox.at.y && y < fox.at.y + fox.at.h;
  const clear = (e) => !e.target.closest('.pitch > *, .talk, .toys');
  hero.addEventListener('click', (e) => {
    if (!clear(e)) return; const p = place(e), h = hit(p);
    if (h) bite(h); else if (onFox(p)) { fox.idle = 0; fox.hold = 0; fox.glad = 24; hearts(e.clientX, e.clientY - 30); sfx('pet'); }
  });
  hero.addEventListener('pointermove', (e) => { fox.idle = 0; eye = e.pointerType === 'touch' ? null : place(e); hero.style.cursor = clear(e) && (hit(eye ?? place(e)) || onFox(eye ?? place(e))) ? 'pointer' : ''; });
  hero.addEventListener('pointerleave', () => { eye = null; });
  const rest = () => { if (quiet()) { halt(); heads.forEach((h) => { h.neck = h.alive ? 1 : .3; h.wait = 0; }); fox.come = 1; bits = []; words = []; party = 0; comet = null; } paint(); go(); };
  new ResizeObserver(() => { size(); rest(); }).observe(hero);
  new MutationObserver(size).observe(root, { attributeFilter: ['data-theme'] });
  matchMedia('(prefers-color-scheme: dark)').addEventListener('change', size);
  new IntersectionObserver(([e]) => { seen = e.isIntersecting; seen ? go() : halt(); }).observe(hero);
  document.addEventListener('visibilitychange', go); calm.addEventListener('change', rest); addEventListener('still', rest);
  document.fonts?.ready.then(size);
}
