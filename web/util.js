// Small helpers shared by the UI modules. Every reader tolerates null and unexpected
// types: the UI must never throw on what the daemon sends. Daemon strings only ever reach
// the page through textContent (h() children, setText) or element properties.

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
export const clamp = (v, lo, hi) => Math.min(hi, Math.max(lo, v));

/** A number never breaks from its unit: "10 s", "55 %", "9 d ago" keep a no-break space. */
const UNIT = /(\d) (?=(?:%|s|min|h|d|MHz|RPM|V|W|MB|°C)(?![\p{L}\d]))/gu;
const nb = (t) => (t.includes(' ') ? t.replace(UNIT, '$1\u00a0') : t);

/**
 * Daemon text is shown as sent; only its typography follows the page: a real minus sign
 * before a number and a typographic apostrophe.
 */
export const typo = (v) => str(v).replace(/(^|[\s(:=])-(?=\d)/g, '$1−').replace(/(\p{L})'(?=\p{L})/gu, '$1’');

/** A reason as a sentence: trimmed, first letter upper case, closed by a full stop. */
export function sentence(v) {
  const t = typo(v).trim();
  if (!t) return '';
  return `${t[0].toUpperCase()}${t.slice(1)}${/[.!?…:]$/.test(t) ? '' : '.'}`;
}

/** A 24 px line icon from its path data, as the ones in index.html. */
export function icon(d) {
  const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
  svg.setAttribute('viewBox', '0 0 24 24');
  svg.setAttribute('class', 'ico');
  svg.setAttribute('aria-hidden', 'true');
  const path = document.createElementNS('http://www.w3.org/2000/svg', 'path');
  path.setAttribute('d', d);
  svg.append(path);
  return svg;
}
export const ICON_CLOSE = 'M6 6l12 12M18 6 6 18';

export const $ = (sel, root = document) => root.querySelector(sel);
export const $$ = (sel, root = document) => [...root.querySelectorAll(sel)];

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
  // children nest freely (a part of a line may itself be a list of parts): flatten all the way, so a node never becomes text
  for (const kid of kids.flat(Infinity)) if (kid != null && kid !== false) el.append(typeof kid === 'string' ? nb(kid) : kid);
  return el;
}

export function setText(el, value) {
  const t = value == null ? '' : nb(String(value));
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

export function setClass(el, name) {
  if (el && el.className !== name) el.className = name;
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
  /** False where the browser refuses to store anything (some private modes, blocked site data). */
  works() {
    try {
      localStorage.setItem('zencurve.probe', '1');
      localStorage.removeItem('zencurve.probe');
      return true;
    } catch { return false; }
  },
};

export const reducedMotion = () => matchMedia('(prefers-reduced-motion: reduce)').matches;

/** Restarts a one-shot CSS animation class on an element. */
export function flash(el, name) {
  if (!el || reducedMotion()) return;
  el.classList.remove(name);
  void el.offsetWidth;
  el.classList.add(name);
  el.addEventListener('animationend', () => el.classList.remove(name), { once: true });
}

// ------------------------------------------------------------------ formatting

/** Curve Optimizer offset with a real minus sign: −39, 0, +5. */
export function fmtOff(v) {
  const n = num(v);
  if (n == null) return '—';
  return n > 0 ? `+${n}` : n < 0 ? `−${-n}` : '0';
}

/** "+4", "4", "-23", "−23" (as fmtOff writes it) → the offset; '' → null; anything else → NaN. */
export function parseOff(text) {
  const t = String(text).trim().replace(/[\u2212\u2013]/g, '-');
  if (!t) return null;
  return /^[+-]?\d+$/.test(t) ? Number(t) : NaN;
}

export function fmtNum(v, digits = 0, unit = '') {
  const n = num(v);
  return n == null ? '—' : `${n.toFixed(digits)}${unit}`;
}

/** 42 s, 4 min 05 s, 1 h 03 min */
export function fmtDur(seconds) {
  const n = num(seconds);
  if (n == null) return '—';
  const s = Math.max(0, Math.round(n));
  const hh = Math.floor(s / 3600), mm = Math.floor((s % 3600) / 60), ss = s % 60;
  if (hh) return `${hh} h ${String(mm).padStart(2, '0')} min`;
  if (mm) return `${mm} min ${String(ss).padStart(2, '0')} s`;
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

const two = (n) => String(n).padStart(2, '0');

/** 24 h wall clock, with the date when it is not today. */
export function fmtTime(ms) {
  const d = validDate(ms);
  if (!d) return '—';
  const time = `${two(d.getHours())}:${two(d.getMinutes())}:${two(d.getSeconds())}`;
  return d.toDateString() === new Date().toDateString() ? time : `${d.toLocaleDateString([], { month: 'short', day: 'numeric' })} ${time}`;
}

export function fmtDateTime(ms) {
  const d = validDate(ms);
  return d ? `${d.toLocaleDateString([], { year: 'numeric', month: 'short', day: 'numeric' })} ${two(d.getHours())}:${two(d.getMinutes())}` : '—';
}

/** A unit of a full pass in words: "FFT 5600K" (Prime95's sizes end in K), "test BKT" (y-cruncher's component tests). */
export const unitName = (u) => (/^\d+K$/.test(str(u)) ? `FFT ${u}` : `test ${str(u)}`);

/** "just now", "42 s ago", "5 min ago", "3 h ago", "2 d ago" relative to `now`. */
export function fmtAgo(ms, now) {
  const n = num(ms);
  if (n == null) return 'never';
  const s = Math.max(0, (now - n) / 1000);
  if (s < 10) return 'just now';
  if (s < 90) return `${Math.round(s)} s ago`;
  if (s < 5400) return `${Math.round(s / 60)} min ago`;
  if (s < 129600) return `${Math.round(s / 3600)} h ago`;
  return `${Math.round(s / 86400)} d ago`;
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

// ------------------------------------------------------------------ clipboard

/**
 * navigator.clipboard needs a secure context, which a LAN http:// page is not: copy goes
 * through a selected off-screen textarea and execCommand('copy').
 */
export function copyText(text) {
  const ta = h('textarea', { value: text, readOnly: true, className: 'offscreen' });
  ta.setAttribute('aria-hidden', 'true');
  document.body.append(ta);
  ta.select();
  ta.setSelectionRange(0, text.length);
  let ok = false;
  try { ok = document.execCommand('copy'); } catch { ok = false; }
  ta.remove();
  return ok;
}

// ------------------------------------------------------------------ vendored libraries

const scripts = new Map();
/**
 * A vendored library that ships as a classic script defining one global (vendor/*.js),
 * loaded from this origin once, on first use. Resolves to that global; a failed load can be
 * tried again.
 */
export function classicScript(src, name) {
  if (window[name] != null) return Promise.resolve(window[name]);
  if (!scripts.has(src)) {
    scripts.set(src, new Promise((resolve, reject) => {
      const s = document.createElement('script');
      s.src = src;
      s.onload = () => (window[name] != null ? resolve(window[name]) : reject(new Error(`${src} did not define ${name}`)));
      s.onerror = () => { scripts.delete(src); s.remove(); reject(new Error(`${src} could not be loaded`)); };
      document.head.append(s);
    }));
  }
  return scripts.get(src);
}

// ------------------------------------------------------------------ press and hold

const HOLD_MS = 900;

/**
 * Press-and-hold for destructive or disruptive actions: a [data-hold] element fires a
 * bubbling `hold` event after it was held for HOLD_MS with the pointer, Enter or Space.
 * Releasing early cancels. The fill is CSS (.holding); nothing here confirms by dialog.
 *
 * A completed hold must not also click: on touch the release would otherwise activate
 * whatever is under the finger by then (the control that replaced the held one). Every
 * click is swallowed from the moment the hold fires until shortly after the release.
 */
export function initHold() {
  let cur = null, held = false, swallowUntil = 0;
  document.addEventListener('click', (e) => {
    if (performance.now() >= swallowUntil) return;
    e.stopImmediatePropagation();
    e.preventDefault();
  }, true);
  const released = () => {
    if (!held) return;
    held = false;
    swallowUntil = performance.now() + 350;
  };
  const cancel = () => {
    if (!cur) return;
    clearTimeout(cur.timer);
    cur.el.classList.remove('holding');
    cur.el.classList.add('nudge'); // released early: the label reminds to hold
    const el = cur.el;
    setTimeout(() => el.classList.remove('nudge'), 1200);
    cur = null;
  };
  const start = (el) => {
    if (cur || el.disabled) return;
    el.classList.remove('nudge');
    el.classList.add('holding');
    cur = {
      el,
      timer: setTimeout(() => {
        cur = null;
        el.classList.remove('holding');
        el.classList.add('held');
        setTimeout(() => el.classList.remove('held'), 500);
        held = true;
        swallowUntil = performance.now() + 10000; // until the release, however long the finger stays
        el.dispatchEvent(new CustomEvent('hold', { bubbles: true }));
      }, HOLD_MS),
    };
  };
  const target = (e) => (e.target instanceof Element ? e.target.closest('[data-hold]') : null);
  document.addEventListener('pointerdown', (e) => {
    const el = target(e);
    if (el && e.button === 0) start(el);
  });
  for (const ev of ['pointerup', 'pointercancel']) document.addEventListener(ev, () => { released(); cancel(); }, true);
  document.addEventListener('pointermove', (e) => {
    if (!cur) return;
    const r = cur.el.getBoundingClientRect();
    if (e.clientX < r.left - 12 || e.clientX > r.right + 12 || e.clientY < r.top - 12 || e.clientY > r.bottom + 12) cancel();
  });
  document.addEventListener('keydown', (e) => {
    const el = target(e);
    if (!el || (e.key !== 'Enter' && e.key !== ' ')) return;
    e.preventDefault(); // no synthetic click
    if (!e.repeat) start(el);
  });
  document.addEventListener('keyup', (e) => {
    if (e.key !== 'Enter' && e.key !== ' ') return;
    released();
    if (cur) { e.preventDefault(); cancel(); }
  });
  document.addEventListener('focusout', (e) => { if (cur && e.target === cur.el) cancel(); });
  document.addEventListener('contextmenu', (e) => { if (target(e)) e.preventDefault(); }); // long press on touch
  window.addEventListener('blur', () => { released(); cancel(); });
}
