// Reading the pairing QR code from a photo. The page is served over plain HTTP on the LAN,
// where a browser gives no camera stream (getUserMedia needs a secure origin). A file input
// with `capture` opens the camera all the same and hands one photo back; the photo is
// decoded here, in the page, and nothing leaves the device.
//
// The reader is zxing-cpp compiled to WebAssembly (vendor/zxing-wasm/, Apache-2.0 and MIT):
// it reads a 1.5 megapixel picture in milliseconds, dim or small codes included. Where the
// page may not run WebAssembly (Safari before 26 under this page's CSP, Lockdown Mode), the
// vendored jsQR (vendor/jsqr.js, Apache-2.0) reads instead. Each is loaded on the first scan.
//
// A phone photo has 12 to 24 million pixels; the readers get far fewer. The photo is halved
// step by step (decoded at half size, then on canvases), each step averaging 2x2 pixels:
// scaled in one step, the canvas samples a few of the photo's pixels, and the sensor noise
// and the moire of the monitor's pixel grid stay in full, which is what made jsQR fail and
// retry at sizes that cost seconds.
import { normalizeCode } from './crypto.js';
import { classicScript } from './util.js';

/** jsQR, loaded once: a classic script from this origin that defines `window.jsQR`. */
const jsqr = () => classicScript('vendor/jsqr.js', 'jsQR').catch(() => {
  throw new Error('The QR reader could not be loaded from the tuner.');
});

let zxingModule;
/** The zxing-cpp reader, loaded and compiled once; null where this page cannot run it. */
function zxing() {
  zxingModule ??= (async () => {
    if (typeof WebAssembly !== 'object') return null; // Lockdown Mode
    try {
      new WebAssembly.Module(Uint8Array.of(0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00)); // an empty module
    } catch {
      return null; // refused by the CSP (Safari before 26 knows no 'wasm-unsafe-eval'): not loaded at all
    }
    try {
      const m = await import('./vendor/zxing-wasm/reader/index.js');
      const wasm = new URL('vendor/zxing-wasm/zxing_reader.wasm', import.meta.url).href;
      await m.prepareZXingModule({ overrides: { locateFile: () => wasm }, fireImmediately: true });
      return m;
    } catch {
      return null; // not loaded or not compiled (a failed fetch, no memory): jsQR reads instead
    }
  })();
  return zxingModule;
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

/** The EXIF orientation (1-8) in an APP1 segment's bytes `b[at..end)`, or 1. */
function exifOrientation(b, at, end) {
  if (String.fromCharCode(...b.subarray(at, at + 4)) !== 'Exif') return 1;
  const t = at + 6; // the TIFF header
  const le = b[t] === 0x49; // "II": little endian, "MM": big
  const u16 = (p) => (le ? b[p] | (b[p + 1] << 8) : (b[p] << 8) | b[p + 1]);
  const u32 = (p) => (le ? u16(p) + u16(p + 2) * 65536 : u16(p) * 65536 + u16(p + 2));
  const ifd = t + u32(t + 4);
  if (ifd + 2 > end) return 1;
  for (let n = u16(ifd), e = ifd + 2; n > 0 && e + 12 <= end; n--, e += 12) {
    if (u16(e) === 0x0112) return u16(e + 8) || 1;
  }
  return 1;
}

/**
 * A JPEG's size as shown, from its frame header and its EXIF orientation (5-8 turn it a
 * quarter: width and height swap); null for other files.
 */
async function jpegSize(file) {
  const b = new Uint8Array(await file.slice(0, 1 << 18).arrayBuffer()); // the header sits before the image data
  if (b[0] !== 0xff || b[1] !== 0xd8) return null;
  let orientation = 1;
  for (let i = 2; i + 9 < b.length && b[i] === 0xff;) {
    const m = b[i + 1], len = (b[i + 2] << 8) | b[i + 3];
    if (m === 0xe1 && orientation === 1) orientation = exifOrientation(b, i + 4, Math.min(b.length, i + 2 + len));
    if (m >= 0xc0 && m <= 0xcf && m !== 0xc4 && m !== 0xc8 && m !== 0xcc) {
      const width = (b[i + 7] << 8) | b[i + 8], height = (b[i + 5] << 8) | b[i + 6]; // SOFn
      return orientation >= 5 ? { width: height, height: width } : { width, height };
    }
    i += 2 + len;
  }
  return null;
}

/**
 * The photo as something a canvas can draw. No blob: URL: the page's CSP has none for images.
 * A large JPEG is decoded straight to half its size, the first step of the pyramid below. The
 * browser turns it upright by its EXIF orientation before it scales (`imageOrientation: 'none'`
 * does not stop that everywhere), so the half size is that of the upright picture.
 */
async function picture(file) {
  if (typeof createImageBitmap === 'function') {
    const size = await jpegSize(file);
    if (size && Math.max(size.width, size.height) > 3200) {
      try {
        return await createImageBitmap(file, { resizeWidth: size.width >> 1, resizeHeight: size.height >> 1, resizeQuality: 'low' });
      } catch { /* no resize options here: decoded whole below */ }
    }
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

/**
 * The picture at full, half, quarter… size, each made once from the one above it when first
 * asked for: `level(side)` is the largest whose longer side is at most `side` pixels.
 * `release()` frees the canvases at once (iOS limits the canvas memory of a page).
 */
function pyramid(pic) {
  const width = pic.naturalWidth || pic.width, height = pic.naturalHeight || pic.height;
  const made = [];
  const make = (k) => {
    if (!made[k]) {
      const canvas = document.createElement('canvas');
      canvas.width = Math.max(1, width >> k);
      canvas.height = Math.max(1, height >> k);
      const ctx = canvas.getContext('2d', { willReadFrequently: true });
      if (k === 0) ctx.drawImage(pic, 0, 0);
      // exactly half of an even-sized area: each pixel the mean of 2x2 (bilinear at the midpoint)
      else ctx.drawImage(k === 1 ? pic : make(k - 1).canvas, 0, 0, canvas.width * 2, canvas.height * 2, 0, 0, canvas.width, canvas.height);
      made[k] = { canvas, pixels: () => ctx.getImageData(0, 0, canvas.width, canvas.height) };
    }
    return made[k];
  };
  return {
    level(side) {
      let k = 0;
      while (Math.max(width >> k, height >> k) > side && Math.min(width >> k, height >> k) > 64) k++;
      return make(k);
    },
    release() {
      for (const l of made) if (l) l.canvas.width = l.canvas.height = 0;
    },
  };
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

const ZXING_OPTIONS = { formats: ['QRCode'], tryHarder: true, tryInvert: true, tryRotate: false, tryDownscale: true, maxNumberOfSymbols: 4 };

/**
 * Looks for a pairing code in a photo. Resolves `{ code }`, or `{ code: '', other: true }`
 * when a QR code was read that is no pairing code, or `{ code: '' }` when none was found.
 */
export async function scanPhoto(file) {
  const [zx, pic] = await Promise.all([zxing(), picture(file)]);
  const { level, release } = pyramid(pic);
  let other = false;
  const code = (texts) => {
    for (const text of texts) {
      const c = codeFromText(text);
      if (c) return c;
      other = true;
    }
    return '';
  };
  const paint = () => new Promise((next) => { setTimeout(next, 0); }); // let the page paint between passes
  try {
    if (zx) {
      try {
        // A code that fills a good part of the picture reads at about 1.5 MP, a small one at up to 6.
        let tried;
        for (const side of [1600, 3200]) {
          const image = level(side);
          if (image === tried) break; // a small photo: read whole already
          tried = image;
          const found = code((await zx.readBarcodes(image.pixels(), ZXING_OPTIONS)).filter((r) => r.isValid).map((r) => r.text));
          if (found) return { code: found };
        }
        return { code: '', other };
      } catch {
        zxingModule = undefined; // the reader failed (out of memory, aborted): loaded afresh next time, jsQR reads now
      }
    }
    const jsQR = await jsqr();
    const read = (image, inversionAttempts) => {
      const hit = image && jsQR(image.data, image.width, image.height, { inversionAttempts });
      return hit ? code([hit.data]) : '';
    };
    // jsQR's binarizer works on 8 px blocks: modules of about 3-8 px read best, so the small
    // picture comes first; its inverted try covers a code drawn light on dark.
    const small = level(800).pixels();
    let found = read(small, 'attemptBoth') || read(boosted(small), 'dontInvert');
    if (!found) {
      await paint();
      found = read(level(1600).pixels(), 'dontInvert');
    }
    return found ? { code: found } : { code: '', other };
  } finally {
    release();
    pic.close?.();
  }
}
