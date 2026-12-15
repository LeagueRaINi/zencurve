// SHA-256 (FIPS 180-4), HMAC-SHA256 (RFC 2104) and the pairing / request-signing scheme of
// docs/api.md ("Auth"). The UI is served over plain HTTP, where crypto.subtle does not
// exist, so it carries its own. No DOM here: web/dev/check_vectors.mjs runs this file
// under bun or node against the contract's test vectors.

const K256 = new Uint32Array(64); // fractional parts of the cube roots of the first 64 primes
const H256 = new Uint32Array(8); // fractional parts of the square roots of the first 8 primes
{
  const frac = (x) => Math.floor((x - Math.floor(x)) * 4294967296) >>> 0;
  for (let p = 2, n = 0; n < 64; p++) {
    let prime = true;
    for (let d = 2; d * d <= p; d++) if (p % d === 0) { prime = false; break; }
    if (!prime) continue;
    if (n < 8) H256[n] = frac(Math.sqrt(p));
    K256[n++] = frac(Math.cbrt(p));
  }
}

/** @param {Uint8Array} msg @returns {Uint8Array} 32 bytes */
export function sha256(msg) {
  const len = msg.length;
  const total = (len + 9 + 63) & ~63;
  const buf = new Uint8Array(total);
  buf.set(msg);
  buf[len] = 0x80;
  const view = new DataView(buf.buffer);
  view.setUint32(total - 8, Math.floor(len / 0x20000000));
  view.setUint32(total - 4, (len << 3) >>> 0);
  const h = Uint32Array.from(H256);
  const w = new Uint32Array(64);
  for (let off = 0; off < total; off += 64) {
    for (let i = 0; i < 16; i++) w[i] = view.getUint32(off + i * 4);
    for (let i = 16; i < 64; i++) {
      const a = w[i - 15], b = w[i - 2];
      const s0 = ((a >>> 7) | (a << 25)) ^ ((a >>> 18) | (a << 14)) ^ (a >>> 3);
      const s1 = ((b >>> 17) | (b << 15)) ^ ((b >>> 19) | (b << 13)) ^ (b >>> 10);
      w[i] = (w[i - 16] + s0 + w[i - 7] + s1) | 0;
    }
    let a = h[0], b = h[1], c = h[2], d = h[3], e = h[4], f = h[5], g = h[6], hh = h[7];
    for (let i = 0; i < 64; i++) {
      const S1 = ((e >>> 6) | (e << 26)) ^ ((e >>> 11) | (e << 21)) ^ ((e >>> 25) | (e << 7));
      const t1 = (hh + S1 + ((e & f) ^ (~e & g)) + K256[i] + w[i]) | 0;
      const S0 = ((a >>> 2) | (a << 30)) ^ ((a >>> 13) | (a << 19)) ^ ((a >>> 22) | (a << 10));
      const t2 = (S0 + ((a & b) ^ (a & c) ^ (b & c))) | 0;
      hh = g; g = f; f = e; e = (d + t1) | 0;
      d = c; c = b; b = a; a = (t1 + t2) | 0;
    }
    h[0] += a; h[1] += b; h[2] += c; h[3] += d; h[4] += e; h[5] += f; h[6] += g; h[7] += hh;
  }
  const out = new Uint8Array(32);
  const ov = new DataView(out.buffer);
  for (let i = 0; i < 8; i++) ov.setUint32(i * 4, h[i]);
  return out;
}

/** @param {Uint8Array} key @param {Uint8Array} msg @returns {Uint8Array} 32 bytes */
export function hmacSha256(key, msg) {
  const k = key.length > 64 ? sha256(key) : key;
  const inner = new Uint8Array(64 + msg.length);
  const outer = new Uint8Array(96);
  for (let i = 0; i < 64; i++) {
    const b = i < k.length ? k[i] : 0;
    inner[i] = b ^ 0x36;
    outer[i] = b ^ 0x5c;
  }
  inner.set(msg, 64);
  outer.set(sha256(inner), 64);
  return sha256(outer);
}

const encoder = new TextEncoder();
export const utf8 = (s) => encoder.encode(s);

export function hex(bytes) {
  let s = '';
  for (let i = 0; i < bytes.length; i++) s += (bytes[i] >>> 4).toString(16) + (bytes[i] & 15).toString(16);
  return s;
}

/** Lowercase or uppercase hex to bytes; null when it is not hex of even length. */
export function unhex(s) {
  if (typeof s !== 'string' || s.length % 2 || /[^0-9a-fA-F]/.test(s)) return null;
  const out = new Uint8Array(s.length / 2);
  for (let i = 0; i < out.length; i++) out[i] = parseInt(s.substr(i * 2, 2), 16);
  return out;
}

// ------------------------------------------------------------------ pairing codes

export const CODE_ALPHABET = 'ABCDEFGHIJKLMNOPQRSTUVWXYZ234567';
export const CODE_LENGTH = 20;

/** Uppercase, dashes and whitespace removed. Returns the 20 characters or null. */
export function normalizeCode(input) {
  const code = String(input ?? '').toUpperCase().replace(/[-\s]/g, '');
  return /^[A-Z2-7]{20}$/.test(code) ? code : null;
}

/** XXXX-XXXX-XXXX-XXXX-XXXX */
export const formatCode = (code) => code.replace(/(.{4})(?=.)/g, '$1-');

/** A fresh code from crypto.getRandomValues: 5 bits per byte, no modulo bias (256 = 8 * 32). */
export function randomCode() {
  const raw = crypto.getRandomValues(new Uint8Array(CODE_LENGTH));
  let code = '';
  for (const b of raw) code += CODE_ALPHABET[b & 31];
  return code;
}

export const randomHex = (bytes) => hex(crypto.getRandomValues(new Uint8Array(bytes)));

// ------------------------------------------------------------------ the scheme (docs/api.md)

/** `code` is the normalized code; its 20 ASCII bytes are the secret S. */
export const pairingId = (code) => hex(sha256(utf8(`zc-pair-id-v1\n${code}`))).slice(0, 16);

export const pairMac = (code, pairingIdHex, clientNonce, name) =>
  hex(hmacSha256(utf8(code), utf8(`zc-pair-v1\n${pairingIdHex}\n${clientNonce}\n${name}`)));

/** Device key K, 32 bytes. */
export const deviceKey = (code, clientNonce, serverNonce) =>
  hmacSha256(utf8(code), utf8(`zc-device-key-v1\n${clientNonce}\n${serverNonce}`));

export const pairConfirm = (key, deviceId) => hex(hmacSha256(key, utf8(`zc-pair-confirm-v1\n${deviceId}`)));

/**
 * `target` = path plus ?query exactly as sent; `epoch` and `t` name the daemon's clock
 * (status `clock.epoch`, and the estimate of `clock.ms`); `body` = the raw bytes (empty
 * for none).
 */
export const requestSignature = (key, method, target, counter, epoch, t, body) =>
  hex(hmacSha256(key, utf8(`zc1\n${method.toUpperCase()}\n${target}\n${counter}\n${epoch}\n${t}\n${hex(sha256(body))}`)));

/** An add-device code XOR the first 20 bytes of HMAC(K, "zc-wrap-v1\n" ‖ counter). */
export function wrapCode(key, counter, code) {
  const pad = hmacSha256(key, utf8(`zc-wrap-v1\n${counter}`));
  const out = utf8(code);
  for (let i = 0; i < out.length; i++) out[i] ^= pad[i];
  return hex(out);
}

export const authorization = (deviceId, counter, epoch, t, sig) => `ZC1 ${deviceId}:${counter}:${epoch}:${t}:${sig}`;

/** Compares two hex strings without an early exit. */
export function sameHex(a, b) {
  if (typeof a !== 'string' || typeof b !== 'string' || a.length !== b.length) return false;
  let diff = 0;
  for (let i = 0; i < a.length; i++) diff |= a.charCodeAt(i) ^ b.charCodeAt(i);
  return diff === 0;
}
