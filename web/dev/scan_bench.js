// Dev only: the page side of scan_bench.mjs. It wraps the browser calls a photo scan is made
// of (image decode, canvas drawing and reading, each decoder pass) with timers before the
// scan module is loaded, so any version of web/scan.js is measured as it is, unchanged.
// `?impl=` names the module under web/ (default scan.js).
const log = [];
const clock = () => performance.now();
const size = (v) => (v ? `${v.width}x${v.height}` : '');
const fromCanvas = new WeakSet(); // pixel buffers read back from a canvas (others were made by scan.js)

function timed(owner, name, stage, detail) {
  const f = owner?.[name];
  if (typeof f !== 'function') return;
  owner[name] = function (...args) {
    const t = clock();
    const done = (v) => { log.push({ stage, at: t, ms: clock() - t, detail: detail(args, v, this) }); return v; };
    const r = f.apply(this, args);
    return r && typeof r.then === 'function' ? r.then(done) : done(r);
  };
}

timed(window, 'createImageBitmap', 'createImageBitmap', (a, v) => {
  const o = a.find((x) => x && typeof x === 'object' && !(x instanceof Blob) && 'resizeWidth' in x);
  return `${size(v)}${o ? ` (resize ${o.resizeWidth ?? ''}x${o.resizeHeight ?? ''})` : ''}`;
});
timed(HTMLImageElement.prototype, 'decode', 'img.decode', (a, v, img) => `${img.naturalWidth}x${img.naturalHeight}`);
timed(WebAssembly, 'instantiateStreaming', 'wasm compile', () => 'streaming');
timed(WebAssembly, 'instantiate', 'wasm compile', () => '');
for (const C of [globalThis.CanvasRenderingContext2D, globalThis.OffscreenCanvasRenderingContext2D]) {
  timed(C?.prototype, 'drawImage', 'drawImage', (a) => {
    const n = a.length;
    return n >= 5 ? `${Math.round(a[n - 2])}x${Math.round(a[n - 1])}` : '';
  });
  timed(C?.prototype, 'getImageData', 'getImageData', (a, v) => { fromCanvas.add(v.data); return size(v); });
}

// jsQR is a classic script that sets window.jsQR: wrap it as it arrives.
let jsQR;
Object.defineProperty(window, 'jsQR', {
  configurable: true,
  get: () => jsQR,
  set(f) {
    jsQR = (data, width, height, opt) => {
      const t = clock();
      const hit = f(data, width, height, opt);
      const how = opt?.inversionAttempts ?? 'attemptBoth';
      log.push({ stage: 'jsQR', at: t, ms: clock() - t, detail: `${width}x${height} ${how}${fromCanvas.has(data) ? '' : ' (scan.js pixels)'} ${hit ? 'found' : 'none'}` });
      return hit;
    };
  },
});

const impl = new URLSearchParams(location.search).get('impl') || 'scan.js'; // scan_before.js: the version scan_bench.mjs --before names
const scan = await import(`../${impl}`);

/** Busy work of fixed size (about a second unthrottled): the bench compares its time across throttle settings. */
window.calibrate = () => {
  const t = clock();
  let x = 0;
  for (let i = 0; i < 2e8; i++) x = (x + i * 7) % 1000003;
  return { ms: clock() - t, x };
};

/** The pairing code a clean screenshot holds, read with jsQR straight from its pixels. */
window.expected = async (url) => {
  const pic = await createImageBitmap(await (await fetch(url)).blob());
  const c = document.createElement('canvas');
  c.width = pic.width;
  c.height = pic.height;
  const ctx = c.getContext('2d');
  ctx.drawImage(pic, 0, 0);
  const img = ctx.getImageData(0, 0, c.width, c.height);
  if (!window.jsQR) {
    await new Promise((resolve, reject) => {
      const s = document.createElement('script');
      s.src = 'vendor/jsqr.js';
      s.onload = resolve;
      s.onerror = reject;
      document.head.append(s);
    });
  }
  const hit = window.jsQR(img.data, img.width, img.height);
  return hit ? scan.codeFromText(hit.data) : '';
};

/**
 * Scans the file in the input once: the result, the total time and each timed call. The time
 * from reading a canvas back to the next timed call is the work done on those pixels in
 * between (the zxing reader, which is not wrapped, or jsQR's contrast boost).
 */
window.scanOnce = async () => {
  const file = document.getElementById('photo').files[0];
  log.length = 0;
  const t = clock();
  const result = await scan.scanPhoto(file);
  const end = clock();
  const stages = [];
  log.sort((a, b) => a.at - b.at).forEach((s, i) => {
    stages.push(s);
    if (s.stage !== 'getImageData') return;
    const next = log[i + 1]?.at ?? end, from = s.at + s.ms;
    if (next - from > 1) stages.push({ stage: 'after getImageData', at: from, ms: next - from, detail: 'reader / boost' });
  });
  return { result, ms: end - t, stages };
};
window.benchReady = true;
