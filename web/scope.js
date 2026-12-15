// Telemetry scope: temperature, package power and core clock as three live traces on one
// canvas, scrolling in real time against the daemon's clock. When the connection drops the
// traces flatline: the last data stays on screen, the signal visibly does not.
import { S, serverNow } from './state.js';
import { reducedMotion } from './util.js';

const WINDOW_MAX_MS = 120_000, WINDOW_MIN_MS = 30_000; // time across the canvas
const LAG_MS = 1500; // render this far behind "now", so the newest segment is always known
const GAP_MS = 5000; // a hole in the samples longer than this breaks the line
const HEAD = 7; // px kept free at the right edge for the head dot
const BANDS = [
  { get: (x) => x.tctl, span: 8 },
  { get: (x) => x.w, span: 30 },
  { get: (x) => x.clk, span: 600 },
];

let canvas = null, ctx = null, w = 0, hgt = 0, raf = 0, windowMs = WINDOW_MIN_MS;

/**
 * The time across the canvas: what there is to show, at least 30 s, at most 2 min. A page
 * that just loaded has only seconds of data; the window grows with it instead of leaving
 * most of the scope empty.
 */
export function scopeWindow() {
  const n = S.samples.length;
  const have = n ? S.samples[n - 1].at - S.samples[0].at : 0;
  return Math.min(WINDOW_MAX_MS, Math.max(WINDOW_MIN_MS, have));
}
const ranges = BANDS.map(() => null);
const colors = { accent: '#4bdcbf', danger: '#f2625f', grid: 'rgba(240,241,244,.06)', dim: '#767b85' };

function resize() {
  const dpr = Math.min(window.devicePixelRatio || 1, 3);
  const r = canvas.getBoundingClientRect();
  w = Math.round(r.width);
  hgt = Math.round(r.height);
  if (!w || !hgt) return;
  canvas.width = Math.round(w * dpr);
  canvas.height = Math.round(hgt * dpr);
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  draw();
}

const visible = () => !document.hidden && canvas.offsetParent !== null && w > 0;

function loop() {
  raf = 0;
  draw();
  if (visible() && !reducedMotion()) raf = requestAnimationFrame(loop);
}

/** Call when samples arrive, the view changes or the connection state flips. */
export function scopeKick() {
  if (!canvas) return;
  if (!w || !hgt) resize();
  if (!raf) raf = requestAnimationFrame(loop);
}

export function initScope(el) {
  canvas = el;
  ctx = el.getContext('2d');
  const css = getComputedStyle(document.documentElement);
  const read = (name, fallback) => css.getPropertyValue(name).trim() || fallback;
  colors.accent = read('--accent', colors.accent);
  colors.danger = read('--danger', colors.danger);
  colors.grid = read('--line-faint', colors.grid);
  colors.dim = read('--text-3', colors.dim);
  new ResizeObserver(resize).observe(el);
  document.addEventListener('visibilitychange', scopeKick);
  scopeKick();
}

function draw() {
  if (!ctx || !w || !hgt) return;
  const samples = S.samples;
  const last = samples.length ? samples[samples.length - 1].at : 0;
  const still = reducedMotion();
  // Reduced motion: no scrolling between samples, the window ends at the newest one.
  const tNow = still && !S.stale ? last : serverNow() - LAG_MS;
  const plotW = w - HEAD;
  const want = scopeWindow();
  windowMs = still || Math.abs(want - windowMs) < 50 ? want : windowMs + (want - windowMs) * 0.06; // glide, no jumps
  const span = windowMs;
  const x = (t) => plotW - ((tNow - t) / span) * plotW;
  const t0 = tNow - span;
  ctx.clearRect(0, 0, w, hgt);

  // time grid: a faint line every 30 s, scrolling with the traces
  ctx.fillStyle = colors.grid;
  const every = span > 70000 ? 30000 : 10000;
  for (let t = Math.ceil(t0 / every) * every; t <= tNow; t += every) ctx.fillRect(Math.round(x(t)), 0, 1, hgt);

  const bandH = hgt / BANDS.length;
  const dead = S.stale && samples.length > 0;
  BANDS.forEach((band, i) => {
    const top = i * bandH + 10, bottom = (i + 1) * bandH - 8;
    let lo = Infinity, hi = -Infinity, first = -1;
    for (let j = samples.length - 1; j >= 0 && samples[j].at >= t0 - 2000; j--) {
      const v = band.get(samples[j]);
      first = j;
      if (v == null) continue;
      if (v < lo) lo = v;
      if (v > hi) hi = v;
    }
    if (lo === Infinity) {
      if (dead) flat(plotW, bottom, 0);
      return;
    }
    if (hi - lo < band.span) { const mid = (lo + hi) / 2; lo = mid - band.span / 2; hi = mid + band.span / 2; }
    const pad = (hi - lo) * 0.12;
    lo -= pad; hi += pad;
    const r = ranges[i];
    if (!r || still) ranges[i] = { lo, hi };
    else { r.lo += (lo - r.lo) * 0.08; r.hi += (hi - r.hi) * 0.08; }
    const { lo: a, hi: b } = ranges[i];
    const y = (v) => bottom - ((v - a) / (b - a)) * (bottom - top);

    ctx.save();
    ctx.beginPath();
    ctx.rect(0, i * bandH, plotW, bandH);
    ctx.clip();
    ctx.beginPath();
    let prev = null, startX = 0, endX = 0, endY = 0, endAt = 0;
    const segments = [];
    for (let j = first; j < samples.length; j++) {
      const s = samples[j], v = band.get(s);
      if (v == null) { prev = null; continue; }
      const px = x(s.at), py = y(v);
      if (prev == null || s.at - prev > GAP_MS) {
        if (prev != null) segments.push([startX, endX]);
        ctx.moveTo(px, py);
        startX = px;
      } else ctx.lineTo(px, py);
      prev = s.at; endX = px; endY = py; endAt = s.at;
    }
    // Between samples the trace holds its last value up to "now"; without a signal it drops.
    const holdTo = dead ? Math.min(x(endAt + 600), plotW) : plotW;
    if (endX < holdTo) { ctx.lineTo(holdTo, endY); endX = holdTo; }
    segments.push([startX, endX]);
    ctx.strokeStyle = colors.accent;
    ctx.globalAlpha = dead ? 0.45 : 1;
    ctx.lineWidth = 1.5;
    ctx.lineJoin = 'round';
    ctx.stroke();
    // soft fill under the trace
    const grad = ctx.createLinearGradient(0, top, 0, bottom + 8);
    grad.addColorStop(0, colors.accent);
    grad.addColorStop(1, 'transparent');
    ctx.globalAlpha = dead ? 0.03 : 0.09;
    ctx.fillStyle = grad;
    for (const [sx, ex] of segments) {
      ctx.save();
      ctx.beginPath();
      ctx.rect(sx, i * bandH, ex - sx, bandH);
      ctx.clip();
      ctx.beginPath();
      prev = null;
      for (let j = first; j < samples.length; j++) {
        const s = samples[j], v = band.get(s);
        if (v == null) continue;
        if (prev == null) ctx.moveTo(x(s.at), y(v)); else ctx.lineTo(x(s.at), y(v));
        prev = s.at;
      }
      ctx.lineTo(ex, endY);
      ctx.lineTo(ex, bottom + 8);
      ctx.lineTo(sx, bottom + 8);
      ctx.closePath();
      ctx.fill();
      ctx.restore();
    }
    ctx.restore();

    if (dead) {
      // flatline: a short drop, then a dead-level line up to now
      const dropX = Math.min(holdTo + 5, plotW);
      ctx.beginPath();
      ctx.moveTo(holdTo, endY);
      ctx.lineTo(dropX, bottom);
      ctx.strokeStyle = colors.danger;
      ctx.globalAlpha = 0.7;
      ctx.lineWidth = 1.5;
      ctx.stroke();
      flat(plotW, bottom, dropX);
    } else {
      ctx.globalAlpha = 1;
      ctx.fillStyle = colors.accent;
      ctx.beginPath();
      ctx.arc(plotW, endY, 2.5, 0, Math.PI * 2);
      ctx.fill();
      if (!still) { // the head breathes once a second
        const k = (performance.now() % 1000) / 1000;
        ctx.globalAlpha = 0.35 * (1 - k);
        ctx.beginPath();
        ctx.arc(plotW, endY, 2.5 + k * 5, 0, Math.PI * 2);
        ctx.fill();
      }
    }
    ctx.globalAlpha = 1;
  });
}

function flat(plotW, yy, from) {
  ctx.globalAlpha = 0.7;
  ctx.fillStyle = colors.danger;
  ctx.fillRect(from, Math.round(yy) - 0.75, Math.max(0, plotW - from), 1.5);
  ctx.beginPath();
  ctx.arc(plotW, yy, 2.5, 0, Math.PI * 2);
  ctx.fill();
  ctx.globalAlpha = 1;
}
