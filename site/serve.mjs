#!/usr/bin/env node
// Builds the site, serves it on this computer only, and rebuilds when a file changes.
import { createServer } from 'node:http';
import { readFile } from 'node:fs/promises';
import { watch } from 'node:fs';
import { spawn } from 'node:child_process';
import { dirname, extname, join, normalize, sep } from 'node:path';
import { fileURLToPath } from 'node:url';
import { build } from './build.mjs';

const here = dirname(fileURLToPath(import.meta.url)), dist = join(here, 'dist');
const TYPES = { '.html': 'text/html; charset=utf-8', '.css': 'text/css', '.js': 'text/javascript', '.json': 'application/json', '.png': 'image/png', '.webp': 'image/webp', '.woff2': 'font/woff2', '.txt': 'text/plain; charset=utf-8', '.xml': 'application/xml' };
build();

const server = createServer(async (req, res) => {
  let path;
  try { path = normalize(decodeURIComponent(new URL(req.url, 'http://x').pathname)); } catch { path = '/404.html'; }
  if (path.endsWith(sep)) path += 'index.html';
  const file = join(dist, path);
  try {
    if (!file.startsWith(dist + sep)) throw 0;
    const body = await readFile(file);
    res.writeHead(200, { 'content-type': TYPES[extname(file)] || 'application/octet-stream', 'cache-control': 'no-store' }).end(body);
  } catch (e) {
    if (e?.code === 'EISDIR') return res.writeHead(302, { location: path + '/' }).end();
    res.writeHead(404, { 'content-type': TYPES['.html'] }).end(await readFile(join(dist, '404.html')).catch(() => 'Not found'));
  }
});
let port = Number(process.env.PORT) || 4242;
server.on('error', (e) => { if (e.code !== 'EADDRINUSE' || process.env.PORT) throw e; server.listen(++port, '127.0.0.1'); });
server.on('listening', () => {
  const url = `http://localhost:${port}`;
  console.log(`Teumi's site is on ${url}\nIt rebuilds when you save; reload the page to see it. Ctrl+C stops it.`);
  if (process.argv.includes('--open') && process.platform === 'darwin') spawn('open', [url], { stdio: 'ignore' });
});
server.listen(port, '127.0.0.1');

let timer;
watch(join(here, 'src'), { recursive: true }, () => {
  clearTimeout(timer);
  timer = setTimeout(() => { try { build(); console.log('rebuilt'); } catch (e) { console.error('not rebuilt: ' + e.message); } }, 80);
});
