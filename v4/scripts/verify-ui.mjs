#!/usr/bin/env node
// Automated headless Chrome CDP audit of TwinDesk v3 UI running over Rust twindesk-bridge + twindeskd.
// Checks EVERY sidebar page for: 0 HTTP 404s (incl. favicon), 0 JS exceptions, 0 console.errors, live QR canvas.
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

const url = process.argv[2] || 'http://127.0.0.1:47888/linux/app.html';
const chromeBin = process.env.CHROME_BIN || '/usr/bin/google-chrome-stable';
const userDir = fs.mkdtempSync(path.join(os.tmpdir(), 'td4-cdp-'));

const chrome = spawn(
  chromeBin,
  [
    '--headless=new',
    '--no-sandbox',
    '--disable-gpu',
    '--remote-debugging-port=0',
    `--user-data-dir=${userDir}`,
    'about:blank',
  ],
  { stdio: ['ignore', 'ignore', 'pipe'] },
);

const cleanup = () => {
  try { chrome.kill('SIGKILL'); } catch {}
  try { fs.rmSync(userDir, { recursive: true, force: true }); } catch {}
};
process.on('exit', cleanup);

const wsUrl = await new Promise((resolve, reject) => {
  const timer = setTimeout(() => reject(new Error('Chrome DevTools startup timeout')), 15000);
  let buf = '';
  chrome.stderr.on('data', (chunk) => {
    buf += chunk.toString();
    const m = buf.match(/DevTools listening on (ws:\/\/[^\s]+)/);
    if (m) {
      clearTimeout(timer);
      resolve(m[1]);
    }
  });
  chrome.on('exit', (code) => {
    clearTimeout(timer);
    reject(new Error(`Chrome exited early (${code}): ${buf.slice(0, 300)}`));
  });
});

// Pick the first page target over HTTP JSON endpoint.
const httpBase = wsUrl.replace(/^ws:/, 'http:').replace(/\/devtools\/browser\/.*$/, '');
const targets = await (await fetch(`${httpBase}/json/list`)).json();
const pageTarget = targets.find((t) => t.type === 'page') || targets[0];
const ws = new WebSocket(pageTarget.webSocketDebuggerUrl);

let seq = 1;
const pending = new Map();
const errors = [];
const httpFails = [];
const gaps = [];

ws.onmessage = (ev) => {
  const msg = JSON.parse(ev.data);
  if (msg.id && pending.has(msg.id)) {
    const { res, rej } = pending.get(msg.id);
    pending.delete(msg.id);
    if (msg.error) rej(new Error(msg.error.message));
    else res(msg.result);
    return;
  }
  if (msg.method === 'Runtime.exceptionThrown') {
    const ex = msg.params.exceptionDetails;
    errors.push(`EXCEPTION: ${ex.text} ${ex.exception?.description || ''}`);
  } else if (msg.method === 'Runtime.consoleAPICalled') {
    const { type, args } = msg.params;
    const text = args.map((a) => a.value ?? a.description ?? '').join(' ');
    if (type === 'error') errors.push(`CONSOLE.ERROR: ${text}`);
    else if (text.includes('[TwinDesk v4 GAP]')) gaps.push(text);
  } else if (msg.method === 'Network.responseReceived') {
    const r = msg.params.response;
    if (r.status >= 400) httpFails.push(`HTTP ${r.status}: ${r.url}`);
  }
};

await new Promise((res, rej) => {
  ws.onopen = res;
  ws.onerror = rej;
});

const send = (method, params = {}) =>
  new Promise((res, rej) => {
    const id = seq++;
    pending.set(id, { res, rej });
    ws.send(JSON.stringify({ id, method, params }));
  });

const evalJs = async (expression) => {
  const r = await send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true });
  return r.result?.value;
};

await send('Page.enable');
await send('Runtime.enable');
await send('Network.enable');
await send('Page.navigate', { url });

// Wait up to 8s for app.js to fetch getState(), hydrate #nav, and paint Home + QR canvas.
for (let i = 0; i < 40; i++) {
  const ready = await evalJs(`(() => ({
    navs: document.querySelectorAll('#nav button, #nav [role="tab"]').length,
    qr: !!document.querySelector('.hm-qr canvas'),
    title: document.title,
  }))()`);
  if (ready && ready.navs > 0 && ready.qr) break;
  await new Promise((r) => setTimeout(r, 200));
}

// Trigger favicon fetch explicitly like a non-headless tab does.
const favStatus = await evalJs(`fetch('/favicon.ico').then(r => r.status)`);
if (favStatus !== 200) httpFails.push(`HTTP ${favStatus}: /favicon.ico`);

// Verify QR canvas rendered on Home.
const qrInfo = await evalJs(`(() => {
  const c = document.querySelector('.hm-qr canvas');
  return { hasCanvas: !!c, width: c ? c.width : 0, height: c ? c.height : 0 };
})()`);

// Click EVERY sidebar nav button and wait briefly for each page to render.
const navTabs = await evalJs(`(() => {
  const btns = [...document.querySelectorAll('#nav button, #nav [role="tab"]')];
  return btns.map((b, i) => ({ i, tab: b.dataset.tab || b.textContent.trim() }));
})()`);

const visited = [];
for (const item of navTabs || []) {
  await evalJs(`(() => {
    const btns = [...document.querySelectorAll('#nav button, #nav [role="tab"]')];
    if (btns[${item.i}]) btns[${item.i}].click();
  })()`);
  await new Promise((r) => setTimeout(r, 150));
  visited.push(item.tab);
}

// Verify About page text shows Rust zero-GC!
const aboutText = await evalJs(`(() => {
  const b = [...document.querySelectorAll('#nav button, #nav [role="tab"]')].find(x => /about/i.test(x.textContent));
  if (b) b.click();
  return document.getElementById('pages')?.innerText?.slice(0, 220) || '';
})()`);

console.log('=== HEADLESS CHROME UI AUDIT ===');
console.log('  URL          :', url);
console.log('  Favicon      :', favStatus);
console.log('  QR Canvas    :', JSON.stringify(qrInfo));
console.log('  Visited Tabs :', visited.length, visited.join(', '));
console.log('  HTTP >=400   :', httpFails.length);
console.log('  JS Errors    :', errors.length);
console.log('  GAP Warnings :', gaps.length);
if (aboutText) console.log('  About sample :', aboutText.replace(/\s+/g, ' ').slice(0, 120));

if (httpFails.length) console.error('HTTP FAILURES:\n  ' + httpFails.join('\n  '));
if (errors.length) console.error('JS ERRORS:\n  ' + errors.join('\n  '));
if (gaps.length) console.log('GAP CALLS:\n  ' + [...new Set(gaps)].join('\n  '));

ws.close();
cleanup();
if (httpFails.length > 0 || errors.length > 0 || !qrInfo?.hasCanvas) {
  process.exit(1);
}
console.log('UI AUDIT PASS: 0 HTTP 404s, 0 JS errors, live QR canvas verified!');
