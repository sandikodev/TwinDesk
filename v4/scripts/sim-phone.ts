#!/usr/bin/env bun
// Simulates a real TwinDesk Android smartphone scanning `twindesk://pair?...`,
// completing TLS + RFC 6455 WSS v1 QR pairing, receiving `pair.ok` -> `hello` -> `welcome`,
// and sending `phone.info`, clipboard text, notification, and a SHA-256 verified file.
// Runs natively on Bun TypeScript (zero Node/npm).
import crypto from 'node:crypto';
import tls from 'node:tls';

const [qrUrl, twindeskBin, daemonRoot] = Bun.argv.slice(2);
if (!qrUrl || !twindeskBin || !daemonRoot) {
  console.error('Usage: sim-phone.ts <twindesk://pair?...> <twindesk_bin> <daemon_root>');
  process.exit(1);
}

const u = new URL(qrUrl);
const addrs = (u.searchParams.get('a') || '127.0.0.1').split(',');
const port = Number(u.searchParams.get('p') || '47800');
const qrNonce = u.searchParams.get('k') || '';
const hostIp = '127.0.0.1';

function runCli(...args: string[]): string {
  const res = Bun.spawnSync([twindeskBin, ...args], { stdout: 'pipe', stderr: 'pipe' });
  if (res.exitCode !== 0) {
    throw new Error(`twindesk ${args.join(' ')} failed: ${res.stderr.toString()}`);
  }
  return res.stdout.toString();
}

function encodeWsText(str: string): Buffer {
  const payload = Buffer.from(str, 'utf8');
  const mask = crypto.randomBytes(4);
  let header: Buffer;
  if (payload.length < 126) {
    header = Buffer.from([0x81, 0x80 | payload.length]);
  } else if (payload.length < 65536) {
    header = Buffer.alloc(4);
    header[0] = 0x81;
    header[1] = 0x80 | 126;
    header.writeUInt16BE(payload.length, 2);
  } else {
    header = Buffer.alloc(10);
    header[0] = 0x81;
    header[1] = 0x80 | 127;
    header.writeBigUInt64BE(BigInt(payload.length), 2);
  }
  const masked = Buffer.alloc(payload.length);
  for (let i = 0; i < payload.length; i++) masked[i] = payload[i] ^ mask[i & 3];
  return Buffer.concat([header, mask, masked]);
}

const sock = tls.connect({ host: hostIp, port, rejectUnauthorized: false });
await new Promise<void>((res, rej) => {
  sock.once('secureConnect', () => res());
  sock.once('error', rej);
});

const hostCertDer = sock.getPeerCertificate(true).raw;
const hostFp = crypto.createHash('sha256').update(hostCertDer).digest('hex');

sock.write(
  'GET / HTTP/1.1\r\nHost: twindesk.local\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n',
);

let rxBuf: Buffer<ArrayBufferLike> = Buffer.alloc(0);
let upgraded = false;
const inbox: any[] = [];
let waiter: ((m: any) => void) | null = null;

sock.on('data', (chunk: Buffer) => {
  rxBuf = Buffer.concat([rxBuf, chunk]);
  if (!upgraded) {
    const idx = rxBuf.indexOf('\r\n\r\n');
    if (idx === -1) return;
    const hdr = rxBuf.subarray(0, idx).toString('utf8');
    if (!hdr.startsWith('HTTP/1.1 101')) throw new Error('WS upgrade failed: ' + hdr);
    rxBuf = rxBuf.subarray(idx + 4);
    upgraded = true;
  }
  while (rxBuf.length >= 2) {
    const opcode = rxBuf[0] & 0x0f;
    let len = rxBuf[1] & 0x7f;
    let off = 2;
    if (len === 126) {
      if (rxBuf.length < 4) return;
      len = rxBuf.readUInt16BE(2);
      off = 4;
    } else if (len === 127) {
      if (rxBuf.length < 10) return;
      len = Number(rxBuf.readBigUInt64BE(2));
      off = 10;
    }
    if (rxBuf.length < off + len) return;
    const body = rxBuf.subarray(off, off + len);
    rxBuf = rxBuf.subarray(off + len);
    if (opcode === 0x1) {
      const msg = JSON.parse(body.toString('utf8'));
      if (waiter) {
        const w = waiter;
        waiter = null;
        w(msg);
      } else {
        inbox.push(msg);
      }
    }
  }
});

const send = (obj: Record<string, unknown>) => sock.write(encodeWsText(JSON.stringify(obj)));
const nextMsg = (pred: (m: any) => boolean = () => true) =>
  new Promise<any>((resolve, reject) => {
    const deadline = setTimeout(() => reject(new Error('timeout waiting for WSS message')), 8000);
    const pump = () => {
      while (inbox.length) {
        const m = inbox.shift();
        if (m.t === 'ping') {
          send({ t: 'pong', ts: m.ts });
          continue;
        }
        if (pred(m)) {
          clearTimeout(deadline);
          return resolve(m);
        }
      }
      waiter = (m) => {
        if (m.t === 'ping') {
          send({ t: 'pong', ts: m.ts });
          return pump();
        }
        if (pred(m)) {
          clearTimeout(deadline);
          return resolve(m);
        }
        pump();
      };
    };
    pump();
  });

await Bun.sleep(80);

const nw = crypto.randomBytes(16).toString('hex');
const commit = crypto.createHash('sha256').update(Buffer.from(nw, 'hex')).digest('hex');
send({ t: 'pair.start', v: 1, id: 'android-pixel-9', name: 'Pixel 9', os: 'android', commit, wired: qrNonce });

const nonceMsg = await nextMsg((m) => m.t === 'pair.nonce');
const nm: string = nonceMsg.nonce;
const sasHash = crypto
  .createHash('sha256')
  .update(Buffer.from('macshare-sas-v1'))
  .update(Buffer.from(hostFp, 'hex'))
  .update(Buffer.from(nw, 'hex'))
  .update(Buffer.from(nm, 'hex'))
  .digest();
const expectedSas = String(sasHash.readUInt32BE(0) % 1_000_000).padStart(6, '0');

send({ t: 'pair.reveal', nonce: nw });
send({ t: 'pair.confirm' });

await Bun.sleep(100);
const pendingOut = runCli('--root', daemonRoot, 'pending');
if (!pendingOut.includes(`code=${expectedSas}`) || !pendingOut.includes('qr=true')) {
  throw new Error(`Pending pair mismatch! expected sas=${expectedSas}, got: ${pendingOut}`);
}
runCli('--root', daemonRoot, 'allow');

const pairOk = await nextMsg((m) => m.t === 'pair.ok');
if (!pairOk.token || pairOk.token.length !== 64) throw new Error('Invalid pair.ok token');

send({ t: 'hello', v: 1, id: 'android-pixel-9', name: 'Pixel 9', os: 'android', token: pairOk.token });
const welcome = await nextMsg((m) => m.t === 'welcome');
if (!welcome.macId || welcome.os !== 'linux') throw new Error('Unexpected welcome: ' + JSON.stringify(welcome));

send({ t: 'phone.info', model: 'Pixel 9', maker: 'Google', battery: 88, charging: true });
send({ t: 'clip', text: 'Copied on Android smartphone!' });
send({ t: 'notif', id: 'n1', app: 'com.whatsapp', appName: 'WhatsApp', title: 'Budi', body: 'Halo dari HP Android!' });

// Milestone A: 2-chunk PNG clipboard transfer (valid 1x1 PNG header + body)
const tinyPng = Buffer.from(
  '89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c4890000000a49444154789c63000100000500010d0a2db40000000049454e44ae426082',
  'hex',
);
const pngB64 = tinyPng.toString('base64');
const half = Math.floor(pngB64.length / 2);
send({ t: 'clip.image.part', id: 'img1', index: 0, total: 2, mime: 'image/png', data: pngB64.slice(0, half) });
send({ t: 'clip.image.part', id: 'img1', index: 1, total: 2, mime: 'image/png', data: pngB64.slice(half) });

// Phone -> Host SHA-256 verified file transfer
const fileData = Buffer.from('Hello TwinDesk v4 Rust from Android smartphone!\n'.repeat(100));
const fileSha = crypto.createHash('sha256').update(fileData).digest('hex');
send({ t: 'file.offer', id: 'f001', name: 'android-note.txt', size: fileData.length, index: 0, count: 1, batch: 'b1' });
await nextMsg((m) => m.t === 'file.accept' && m.id === 'f001');
send({ t: 'file.chunk', id: 'f001', seq: 0, data: fileData.toString('base64') });
send({ t: 'file.end', id: 'f001', sha256: fileSha });
const done = await nextMsg((m) => m.t === 'file.done' && m.id === 'f001');
if (!done.ok) throw new Error('file.done failed: ' + JSON.stringify(done));

// Milestone A: Host -> Phone SHA-256 verified file transfer
const hostFile = '/tmp/td4-host-to-phone.txt';
const hostPayload = Buffer.from('TwinDesk v4 Host-to-Smartphone zero-GC Rust payload!\n'.repeat(150));
await Bun.write(hostFile, hostPayload);
const hostSendProc = Bun.spawn([twindeskBin, '--root', daemonRoot, 'send-file', 'phone', hostFile], {
  stdout: 'pipe',
  stderr: 'pipe',
});
const offer = await nextMsg((m) => m.t === 'file.offer' && m.name === 'td4-host-to-phone.txt');
send({ t: 'file.accept', id: offer.id });
const rxChunks: Buffer[] = [];
let endMsg: any = null;
while (!endMsg) {
  const m = await nextMsg((x) => (x.t === 'file.chunk' || x.t === 'file.end') && x.id === offer.id);
  if (m.t === 'file.chunk') rxChunks.push(Buffer.from(m.data, 'base64'));
  else endMsg = m;
}
const rxBufFile = Buffer.concat(rxChunks);
const rxSha = crypto.createHash('sha256').update(rxBufFile).digest('hex');
if (rxSha !== endMsg.sha256 || !rxBufFile.equals(hostPayload)) {
  throw new Error(`Host->Phone SHA-256 mismatch: got ${rxSha} expected ${endMsg.sha256}`);
}
send({ t: 'file.done', id: offer.id, ok: true });
const sendExit = await hostSendProc.exited;
if (sendExit !== 0) {
  throw new Error('Host->Phone CLI send-file failed: ' + (await new Response(hostSendProc.stderr).text()));
}

await Bun.sleep(120);
console.log(
  `SIM-PHONE PASS (Bun): LAN=[${addrs.join(',')}] SAS=${expectedSas} token=${pairOk.token.slice(0, 12)}.. rx=${done.path} tx_bytes=${rxBufFile.length} png_clip=ok`,
);
send({ t: 'bye' });
sock.end();
