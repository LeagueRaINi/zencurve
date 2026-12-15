// Reading the pairing QR code from a photo. The page is served over plain HTTP on the LAN,
// where a browser gives no camera stream (getUserMedia needs a secure origin). A file input
// with `capture` opens the camera all the same and hands one photo back; the photo is
// decoded here, in the page, by the vendored jsQR (vendor/jsqr.js, Apache-2.0), which is
// loaded on the first scan only. Nothing leaves the device.
import { normalizeCode } from './crypto.js';

let loading = null;
/** jsQR, loaded once: a classic script from this origin that defines `window.jsQR`. */
function decoder() {
  loading ??= new Promise((resolve, reject) => {
    if (typeof window.jsQR === 'function') return resolve(window.jsQR);
    const s = document.createElement('script');
    s.src = 'vendor/jsqr.js';
    s.onload = () => (typeof window.jsQR === 'function' ? resolve(window.jsQR) : reject(new Error('The QR reader did not start.')));
    s.onerror = () => { loading = null; reject(new Error('The QR reader could not be loaded from the tuner.')); };
    document.head.append(s);
  });
  return loading;
}

/**
 * The pairing code in a QR code's text, or ''. The tuner's screen encodes
 * `http://<address>/#pair=<code>`; a bare code (with or without dashes) counts too.
 */
export function codeFromText(text) {
  const t = String(text ?? '').trim();
  const link = /#pair=([^&#\s]*)/.exec(t);
  let raw = link ? link[1] : t;
  try { raw = decodeURIComponent(raw); } catch { /* as written */ }
  return normalizeCode(raw) || '';
}

/** The photo as something a canvas can draw. No blob: URL: the page's CSP has none for images. */
async function picture(file) {
  if (typeof createImageBitmap === 'function') {
    try { return await createImageBitmap(file); } catch { /* an image type it cannot read: the <img> path may */ }
  }
  const url = await new Promise((resolve, reject) => {
    const r = new FileReader();
    r.onload = () => resolve(r.result);
    r.onerror = () => reject(r.error);
    r.readAsDataURL(file);
  });
  const img = new Image();
  img.src = url;
  await img.decode();
  return img;
}

/** The picture scaled so that its longer side is `side` pixels at most (a phone photo has 12 million). */
function pixels(pic, side) {
  const w0 = pic.naturalWidth || pic.width, h0 = pic.naturalHeight || pic.height;
  const k = Math.min(1, side / Math.max(w0, h0));
  const w = Math.max(1, Math.round(w0 * k)), h = Math.max(1, Math.round(h0 * k));
  const canvas = document.createElement('canvas');
  canvas.width = w;
  canvas.height = h;
  const ctx = canvas.getContext('2d', { willReadFrequently: true });
  ctx.drawImage(pic, 0, 0, w, h);
  return ctx.getImageData(0, 0, w, h);
}

/** A grey copy with its contrast stretched from the 2nd to the 98th percentile: for dim or flat photos. */
function boosted(image) {
  const { data, width, height } = image;
  const n = width * height, luma = new Uint8ClampedArray(n), hist = new Uint32Array(256);
  for (let i = 0, p = 0; i < n; i++, p += 4) {
    const y = (data[p] * 77 + data[p + 1] * 150 + data[p + 2] * 29) >> 8;
    luma[i] = y;
    hist[y]++;
  }
  let lo = 0, hi = 255;
  for (let sum = 0; lo < 255 && (sum += hist[lo]) < n * 0.02;) lo++;
  for (let sum = 0; hi > 0 && (sum += hist[hi]) < n * 0.02;) hi--;
  if (hi - lo < 8) return null; // nothing to stretch
  const out = new Uint8ClampedArray(n * 4), k = 255 / (hi - lo);
  for (let i = 0, p = 0; i < n; i++, p += 4) {
    const v = (luma[i] - lo) * k;
    out[p] = out[p + 1] = out[p + 2] = v;
    out[p + 3] = 255;
  }
  return { data: out, width, height };
}

/**
 * Looks for a pairing code in a photo. Resolves `{ code }`, or `{ code: '', other: true }`
 * when a QR code was read that is no pairing code, or `{ code: '' }` when none was found.
 */
export async function scanPhoto(file) {
  const [jsQR, pic] = await Promise.all([decoder(), picture(file)]);
  const longest = Math.max(pic.naturalWidth || pic.width, pic.naturalHeight || pic.height);
  let other = false;
  const read = (image) => {
    if (!image) return '';
    const hit = jsQR(image.data, image.width, image.height, { inversionAttempts: 'attemptBoth' }); // the tuner's screen is light on dark
    if (!hit) return '';
    const code = codeFromText(hit.data);
    if (!code) other = true;
    return code;
  };
  try {
    // A code that fills most of the picture reads at the first size; a small one needs more pixels.
    for (const side of [1200, 2000, 700]) {
      if (side !== 1200 && longest <= 1200) break; // no other size to try
      const image = pixels(pic, side);
      const code = read(image) || read(boosted(image));
      if (code) return { code };
      await new Promise((next) => { setTimeout(next, 0); }); // let the page paint between passes
    }
    return { code: '', other };
  } finally {
    pic.close?.();
  }
}
