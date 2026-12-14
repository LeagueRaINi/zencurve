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

// ---- docs/api.md test vector, code K7QF-2M5X-PD4T-HW3A
const code = normalizeCode('k7qf-2m5x pd4t-hw3a');
check('code normalization', code, 'K7QF2M5XPD4THW3A');
check('code formatting', formatCode(code), 'K7QF-2M5X-PD4T-HW3A');
const pid = pairingId(code);
check('pairing_id', pid, '5e8bf8b78833d93a');
const clientNonce = '000102030405060708090a0b0c0d0e0f';
const name = 'Pixel 8';
check('mac', pairMac(code, pid, clientNonce, name), '30782dbea6e36efc2bce35385f80e445aa19813637721b1a32821d2d00ac02b4');
const serverNonce = 'f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff';
const K = deviceKey(code, clientNonce, serverNonce);
check('K', hex(K), '415c3ff6b9130981fc7f300f6ed0d73db9e4b8002c3e15830e07a5a0bbac8f64');
const deviceId = '0123456789abcdef';
check('confirm for device_id 0123456789abcdef', pairConfirm(K, deviceId),
  '0a0c5f8ddf019dfe0aca1f1a03a8e1f0a2ed5636efbd7b7da0e2ec406020c1ca');
check('sig: POST /api/session/pause, counter 1765750142500, body {}',
  requestSignature(K, 'POST', '/api/session/pause', 1765750142500, utf8('{}')),
  '1d399605642f134269d0ac56b20fd07e73c063b8db617ff0d328d3f34d5f8f3f');
check('sig: GET /api/devices, counter 1765750142501, no body',
  requestSignature(K, 'GET', '/api/devices', 1765750142501, new Uint8Array(0)),
  'e9b65b6b0bb41bf8756428343f6158fde758df68fe26eeab8183e43c20ee98e8');
const newCode = 'ZENC2URVE5PAIR7Q';
const wrapped = wrapCode(K, 1765750142502, newCode);
check('wrapped for new code ZENC2URVE5PAIR7Q, counter 1765750142502', wrapped, '7afb966d64ea837e0c89319869140ba3');
const body = JSON.stringify({ wrapped });
check('request body as the UI serializes it', body, '{"wrapped":"7afb966d64ea837e0c89319869140ba3"}');
const sig = requestSignature(K, 'POST', '/api/devices/pairing', 1765750142502, utf8(body));
check('sig: POST /api/devices/pairing, that counter, wrapped body', sig,
  'fd892f4ab53bf8e3f5eeffaf16d7cdcd44eb6776e3452e6ea8bcee90ea3fff2a');
check('pairing_id of the new code', pairingId(newCode), 'dba6c23e32aad35e');

// ---- round trips the UI relies on
check('Authorization header', authorization(deviceId, 1765750142502, sig),
  `ZC1 0123456789abcdef:1765750142502:${sig}`);
check('K survives hex storage', hex(unhex(hex(K))), hex(K));
const fresh = randomCode();
check('randomCode: 16 characters of the alphabet', String(fresh.length === 16 && [...fresh].every((c) => CODE_ALPHABET.includes(c))), 'true');
check('normalizeCode rejects 0, 1, 8, 9 and short input',
  String([normalizeCode('K7QF-2M5X-PD4T-HW30'), normalizeCode('K7QF-2M5X-PD4T'), normalizeCode('')]), ',,');

console.log(failed ? `\n${failed} check(s) FAILED` : '\nall checks passed');
process.exit(failed ? 1 : 0);
