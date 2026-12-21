#!/usr/bin/env bun
// Automated headless Chrome CDP audit of TwinDesk v3 UI running over Rust twindesk-bridge + twindeskd.
// Zero Node/npm dependencies — runs natively on Bun TypeScript.
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

const url = Bun.argv[2] || 'http://127.0.0.1:47888/linux/app.html';
const chromeBin = process.env.CHROME_BIN || '/usr/bin/google-chrome-stable';
const userDir = fs.mkdtempSync(path.join(os.tmpdir(), 'td4-cdp-'));

const chrome = Bun.spawn(
  [
    chromeBin,
    '--headless=new',
    '--no-sandbox',
    '--disable-gpu',
    '--remote-debugging-port=0',
    `--user-data-dir=${userDir}`,
    'about:blank',
  ],
  { stdin: 'ignore', stdout: 'ignore', stderr: 'pipe' },
);

const cleanup = () => {
  try { chrome.kill(9); } catch {}
  try { fs.rmSync(userDir, { recursive: true, force: true }); } catch {}
};

async function readDevToolsUrl(stream: ReadableStream<Uint8Array>): Promise<string> {
  const reader = stream.getReader();
  const dec = new TextDecoder();
  let buf = '';
  const deadline = Date.now() + 15000;
  while (Date.now() < deadline) {
    const { value, done } = await reader.read();
    if (done) break;
    buf += dec.decode(value, { stream: true });
    const m = buf.match(/DevTools listening on (ws:\/\/[^\s]+)/);
    if (m) {
      reader.releaseLock();
      return m[1];
    }
  }
  throw new Error(`Chrome DevTools startup timeout: ${buf.slice(0, 300)}`);
}

try {
  const wsUrl = await readDevToolsUrl(chrome.stderr);
  const httpBase = wsUrl.replace(/^ws:/, 'http:').replace(/\/devtools\/browser\/.*$/, '');
  const targets = (await (await fetch(`${httpBase}/json/list`)).json()) as Array<{
    type: string;
    webSocketDebuggerUrl: string;
  }>;
  const pageTarget = targets.find((t) => t.type === 'page') || targets[0];
  const ws = new WebSocket(pageTarget.webSocketDebuggerUrl);

  let seq = 1;
  const pending = new Map<number, { res: (v: any) => void; rej: (e: Error) => void }>();
  const errors: string[] = [];
  const httpFails: string[] = [];
  const gaps: string[] = [];

  ws.onmessage = (ev) => {
    const msg = JSON.parse(String(ev.data));
    if (msg.id && pending.has(msg.id)) {
      const { res, rej } = pending.get(msg.id)!;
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
      const text = args.map((a: any) => a.value ?? a.description ?? '').join(' ');
      if (type === 'error') errors.push(`CONSOLE.ERROR: ${text}`);
      else if (text.includes('[TwinDesk v4 GAP]')) gaps.push(text);
    } else if (msg.method === 'Network.responseReceived') {
      const r = msg.params.response;
      if (r.status >= 400) httpFails.push(`HTTP ${r.status}: ${r.url}`);
    }
  };

  await new Promise<void>((res, rej) => {
    ws.onopen = () => res();
    ws.onerror = () => rej(new Error('CDP WebSocket error'));
  });

  const send = (method: string, params: Record<string, unknown> = {}) =>
    new Promise<any>((res, rej) => {
      const id = seq++;
      pending.set(id, { res, rej });
      ws.send(JSON.stringify({ id, method, params }));
    });

  const evalJs = async (expression: string) => {
    const r = await send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true });
    return r.result?.value;
  };

  await send('Page.enable');
  await send('Runtime.enable');
  await send('Network.enable');
  await send('Page.navigate', { url });

  for (let i = 0; i < 40; i++) {
    const ready = await evalJs(`(() => ({
      navs: document.querySelectorAll('#nav button, #nav [role="tab"]').length,
      qr: !!document.querySelector('.hm-qr canvas'),
    }))()`);
    if (ready && ready.navs > 0 && ready.qr) break;
    await Bun.sleep(200);
  }

  const favStatus = await evalJs(`fetch('/favicon.ico').then(r => r.status)`);
  if (favStatus !== 200) httpFails.push(`HTTP ${favStatus}: /favicon.ico`);

  const qrInfo = await evalJs(`(() => {
    const c = document.querySelector('.hm-qr canvas');
    return { hasCanvas: !!c, width: c ? c.width : 0, height: c ? c.height : 0 };
  })()`);

  const navTabs = (await evalJs(`(() => {
    const btns = [...document.querySelectorAll('#nav button, #nav [role="tab"]')];
    return btns.map((b, i) => ({ i, tab: b.dataset.tab || b.textContent.trim() }));
  })()`)) as Array<{ i: number; tab: string }>;

  const visited: string[] = [];
  for (const item of navTabs || []) {
    await evalJs(`(() => {
      const btns = [...document.querySelectorAll('#nav button, #nav [role="tab"]')];
      if (btns[${item.i}]) btns[${item.i}].click();
    })()`);
    await Bun.sleep(150);
    visited.push(item.tab);
  }

  const aboutText = (await evalJs(`(() => {
    const b = [...document.querySelectorAll('#nav button, #nav [role="tab"]')].find(x => /about/i.test(x.textContent));
    if (b) b.click();
    return document.getElementById('pages')?.innerText?.slice(0, 220) || '';
  })()`)) as string;

  console.log('=== HEADLESS CHROME UI AUDIT (Bun) ===');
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
  if (httpFails.length > 0 || errors.length > 0 || !qrInfo?.hasCanvas) {
    process.exitCode = 1;
  } else {
    console.log('UI AUDIT PASS: 0 HTTP 404s, 0 JS errors, live QR canvas verified!');
  }
} finally {
  cleanup();
}
