// The small part of Markdown the docs use: headings, paragraphs, lists, tables,
// fenced code, links, bold, code, and notes that start with "> fox:" or "> hydra:".
export const esc = (s) => String(s).replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;');
export const slug = (s) => s.toLowerCase().replace(/`/g, '').replace(/[^a-z0-9]+/g, '-').replace(/^-|-$/g, '');

function inline(s) {
  const code = [];
  s = s.replace(/(`+)(.+?)\1/g, (_, t, c) => { c = c.replace(/\\\|/g, '|').trim(); return `\u0000${code.push(`<code${c.length < 20 ? ' class="nb"' : ''}>${esc(c)}</code>`) - 1}\u0000`; });
  s = esc(s.replace(/\\\|/g, '|'))
    .replace(/\[([^\]]+)\]\(([^)\s]+)\)/g, (_, t, h) => `<a href="${h}">${t}</a>`)
    .replace(/\*\*(.+?)\*\*/g, '<strong>$1</strong>');
  return s.replace(/\u0000(\d+)\u0000/g, (_, i) => code[i]);
}
const cells = (l) => l.trim().replace(/^\||\|$/g, '').split(/(?<!\\)\|/).map((c) => c.trim());
const plain = (h) => h.replace(/<[^>]+>/g, '').replace(/&lt;/g, '<').replace(/&gt;/g, '>').replace(/&quot;/g, '"').replace(/&amp;/g, '&');

export function markdown(md) {
  const L = md.trim().split('\n'), out = [], heads = [], seen = new Set();
  let i = 0;
  while (i < L.length) {
    const l = L[i];
    if (!l.trim()) { i++; continue; }
    let m;
    if ((m = l.match(/^```(\w*)\s*(.*)$/))) {
      const body = []; i++;
      while (i < L.length && !L[i].startsWith('```')) body.push(L[i++]);
      if (i++ >= L.length) throw new Error('a code block is never closed');
      const text = body.join('\n');
      out.push(`<figure class="code">${m[2] ? `<figcaption>${esc(m[2])}</figcaption>` : ''}<button type="button" class="copy">Copy</button><pre tabindex="0"><code>${esc(text)}</code></pre></figure>`);
    } else if ((m = l.match(/^(##|###) (.+)$/))) {
      let id = slug(m[2]), n = 2; while (seen.has(id)) id = `${slug(m[2])}-${n++}`; seen.add(id);
      if (m[1] === '##') heads.push({ id, text: plain(inline(m[2])) });
      out.push(`<h${m[1].length} id="${id}">${inline(m[2])}</h${m[1].length}>`); i++;
    } else if (l.startsWith('|')) {
      const rows = []; while (i < L.length && L[i].startsWith('|')) rows.push(cells(L[i++]));
      const [head, , ...rest] = rows;
      out.push(`<div class="scroll"><table><thead><tr>${head.map((c) => `<th>${inline(c)}</th>`).join('')}</tr></thead><tbody>${rest.map((r) => `<tr>${r.map((c, k) => `<td data-l="${esc(head[k])}">${inline(c)}</td>`).join('')}</tr>`).join('')}</tbody></table></div>`);
    } else if (l.startsWith('> ')) {
      const b = []; while (i < L.length && L[i].startsWith('>')) b.push(L[i++].slice(1).trim());
      const t = b.join(' ').match(/^(fox|hydra): (.*)$/); if (!t) throw new Error('a note starts with "fox:" or "hydra:"');
      out.push(`<aside class="note ${t[1]}">${t[1] === 'fox' ? '{{art:mark:5}}' : '{{art:bug:2}}'}<p>${inline(t[2])}</p></aside>`);
    } else if ((m = l.match(/^(-|\d+\.) /))) {
      const tag = m[1] === '-' ? 'ul' : 'ol', items = [];
      while (i < L.length && (/^(-|\d+\.) /.test(L[i]) || /^ {2,}\S/.test(L[i]))) {
        if (/^ /.test(L[i])) items[items.length - 1] += ' ' + L[i].trim(); else items.push(L[i].replace(/^(-|\d+\.) /, ''));
        i++;
      }
      out.push(`<${tag}>${items.map((x) => `<li>${inline(x)}</li>`).join('')}</${tag}>`);
    } else {
      const p = []; while (i < L.length && L[i].trim() && !/^(```|##|\||> |- |\d+\. )/.test(L[i])) p.push(L[i++].trim());
      out.push(`<p>${inline(p.join(' '))}</p>`);
    }
  }
  const html = out.join('\n');
  return { html, heads, text: plain(html.replace(/\{\{art:[^}]+\}\}/g, '').replace(/<button[^>]*>Copy<\/button>/g, '').replace(/<\/(p|li|td|th|h2|h3|pre)>/g, ' ')).replace(/\s+/g, ' ') };
}
