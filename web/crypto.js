// SHA-256, HMAC-SHA256 and the pairing / request-signing scheme of docs/api.md ("Auth").
// The UI is served over plain HTTP, where crypto.subtle does not exist: the hashing is the
// vendored @noble/hashes 2.5.0 (vendor/noble-hashes/, MIT, audited). No DOM here:
// web/dev/check_vectors.mjs runs this file under bun or node against the contract's test vectors.
import { sha256 as nobleSha256 } from './vendor/noble-hashes/sha2.js';
import { hmac } from './vendor/noble-hashes/hmac.js';

/** @param {Uint8Array} msg @returns {Uint8Array} 32 bytes */
export const sha256 = (msg) => nobleSha256(msg);

/** @param {Uint8Array} key @param {Uint8Array} msg @returns {Uint8Array} 32 bytes */
export const hmacSha256 = (key, msg) => hmac(nobleSha256, key, msg);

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
