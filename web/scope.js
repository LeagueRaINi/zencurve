// Telemetry scope: temperature, package power and core clock as three traces on one canvas,
// over the range the owner picked (10 min to 24 h), against the daemon's clock. The daemon
// keeps the history (GET /api/telemetry): it is loaded when the page opens, becomes visible
// again, changes range or sees a hole in the live samples, and the live samples are appended
// to it. A restart of the machine shows as a gap with a marker. When the connection drops
// the traces flatline: the last data stays on screen, the signal visibly does not.
import { S, serverNow, getJSON } from './state.js';
import { isObj, obj, arr, num, str, store, reducedMotion } from './util.js';

const RANGES = { '10m': 600_000, '1h': 3_600_000, '6h': 21_600_000, '24h': 86_400_000 };
const RANGE_KEY = 'zencurve.range';
const SMOOTH_MS = 600_000; // ranges up to this scroll every frame; longer ones redraw with each sample
const LAG_MS = 1500; // render this far behind "now", so the newest segment is always known
const GAP_MS = 12_000; // a hole in the samples longer than this (or 2.5 points) breaks the line
const RELOAD_GAP_MS = 15_000; // live samples this far apart: ask the daemon what happened between them
const MERGE_MS = 5000; // history points this long or longer: live samples are averaged into them
const HEAD = 7; // px kept free at the right edge for the head dot
const AXIS_H = 16; // px at the bottom for the time labels
// grid line spacing by range
const GRID = [[600_000, 60_000], [3_600_000, 600_000], [21_600_000, 3_600_000], [Infinity, 3 * 3_600_000]];
// the daemon's log lines that say the machine died, not just restarted (crates/zencurved orchestrator, zc-tuner engine)
const CRASH = /^(Recovering from a crash|The system rebooted)/;
const BANDS = [
  { get: (x) => x.tctl, max: (x) => x.tmax, span: 8 },
  { get: (x) => x.w, span: 30 },
  { get: (x) => x.clk, span: 600 },
];

let canvas = null, ctx = null, w = 0, hgt = 0, raf = 0, picker = null;
let logs = () => [], changed = () => {};
let rangeKey = Object.hasOwn(RANGES, store.get(RANGE_KEY)) ? store.get(RANGE_KEY) : '10m';
let boots = []; // [{ first, last }] sample times of each boot, from the daemon
let bucketMs = 1000; // time per point of the loaded history
let persistent = true; // false: the daemon cannot write its telemetry file and keeps only the last hour
let started = false, inflight = false, again = false;
const crashes = new Map(); // boot's first sample time -> { n: log lines seen, crash }
const ranges = BANDS.map(() => null);
const colors = { accent: '#4bdcbf', danger: '#f2625f', grid: 'rgba(240,241,244,.06)', dim: '#767b85', mono: 'monospace' };

/** The time across the canvas: the range the owner picked. */
export const scopeWindow = () => RANGES[rangeKey];

const animated = () => !reducedMotion() && scopeWindow() <= SMOOTH_MS;
const points = () => Math.min(2000, Math.max(300, Math.round((w || 300) * 2)));

/**
 * A live status: its telemetry becomes the newest sample. The clock trace is the highest
 * clock among the cores under test, or among all cores when nothing runs (the daemon's
 * history uses the same rule).
 */
export function scopeSample(s) {
  const t = obj(s.telemetry);
  const at = num(t.at);
  if (at == null) return;
  const mhz = isObj(t.core_mhz) ? t.core_mhz : {};
  const stressed = arr(obj(s.test).stressed);
  let clk = null;
  for (const c of stressed.length ? stressed : Object.keys(mhz)) {
    const v = num(mhz[String(c)]);
    if (v != null && (clk == null || v > clk)) clk = v;
  }
  const tctl = num(t.tctl_c);
  const x = { at, t0: at, n: 1, live: true, tctl, tmax: tctl, w: num(t.package_w), v: num(t.vcore_v), clk };
  let a = S.samples, last = a[a.length - 1];
  if (last && at <= last.at) {
    if (at > last.at - 60000) return; // seen already
    S.samples = a = []; // the server clock went back: start over
    last = null;
    load();
  }
  if (!started || (last && at - last.at > RELOAD_GAP_MS)) load(); // first sample, or back after a hole
  const b = boots[boots.length - 1];
  if (b && at > b.last) b.last = at;
  if (last?.live && bucketMs >= MERGE_MS && at - last.t0 < bucketMs) { // long range: one point per bucket
    const k = last.n;
    const avg = (p, v) => (v == null ? p : p == null ? v : (p * k + v) / (k + 1));
    last.tctl = avg(last.tctl, tctl);
    last.tmax = tctl == null ? last.tmax : Math.max(last.tmax ?? tctl, tctl);
    last.w = avg(last.w, x.w);
    last.v = avg(last.v, x.v);
    last.clk = avg(last.clk, clk);
    last.n = k + 1;
    last.at = at;
  } else a.push(x);
  const cut = at - scopeWindow() - 60000;
  let drop = 0;
  while (drop < a.length && a[drop].at < cut) drop++;
  if (drop) a.splice(0, drop);
}

/** One history row of GET /api/telemetry as a sample. */
function fromRow(r) {
  const at = num(obj(r).at);
  if (at == null) return null;
  const tctl = num(r.tctl_c);
  return { at, t0: at, n: 1, live: false, tctl, tmax: num(r.tctl_max_c) ?? tctl, w: num(r.package_w), v: num(r.vcore_v), clk: num(r.clock_mhz) };
}

/** The daemon's history for the range; live samples newer than it stay. One request at a time. */
async function load() {
  started = true;
  if (inflight) { again = true; return; }
  inflight = true;
  try {
    do {
      again = false;
      const span = scopeWindow(), n = points(), to = Math.ceil(serverNow()) + 5000, from = to - span - 5000;
      let d = null;
      for (let busy = 0; !d; busy++) {
        try {
          d = obj(await getJSON(`/api/telemetry?from=${from}&to=${to}&points=${n}`));
        } catch (e) {
          // 503: the history is answering another request; ask again when it says, at most 3 times
          if (e.status !== 503 || busy >= 3) break;
          await new Promise((ok) => setTimeout(ok, Math.min(Math.max(e.retryAfter ?? 1, 0), 30) * 1000));
        }
      }
      if (!d) break; // unreachable, or a daemon without history: the live samples carry on alone
      if (again) continue; // the range changed meanwhile
      const rows = arr(d.rows).map(fromRow).filter(Boolean).sort((p, q) => p.at - q.at);
      const newest = rows.length ? rows[rows.length - 1].at : -Infinity;
      S.samples = rows.concat(S.samples.filter((x) => x.live && x.at > newest));
      bucketMs = Math.max(1000, num(d.step_ms) ?? span / n);
      persistent = d.persistent !== false;
      showKeep();
      boots = arr(d.boots).filter(isObj)
        .map((b) => ({ first: num(b.first_at), last: num(b.last_at) }))
        .filter((b) => b.first != null && b.last != null)
        .sort((p, q) => p.first - q.first);
      const end = S.samples.length ? S.samples[S.samples.length - 1].at : null;
      const b = boots[boots.length - 1];
      if (b && end != null && end > b.last) b.last = end;
      ranges.fill(null);
      changed();
      scopeKick();
    } while (again);
  } finally {
    inflight = false;
  }
}

function pick(key) {
  if (!Object.hasOwn(RANGES, key) || key === rangeKey) return;
  rangeKey = key;
  store.set(RANGE_KEY, key);
  markPicker();
  showKeep();
  ranges.fill(null);
  load();
  changed();
  scopeKick();
}

/** The note under the graphs when a range reaches back further than the daemon keeps. */
function showKeep() {
  const el = document.getElementById('tele-keep');
  if (el) el.hidden = persistent || scopeWindow() <= RANGES['1h'];
}

function markPicker() {
  for (const b of picker?.querySelectorAll('[data-range]') ?? []) b.setAttribute('aria-checked', b.dataset.range === rangeKey ? 'true' : 'false');
}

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
  if (visible() && animated()) raf = requestAnimationFrame(loop);
}

/** Call when samples arrive, the view changes or the connection state flips. */
export function scopeKick() {
  if (!canvas) return;
  if (!w || !hgt) resize();
  if (!raf) raf = requestAnimationFrame(loop);
}

/**
 * `picker`: the range radio group (buttons with `data-range`); `logs()`: the event log lines
 * the page holds, to tell a crash from a restart; `onChange()`: the history or range changed.
 */
export function initScope(el, opts) {
  canvas = el;
  ctx = el.getContext('2d');
  picker = opts.picker;
  logs = opts.logs;
  changed = opts.onChange;
  const css = getComputedStyle(document.documentElement);
  const read = (name, fallback) => css.getPropertyValue(name).trim() || fallback;
  colors.accent = read('--accent', colors.accent);
  colors.danger = read('--danger', colors.danger);
  colors.grid = read('--line-faint', colors.grid);
  colors.dim = read('--text-3', colors.dim);
  colors.mono = read('--mono', colors.mono);
  markPicker();
  picker.addEventListener('click', (e) => {
    const b = e.target.closest('[data-range]');
    if (b) pick(b.dataset.range);
  });
  new ResizeObserver(resize).observe(el);
  document.addEventListener('visibilitychange', () => {
    if (!document.hidden && started) load(); // back from the lock screen: what happened meanwhile
    scopeKick();
  });
  scopeKick();
}

/** Whether the event log says the machine crashed before boot `b` (the one after `a`). */
function crashed(a, b) {
  const lines = logs();
  const seen = crashes.get(b.first);
  if (seen && seen.n === lines.length) return seen.crash;
  const crash = lines.some((e) => {
    const at = num(obj(e).at);
    return at != null && at >= a.last - 60_000 && at <= b.first + 900_000 && CRASH.test(str(e.message));
  });
  crashes.set(b.first, { n: lines.length, crash });
  return crash;
}

const pad2 = (n) => String(n).padStart(2, '0');

function draw() {
  if (!ctx || !w || !hgt) return;
  const samples = S.samples;
  const last = samples.length ? samples[samples.length - 1].at : 0;
  const still = !animated();
  // Reduced motion: no scrolling between samples, the window ends at the newest one.
  const tNow = reducedMotion() && !S.stale && last ? last : serverNow() - LAG_MS;
  const plotW = w - HEAD, plotH = hgt - AXIS_H;
  const span = scopeWindow();
  const x = (t) => plotW - ((tNow - t) / span) * plotW;
  const t0 = tNow - span;
  const gapMs = Math.max(GAP_MS, bucketMs * 2.5);
  ctx.clearRect(0, 0, w, hgt);

  // time grid, aligned to the local clock, with a time under every line there is room for
  const every = GRID.find(([upTo]) => span <= upTo)[1];
  const off = -new Date(tNow).getTimezoneOffset() * 60000;
  const stride = Math.max(1, Math.ceil(44 / ((plotW * every) / span)));
  ctx.font = `10px ${colors.mono}`;
  ctx.textAlign = 'center';
  ctx.textBaseline = 'alphabetic';
  for (let t = Math.ceil((t0 + off) / every) * every - off; t <= tNow; t += every) {
    const gx = Math.round(x(t));
    ctx.fillStyle = colors.grid;
    ctx.fillRect(gx, 0, 1, plotH);
    if (Math.round((t + off) / every) % stride || gx < 16 || gx > w - 16) continue;
    const d = new Date(t);
    ctx.fillStyle = colors.dim;
    ctx.fillText(`${pad2(d.getHours())}:${pad2(d.getMinutes())}`, gx, hgt - 4);
  }

  // machine restarts: the dark time shaded, a dashed line where the new boot began
  const marks = [];
  for (let i = 1; i < boots.length; i++) {
    const a = boots[i - 1], b = boots[i];
    if (b.first < t0 || b.first > tNow) continue;
    const crash = crashed(a, b);
    const gx0 = Math.max(0, x(a.last)), gx1 = Math.round(x(b.first)) + 0.5;
    ctx.fillStyle = colors.grid;
    ctx.fillRect(gx0, 0, gx1 - gx0, plotH);
    ctx.save();
    ctx.setLineDash([2, 3]);
    ctx.strokeStyle = crash ? colors.danger : colors.dim;
    ctx.globalAlpha = 0.9;
    ctx.lineWidth = 1;
    ctx.beginPath();
    ctx.moveTo(gx1, 0);
    ctx.lineTo(gx1, plotH);
    ctx.stroke();
    ctx.restore();
    marks.push({ gx: gx1, crash });
  }

  const bandH = plotH / BANDS.length;
  const dead = S.stale && samples.length > 0;
  BANDS.forEach((band, i) => {
    const top = i * bandH + 10, bottom = (i + 1) * bandH - 8;
    let lo = Infinity, hi = -Infinity, first = -1, peaks = false;
    for (let j = samples.length - 1; j >= 0 && samples[j].at >= t0 - gapMs; j--) {
      const v = band.get(samples[j]);
      first = j;
      if (v == null) continue;
      if (v < lo) lo = v;
      const m = band.max?.(samples[j]) ?? v;
      if (m > v + 0.05) peaks = true;
      if (m > hi) hi = m;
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
    const { lo: ya, hi: yb } = ranges[i];
    const y = (v) => bottom - ((v - ya) / (yb - ya)) * (bottom - top);

    ctx.save();
    ctx.beginPath();
    ctx.rect(0, i * bandH, plotW, bandH);
    ctx.clip();
    ctx.lineWidth = 1.5;
    ctx.lineJoin = 'round';
    if (peaks) { // downsampled temperature: the hottest second of each point, faint above the average
      ctx.beginPath();
      let prev = null;
      for (let j = first; j < samples.length; j++) {
        const s = samples[j], v = band.max(s);
        if (v == null) { prev = null; continue; }
        if (prev == null || s.at - prev > gapMs) ctx.moveTo(x(s.at), y(v)); else ctx.lineTo(x(s.at), y(v));
        prev = s.at;
      }
      ctx.strokeStyle = colors.accent;
      ctx.globalAlpha = dead ? 0.15 : 0.3;
      ctx.lineWidth = 1;
      ctx.stroke();
      ctx.lineWidth = 1.5;
    }
    ctx.beginPath();
    let prev = null, startX = 0, endX = 0, endY = 0, endAt = 0;
    const segments = [];
    for (let j = first; j < samples.length; j++) {
      const s = samples[j], v = band.get(s);
      if (v == null) { prev = null; continue; }
      const px = x(s.at), py = y(v);
      if (prev == null || s.at - prev > gapMs) {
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

  // the restart labels last, on a cleared patch so no trace runs through them; the newest
  // first, an older one shortened or left out where it would run into it (its line stays)
  ctx.font = `500 10px ${colors.mono}`;
  ctx.textAlign = 'left';
  ctx.textBaseline = 'top';
  let free = plotW; // labels may not reach past this x
  for (const m of marks.reverse()) {
    for (const text of m.crash ? ['Crashed, restarted', 'Crashed'] : ['Restarted']) {
      const tw = ctx.measureText(text).width;
      let lx = m.gx + 4;
      if (lx + tw > free) lx = m.gx - 4 - tw;
      if (lx < 2 || lx + tw > free) continue;
      ctx.clearRect(lx - 3, 0, tw + 6, 14);
      ctx.fillStyle = m.crash ? colors.danger : colors.dim;
      ctx.fillText(text, lx, 2);
      free = lx - 8;
      break;
    }
  }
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
