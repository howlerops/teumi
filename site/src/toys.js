// ---- sound: off until someone turns it on -----------------------------------
let loud = keep.get('sound') === '1', speaker;
// wave, from Hz, to Hz, seconds, starts at
const TUNES = {
  bite: [['square', 320, 90, .08, 0], ['sawtooth', 120, 45, .14, .06]], jump: [['square', 220, 520, .1, 0]], land: [['triangle', 120, 60, .06, 0]],
  hiss: [['sawtooth', 90, 70, .12, 0]], pet: [['triangle', 520, 660, .09, 0], ['triangle', 660, 880, .12, .1]], copy: [['square', 660, 660, .05, 0], ['square', 990, 990, .07, .06]],
  crack: [['square', 700, 200, .05, 0]], egg: [['square', 440, 440, .07, 0], ['square', 554, 554, .07, .08], ['square', 659, 659, .07, .16], ['square', 880, 880, .16, .24]],
  win: [['square', 523, 523, .1, 0], ['square', 659, 659, .1, .11], ['square', 784, 784, .1, .22], ['square', 1047, 1047, .3, .33]],
  lose: [['square', 330, 300, .14, 0], ['square', 247, 220, .14, .15], ['square', 165, 90, .32, .3]], day: [['triangle', 330, 660, .25, 0]], night: [['triangle', 660, 330, .25, 0]],
};
function sfx(name) {
  if (!loud) return;
  try {
    speaker ??= new AudioContext(); speaker.resume();
    for (const [wave, from, to, long, at] of TUNES[name]) {
      const o = speaker.createOscillator(), v = speaker.createGain(), t = speaker.currentTime + at;
      o.type = wave; o.frequency.setValueAtTime(from, t); o.frequency.exponentialRampToValueAtTime(to, t + long);
      v.gain.setValueAtTime(.05, t); v.gain.exponentialRampToValueAtTime(.001, t + long);
      o.connect(v).connect(speaker.destination); o.start(t); o.stop(t + long);
    }
  } catch {}
}

// ---- bits that fly off things, and the little sign at the bottom ----------------
function burst(x, y, { n = 14, colors = 'gGd', size = 6, spread = 90 } = {}) {
  if (quiet() || !Element.prototype.animate) return;
  for (let i = 0; i < n; i++) {
    const b = document.createElement('i'), a = Math.random() * 6.28, r = spread * (.4 + Math.random() * .6), dx = Math.cos(a) * r, dy = Math.sin(a) * r - spread * .5;
    b.className = 'crumb'; b.style.cssText = `left:${x}px;top:${y}px;width:${size}px;height:${size}px;background:${pal[colors[i % colors.length]]}`;
    document.body.append(b);
    b.animate([{ transform: 'none' }, { transform: `translate(${dx}px,${dy}px)`, offset: .5 }, { transform: `translate(${dx * 1.35}px,${dy + spread * 1.4}px)`, opacity: 0 }], { duration: 500 + Math.random() * 300, easing: 'steps(12)' }).onfinish = () => b.remove();
  }
}
const burstAt = (el, o) => { const r = el.getBoundingClientRect(); burst(r.left + r.width / 2, r.top + r.height / 2, o); };
let sign;
function toast(text, name) {
  $('.toast')?.remove(); clearTimeout(sign);
  const t = document.createElement('div'), p = document.createElement('p'); t.className = 'toast'; t.setAttribute('role', 'status'); p.textContent = text;
  document.body.append(t); t.append(picture(name, 3), p); sign = setTimeout(() => t.remove(), 6500);
}
function picture(name, z, flip) { const c = document.createElement('canvas'), s = sprite(name, flip); c.width = s.width; c.height = s.height; c.style.width = s.width * z + 'px'; c.getContext('2d').drawImage(s, 0, 0); return c; }

// ---- Teumi, out of the den --------------------------------------------------
// Follows the pointer (or the last tap), sits when it gets there, and falls asleep if nothing happens.
const pet = { on: false, x: 0, y: 0, tx: 0, ty: 0, pose: 'sit', left: false, idle: 0, glad: 0, last: 0 };
{
  let el, g, z;
  const spot = () => { try { return JSON.parse(sessionStorage.getItem('teumi-spot')); } catch { return null; } };
  const save = () => { try { sessionStorage.setItem('teumi-spot', JSON.stringify(pet.on ? [Math.round(pet.x), Math.round(pet.y)] : null)); } catch {} };
  const fit = () => { pet.tx = Math.max(30 * z, Math.min(innerWidth - 30 * z, pet.tx)); pet.ty = Math.max(110, Math.min(innerHeight - 6, pet.ty)); };
  const show = () => {
    const s = sprite(pet.pose, pet.left); g.clearRect(0, 0, 56, 48); g.drawImage(s, Math.round(28 - s.width / 2), 48 - s.height);
    if (pet.pose === 'sleep') for (let i = 0; i < 3; i++) if ((pet.idle / 700 | 0) % 4 > i) write(g, 'Z', 38 + i * 5, 24 - i * 7, isNight() ? '#f3eefb' : pal.k);
    el.style.transform = `translate(${Math.round(pet.x) - 28 * z}px,${Math.round(pet.y) - 48 * z}px)`;
  };
  const frame = (now) => {
    if (!pet.on) return;
    const dt = Math.min(50, now - pet.last); pet.last = now;
    const dx = pet.tx - pet.x, dy = pet.ty - pet.y, far = Math.hypot(dx, dy);
    if (!quiet() && far > (pet.running ? 8 : 90)) {
      const step = Math.min(far, dt * Math.min(.75, .3 + far / 900)); pet.x += dx / far * step; pet.y += dy / far * step;
      if (Math.abs(dx) > 6) pet.left = dx < 0;
      pet.running = true; pet.idle = pet.glad = 0; pet.pose = 'run' + (now / 85 | 0) % 4;
    } else {
      if (pet.running) { pet.running = false; save(); }
      pet.idle += dt; pet.glad = Math.max(0, pet.glad - dt); pet.left = false;
      const beat = pet.idle % 3600;
      pet.pose = quiet() ? (pet.glad ? 'happy' : 'sit') : pet.glad ? 'happy' : pet.idle > 11000 ? 'sleep' : beat > 3400 ? 'blink' : (pet.idle / 420 | 0) % 5 === 1 ? 'wag' : 'sit';
    }
    show(); requestAnimationFrame(frame);
  };
  pet.go = (on, from) => {
    if (pet.on === on) return; pet.on = on; root.toggleAttribute('data-out', on);
    if (!on) { el.remove(); save(); return; }
    z = innerWidth < 700 ? 1 : 2;
    if (!el) {
      el = document.createElement('button'); el.type = 'button'; el.className = 'pet'; el.setAttribute('aria-label', 'Pet Teumi');
      const c = document.createElement('canvas'); c.width = 56; c.height = 48; g = c.getContext('2d'); el.append(c);
      el.onclick = () => { pet.idle = 0; pet.glad = 1500; sfx('pet'); hearts(pet.x, pet.y - 34 * z); };
    }
    el.style.width = 56 * z + 'px'; el.style.height = 48 * z + 'px';
    [pet.x, pet.y] = from ?? [innerWidth - 80, innerHeight - 20]; pet.tx = pet.x; pet.ty = pet.y; fit(); pet.x = pet.tx; pet.y = pet.ty;
    if (!spot()) { pet.tx = innerWidth * .6; pet.ty = innerHeight * .75; }
    pet.idle = 0; pet.last = performance.now(); document.body.append(el); save(); requestAnimationFrame(frame);
  };
  const aim = (e) => { if (!pet.on || e.target.closest?.('.pet')) return; pet.tx = e.clientX + 34 * z; pet.ty = e.clientY + 52 * z; fit(); };
  addEventListener('pointermove', aim, { passive: true }); addEventListener('pointerdown', aim, { passive: true });
  addEventListener('resize', () => { if (pet.on) { pet.tx = pet.x; pet.ty = pet.y; fit(); } });
  pet.back = () => { const s = spot(); if (s) pet.go(true, s); };
}
function hearts(x, y) {
  if (quiet() || !Element.prototype.animate) return;
  for (let i = 0; i < 4; i++) { const c = picture('heart', 3); c.className = 'crumb'; c.style.left = x - 40 + i * 20 + 'px'; c.style.top = y + 'px'; document.body.append(c); c.animate([{ transform: 'none' }, { transform: `translateY(${-50 - i % 2 * 26}px)`, opacity: 0 }], { duration: 900, delay: i * 90, easing: 'steps(9)', fill: 'backwards' }).onfinish = () => c.remove(); }
}

// ---- the switches: sound, hold still, let Teumi out ------------------------------
const toys = () => $$('[data-toy]').forEach((b) => b.setAttribute('aria-pressed', { sound: loud, still, out: pet.on }[b.dataset.toy]));
document.addEventListener('click', (e) => {
  const b = e.target.closest('[data-toy]'); if (!b) return;
  if (b.dataset.toy === 'sound') { loud = !loud; keep.set('sound', loud ? 1 : 0); sfx('copy'); }
  if (b.dataset.toy === 'still') { still = !still; keep.set('still', still ? 1 : 0); root.toggleAttribute('data-still', still); dispatchEvent(new Event('still')); }
  if (b.dataset.toy === 'out') { const r = b.getBoundingClientRect(); pet.go(!pet.on, [r.left + r.width / 2, r.bottom]); if (pet.on) sfx('pet'); }
  toys();
});
pet.back(); toys();

// ---- seven eggs, hidden in the docs ----------------------------------------------
{
  const found = new Set((keep.get('eggs') ?? '').split(',').filter(Boolean)), all = $$('.egg'), TOTAL = 7;
  const tally = () => { const c = $('#eggs'); c.hidden = !found.size; c.textContent = `Eggs: ${found.size} of ${TOTAL}`; };
  all.forEach((b) => {
    const draw = (n) => b.replaceChildren(picture(n, 3)); b.hidden = false; draw(found.has(b.dataset.egg) ? 'crack' : 'shell');
    b.onclick = () => {
      if (found.has(b.dataset.egg)) return burstAt(b, { n: 5, colors: 'Gw' });
      found.add(b.dataset.egg); keep.set('eggs', [...found].join()); draw('crack'); burstAt(b, { n: 18, colors: 'gGdw' }); tally();
      const left = TOTAL - found.size;
      if (left > 0) { sfx('egg'); toast(found.size === 1 ? 'A hydra egg, and it never hatched. Six more are hidden in the docs.' : `Egg ${found.size} of ${TOTAL}. ${left === 1 ? 'One more.' : left + ' to go.'}`, 'crack'); }
      else { sfx('win'); gold = true; keep.set('gold', 1); strips(); pet.go(true); toys(); toast('All seven. The hydra is out of eggs, and Teumi has a gold coat now.', 'happy'); }
    };
  });
  tally();
  const lost = $('.lost img'); let taps = 0;
  if (lost) { lost.style.cursor = 'pointer'; lost.onclick = () => { sfx('crack'); burstAt(lost, { n: 8 + taps * 6 }); if (++taps > 2) { lost.replaceWith(picture('bug', 8)); $('.lost h1').textContent = 'Now you\u2019ve done it'; sfx('hiss'); } else lost.animate?.([{ transform: 'rotate(-6deg)' }, { transform: 'rotate(6deg)' }, { transform: 'none' }], { duration: 260, easing: 'steps(3)' }); }; }
}
