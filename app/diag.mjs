// Temporary: where the parts of the form's card are.
import { createRequire } from 'node:module';
const require = createRequire(import.meta.url);
const T = require('./web-test.js');
const { chromium } = require('playwright');
const set = (v) => '```teumi-ui\n' + JSON.stringify({ type: 'form', ...v }) + '\n```';
const content = 'First:\n\n' + set({ title: 'Where', submit_label: 'Use these', fields: [
  { name: 'env', label: 'Environment', kind: 'select', options: ['dev', 'prod'] }, { name: 'copies', label: 'Copies', kind: 'number' }] })
  + '\n\n' + set({ title: 'Alerts', fields: [{ name: 'who', label: 'Who hears of it?', kind: 'text' }] });
const ws = await T.startWsServer({ quiet: true, events: [{ type: 'task', text: 'deploy it' }, { type: 'message', parent_id: null, message: { role: 'assistant', content } }] });
const site = await T.startSite(await T.freePort(), T.newSiteState('off'));
const browser = await chromium.launch({ args: ['--no-sandbox'] });
for (const [w, h] of [[1000, 800], [390, 844]]) {
  const page = await browser.newPage({ viewport: { width: w, height: h } });
  await page.goto(`${site.base}/?url=${encodeURIComponent(ws.url)}&session=${T.SESSION}`);
  await page.waitForFunction(() => document.body.innerText.includes('answered'), null, { timeout: 30000 });
  await page.waitForTimeout(800);
  const out = await page.evaluate(() => {
    const r = (e) => { const b = e.getBoundingClientRect(); const s = getComputedStyle(e); return `${Math.round(b.left)},${Math.round(b.top)} ${Math.round(b.width)}x${Math.round(b.height)} f=${s.flexGrow}/${s.flexShrink}/${s.flexBasis} o=${s.overflowY} mh=${s.minHeight}/${s.maxHeight} p=${s.position} d=${s.display}`; };
    const up = (e) => { const l = []; for (; e && e !== document.body; e = e.parentElement) l.push(r(e)); return l; };
    const radio = document.querySelector('[role=radio]');
    const leaf = (t) => [...document.querySelectorAll('*')].find((e) => !e.children.length && e.textContent.trim() === t);
    return { radio: up(radio), send: up(leaf('Use these')).slice(0, 4), box: r([...document.querySelectorAll('textarea,input:not([type=file])')].pop()), fields: [...document.querySelectorAll('textarea,input:not([type=file])')].map(r) };
  });
  const say = (name, list) => console.log(`::error title=${w} ${name}::` + list.join('%0A'));
  say('radio', out.radio); say('send', out.send); say('fields', out.fields);
  await page.close();
}
await browser.close(); ws.close(); site.close(); process.exit(0);
