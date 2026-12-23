// The page works without any of these scripts. They add the scene, the toys, the tabs and search.
// The build joins them in this order: base, toys, hunt, run, pages.
const $ = (s, r = document) => r.querySelector(s), $$ = (s, r = document) => [...r.querySelectorAll(s)];
const base = document.currentScript?.dataset.base ?? './';
const single = typeof SEARCH !== 'undefined';
const root = document.documentElement;
const { pal, art } = SPRITES;
const keep = {
  get(k) { try { return localStorage.getItem('teumi-' + k); } catch { return null; } },
  set(k, v) { try { localStorage.setItem('teumi-' + k, v); } catch {} },
};

// Nothing moves by itself when the system asks for less motion, or after "Hold still".
const calm = matchMedia('(prefers-reduced-motion: reduce)');
let still = keep.get('still') === '1';
const quiet = () => calm.matches || still;
root.toggleAttribute('data-still', still);

// ---- sprites ---------------------------------------------------------------
const drawn = {}, GOLD = { f: 'F', F: 'Y', R: 'y' }, FOX = /^(sit|crouch|run|sleep|chomp|blink|happy|wag|low|wink)/;
let gold = keep.get('gold') === '1';
function sprite(name, flip) {
  const coat = gold && FOX.test(name), key = name + (flip ? '<' : '') + (coat ? '$' : '');
  if (drawn[key]) return drawn[key];
  const rows = art[name], c = document.createElement('canvas'); c.width = rows[0].length; c.height = rows.length;
  const g = c.getContext('2d');
  rows.forEach((r, y) => [...r].forEach((ch, x) => { if (ch !== '.') { g.fillStyle = pal[coat ? GOLD[ch] ?? ch : ch]; g.fillRect(flip ? c.width - 1 - x : x, y, 1, 1); } }));
  return drawn[key] = c;
}
function strips() {
  const strip = document.createElement('canvas'); strip.width = 208; strip.height = 32;
  for (let i = 0; i < 4; i++) { const s = sprite('run' + i); strip.getContext('2d').drawImage(s, i * 52 + 52 - s.width, 32 - s.height); }
  root.style.setProperty('--run', `url(${strip.toDataURL()})`);
  root.style.setProperty('--prey', `url(${sprite('bug').toDataURL()})`);
  root.style.setProperty('--gone', `url(${sprite('bugdead').toDataURL()})`);
}
strips();

// Letters for the words inside the drawings, most of them three dots wide. Each digit is one row of dots.
const BROAD = { N: [4, 9, 13, 11, 9, 9], M: [5, 17, 27, 21, 17, 17], W: [5, 17, 17, 21, 27, 17] };
const GLYPHS = { A: 25755, B: 65656, C: 34443, D: 65556, E: 74647, F: 74644, G: 34553, H: 55755, I: 72227, J: 11152, K: 55655, L: 44447, O: 25552, P: 65644, Q: 25563, R: 65655, S: 34216, T: 72222, U: 55557, V: 55552, X: 55255, Y: 55222, Z: 71247, 0: 75557, 1: 26227, 2: 61247, 3: 61216, 4: 55711, 5: 74616, 6: 34652, 7: 71122, 8: 25252, 9: 25316, '!': 22202, '(': 12221, ')': 42224, '.': 2, '+': 2720, '?': 61202 };
const glyph = (ch) => BROAD[ch] ?? [3, ...[...String(GLYPHS[ch] ?? 0).padStart(5, '0')].map(Number)];
const wide = (text, z = 1) => [...text].reduce((w, ch) => w + glyph(ch)[0] + 1, -1) * z;
function write(g, text, x, y, color, z = 1) {
  g.fillStyle = color;
  for (const ch of text) { const [w, ...rows] = glyph(ch); rows.forEach((row, j) => { for (let b = 0; b < w; b++) if (row >> (w - 1 - b) & 1) g.fillRect(x + b * z, y + j * z, z, z); }); x += (w + 1) * z; }
}

// ---- day and night ---------------------------------------------------------
const isNight = () => root.dataset.theme ? root.dataset.theme === 'dark' : matchMedia('(prefers-color-scheme: dark)').matches;
$('#night').onclick = (e) => {
  const flip = () => { root.dataset.theme = isNight() ? 'light' : 'dark'; keep.set('theme', root.dataset.theme); };
  sfx(isNight() ? 'day' : 'night');
  if (!document.startViewTransition || quiet()) return flip();
  const r = e.currentTarget.getBoundingClientRect();
  root.style.setProperty('--vx', r.left + r.width / 2 + 'px'); root.style.setProperty('--vy', r.top + r.height / 2 + 'px');
  root.classList.add('sky'); document.startViewTransition(flip).finished.finally(() => root.classList.remove('sky'));
};

// ---- tabs and copy ---------------------------------------------------------
$$('[role=tablist]').forEach((list) => {
  const tabs = $$('[role=tab]', list);
  const pick = (t, focus) => { tabs.forEach((o) => { const on = o === t; o.setAttribute('aria-selected', on); o.tabIndex = on ? 0 : -1; $('#' + o.getAttribute('aria-controls')).hidden = !on; }); if (focus) t.focus(); list.dispatchEvent(new CustomEvent('pick', { detail: $('#' + t.getAttribute('aria-controls')) })); };
  list.onclick = (e) => { const t = e.target.closest('[role=tab]'); if (t) pick(t); };
  list.onkeydown = (e) => { const d = { ArrowRight: 1, ArrowDown: 1, ArrowLeft: -1, ArrowUp: -1 }[e.key]; if (!d) return; e.preventDefault(); pick(tabs[(tabs.indexOf(document.activeElement) + d + tabs.length) % tabs.length], true); };
});
document.addEventListener('click', async (e) => {
  const b = e.target.closest('.copy'); if (!b) return;
  const text = $('code', b.parentElement).textContent;
  try { await navigator.clipboard.writeText(text); b.textContent = 'Got it'; sfx('copy'); burstAt(b, { n: 12, colors: 'YFyw' }); }
  catch { const r = document.createRange(); r.selectNodeContents($('code', b.parentElement)); const s = getSelection(); s.removeAllRanges(); s.addRange(r); b.textContent = 'Selected'; }
  setTimeout(() => { b.textContent = 'Copy'; }, 1600);
});
