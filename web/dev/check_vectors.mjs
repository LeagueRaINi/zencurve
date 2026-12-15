#!/usr/bin/env node
// Dev only: checks web/crypto.js against known answers and EVERY row of the test vector
// table in docs/api.md ("Signed requests"). Run from anywhere:
//   bun web/dev/check_vectors.mjs      or      node web/dev/check_vectors.mjs
// Exits 1 on the first mismatch report; prints one line per check.
import {
  sha256, hmacSha256, utf8, hex, unhex, normalizeCode, formatCode, pairingId, pairMac, deviceKey,
  pairConfirm, requestSignature, wrapCode, authorization, randomCode, CODE_ALPHABET,
} from '../crypto.js';

let failed = 0;
function check(name, got, want) {
  const ok = got === want;
  if (!ok) failed++;
  console.log(`${ok ? 'ok  ' : 'FAIL'}  ${name}`);
  if (!ok) console.log(`        got  ${got}\n        want ${want}`);
}

// ---- primitives: FIPS 180-4 and RFC 4231 known answers
check('SHA-256("")', hex(sha256(utf8(''))), 'e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855');
check('SHA-256("abc")', hex(sha256(utf8('abc'))), 'ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad');
check('SHA-256(448-bit message)', hex(sha256(utf8('abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq'))),
  '248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1');
check('SHA-256(1,000,000 x "a")', hex(sha256(new Uint8Array(1e6).fill(0x61))),
  'cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0');
check('HMAC-SHA256 RFC 4231 case 1', hex(hmacSha256(new Uint8Array(20).fill(0x0b), utf8('Hi There'))),
  'b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7');
check('HMAC-SHA256 RFC 4231 case 2', hex(hmacSha256(utf8('Jefe'), utf8('what do ya want for nothing?'))),
  '5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843');
check('HMAC-SHA256 RFC 4231 case 6 (key longer than a block)',
  hex(hmacSha256(new Uint8Array(131).fill(0xaa), utf8('Test Using Larger Than Block-Size Key - Hash Key First'))),
  '60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54');

// ---- docs/api.md test vector, code K7QF-2M5X-PD4T-HW3A-Z6BN, epoch 9f3a1c20
const code = normalizeCode('k7qf-2m5x pd4t-hw3a-z6bn');
check('code normalization', code, 'K7QF2M5XPD4THW3AZ6BN');
check('code formatting', formatCode(code), 'K7QF-2M5X-PD4T-HW3A-Z6BN');
const pid = pairingId(code);
check('pairing_id', pid, '6aaf215b6b978af4');
const clientNonce = '000102030405060708090a0b0c0d0e0f';
const name = 'Pixel 8';
check('mac', pairMac(code, pid, clientNonce, name), '2e210134ab67f1ab84b20ee2b37f2cc29137049b6471576e9f6e3627e51309e4');
const serverNonce = 'f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff';
const K = deviceKey(code, clientNonce, serverNonce);
check('K', hex(K), '972535063f3ef939055edbddef9bff9cf64265533cd3d4a898f491b23dccdd78');
const deviceId = '0123456789abcdef';
check('confirm for device_id 0123456789abcdef', pairConfirm(K, deviceId),
  'db8a0ff9e5b3e5a9c553abfcddd718ff29d12911e4f653cdabf2b4f741427028');
const epoch = '9f3a1c20';
check('sig: POST /api/session/pause, counter 1765750142500, t 86400000, body {}',
  requestSignature(K, 'POST', '/api/session/pause', 1765750142500, epoch, 86400000, utf8('{}')),
  '410fff82938fb30a71c4ba6f9f31774ed3fb13113e99105d2b2b40f5602d4018');
check('sig: GET /api/devices, counter 1765750142501, t 86401000, no body',
  requestSignature(K, 'GET', '/api/devices', 1765750142501, epoch, 86401000, new Uint8Array(0)),
  '22eda9d63d179f981bf8b12a590778a32389d89e722fe1431700002caadd03c8');
const newCode = 'ZENC2URVE5PAIR7QCODE';
const wrapped = wrapCode(K, 1765750142502, newCode);
check('wrapped for new code ZENC2URVE5PAIR7QCODE, counter 1765750142502', wrapped, 'e230566ad246134039e579b97b7d3e3040fca9c4');
const body = JSON.stringify({ wrapped });
check('request body as the UI serializes it', body, '{"wrapped":"e230566ad246134039e579b97b7d3e3040fca9c4"}');
const sig = requestSignature(K, 'POST', '/api/devices/pairing', 1765750142502, epoch, 86402000, utf8(body));
check('sig: POST /api/devices/pairing, that counter, t 86402000, wrapped body', sig,
  'fb13b7eaef998648f874f19848f03ca97d89b6e62d7a8f823ec11137d6164b4c');
check('pairing_id of the new code', pairingId(newCode), '8f3ed97479948a61');

// ---- round trips the UI relies on
check('Authorization header', authorization(deviceId, 1765750142502, epoch, 86402000, sig),
  `ZC1 0123456789abcdef:1765750142502:9f3a1c20:86402000:${sig}`);
check('K survives hex storage', hex(unhex(hex(K))), hex(K));
const fresh = randomCode();
check('randomCode: 20 characters of the alphabet', String(fresh.length === 20 && [...fresh].every((c) => CODE_ALPHABET.includes(c))), 'true');
check('normalizeCode rejects 0, 1, 8, 9, short and the old 16-character length',
  String([normalizeCode('K7QF-2M5X-PD4T-HW3A-Z6B0'), normalizeCode('K7QF-2M5X-PD4T'), normalizeCode('K7QF-2M5X-PD4T-HW3A'), normalizeCode('')]), ',,,');

// ---- what a scanned QR code may say (web/scan.js): the console's link, or the bare code
{
  const { codeFromText } = await import('../scan.js');
  const C = 'K7QF2M5XPD4THW3AZ6BC';
  check('scan: the console link, with a port, the bare code with dashes and in lower case',
    [codeFromText(`http://192.168.1.50/#pair=${C}`), codeFromText(`http://192.168.1.50:8473/#pair=${C}`), codeFromText('K7QF-2M5X-PD4T-HW3A-Z6BC'), codeFromText(' k7qf2m5xpd4thw3az6bc\n')].join(' '),
    [C, C, C, C].join(' '));
  check('scan: another link, a code that is too short and an empty link give nothing',
    [codeFromText('https://example.com/'), codeFromText('http://192.168.1.50/#pair=K7QF2M5X'), codeFromText('http://192.168.1.50/#pair='), codeFromText('')].join('|'), '|||');
}

// ---- the client rules of web/auth.js against scripted answers.
// Retry: one request may meet stale_counter and stale_time, in either order; each gets one
// retry on that request and never a second. Answers are not authenticated: none deletes the
// stored key, and a forged counter is not followed.
const mem = new Map();
globalThis.localStorage = { getItem: (k) => mem.get(k) ?? null, setItem: (k, v) => { mem.set(k, String(v)); }, removeItem: (k) => { mem.delete(k); } };
globalThis.window = { addEventListener(type, fn) { if (type === 'storage') this.onstorage = fn; } };
const realFetch = globalThis.fetch;
const auth = await import('../auth.js');
const AUTH = /^ZC1 ([0-9a-f]{16}):(\d+):([0-9a-f]{8}):(\d+):([0-9a-f]{64})$/;
const reply = (status, data) => new Response(JSON.stringify(data), { status, headers: { 'Content-Type': 'application/json' } });

/** Runs one signed GET against scripted answers; returns what was sent and the outcome. */
async function scripted(answers) {
  mem.set('zencurve.device', JSON.stringify({ id: deviceId, key: hex(K), name: 'check', counter: 0 }));
  auth.setClock({ epoch: 'aaaaaaaa', ms: 5000 });
  const sent = [];
  globalThis.fetch = async (target, init) => {
    const m = AUTH.exec(init.headers.Authorization);
    const good = m && m[5] === requestSignature(K, init.method, target, Number(m[2]), m[3], Number(m[4]), new Uint8Array(0));
    sent.push(m ? { counter: Number(m[2]), epoch: m[3], good } : { good: false });
    const a = answers[sent.length - 1];
    return a ? reply(401, a) : reply(200, { devices: [] });
  };
  const r = await auth.signed('GET', '/api/devices');
  return { sent, r, signedOk: sent.every((s) => s.good) };
}
const staleCounter = (last) => ({ error: 'counter already used', code: 'stale_counter', last_counter: last });
const staleTime = (epoch) => ({ error: 'outside the clock window', code: 'stale_time', clock: { epoch, ms: 9000 } });
const FAR = Date.now() + 5e6; // a counter ahead of this device's clock, as another tab would have left it
const stored = () => JSON.parse(mem.get('zencurve.device') || 'null');

let run = await scripted([staleCounter(FAR), staleTime('bbbbbbbb')]);
check('retry: stale_counter then stale_time on one request succeeds in 3 sends',
  `${run.r.ok} ${run.sent.length} ${run.signedOk}`, 'true 3 true');
check('retry: the second send takes last_counter + 1, the third the new epoch',
  `${run.sent[1].counter} ${run.sent[1].epoch} ${run.sent[2].epoch} ${run.sent[2].counter > run.sent[1].counter}`, `${FAR + 1} aaaaaaaa bbbbbbbb true`);
run = await scripted([staleTime('cccccccc'), staleCounter(FAR)]);
check('retry: stale_time then stale_counter on one request succeeds in 3 sends',
  `${run.r.ok} ${run.sent.length} ${run.signedOk} ${run.sent[1].epoch} ${run.sent[2].counter}`, `true 3 true cccccccc ${FAR + 1}`);
run = await scripted([staleCounter(FAR), staleCounter(FAR + 5), staleCounter(FAR + 9)]);
check('retry: a second stale_counter is not retried', `${run.r.ok} ${run.r.code} ${run.sent.length}`, 'false stale_counter 2');
run = await scripted([staleTime('dddddddd'), staleTime('eeeeeeee'), staleTime('ffffffff')]);
check('retry: a second stale_time is not retried', `${run.r.ok} ${run.r.code} ${run.sent.length}`, 'false stale_time 2');
run = await scripted([staleCounter(FAR), staleTime('bbbbbbbb'), staleCounter(FAR + 5), staleTime('cccccccc')]);
check('retry: never more than one retry for each (3 sends at most)', `${run.r.ok} ${run.r.code} ${run.sent.length}`, 'false stale_counter 3');
run = await scripted([staleCounter(2 ** 53 - 2)]);
check('retry: a forged last_counter near 2^53 is not followed and burns nothing',
  `${run.r.ok} ${run.r.code} ${run.sent.length} ${stored().counter < FAR}`, 'false stale_counter 1 true');
run = await scripted([{ error: 'this device is not paired', code: 'unpaired' }]);
check('an unpaired answer is not retried and leaves the stored key untouched',
  `${run.r.code} ${run.sent.length} ${stored().id} ${stored().key === hex(K)} ${auth.isPaired()} ${auth.isRefused()}`, `unpaired 1 ${deviceId} true true true`);
run = await scripted([]);
check('the next accepted request clears the "not accepted" mark', `${run.r.ok} ${auth.isRefused()}`, 'true false');
{ // a request still in flight under an old key is refused after this browser paired again (another tab)
  mem.set('zencurve.device', JSON.stringify({ id: deviceId, key: hex(K), name: 'old', counter: 0 }));
  auth.setClock({ epoch: 'aaaaaaaa', ms: 5000 });
  const newer = { id: 'fedcba9876543210', key: 'ab'.repeat(32), name: 'new', counter: 0 };
  globalThis.fetch = async () => {
    mem.set('zencurve.device', JSON.stringify(newer)); // the re-pair lands while the request is under way
    globalThis.window.onstorage?.({ key: 'zencurve.device' });
    return reply(401, { error: 'this device is not paired', code: 'unpaired' });
  };
  const r = await auth.signed('GET', '/api/devices');
  check('an unpaired answer about an older key leaves a newer pairing untouched',
    `${r.code} ${stored().id} ${stored().key === newer.key} ${auth.isRefused()}`, 'unpaired fedcba9876543210 true false');
}
{ // no storage (some private modes): nothing can be "revoked", and nothing is signed without a key
  mem.delete('zencurve.device');
  globalThis.window.onstorage?.({ key: 'zencurve.device' });
  let asked = 0;
  globalThis.fetch = async () => { asked++; return reply(200, {}); };
  const r = await auth.signed('GET', '/api/devices');
  check('without a stored key nothing is sent, and the answer is not "unpaired"', `${r.code} ${asked} ${auth.isRefused()}`, 'no_key 0 false');
}

{ // GET /api/diagnostics: a plain-text answer arrives whole, and a control sent meanwhile does not wait for it
  mem.set('zencurve.device', JSON.stringify({ id: deviceId, key: hex(K), name: 'check', counter: 0 }));
  globalThis.window.onstorage?.({ key: 'zencurve.device' });
  auth.setClock({ epoch: 'aaaaaaaa', ms: 5000 });
  const report = `zencurve diagnostics\n${'journal line\n'.repeat(400)}`;
  const order = [], counters = {};
  let release;
  globalThis.fetch = async (target, init) => {
    counters[target] = Number(AUTH.exec(init.headers.Authorization)[2]);
    if (target === '/api/diagnostics') {
      await new Promise((done) => { release = done; });
      order.push('report');
      return new Response(report, { status: 200, headers: { 'Content-Type': 'text/plain; charset=utf-8' } });
    }
    order.push('control');
    return reply(200, {});
  };
  const slow = auth.signed('GET', '/api/diagnostics', undefined, { slow: true });
  const control = await auth.signed('POST', '/api/session/stop', {});
  release();
  const r = await slow;
  check('a plain-text answer is handed through whole', `${r.ok} ${r.text === report}`, 'true true');
  check('a control sent during a slow request is answered first, with the later counter',
    `${control.ok} ${order.join(',')} ${counters['/api/session/stop'] > counters['/api/diagnostics']}`, 'true control,report true');
}

// ---- the same rule against the dev mock (optional): --mock http://127.0.0.1:8090
const mockAt = process.argv.indexOf('--mock');
if (mockAt > 0) {
  const base = String(process.argv[mockAt + 1] || '').replace(/\/$/, '');
  let sends = 0;
  globalThis.fetch = (target, init) => {
    if (target === '/api/devices') sends++;
    return realFetch(base + target, init);
  };
  const dev = async (path) => (await realFetch(base + path, { method: 'POST' })).json();
  auth.forget();
  const { code } = await (await realFetch(`${base}/dev/console`)).json();
  await auth.pair(code, 'check_vectors');
  auth.setClock((await (await realFetch(`${base}/api/status`)).json()).clock);
  for (const [seq, want] of [['counter,time', 'true  3'], ['time,counter', 'true  3'], ['counter,counter', 'false stale_counter 2'], ['time,time', 'false stale_time 2']]) {
    await dev(`/dev/stale?seq=${seq}`);
    sends = 0;
    const r = await auth.signed('GET', '/api/devices');
    check(`mock: one request answered ${seq}`, `${r.ok} ${r.ok ? '' : r.code} ${sends}`, want);
  }
  await dev('/dev/stale?seq=unpaired');
  const refused = await auth.signed('GET', '/api/devices');
  check('mock: an unpaired answer keeps the key and marks the device', `${refused.code} ${auth.isPaired()} ${auth.isRefused()}`, 'unpaired true true');
  const again = await auth.signed('GET', '/api/devices');
  check('mock: the next accepted request clears the mark', `${again.ok} ${auth.isRefused()}`, 'true false');
  await dev('/dev/stale?seq=');
  const gone = await auth.signed('DELETE', `/api/devices/${auth.device().id}`);
  check('mock: the check device removed itself again', String(gone.ok), 'true');
}

console.log(failed ? `\n${failed} check(s) FAILED` : '\nall checks passed');
process.exit(failed ? 1 : 0);
