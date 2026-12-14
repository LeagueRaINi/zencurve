// QR Code encoder (ISO/IEC 18004), written for zencurve: byte mode, error correction level
// M, versions 1-10 (up to 213 bytes), which is all a pairing URL needs. No DOM here except
// drawQr(), so the encoder can be checked from the command line.

const ECC_PER_BLOCK = [0, 10, 16, 26, 18, 24, 16, 18, 22, 22, 26]; // level M, by version
const BLOCKS = [0, 1, 1, 1, 2, 2, 4, 4, 4, 5, 5];
const MAX_VERSION = 10;

// GF(2^8) with the QR polynomial x^8 + x^4 + x^3 + x^2 + 1
const EXP = new Uint8Array(510), LOG = new Uint8Array(256);
for (let i = 0, x = 1; i < 255; i++) {
  EXP[i] = EXP[i + 255] = x;
  LOG[x] = i;
  x = (x << 1) ^ (x & 0x80 ? 0x11d : 0);
}
const mul = (a, b) => (a && b ? EXP[LOG[a] + LOG[b]] : 0);

function rawCodewords(ver) {
  let bits = (16 * ver + 128) * ver + 64;
  if (ver >= 2) {
    const align = Math.floor(ver / 7) + 2;
    bits -= (25 * align - 10) * align - 55;
    if (ver >= 7) bits -= 36;
  }
  return bits >> 3;
}

const dataCodewords = (ver) => rawCodewords(ver) - ECC_PER_BLOCK[ver] * BLOCKS[ver];

/** Reed-Solomon remainder of `data` for `degree` error correction codewords. */
function eccFor(data, degree) {
  const gen = new Uint8Array(degree); // divisor without its leading 1
  gen[degree - 1] = 1;
  for (let i = 0, root = 1; i < degree; i++) {
    for (let j = 0; j < degree; j++) {
      gen[j] = mul(gen[j], root);
      if (j + 1 < degree) gen[j] ^= gen[j + 1];
    }
    root = mul(root, 2);
  }
  const rem = new Uint8Array(degree);
  for (const b of data) {
    const factor = b ^ rem[0];
    rem.copyWithin(0, 1);
    rem[degree - 1] = 0;
    for (let j = 0; j < degree; j++) rem[j] ^= mul(gen[j], factor);
  }
  return rem;
}

function codewords(bytes, ver) {
  const capacity = dataCodewords(ver);
  const data = new Uint8Array(capacity);
  let bit = 0;
  const put = (value, len) => {
    for (let i = len - 1; i >= 0; i--, bit++) if ((value >>> i) & 1) data[bit >> 3] |= 0x80 >> (bit & 7);
  };
  put(4, 4); // byte mode
  put(bytes.length, ver < 10 ? 8 : 16);
  for (const b of bytes) put(b, 8);
  put(0, Math.min(4, capacity * 8 - bit));
  for (let i = (bit + 7) >> 3, pad = 0xec; i < capacity; i++, pad ^= 0xec ^ 0x11) data[i] = pad;

  const blocks = BLOCKS[ver], eccLen = ECC_PER_BLOCK[ver], raw = rawCodewords(ver);
  const shortBlocks = blocks - (raw % blocks), shortLen = Math.floor(raw / blocks) - eccLen;
  const parts = [];
  for (let i = 0, at = 0; i < blocks; i++) {
    const len = shortLen + (i < shortBlocks ? 0 : 1);
    const chunk = data.subarray(at, at + len);
    parts.push([chunk, eccFor(chunk, eccLen)]);
    at += len;
  }
  const out = new Uint8Array(raw);
  let n = 0;
  for (let i = 0; i <= shortLen; i++) for (const [chunk] of parts) if (i < chunk.length) out[n++] = chunk[i];
  for (let i = 0; i < eccLen; i++) for (const [, ecc] of parts) out[n++] = ecc[i];
  return out;
}

const MASKS = [
  (x, y) => (x + y) % 2 === 0,
  (x, y) => y % 2 === 0,
  (x) => x % 3 === 0,
  (x, y) => (x + y) % 3 === 0,
  (x, y) => (Math.floor(x / 3) + Math.floor(y / 2)) % 2 === 0,
  (x, y) => ((x * y) % 2) + ((x * y) % 3) === 0,
  (x, y) => (((x * y) % 2) + ((x * y) % 3)) % 2 === 0,
  (x, y) => (((x + y) % 2) + ((x * y) % 3)) % 2 === 0,
];

function penalty(m, size) {
  let score = 0, dark = 0;
  const line = (get) => {
    for (let a = 0; a < size; a++) {
      let run = 1, window = get(a, 0);
      for (let b = 1; b < size; b++) {
        const v = get(a, b);
        if (v === get(a, b - 1)) {
          if (++run === 5) score += 3;
          else if (run > 5) score++;
        } else run = 1;
        window = ((window << 1) | v) & 0x7ff;
        if (b >= 10 && (window === 0x5d0 || window === 0x05d)) score += 40; // finder look-alikes
      }
    }
  };
  line((y, x) => m[y * size + x]);
  line((x, y) => m[y * size + x]);
  for (let y = 0; y < size; y++) {
    for (let x = 0; x < size; x++) {
      const v = m[y * size + x];
      dark += v;
      if (x + 1 < size && y + 1 < size && v === m[y * size + x + 1] && v === m[(y + 1) * size + x] && v === m[(y + 1) * size + x + 1]) score += 3;
    }
  }
  return score + Math.floor(Math.abs(dark * 20 - size * size * 10) / (size * size)) * 10;
}

/**
 * Encodes `text` (as UTF-8). Returns { size, modules } with modules[y * size + x] = 1 for
 * a dark module, or null when the text does not fit version 10 at level M.
 */
export function encodeQr(text) {
  const bytes = new TextEncoder().encode(text);
  let ver = 1;
  while (ver <= MAX_VERSION && bytes.length > dataCodewords(ver) - (ver < 10 ? 2 : 3)) ver++;
  if (ver > MAX_VERSION) return null;
  const size = ver * 4 + 17;
  const base = new Uint8Array(size * size), fixed = new Uint8Array(size * size);
  const set = (x, y, dark) => {
    if (x < 0 || y < 0 || x >= size || y >= size) return;
    base[y * size + x] = dark ? 1 : 0;
    fixed[y * size + x] = 1;
  };

  for (let i = 0; i < size; i++) { set(6, i, i % 2 === 0); set(i, 6, i % 2 === 0); } // timing
  for (const [cx, cy] of [[3, 3], [size - 4, 3], [3, size - 4]]) { // finders and separators
    for (let dy = -4; dy <= 4; dy++) {
      for (let dx = -4; dx <= 4; dx++) {
        const d = Math.max(Math.abs(dx), Math.abs(dy));
        set(cx + dx, cy + dy, d !== 2 && d !== 4);
      }
    }
  }
  if (ver >= 2) { // alignment patterns
    const count = Math.floor(ver / 7) + 2;
    const step = Math.ceil((size - 13) / (count * 2 - 2)) * 2;
    const pos = [6];
    for (let p = size - 7; pos.length < count; p -= step) pos.splice(1, 0, p);
    for (let i = 0; i < count; i++) {
      for (let j = 0; j < count; j++) {
        if ((i === 0 && j === 0) || (i === 0 && j === count - 1) || (i === count - 1 && j === 0)) continue;
        for (let dy = -2; dy <= 2; dy++) for (let dx = -2; dx <= 2; dx++) set(pos[i] + dx, pos[j] + dy, Math.max(Math.abs(dx), Math.abs(dy)) !== 1);
      }
    }
  }
  const format = (target, mask) => {
    let rem = mask; // level M has format bits 00
    for (let i = 0; i < 10; i++) rem = (rem << 1) ^ ((rem >>> 9) * 0x537);
    const bits = ((mask << 10) | rem) ^ 0x5412;
    const put = (x, y, i) => { target[y * size + x] = (bits >>> i) & 1; fixed[y * size + x] = 1; };
    for (let i = 0; i <= 5; i++) put(8, i, i);
    put(8, 7, 6); put(8, 8, 7); put(7, 8, 8);
    for (let i = 9; i < 15; i++) put(14 - i, 8, i);
    for (let i = 0; i < 8; i++) put(size - 1 - i, 8, i);
    for (let i = 8; i < 15; i++) put(8, size - 15 + i, i);
    target[(size - 8) * size + 8] = 1;
    fixed[(size - 8) * size + 8] = 1;
  };
  format(base, 0); // reserves the format areas before the data is placed
  if (ver >= 7) {
    let rem = ver;
    for (let i = 0; i < 12; i++) rem = (rem << 1) ^ ((rem >>> 11) * 0x1f25);
    const bits = (ver << 12) | rem;
    for (let i = 0; i < 18; i++) {
      const a = size - 11 + (i % 3), b = Math.floor(i / 3), dark = (bits >>> i) & 1;
      set(a, b, dark);
      set(b, a, dark);
    }
  }

  const cw = codewords(bytes, ver);
  let i = 0;
  for (let right = size - 1; right >= 1; right -= 2) { // zigzag placement
    if (right === 6) right = 5;
    for (let vert = 0; vert < size; vert++) {
      for (let j = 0; j < 2; j++) {
        const x = right - j, y = ((right + 1) & 2) === 0 ? size - 1 - vert : vert;
        if (fixed[y * size + x] || i >= cw.length * 8) continue;
        base[y * size + x] = (cw[i >> 3] >>> (7 - (i & 7))) & 1;
        i++;
      }
    }
  }

  let best = null, bestScore = Infinity;
  for (let mask = 0; mask < 8; mask++) {
    const m = Uint8Array.from(base);
    for (let y = 0; y < size; y++) for (let x = 0; x < size; x++) if (!fixed[y * size + x] && MASKS[mask](x, y)) m[y * size + x] ^= 1;
    format(m, mask);
    const score = penalty(m, size);
    if (score < bestScore) { bestScore = score; best = m; }
  }
  return { size, modules: best };
}

/**
 * Draws the code on a canvas: dark on white with the 4-module quiet zone a scanner needs,
 * whatever the page colours are. Returns false when the text does not fit.
 */
export function drawQr(canvas, text, cssSize = 232) {
  const qr = encodeQr(text);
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
