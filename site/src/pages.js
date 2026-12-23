// ---- docs: the fox runs along the top as you read ----------------------------
function chase() {
  const c = $$('.chase').find((x) => x.offsetParent); if (!c) return;
  const long = root.scrollHeight - innerHeight, at = long > 40 ? Math.min(1, scrollY / long) : 1;
  c.style.setProperty('--at', at.toFixed(4)); c.style.setProperty('--f', calm.matches ? 0 : Math.floor(scrollY / 28) % 4); 
  if (at > .985 !== c.classList.contains('caught')) { c.classList.toggle('caught'); if (at > .985 && long > 40) { burstAt($('.prey', c), { n: 16, spread: 60 }); sfx('bite'); } }
}
addEventListener('scroll', chase, { passive: true }); addEventListener('resize', chase);
const openMenu = matchMedia('(min-width: 981px)'), setMenu = () => $$('.menu').forEach((m) => { m.open = openMenu.matches; });
openMenu.addEventListener('change', setMenu); setMenu();

// ---- the three jobs type themselves out ----------------------------------------
{
  const term = $('.term'); let run = 0;
  const wait = (ms) => new Promise((r) => setTimeout(r, ms));
  // The words are always in the page and keep their place; they are only see-through until their turn.
  const type = async (job) => {
    const me = ++run, rows = [...job.children];
    $$('.typing', term).forEach((x) => { x.textContent = x.textContent; x.classList.remove('typing'); });
    $$('.soon', term).forEach((x) => x.classList.remove('soon'));
    if (quiet()) return;
    rows.forEach((r) => r.classList.add('soon'));
    for (const r of rows) {
      await wait(r.matches('.you') ? 500 : r.matches('.ok') ? 420 : r.matches('.cut, .add') ? 120 : 650); if (me !== run) return;
      if (quiet()) return rows.forEach((x) => x.classList.remove('soon'));
      if (r.matches('.you')) {
        const text = r.textContent, head = document.createTextNode(''), rest = document.createElement('span'); rest.className = 'see'; rest.textContent = text; r.replaceChildren(head, rest); r.classList.remove('soon'); r.classList.add('typing');
        for (let i = 2; i < text.length; i += 2) { head.data = text.slice(0, i); rest.textContent = text.slice(i); await wait(34); if (me !== run) return; }
        r.textContent = text; r.classList.remove('typing');
      }
      r.classList.remove('soon');
    }
  };
  if (term) {
    const open = () => $$('[role=tabpanel]', term).find((p) => !p.hidden);
    $('.jobs').addEventListener('pick', (e) => type(e.detail)); $('#again').onclick = () => type(open());
    new IntersectionObserver(([e], me) => { if (e.isIntersecting) { me.disconnect(); type(open()); } }, { threshold: .35 }).observe(term);
  }
}

// ---- pictures of the app: play the recording, and start with the narrow one on a phone ------
$$('[data-film]').forEach((b) => {
  const frame = $('.frame', b.closest('figure')); let back, n = 0; b.hidden = false;
  const stop = () => { clearTimeout(back); frame.classList.remove('film'); $('.reel', frame)?.remove(); b.textContent = n ? 'Watch it again' : 'Watch it'; };
  b.onclick = () => {
    if (frame.classList.contains('film')) return stop();
    const reel = new Image(); reel.className = 'reel'; reel.alt = 'A recording of the job, from the request to the answer';
    reel.onload = () => { stop(); n++; frame.append(reel); frame.classList.add('film'); b.textContent = 'Stop'; back = setTimeout(stop, 14000); };
    reel.src = b.dataset.film + (b.dataset.film.startsWith('data:') ? '' : '?' + n);
  };
});
if (innerWidth < 700) $('#tab-shot-narrow')?.click();

// ---- "Sniff one out": the light hops around the long list and stops on something -------
{
  const go = $('#sniff'), all = $$('.more li'); let busy;
  if (go) go.onclick = () => {
    clearTimeout(busy); let left = quiet() ? 1 : 12;
    const hop = () => {
      const last = $('.more li.found'), pick = all.filter((x) => x !== last)[Math.random() * (all.length - 1) | 0]; last?.classList.remove('found'); pick.classList.add('found');
      if (--left) { sfx('land'); busy = setTimeout(hop, 60 + (12 - left) * 14); return; }
      pick.scrollIntoView({ block: 'nearest', behavior: quiet() ? 'auto' : 'smooth' }); sfx('pet'); burstAt($('code, b', pick), { n: 14, colors: 'YFyw', spread: 60 });
    };
    hop();
  };
}

// ---- the race: bars grow when they come into view ---------------------------------
{
  const race = $('.race');
  if (race) { race.classList.add('ready'); new IntersectionObserver(([e], me) => { if (e.isIntersecting) { me.disconnect(); race.classList.add('off'); } }, { threshold: .4 }).observe(race); }
}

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
