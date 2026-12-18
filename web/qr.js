// QR codes for the add-device screen, made by Nayuki's QR Code generator 1.8.0
// (vendor/qrcodegen-v1.8.0-es6.js, MIT), loaded on the first code only: a classic script from
// this origin that defines `qrcodegen`. Byte mode, error correction level M, versions 1-10
// (up to 213 bytes), which is all a pairing URL needs.
import { classicScript } from './util.js';

/**
 * Encodes `text` (as UTF-8) with the library `lib` (the `qrcodegen` global). Returns
 * { size, modules } with modules[y * size + x] = 1 for a dark module, or null when the text
 * does not fit version 10 at level M.
 */
export function encodeQr(lib, text) {
  const { QrCode, QrSegment } = lib;
  let qr;
  try {
    qr = QrCode.encodeSegments([QrSegment.makeBytes(Array.from(new TextEncoder().encode(text)))], QrCode.Ecc.MEDIUM, 1, 10, -1, false);
  } catch {
    return null; // longer than version 10 holds at level M
  }
  const modules = new Uint8Array(qr.size * qr.size);
  for (let y = 0; y < qr.size; y++) for (let x = 0; x < qr.size; x++) modules[y * qr.size + x] = qr.getModule(x, y) ? 1 : 0;
  return { size: qr.size, modules };
}

/**
 * Draws the code on a canvas: dark on white with the 4-module quiet zone a scanner needs,
 * whatever the page colours are. Resolves false when the text does not fit or the library
 * could not be loaded.
 */
export async function drawQr(canvas, text, cssSize = 232) {
  let lib;
  // next to this module, whichever page uses it (the dev console page lives under /dev/)
  try { lib = await classicScript(new URL('vendor/qrcodegen-v1.8.0-es6.js', import.meta.url).href, 'qrcodegen'); } catch { return false; }
  const qr = encodeQr(lib, text);
  if (!qr) return false;
  const total = qr.size + 8;
  const scale = Math.max(1, Math.ceil((cssSize * (window.devicePixelRatio || 1)) / total));
  canvas.width = canvas.height = total * scale;
  const ctx = canvas.getContext('2d');
  ctx.fillStyle = '#fff';
  ctx.fillRect(0, 0, canvas.width, canvas.height);
  ctx.fillStyle = '#000';
  for (let y = 0; y < qr.size; y++) {
    for (let x = 0; x < qr.size; x++) if (qr.modules[y * qr.size + x]) ctx.fillRect((x + 4) * scale, (y + 4) * scale, scale, scale);
  }
  return true;
}
