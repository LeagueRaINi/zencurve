// Small helpers shared by the dashboard modules. Every reader tolerates null and
// unexpected types: the UI must never throw on what the daemon sends.

export const isObj = (v) => v !== null && typeof v === 'object' && !Array.isArray(v);
export const obj = (v) => (isObj(v) ? v : {});
export const arr = (v) => (Array.isArray(v) ? v : []);
export const num = (v) => (typeof v === 'number' && Number.isFinite(v) ? v : null);
export function str(v) {
  if (typeof v === 'string') return v;
  if (v == null) return '';
  if (typeof v === 'object') {
    try { return JSON.stringify(v); } catch { return ''; }
  }
  return String(v);
}

export const $ = (sel, root = document) => root.querySelector(sel);

/** h('button', { class: 'btn', onclick: fn, 'aria-label': 'x' }, 'text', child) */
export function h(tag, props, ...kids) {
  const el = document.createElement(tag);
  for (const [k, v] of Object.entries(props || {})) {
    if (v == null || v === false) continue;
    if (k === 'class') el.className = v;
    else if (k.startsWith('on') && typeof v === 'function') el.addEventListener(k.slice(2), v);
    else if (k.includes('-') || k === 'role' || k === 'for' || k === 'scope') el.setAttribute(k, v === true ? '' : v);
    else el[k] = v;
  }
  for (const kid of kids.flat()) if (kid != null && kid !== false) el.append(kid);
  return el;
}

export function setText(el, value) {
  const t = value == null ? '' : String(value);
  if (el && el.textContent !== t) el.textContent = t;
}

export function setAttr(el, name, value) {
  if (!el) return;
  if (value == null || value === false) {
    if (el.hasAttribute(name)) el.removeAttribute(name);
    return;
  }
  const v = value === true ? '' : String(value);
  if (el.getAttribute(name) !== v) el.setAttribute(name, v);
}

export function show(el, visible) {
  if (el && el.hidden === !!visible) el.hidden = !visible;
}

export const store = {
  get(key) {
    try { return localStorage.getItem(key); } catch { return null; }
  },
  set(key, value) {
    try {
      if (value == null) localStorage.removeItem(key);
      else localStorage.setItem(key, value);
    } catch { /* storage unavailable (private mode): keep working without it */ }
  },
};

// ------------------------------------------------------------------ formatting

/** Curve Optimizer offset: -39, 0, +5. */
export function fmtOff(v) {
  const n = num(v);
  if (n == null) return '—';
  return n > 0 ? `+${n}` : String(n);
}

export function fmtNum(v, digits = 0, unit = '') {
  const n = num(v);
  return n == null ? '—' : `${n.toFixed(digits)}${unit}`;
}

/** 42 s, 4 m 05 s, 1 h 03 m */
export function fmtDur(seconds) {
  const n = num(seconds);
  if (n == null) return '—';
  const s = Math.max(0, Math.round(n));
  const hh = Math.floor(s / 3600), mm = Math.floor((s % 3600) / 60), ss = s % 60;
  if (hh) return `${hh} h ${String(mm).padStart(2, '0')} m`;
  if (mm) return `${mm} m ${String(ss).padStart(2, '0')} s`;
  return `${ss} s`;
}

/** 4:05, 1:03:20 */
export function fmtClock(seconds) {
  const n = num(seconds);
  if (n == null) return '—';
  const s = Math.max(0, Math.floor(n));
  const hh = Math.floor(s / 3600), mm = Math.floor((s % 3600) / 60), ss = String(s % 60).padStart(2, '0');
  return hh ? `${hh}:${String(mm).padStart(2, '0')}:${ss}` : `${mm}:${ss}`;
}

function validDate(ms) {
  const n = num(ms);
  if (n == null) return null;
  const d = new Date(n);
  return Number.isNaN(d.getTime()) ? null : d;
}

export function fmtTime(ms) {
  const d = validDate(ms);
  if (!d) return '—';
  const sameDay = d.toDateString() === new Date().toDateString();
  const time = d.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit', second: '2-digit' });
  return sameDay ? time : `${d.toLocaleDateString([], { month: 'short', day: 'numeric' })} ${time}`;
}

export function fmtDateTime(ms) {
  const d = validDate(ms);
  return d ? d.toLocaleString([], { year: 'numeric', month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' }) : '—';
}

/** [0,1,2,3,5,7] -> "0–3, 5, 7" */
export function coreRanges(list) {
  const cores = [...new Set(arr(list).map(num).filter((n) => n != null))].sort((a, b) => a - b);
  const out = [];
  for (let i = 0; i < cores.length; i++) {
    let j = i;
    while (j + 1 < cores.length && cores[j + 1] === cores[j] + 1) j++;
    out.push(j > i + 1 ? `${cores[i]}–${cores[j]}` : j === i + 1 ? `${cores[i]}, ${cores[j]}` : `${cores[i]}`);
    i = j;
  }
  return out.join(', ');
}

// ------------------------------------------------------------------ sparklines

const GAP_MS = 8000; // a hole in the samples longer than this breaks the line

/**
 * SVG path for points [[at, value|null], ...] on a 100 x 24 viewBox spanning [t0, t1].
 * `minSpan` keeps sensor noise from looking like a cliff.
 */
export function sparkPath(points, t0, t1, minSpan) {
  let lo = Infinity, hi = -Infinity;
  for (const [, v] of points) {
    if (v == null) continue;
    if (v < lo) lo = v;
    if (v > hi) hi = v;
  }
  if (lo === Infinity) return { d: '', lo: null, hi: null };
  const dataLo = lo, dataHi = hi;
  if (hi - lo < minSpan) {
    const mid = lo / 2 + hi / 2; // no overflow near Number.MAX_VALUE
    lo = mid - minSpan / 2;
    hi = mid + minSpan / 2;
  }
  const span = Math.max(1, t1 - t0), range = hi - lo || 1;
  let d = '', prev = null;
  for (const [at, v] of points) {
    const y = 22.5 - ((v - lo) / range) * 21;
    if (v == null || at < t0 || !Number.isFinite(y)) { prev = null; continue; }
    const x = (((at - t0) / span) * 100).toFixed(2);
    d += `${prev == null || at - prev > GAP_MS ? 'M' : 'L'}${x} ${y.toFixed(2)}`;
    prev = at;
  }
  return { d, lo: dataLo, hi: dataHi };
}

// ------------------------------------------------------------------ clipboard

/** Clipboard API needs a secure context; a LAN http:// page usually is not one. */
export async function copyText(text) {
  try {
    if (navigator.clipboard && window.isSecureContext) {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch { /* fall through to the legacy path */ }
  const ta = h('textarea', { value: text, readOnly: true, class: 'offscreen', 'aria-hidden': 'true' });
  document.body.append(ta);
  ta.select();
  let ok = false;
  try { ok = document.execCommand('copy'); } catch { ok = false; }
  ta.remove();
  return ok;
}
