// Fan and pump headers (docs/api.md, /api/fans; DESIGN.md I10): the Cooling pane in
// Settings with its curve editor, and the small speed readouts beside the telemetry.
// A header on "BIOS" is never written; "Fixed" holds a duty; "Curve" maps the hottest of
// its sensors through a curve the owner shapes. Settings apply while the daemon runs.
import { $, h, isObj, obj, arr, num, str, clamp, setText, setAttr, show, typo } from './util.js';
import { S, getJSON, command, toast, failText, generalGate, setWhy, daemonState } from './state.js';
import { signed, isPaired, cleanName } from './auth.js';

const IDENTIFY_MS = 8000; // docs/api.md: the header runs at 100 % for 8 s
const MAX_POINTS = 8, MIN_POINTS = 2, MAX_SOURCES = 4;
const NEW_CURVE = { sources: ['cpu'], points: [[40, 40], [60, 60], [80, 100]], hysteresis_c: 3, ramp_pct_per_s: 8 };
const SVG = 'http://www.w3.org/2000/svg';
const F = { data: null, error: '', loading: false, rows: new Map(), ident: new Map(), busy: false, lastLoad: 0, key: null, accessError: '' };
const LOW_DUTY = 20; // below this a stopped rotor is not detected (docs/api.md, `stalled`)

const headers = () => arr(F.data?.headers).filter((x) => isObj(x) && str(x.id));
const sensors = () => arr(F.data?.sensors).filter((x) => isObj(x) && str(x.id));
export const fanName = (x) => str(x.name) || str(x.label) || str(x.id);

/** States the owner must notice (I8): a stopped header paused the session; a blind curve runs at 100 %. */
export function fanAlerts() {
  const out = [];
  for (const x of headers()) {
    if (x.stalled === true) {
      out.push({ tone: 'bad', head: `${fanName(x)} stopped`, link: ['#/settings/cooling', 'Open Cooling'],
        text: `It read 0 RPM for 10 s while driven at ${num(x.target_pct) ?? num(x.fixed_pct) ?? '?'} %. A running session is paused for that reason. Check that it spins before you resume.` });
    } else if (x.failsafe === true) {
      out.push({ tone: 'warn', head: `${fanName(x)} runs at 100 %: failsafe`, link: ['#/settings/cooling', 'Open Cooling'],
        text: 'None of its curve’s sensors could be read for 10 s, so it runs at full speed until one can.' });
    } else if (x.controllable !== false && str(x.reason)) {
      out.push({ tone: 'warn', head: `${fanName(x)}: the tuner fell back`, link: ['#/settings/cooling', 'Open Cooling'], text: typo(x.reason) });
    }
  }
  return out;
}

/**
 * The temperature a sensor reads now, as the fan control sees it: /api/fans decides whether
 * a sensor is readable at all (a failsafe must not sit beside a reading); for the CPU the
 * status stream then gives the fresher value (1 Hz).
 */
function sensorTemp(id) {
  const seen = num(sensors().find((s) => s.id === id)?.temp_c);
  if (seen != null && id === 'cpu' && !S.stale) return num(obj(S.status?.telemetry).tctl_c) ?? seen;
  return seen;
}

/** rpm and duty as live as we have them: the status stream carries them once a second. */
function live(x) {
  const t = arr(obj(S.status?.telemetry).fans).find((f) => isObj(f) && f.id === x.id);
  return t && !S.stale ? { rpm: num(t.rpm), duty: num(t.duty_pct) } : { rpm: num(x.rpm), duty: num(x.duty_pct) };
}

export async function loadFans() {
  if (F.loading) return;
  F.loading = true;
  F.lastLoad = Date.now();
  try {
    const d = await getJSON('/api/fans');
    F.data = isObj(d) ? d : null;
    F.error = '';
  } catch (e) {
    F.error = e.status === 404 ? 'This tuner has no fan control.' : `Could not load the fan headers: ${e.message}`;
  } finally {
    F.loading = false;
  }
  renderCooling();
  renderFanReadouts();
}

/** Refetch when the daemon's state flips: `stalled` and `failsafe` follow it. */
export function watchFans() {
  const key = `${daemonState()}|${str(obj(S.status?.session).id)}|${arr(obj(S.status?.telemetry).fans).length}|${str(obj(S.status?.clock).epoch)}`;
  if (key === F.key) return;
  F.key = key;
  loadFans();
}

// `errors: [{ header, field, message }]` of a refused PUT: where each message is shown.
const ERR_FIELDS = { 'curve.points': 'points', 'curve.sources': 'sources', 'curve.hysteresis_c': 'hyst', 'curve.ramp_pct_per_s': 'ramp',
  fixed_pct: 'fixed', name: 'name' };

/** Saves one header. The tuner's validation errors land at the fields they name. */
async function putFan(row, x, patch) {
  if (F.busy) return false;
  if (!isPaired()) { toast('warn', 'This device is read-only. Pair it to use the controls.'); return false; }
  const id = str(x.id);
  F.busy = true;
  row.errors = {};
  renderCooling();
  let ok = false;
  try {
    const r = await signed('PUT', '/api/fans', { headers: { [id]: patch } });
    if (r.ok && isObj(r.data)) {
      F.data = r.data;
      ok = true;
    } else if (r.status === 400 && arr(obj(r.data).errors).some(isObj)) {
      for (const e of arr(r.data.errors).filter(isObj)) {
        if (e.header != null && str(e.header) !== id) continue;
        const message = typo(e.message) || 'Not accepted.';
        // `curve.points.<i>`, `curve.sources.<i>`: about one entry of the curve that was sent (0-based)
        const entry = /^curve\.(points|sources)\.(\d+)$/.exec(str(e.field));
        if (entry) {
          const at = row.errors[entry[1] === 'points' ? 'pointAt' : 'sourceAt'] ??= new Map(), i = Number(entry[2]);
          at.set(i, [...(at.get(i) ?? []), message]);
          continue;
        }
        const field = Object.hasOwn(ERR_FIELDS, str(e.field)) ? ERR_FIELDS[str(e.field)] : 'other';
        (row.errors[field] ??= []).push(message);
      }
      // the sensors as they were sent: an index names one of them, also one that has no chip here
      if (row.errors.sourceAt) row.errors.sourceIds = arr(patch.curve?.sources).map(str);
      // the first point a message is about becomes the selected one, so its inputs show it
      if (row.errors.pointAt) row.graph.select(Math.min(...row.errors.pointAt.keys()));
      toast('bad', 'The tuner did not accept these fan settings. Nothing was changed; see the marked fields.');
    } else {
      toast('bad', failText(r));
    }
  } catch (e) {
    toast('bad', `${e.message}. Nothing was saved.`);
  }
  F.busy = false;
  if (!ok) await loadFans(); // show what the daemon holds, not what was tried
  renderCooling(true);
  renderFanReadouts();
  return ok;
}

async function identify(x) {
  const id = str(x.id);
  if (F.ident.has(id)) return;
  const r = await command('POST', `/api/fans/${encodeURIComponent(id)}/identify`, {});
  if (r?.ok) {
    F.ident.set(id, Date.now() + IDENTIFY_MS);
    const row = F.rows.get(id);
    if (row) { // the fill runs for the 8 s
      row.ident.classList.remove('is-running');
      void row.ident.offsetWidth;
      row.ident.classList.add('is-running');
    }
  }
  renderCooling();
}

// ------------------------------------------------------------------ curve editor

const sv = (tag, attrs, ...kids) => {
  const el = document.createElementNS(SVG, tag);
  for (const [k, v] of Object.entries(attrs || {})) el.setAttribute(k, v);
  el.append(...kids);
  return el;
};
const cloneCurve = (c) => ({
  sources: arr(c?.sources).map(str).filter(Boolean).slice(0, MAX_SOURCES),
  points: arr(c?.points).filter((p) => Array.isArray(p) && num(p[0]) != null && num(p[1]) != null).map((p) => [p[0], p[1]]).slice(0, MAX_POINTS),
  hysteresis_c: num(c?.hysteresis_c) ?? 3,
  ramp_pct_per_s: num(c?.ramp_pct_per_s) ?? 8,
});
const sameCurve = (a, b) => JSON.stringify(a) === JSON.stringify(b);

/**
 * The curve graph: temperature across, duty up. Points are dragged with touch or mouse and
 * moved with the arrow keys when focused; the live marker shows where on the curve the
 * header is right now. `curve()` returns the draft being edited; `changed()` is called
 * after every edit.
 */
function makeGraph(curve, changed) {
  const PAD = { l: 44, r: 20, t: 12, b: 22 };
  const grid = sv('g', { class: 'curve__grid' }), area = sv('path', { class: 'curve__area' }), line = sv('path', { class: 'curve__line' });
  // the live marker: a line at the temperature and a dot at the duty; the number itself is on the sensor chip
  const liveLine = sv('line', { class: 'curve__now', y1: '0' }), liveDot = sv('circle', { class: 'curve__nowdot', r: '4.5' });
  const liveRing = sv('circle', { class: 'curve__target', r: '4.5' });
  const liveG = sv('g', { class: 'curve__live' }, liveLine, liveRing, liveDot);
  const ptsG = sv('g', { class: 'curve__pts' });
  const svg = sv('svg', { class: 'curve', role: 'group', 'aria-label': 'Fan curve: temperature across, duty up' }, grid, area, line, liveG, ptsG);
  const g = { el: svg, sel: 0, w: 0, hgt: 0, lo: 20, hi: 100, domainKey: '', nodes: [], drag: null, liveState: null, onSelect: () => {}, bad: () => false };

  const x = (t) => PAD.l + ((t - g.lo) / (g.hi - g.lo)) * (g.w - PAD.l - PAD.r);
  const y = (d) => PAD.t + (1 - d / 100) * (g.hgt - PAD.t - PAD.b);
  const tAt = (px) => g.lo + ((px - PAD.l) / (g.w - PAD.l - PAD.r)) * (g.hi - g.lo);
  const dAt = (py) => (1 - (py - PAD.t) / (g.hgt - PAD.t - PAD.b)) * 100;

  /** Temperatures strictly rise, duties never fall: a point moves only between its neighbours. */
  function fit(i, t, d) {
    const p = curve().points, prev = p[i - 1], next = p[i + 1];
    return [clamp(Math.round(t), prev ? prev[0] + 1 : 0, next ? next[0] - 1 : 120),
      clamp(Math.round(d), prev ? prev[1] : 0, next ? next[1] : 100)];
  }
  function move(i, t, d) {
    const p = curve().points;
    if (!p[i]) return;
    const [nt, nd] = fit(i, t, d);
    if (nt === p[i][0] && nd === p[i][1]) return;
    p[i] = [nt, nd];
    changed();
    g.draw();
  }
  g.select = (i) => { g.sel = clamp(i, 0, curve().points.length - 1); g.draw(); g.onSelect(); };
  g.add = () => {
    const p = curve().points;
    if (p.length >= MAX_POINTS) return;
    // into the widest gap beside the selected point, on the line that is already there
    let i = g.sel < p.length - 1 ? g.sel : g.sel - 1;
    if (p[i + 1][0] - p[i][0] < 2) i = p.findIndex((q, k) => p[k + 1] && p[k + 1][0] - q[0] >= 2);
    if (i < 0) return;
    p.splice(i + 1, 0, [Math.round((p[i][0] + p[i + 1][0]) / 2), Math.round((p[i][1] + p[i + 1][1]) / 2)]);
    g.sel = i + 1;
    changed();
    g.draw();
    g.onSelect();
    g.nodes[g.sel]?.focus();
  };
  g.remove = () => {
    const p = curve().points;
    if (p.length <= MIN_POINTS) return;
    p.splice(g.sel, 1);
    g.sel = Math.min(g.sel, p.length - 1);
    changed();
    g.draw();
    g.onSelect();
  };
  g.set = (i, t, d) => move(i, t, d);

  function pointNode(i) {
    const node = sv('g', { class: 'curve__pt', tabindex: '0', role: 'slider' }, sv('circle', { class: 'curve__hit', r: '18' }), sv('circle', { class: 'curve__dot', r: '6' }));
    // Safari does not apply touch-action to SVG children: stop the page from scrolling under a drag
    node.addEventListener('touchstart', (e) => { if (!svg.classList.contains('is-locked')) e.preventDefault(); }, { passive: false });
    node.addEventListener('pointerdown', (e) => {
      if (e.button !== 0 || svg.classList.contains('is-locked')) return;
      e.preventDefault();
      node.setPointerCapture(e.pointerId);
      g.drag = i;
      g.select(i);
      node.focus();
    });
    node.addEventListener('pointermove', (e) => {
      if (g.drag !== i || !node.hasPointerCapture(e.pointerId)) return;
      const box = svg.getBoundingClientRect();
      move(i, tAt(e.clientX - box.left), dAt(e.clientY - box.top));
      g.onSelect();
    });
    const end = () => { g.drag = null; g.draw(); };
    node.addEventListener('pointerup', end);
    node.addEventListener('pointercancel', end);
    node.addEventListener('focus', () => { if (g.sel !== i) g.select(i); });
    node.addEventListener('keydown', (e) => {
      if (svg.classList.contains('is-locked')) return;
      const p = curve().points[i], step = e.shiftKey ? 5 : 1;
      if (e.key === 'ArrowLeft') move(i, p[0] - step, p[1]);
      else if (e.key === 'ArrowRight') move(i, p[0] + step, p[1]);
      else if (e.key === 'ArrowUp') move(i, p[0], p[1] + step);
      else if (e.key === 'ArrowDown') move(i, p[0], p[1] - step);
      else if (e.key === 'Delete' || e.key === 'Backspace') { g.remove(); g.nodes[g.sel]?.focus(); }
      else return;
      e.preventDefault();
      g.onSelect();
    });
    return node;
  }

  g.draw = () => {
    if (!g.w || !g.hgt) return;
    const p = curve().points;
    if (!p.length) return;
    // the visible range follows the curve: 20-100 °C unless a point lies outside
    const lo = clamp(Math.min(20, Math.floor(p[0][0] / 10) * 10), 0, 120), hi = clamp(Math.max(100, Math.ceil(p[p.length - 1][0] / 10) * 10), 0, 120);
    const dk = `${lo}|${hi}|${g.w}|${g.hgt}`;
    g.lo = lo; g.hi = hi;
    if (dk !== g.domainKey) {
      g.domainKey = dk;
      const parts = [];
      for (let d = 0; d <= 100; d += 25) {
        parts.push(sv('line', { x1: PAD.l, x2: g.w - PAD.r, y1: y(d), y2: y(d) }));
        const label = sv('text', { x: PAD.l - 8, y: y(d) + 3.5, 'text-anchor': 'end' });
        label.textContent = d === 100 ? '100\u00a0%' : `${d}`;
        parts.push(label);
      }
      for (let t = Math.ceil(lo / 20) * 20; t <= hi; t += 20) {
        parts.push(sv('line', { x1: x(t), x2: x(t), y1: PAD.t, y2: g.hgt - PAD.b }));
        const label = sv('text', { x: x(t), y: g.hgt - 6, 'text-anchor': 'middle' });
        label.textContent = `${t}\u00a0°C`;
        parts.push(label);
      }
      grid.replaceChildren(...parts);
      liveLine.setAttribute('y1', String(PAD.t));
      liveLine.setAttribute('y2', String(g.hgt - PAD.b));
    }
    const first = p[0], last = p[p.length - 1];
    const d = `M${x(lo).toFixed(1)} ${y(first[1]).toFixed(1)}${p.map((q) => `L${x(q[0]).toFixed(1)} ${y(q[1]).toFixed(1)}`).join('')}L${x(hi).toFixed(1)} ${y(last[1]).toFixed(1)}`;
    line.setAttribute('d', d);
    area.setAttribute('d', `${d}L${x(hi).toFixed(1)} ${y(0).toFixed(1)}L${x(lo).toFixed(1)} ${y(0).toFixed(1)}Z`);
    while (g.nodes.length > p.length) g.nodes.pop().remove();
    while (g.nodes.length < p.length) { const n = pointNode(g.nodes.length); g.nodes.push(n); ptsG.append(n); }
    g.sel = clamp(g.sel, 0, p.length - 1);
    p.forEach((q, i) => {
      const n = g.nodes[i];
      n.setAttribute('transform', `translate(${x(q[0]).toFixed(1)} ${y(q[1]).toFixed(1)})`);
      n.setAttribute('class', `curve__pt${i === g.sel ? ' is-sel' : ''}${g.drag === i ? ' is-drag' : ''}${g.bad(i) ? ' is-bad' : ''}`);
      n.setAttribute('aria-label', `Point ${i + 1} of ${p.length}`);
      n.setAttribute('aria-valuetext', `${q[0]} °C, ${q[1]} %`);
      n.setAttribute('aria-valuenow', String(q[1]));
    });
    if (g.liveState) g.live(g.liveState);
  };

  /** Where the header is right now: hottest source temperature, driven duty, and the target if it still ramps. */
  g.live = (state) => {
    g.liveState = state;
    const { temp, duty, target } = state;
    const on = temp != null && g.w > 0;
    liveG.classList.toggle('is-on', on);
    if (!on) return;
    const px = x(clamp(temp, g.lo, g.hi));
    liveLine.style.transform = `translateX(${px.toFixed(1)}px)`;
    liveDot.classList.toggle('is-off', duty == null);
    if (duty != null) liveDot.style.transform = `translate(${px.toFixed(1)}px, ${y(duty).toFixed(1)}px)`;
    const ramping = target != null && duty != null && Math.abs(target - duty) >= 2;
    liveRing.classList.toggle('is-off', !ramping);
    if (ramping) liveRing.style.transform = `translate(${px.toFixed(1)}px, ${y(target).toFixed(1)}px)`;
  };

  new ResizeObserver(() => {
    const r = svg.getBoundingClientRect();
    if (!r.width || !r.height) return;
    g.w = Math.round(r.width); g.hgt = Math.round(r.height);
    svg.setAttribute('viewBox', `0 0 ${g.w} ${g.hgt}`);
    g.draw();
  }).observe(svg);
  return g;
}

// ------------------------------------------------------------------ rows

/** A whole number with its unit. What is typed outside the range is said, not silently changed. */
function numberField(label, unit, min, max, onInput) {
  const input = h('input', { class: 'input num', type: 'number', min: String(min), max: String(max), step: '1', inputMode: 'numeric' });
  const err = h('span', { class: 'field__err', role: 'alert' });
  const f = { input, err, local: '' };
  f.say = (text) => {
    f.local = text;
    setAttr(input, 'aria-invalid', text ? 'true' : null);
    setText(err, text);
    err.hidden = !text;
  };
  input.addEventListener('input', () => {
    const v = Number(input.value);
    const ok = input.value.trim() !== '' && Number.isInteger(v) && v >= min && v <= max;
    f.say(ok ? '' : `A whole number from ${min} to ${max}.`);
    if (ok) onInput(v);
  });
  f.el = h('label', { class: 'field field--num' }, h('span', { class: 'field__label' }, label), h('span', { class: 'field__unit' }, input, h('span', {}, unit)), err);
  return f;
}

function makeRow(x) {
  const id = str(x.id);
  const cur = () => headers().find((y) => y.id === id) ?? x;
  const row = { id, draft: null, dirty: false, wantCurve: false, errors: {}, chips: new Map(), chipKey: null };
  const mark = () => {
    row.dirty = !sameCurve(row.draft, cloneCurve(cur().curve)) || str(cur().mode) !== 'curve';
    row.errors.pointAt = null; // the points changed: what the tuner said about the old ones no longer applies
    renderCooling();
  };

  // name, live values, state
  row.name = h('input', { class: 'input fan__name', maxLength: 24, placeholder: 'Name this header', autocomplete: 'off', spellcheck: false, 'aria-label': `Name of header ${id}` });
  row.saved = h('span', { class: 'saved', role: 'status' });
  const sayApplied = (text) => { // "Saved", where the change was made
    setText(row.saved, text);
    clearTimeout(row.savedTimer);
    row.savedTimer = setTimeout(() => setText(row.saved, ''), 4000);
  };
  row.name.addEventListener('change', async () => {
    const now = cur(), value = [...cleanName(row.name.value)].slice(0, 24).join('').trim(); // the device-name character rules, 24 at most
    if (value === str(now.name)) return;
    if (await putFan(row, now, { name: value || null })) sayApplied(value ? 'Saved' : 'Name cleared');
  });
  row.name.addEventListener('keydown', (e) => { if (e.key === 'Enter') { e.preventDefault(); row.name.blur(); } });
  row.rpm = h('span', { class: 'num fan__rpm' });
  row.duty = h('span', { class: 'num fan__duty' });
  row.idText = h('span', { class: 'fan__id num' });
  row.state = h('p', { class: 'fan__state' });
  row.why = h('p', { class: 'why' });
  row.errOther = h('p', { class: 'field__err' });
  row.errName = h('span', { class: 'field__err' });

  // mode
  const seg = (mode, label) => h('button', { type: 'button', class: 'segmented__item', role: 'radio', onclick: () => pickMode(mode) }, label);
  row.modes = { bios: seg('bios', 'BIOS'), fixed: seg('fixed', 'Fixed'), curve: seg('curve', 'Curve') };
  function pickMode(mode) {
    const now = cur(), was = str(now.mode);
    row.errors = {};
    if (mode === 'curve') { // a curve is shaped first and applied with its button
      row.wantCurve = true;
      if (!row.draft || !row.draft.points.length) row.draft = cloneCurve(isObj(now.curve) ? now.curve : NEW_CURVE);
      row.dirty = was !== 'curve' || row.dirty;
      return renderCooling();
    }
    row.wantCurve = false;
    row.dirty = false;
    row.draft = null;
    if (mode === was) return renderCooling();
    putFan(row, now, mode === 'fixed' ? { mode, fixed_pct: num(now.fixed_pct) ?? 100 } : { mode });
  }

  // fixed duty
  row.range = h('input', { type: 'range', class: 'range', min: '20', max: '100', step: '1', 'aria-label': `Fixed duty of ${id}, percent` });
  row.out = h('output', { class: 'num fan__pct' });
  row.paint = () => {
    setText(row.out, `${row.range.value} %`);
    row.range.style.setProperty('--fill', `${((Number(row.range.value) - 20) / 80) * 100}%`);
  };
  row.range.addEventListener('input', row.paint);
  row.range.addEventListener('change', () => putFan(row, cur(), { mode: 'fixed', fixed_pct: Number(row.range.value) }));
  row.errFixed = h('p', { class: 'field__err' });
  row.fixedBox = h('div', { class: 'fan__panel fan__fixed' }, h('div', { class: 'fan__slider' }, row.range, row.out), row.errFixed,
    h('p', { class: 'field__hint' }, 'The duty applies the moment you let go of the slider.'));

  // curve
  row.graph = makeGraph(() => row.draft ?? cloneCurve(NEW_CURVE), mark);
  row.selLabel = h('span', { class: 'curve__which' });
  // A point stays between its neighbours (temperatures rise, duties never fall): a typed
  // value outside that is not moved there silently.
  const typed = (f, at, v) => {
    const p = row.draft.points, i = row.graph.sel;
    row.graph.set(i, at === 0 ? v : p[i][0], at === 1 ? v : p[i][1]);
    const got = p[i][at];
    f.say(got === v ? '' : `Kept at ${got}: a point stays between its neighbours (${at === 0 ? 'temperatures rise' : 'duties never fall'}).`);
    syncSel();
  };
  const temp = numberField('Temperature', '°C', 0, 120, (v) => typed(temp, 0, v));
  const duty = numberField('Duty', '%', 0, 100, (v) => typed(duty, 1, v));
  for (const f of [temp, duty]) f.input.addEventListener('blur', () => { f.say(''); syncSel(); });
  row.addBtn = h('button', { type: 'button', class: 'btn btn--sm', onclick: () => row.graph.add() }, 'Add point');
  row.delBtn = h('button', { type: 'button', class: 'btn btn--sm btn--ghost', onclick: () => row.graph.remove() }, 'Remove');
  function syncSel() {
    const p = row.draft?.points ?? [], q = p[row.graph.sel];
    if (!q) return;
    setText(row.selLabel, `Point ${row.graph.sel + 1} of ${p.length}`);
    if (document.activeElement !== temp.input) { temp.input.value = String(q[0]); temp.say(''); }
    if (document.activeElement !== duty.input) { duty.input.value = String(q[1]); duty.say(''); }
    // what the tuner said about this very point, at its inputs
    const refused = row.errors.pointAt?.get(row.graph.sel);
    setErr(row.errPoint, refused);
    if (refused) for (const f of [temp, duty]) if (!f.local) setAttr(f.input, 'aria-invalid', 'true');
    show(row.lowHint, p.some((x) => x[1] < LOW_DUTY));
    row.addBtn.disabled = p.length >= MAX_POINTS || row.locked;
    row.delBtn.disabled = p.length <= MIN_POINTS || row.locked;
  }
  row.syncSel = syncSel;
  row.graph.bad = (i) => !!row.errors.pointAt?.has(i);
  row.errPoint = h('p', { class: 'field__err curve__pterr', role: 'alert' });
  row.graph.onSelect = syncSel;
  row.temp = temp; row.dutyIn = duty;
  row.errPoints = h('p', { class: 'field__err' });
  row.lowHint = h('p', { class: 'field__hint field__hint--warn', hidden: true },
    `Below ${LOW_DUTY} % this header may stop, and a stopped fan or pump is not detected below that duty.`);
  row.srcBox = h('div', { class: 'chips', role: 'group', 'aria-label': 'Sensors this curve follows; the hottest wins' });
  row.errSources = h('p', { class: 'field__err' });
  row.hyst = numberField('Hysteresis', '°C', 0, 10, (v) => { row.draft.hysteresis_c = v; mark(); });
  row.ramp = numberField('Ramp limit', '% per s', 1, 100, (v) => { row.draft.ramp_pct_per_s = v; mark(); });
  row.apply = h('button', { type: 'button', class: 'btn btn--primary', onclick: async () => {
    const ok = await putFan(row, cur(), { mode: 'curve', curve: cloneCurve(row.draft) });
    if (ok) { row.dirty = false; row.wantCurve = false; row.draft = null; renderCooling(true); }
  } }, 'Apply curve');
  row.revert = h('button', { type: 'button', class: 'btn btn--ghost', onclick: () => {
    row.draft = null; row.dirty = false; row.wantCurve = false; row.errors = {};
    renderCooling(true);
  } }, 'Revert');
  row.dirtyNote = h('span', { class: 'hint' });
  row.curveBox = h('div', { class: 'fan__panel fan__curve' },
    h('div', { class: 'curve-wrap' }, row.graph.el),
    row.errPoints, row.lowHint,
    h('div', { class: 'curve__sel' }, row.selLabel, temp.el, duty.el, h('div', { class: 'curve__selbtns' }, row.addBtn, row.delBtn), row.errPoint),
    h('div', { class: 'field' }, h('span', { class: 'field__label' }, 'Sensors', h('span', { class: 'field__aside' }, 'the hottest one drives the curve')), row.srcBox, row.errSources),
    h('div', { class: 'curve__opts' }, row.hyst.el, row.ramp.el,
      h('p', { class: 'field__hint' }, 'The duty rises at once and falls only after the temperature dropped by the hysteresis; changes are limited to the ramp.')),
    h('div', { class: 'curve__bar' }, row.apply, row.revert, row.dirtyNote));

  // identify
  row.identLabel = h('span', { class: 'btn__label' }, 'Identify');
  row.ident = h('button', { type: 'button', class: 'btn btn--sm fan__ident', title: 'Runs this header at full speed for 8 s, so you can tell which fan it is', onclick: () => identify(cur()) }, h('span', { class: 'hold-fill' }), row.identLabel);

  row.el = h('li', { class: 'fan' },
    h('div', { class: 'fan__head' },
      h('div', { class: 'fan__title' }, h('div', { class: 'fan__nameline' }, row.name, row.saved), row.errName, row.idText),
      h('div', { class: 'fan__live' }, h('span', { class: 'fan__speed' }, row.rpm, h('span', { class: 'unit' }, 'RPM')), row.duty)),
    row.state,
    h('div', { class: 'fan__ctl' },
      h('div', { class: 'segmented', role: 'radiogroup', 'aria-label': `Mode of ${id}` }, row.modes.bios, row.modes.fixed, row.modes.curve),
      row.ident),
    row.why, row.errOther, row.fixedBox, row.curveBox);
  return row;
}

function renderSources(row, locked) {
  const list = sensors(), picked = row.draft?.sources ?? [];
  const key = list.map((s) => s.id).join('|');
  if (key !== row.chipKey) {
    row.chipKey = key;
    row.chips.clear();
    row.srcBox.replaceChildren(...list.map((s) => {
      const id = str(s.id), val = h('span', { class: 'num chip__val' });
      const chip = h('button', { type: 'button', class: 'chip', onclick: () => {
        const src = row.draft.sources, at = src.indexOf(id);
        if (at >= 0) { if (src.length > 1) src.splice(at, 1); } else if (src.length < MAX_SOURCES) src.push(id);
        row.dirty = true;
        row.errors.sources = row.errors.sourceAt = null;
        renderCooling();
      } }, h('span', {}, str(s.label) || id), val);
      row.chips.set(id, { chip, val });
      return chip;
    }));
  }
  // the chips the tuner's messages are about (`curve.sources.<i>` of the curve that was sent)
  const badSources = new Set([...(row.errors.sourceAt?.keys() ?? [])].map((i) => row.errors.sourceIds?.[i]));
  let hottest = null, top = -Infinity;
  for (const id of picked) { const t = sensorTemp(id); if (t != null && t > top) { top = t; hottest = id; } }
  for (const [id, { chip, val }] of row.chips) {
    const on = picked.includes(id), t = sensorTemp(id);
    setAttr(chip, 'aria-pressed', on ? 'true' : 'false');
    setAttr(chip, 'data-hot', on && id === hottest ? 'true' : null);
    setAttr(chip, 'aria-invalid', badSources.has(id) ? 'true' : null);
    chip.disabled = locked || (on ? picked.length <= 1 : picked.length >= MAX_SOURCES);
    setText(val, t == null ? 'no reading' : `${t.toFixed(1)} °C`);
  }
  return hottest == null ? null : top;
}

function setErr(el, list) {
  setText(el, arr(list).join(' ')); // each is a sentence of its own
  show(el, arr(list).length > 0);
}

// ------------------------------------------------------------------ firmware access

let accessBusy = false;
async function setAccess(allow) {
  if (accessBusy) return;
  accessBusy = true;
  F.accessError = '';
  const r = await command('POST', '/api/fans/access', { allow }, allow
    ? 'Access is allowed. It takes effect after the tuner PC reboots.' : 'Access is withdrawn. That takes effect after the tuner PC reboots.');
  accessBusy = false;
  if (r?.ok && isObj(r.data) && F.data) F.data.access = r.data;
  // a refusal stays in the notice: a toast alone is gone before it is read
  else if (r && !r.ok) F.accessError = `${allow ? 'Access was not allowed' : 'Access was not withdrawn'}. ${failText(r)}`;
  else if (!r) F.accessError = 'Nothing was changed: the request did not reach the tuner.';
  await loadFans();
}

function renderAccess(gate) {
  const a = obj(F.data?.access), box = $('#fans-access');
  const needed = a.needed === true, allowed = a.allowed === true, active = a.active === true;
  const mode = needed && !allowed ? 'ask' : allowed && !active ? 'pending' : !allowed && active ? 'withdrawn' : allowed && active ? 'on' : '';
  show(box, !!mode);
  const key = `${mode}|${gate}|${accessBusy}|${F.accessError}|${str(F.data?.reason)}`;
  if (box.dataset.key === key) return;
  box.dataset.key = key;
  const lock = !!gate || accessBusy;
  // Allowing is a hold because it should be meant, not because it destroys anything: no red.
  const holdBtn = (label, onhold, danger) => h('button', { type: 'button', class: `btn${danger ? ' btn--danger' : ''}`, 'data-hold': '', disabled: lock, onhold },
    h('span', { class: 'hold-fill' }), h('span', { class: 'btn__label' }, label));
  const reboot = () => command('POST', '/api/power', { action: 'reboot' }, 'Reboot requested. A running session is paused and stays paused; this page reconnects when the tuner is back.');
  const head = (t) => h('strong', { class: 'notice__head' }, t), say = (t) => h('p', { class: 'notice__text' }, t);
  // The plain words lead; port range, driver and option name are for those who ask.
  const tech = h('details', { class: 'tech disc' }, h('summary', {}, 'Technical details'),
    str(F.data?.reason) ? h('p', {}, typo(F.data.reason)) : '',
    h('p', {}, 'Allowing access adds the kernel option acpi_enforce_resources=lax to the stick’s boot settings (on its EFI partition). It lets Linux use hardware ports that the firmware (ACPI) also claims, so the kernel’s driver for the fan controller can load.'));
  const failed = F.accessError ? h('p', { class: 'field__err', role: 'alert' }, F.accessError) : '';
  const why = h('p', { class: 'why' });
  setWhy(why, gate);
  box.dataset.tone = mode === 'ask' ? 'warn' : 'quiet';
  if (mode === 'ask') {
    box.replaceChildren(
      head('The board’s firmware keeps the fan controller to itself'),
      say('So zencurve can neither read nor set the fans and the pump here. The BIOS keeps controlling them, as it does without zencurve.'),
      say('You can allow access. That is a setting on this stick which takes effect after the tuner PC has rebooted, and you can withdraw it here at any time. What could go wrong: the firmware and zencurve then both talk to the same chip, and on a few boards that disturbs the firmware’s own fan control or its sensor readings until access is withdrawn again.'),
      failed, tech,
      h('div', { class: 'actions' }, holdBtn('Hold to allow access', () => setAccess(true), false)), why);
  } else if (mode === 'pending') {
    box.replaceChildren(
      head('Access is allowed: it takes effect after a reboot'),
      say('Reboot the tuner PC to use it. A running session is paused before the reboot and stays paused: resume it yourself afterwards.'),
      failed, tech,
      h('div', { class: 'actions' }, holdBtn('Hold to reboot now', reboot, true), h('button', { type: 'button', class: 'btn', disabled: lock, onclick: () => setAccess(false) }, 'Withdraw access')), why);
  } else if (mode === 'withdrawn') {
    box.replaceChildren(
      head('Access is withdrawn: that takes effect after a reboot'),
      say('Until the tuner PC reboots, the headers below keep working. After the reboot the BIOS controls every fan again.'),
      failed, tech,
      h('div', { class: 'actions' }, h('button', { type: 'button', class: 'btn', disabled: lock, onclick: () => setAccess(true) }, 'Keep access')), why);
  } else if (mode === 'on') {
    box.replaceChildren(
      head('Fan control runs with the access you allowed'),
      say('The firmware and zencurve both talk to the fan controller. If the firmware’s own fan control or its readings misbehave, withdraw the access and reboot.'),
      failed, tech,
      h('div', { class: 'actions' }, h('button', { type: 'button', class: 'btn', disabled: lock, onclick: () => setAccess(false) }, 'Withdraw access')), why);
  }
}

// ------------------------------------------------------------------ pane

/** `force` also overwrites fields the user is not editing right now (after a save). */
export function renderCooling(force) {
  const d = F.data, list = headers();
  const gate = generalGate();
  const off = d ? d.available === false : false;
  const access = obj(d?.access);
  renderAccess(gate);
  show($('#fans-unavailable'), off && !(access.needed === true || access.allowed === true));
  setText($('#fans-reason'), off ? `${typo(d.reason) || 'No supported fan controller was found.'} The BIOS keeps controlling every fan and pump.` : '');
  show($('#fans-card'), !off);
  const msg = $('#fans-msg');
  msg.dataset.tone = F.error ? 'bad' : '';
  setText(msg, F.error || (d ? (list.length || off ? '' : 'The controller reports no headers.') : 'Loading…'));
  setText($('#fans-count'), list.length ? String(list.length) : '');
  setWhy($('#fans-why'), gate);
  const set = list.filter((x) => str(x.mode) !== 'bios').length, alerts = fanAlerts();
  setText($('#idx-cooling'), off ? (access.needed ? 'The firmware reserves the fan controller' : 'Not available on this board') : list.length
    ? `${list.length} headers · ${set ? `${set} set by zencurve` : 'all on BIOS'}${alerts.length ? ` · ${alerts[0].head}` : ''}` : 'Fan and pump headers: names, fixed duty, curves');

  const box = $('#fans');
  const ids = new Set(list.map((x) => str(x.id)));
  for (const [id, row] of F.rows) if (!ids.has(id)) { row.el.remove(); F.rows.delete(id); }
  list.forEach((x, i) => {
    const id = str(x.id);
    let row = F.rows.get(id);
    if (!row) { row = makeRow(x); F.rows.set(id, row); }
    if (box.children[i] !== row.el) box.insertBefore(row.el, box.children[i] ?? null);
    const mode = ['fixed', 'curve'].includes(str(x.mode)) ? str(x.mode) : 'bios';
    const view = row.wantCurve ? 'curve' : mode;
    const can = x.controllable !== false;
    const { rpm, duty } = live(x);
    const target = num(x.target_pct);
    const until = F.ident.get(id), identifying = until != null && until > Date.now();
    if (until != null && !identifying) { F.ident.delete(id); row.ident.classList.remove('is-running'); }
    const lock = !!gate || F.busy;
    row.locked = lock;

    if (document.activeElement !== row.name || force) row.name.value = str(x.name);
    setText(row.idText, [id, str(x.label)].filter(Boolean).join(' · '));
    setText(row.rpm, rpm == null ? '—' : String(Math.round(rpm)));
    setText(row.duty, duty == null ? 'duty unknown' : target != null && Math.abs(target - duty) >= 2 ? `${Math.round(duty)} % → ${Math.round(target)} %` : `${Math.round(duty)} %`);
    const fallback = can && str(x.reason) ? typo(x.reason) : ''; // the tuner's own notice, e.g. a full-speed fallback
    const state = x.stalled === true ? 'stalled' : x.failsafe === true ? 'failsafe' : fallback ? 'fallback' : null;
    setAttr(row.el, 'data-state', state);
    for (const [m, btn] of Object.entries(row.modes)) {
      setAttr(btn, 'aria-checked', m === view ? 'true' : 'false');
      btn.disabled = lock || (m !== 'bios' && !can);
    }
    row.name.disabled = lock;
    row.ident.disabled = lock || !can || identifying;
    setText(row.identLabel, identifying ? `Full speed, ${Math.max(1, Math.ceil((until - Date.now()) / 1000))} s left` : 'Identify');
    setText(row.state, state === 'stalled'
      ? `Stopped: 0 RPM for 10 s while driven at ${target ?? num(x.fixed_pct) ?? '?'} %. A running session is paused for this. Check that it spins, then resume; the flag clears on resume or when you change this header.`
      : state === 'failsafe' ? 'Failsafe: none of this curve’s sensors could be read for 10 s, so the header runs at 100 % until one can.'
        : state === 'fallback' ? fallback
          : mode === 'fixed' ? `Held at ${num(x.fixed_pct) ?? '?'} % by zencurve.`
          : mode === 'curve' ? 'Follows its curve, driven by zencurve.'
            : 'The BIOS controls this header; zencurve never writes it.');
    setText(row.why, can ? '' : `${typo(x.reason) || 'This header has no writable control.'} It stays with the BIOS.`);
    setErr(row.errOther, row.errors.other);
    setErr(row.errName, row.errors.name);

    show(row.fixedBox, view === 'fixed');
    if (document.activeElement !== row.range || force) { row.range.value = String(num(x.fixed_pct) ?? 100); row.paint(); }
    row.range.disabled = lock || !can;
    setErr(row.errFixed, row.errors.fixed);

    show(row.curveBox, view === 'curve');
    if (view === 'curve') {
      if (!row.draft || (!row.dirty && (force || !row.graph.drag))) {
        const server = cloneCurve(isObj(x.curve) ? x.curve : NEW_CURVE);
        if (!row.draft || (!row.dirty && !sameCurve(row.draft, server))) { row.draft = server; row.graph.draw(); }
      }
      if (row.draft.points.length < MIN_POINTS) row.draft.points = cloneCurve(NEW_CURVE).points;
      row.graph.el.classList.toggle('is-locked', lock);
      const hot = renderSources(row, lock);
      // the marker belongs to the curve the header really runs: hidden while a draft differs
      row.graph.live({ temp: hot, duty: mode === 'curve' ? duty : null, target: mode === 'curve' && !row.dirty ? target : null });
      row.graph.draw();
      row.syncSel();
      for (const f of [row.temp, row.dutyIn, row.hyst, row.ramp]) f.input.disabled = lock;
      if (document.activeElement !== row.hyst.input) row.hyst.input.value = String(row.draft.hysteresis_c);
      if (document.activeElement !== row.ramp.input) row.ramp.input.value = String(row.draft.ramp_pct_per_s);
      setErr(row.errPoints, row.errors.points);
      setErr(row.errSources, [...arr(row.errors.sources), ...[...(row.errors.sourceAt?.values() ?? [])].flat()]);
      for (const [f, list] of [[row.hyst, row.errors.hyst], [row.ramp, row.errors.ramp]]) setErr(f.err, list ?? (f.local ? [f.local] : null));
      row.apply.disabled = lock || !row.dirty;
      row.revert.disabled = lock || !row.dirty;
      setText(row.dirtyNote, row.dirty ? (mode === 'curve' ? 'Edited: not applied yet' : `Not applied yet: the header is still on ${mode === 'fixed' ? 'its fixed duty' : 'BIOS'}`) : 'Applied');
    }
  });
}

/** Named or zencurve-driven headers beside the telemetry: a small live readout each, not a trace. */
export function renderFanReadouts() {
  const box = $('#tele-fans');
  const known = new Map(headers().map((x) => [str(x.id), x]));
  const fans = arr(obj(S.status?.telemetry).fans).filter((f) => isObj(f) && str(f.id))
    .filter((f) => str(f.name) || ['fixed', 'curve'].includes(str(known.get(f.id)?.mode))).slice(0, 6);
  show(box, fans.length > 0);
  if (box.childElementCount !== fans.length) {
    box.replaceChildren(...fans.map(() => h('li', { class: 'fanread' }, h('span', { class: 'fanread__name' }),
      h('span', { class: 'fanread__val' }, h('span', { class: 'num' }), h('span', { class: 'unit' }, 'RPM')), h('span', { class: 'fanread__duty' }))));
  }
  fans.forEach((f, i) => {
    const el = box.children[i], rpm = num(f.rpm), duty = num(f.duty_pct), x = known.get(f.id), mode = str(x?.mode);
    setText(el.children[0], str(f.name) || str(f.id));
    setText(el.children[1].firstElementChild, rpm == null ? '—' : String(Math.round(rpm)));
    setText(el.children[2], x?.stalled === true ? 'stopped' : x?.failsafe === true ? 'failsafe · 100 %'
      : duty == null ? '' : `${Math.round(duty)} %${mode === 'fixed' ? ' fixed' : mode === 'curve' ? ' curve' : ''}`);
    setAttr(el, 'data-tone', x?.stalled === true ? 'bad' : x?.failsafe === true ? 'warn' : null);
  });
}

/** Once a second: identify countdowns, live values, and a refresh while the pane is open. */
export function tickCooling() {
  const open = S.view === 'settings' && S.sub === 'cooling';
  if (F.ident.size || open) renderCooling();
  if (open && Date.now() - F.lastLoad > 3000) loadFans();
}
