// Tuner config editor: a form for the common TunerConfig fields (crates/zc-tuner/src/config.rs)
// plus a raw JSON editor for everything. Fields the form does not know stay in the model
// untouched, so a save never drops them. The tuner validates; its answer names the fields
// (`errors: [{ field, message }]`, docs/api.md) and each message is shown at its field.
import { $, h, isObj, arr, num, str, setText, setAttr, typo, icon as pathIcon, ICON_CLOSE } from './util.js';
import { S, getJSON, failText, generalGate, setWhy } from './state.js';
import { signed, isPaired } from './auth.js';

const ENUMS = {
  direction: [[-1, 'Negative (undervolt)'], [1, 'Positive']],
  test_order: [['sequential', 'Sequential'], ['round_robin', 'Round robin'], ['weakest_first', 'Weakest first'],
    ['ccd_alternating', 'CCD alternating'], ['ccd_round_robin', 'CCD round robin']],
  backend: [['mprime', 'mprime'], ['y_cruncher', 'y-cruncher'], ['stressapptest', 'stressapptest'],
    ['zencurve', 'zencurve load transitions']],
  stress_mode: [['sse', 'SSE'], ['avx', 'AVX'], ['avx2', 'AVX2'], ['avx512', 'AVX-512']],
  fft_preset: [['smallest', 'Smallest'], ['small', 'Small'], ['large', 'Large'], ['huge', 'Huge'], ['all', 'All'],
    ['moderate', 'Moderate'], ['heavy', 'Heavy'], ['heavy_short', 'Heavy, short']],
  profile: [['sustained', 'Sustained'], ['spectrum', 'Spectrum'], ['curve', 'Curve']],
  // Prime95's minutes on each FFT size (1 to 60); a tier's full-pass cap grows with it
  torture_minutes: [1, 2, 3, 4, 5, 6, 8, 10, 15, 20, 30, 45, 60].map((m) => [m, `${m} min per size`]),
};

// [key, label, type, help, unit]: a unit stands behind its field, as everywhere else.
const GROUPS = [
  ['Search', [
    ['start_offset', 'Start offset', 'int'],
    ['max_offset', 'Max offset', 'int', 'Most aggressive offset tried; clamped to the CPU’s CO range.'],
    ['allow_positive', 'Try positive offsets for a core that is unstable at 0', 'bool', 'Such a core gets more voltage than stock, +2 at a time, up to the max positive offset.'],
    ['max_positive_offset', 'Max positive offset', 'int', 'The most voltage a core may get that way, from 0 to 30.'],
    ['coarse_step', 'Coarse step', 'int'],
    ['fine_step', 'Fine step', 'int'],
    ['direction', 'Direction', 'enum'],
    ['test_order', 'Test order', 'enum'],
    ['cores_to_test', 'Cores to test', 'cores', 'Empty: every core. BIOS core numbers, for example 0-3, 6.'],
  ]],
  ['Durations', [
    ['search_duration_seconds', 'Search test', 'int', '', 's'],
    ['confirm_duration_seconds', 'Confirm test', 'int', '', 's'],
    ['validate_duration_seconds', 'Validation test', 'int', '', 's'],
    ['soak_duration_seconds', 'Soak (stage 7)', 'int', '', 's'],
  ]],
  ['Stress', [
    ['backend', 'Backend', 'enum'],
    ['stress_mode', 'Instruction set', 'enum'],
    ['fft_preset', 'FFT preset', 'enum'],
  ]],
  ['Thermal', [
    ['max_temperature_c', 'Max temperature', 'float', '', '°C'],
    ['thermal_cooldown_seconds', 'Thermal-stop cooldown', 'float', '', 's'],
  ]],
  ['Validation', [
    ['auto_validate', 'Validate automatically after the search', 'bool', 'Off: the session finishes without validation and every value stays provisional.'],
    ['validate_transitions', 'Stage 4: load/idle transitions', 'bool'],
    ['validate_spectrum', 'Stage 5: spectrum (light load)', 'bool'],
    ['validate_memory', 'Stage 6: memory', 'bool'],
    ['validate_soak', 'Stage 7: soak', 'bool'],
    ['inherit_current', 'Start from the offsets the CPU already holds', 'bool'],
  ]],
];
// Folded away under "Advanced": rarely changed, and the defaults are right for almost everyone.
const ADVANCED = [
  ['Benchmark', [
    ['benchmark', 'Benchmark at stock and at the tuned values', 'bool', 'Measures the performance before the search and again after validation, for the Performance section of the BIOS entry sheet. Off: no such section.'],
    ['bench_all_core_seconds', 'All cores together', 'int', '', 's'],
    ['bench_single_core_seconds', 'Each core alone', 'int', '', 's'],
    ['bench_margin_steps', 'Margin of the tuned run', 'int', 'Fine steps taken off each validated offset for the tuned run. The BIOS entry sheet starts at this margin.'],
  ]],
];
const LABELS = Object.fromEntries([...GROUPS, ...ADVANCED].flatMap(([, fields]) => fields.map(([key, label]) => [key, label])));
const TIER_FIELDS = [['backend', 'backend'], ['stress_mode', 'instruction set'], ['fft_preset', 'FFT preset'], ['profile', 'profile'],
  ['torture_minutes', 'minutes per FFT size']];

const NEW_TIER = { backend: 'mprime', stress_mode: 'sse', fft_preset: 'small', profile: 'sustained', torture_minutes: 1 };
const ICONS = { up: 'm6 14 6-6 6 6', down: 'm6 10 6 6 6-6', remove: ICON_CLOSE };
const icon = (name) => pathIcon(ICONS[name]);
const clone = (v) => JSON.parse(JSON.stringify(v ?? null));
// The tuner's own bookkeeping: the settings format (`config_version`) goes back on save exactly as it came, and is
// neither a form field nor part of the JSON the owner edits.
const HIDDEN = new Set(['config_version']);
const rawText = (m) => JSON.stringify(m, (k, v) => (HIDDEN.has(k) ? undefined : v), 2);

function parseCores(text) {
  const t = text.trim();
  if (!t) return null;
  const out = [];
  for (const part of t.split(/[\s,]+/).filter(Boolean)) {
    const m = /^(\d+)(?:\s*[-–]\s*(\d+))?$/.exec(part);
    if (!m) throw new Error(`“${part}” is not a core number or a range.`);
    const a = Number(m[1]), b = m[2] == null ? a : Number(m[2]);
    if (b < a || b - a > 1024) throw new Error(`“${part}” is not a range that counts up.`);
    for (let c = a; c <= b; c++) if (!out.includes(c)) out.push(c);
  }
  return out;
}

const fmtCores = (v) => (Array.isArray(v) ? v.join(', ') : '');

function fmtDefault(v, type, key, unit) {
  if (v === undefined) return '';
  if (type === 'bool') return v === true ? 'on' : v === false ? 'off' : str(v);
  if (type === 'cores') return Array.isArray(v) ? v.join(', ') : 'every core';
  if (type === 'enum') {
    const hit = (ENUMS[key] || []).find(([val]) => val === v);
    return hit ? hit[1] : str(v);
  }
  return typo(unit ? `${str(v)} ${unit}` : str(v)); // "−50", as every other offset on the page
}

function select(options, value, onchange, attrs) {
  const opts = options.slice();
  if (value !== undefined && !opts.some(([v]) => v === value)) opts.push([value, `${str(value)} (unknown)`]);
  const el = h('select', { class: 'select', ...attrs }, opts.map(([v, label], i) => h('option', { value: String(i), selected: v === value }, label)));
  el.addEventListener('change', () => onchange(opts[Number(el.value)]?.[0]));
  return el;
}

export function initConfig() {
  const form = $('#config-form');
  const raw = $('#config-raw');
  const rawBox = $('#config-raw-box');
  let model = null, defaults = {}, saved = '', busy = false;
  let local = new Map(); // key -> what is wrong with what was typed (never sent)
  let marks = new Map(); // key or `hardening_tiers.<n>` -> { input, err }
  let bar = { tone: '', text: '', list: [] };
  let advancedOpen = false; // the Advanced fold keeps its state across redraws

  /** The result of a save or a reset: in the bar that holds the buttons, so it is seen where it was asked for. */
  function say(tone, text, list) {
    bar = { tone, text: text || '', list: arr(list) };
    const el = $('#config-bar-msg');
    if (!el) return;
    el.dataset.tone = tone;
    el.replaceChildren(text ? h('p', {}, text) : '', bar.list.length ? h('ul', {}, bar.list.map((e) => h('li', {}, e))) : '');
  }
  function sayRaw(tone, text) {
    const el = $('#config-raw-msg');
    el.dataset.tone = tone;
    setText(el, text);
  }

  function mark(key, message) {
    const m = marks.get(key);
    if (!m) return false;
    setAttr(m.input, 'aria-invalid', message ? 'true' : null);
    setText(m.err, message || '');
    if (message) { const fold = m.input.closest('details'); if (fold) fold.open = true; } // a marked field is never folded away
    return true;
  }
  function clearMarks() {
    for (const key of marks.keys()) mark(key, local.get(key) || '');
  }

  function changed() {
    if (rawBox.open && model) raw.value = rawText(model);
    const dirty = model && JSON.stringify(model) !== saved;
    setText($('#config-dirty'), dirty ? 'Unsaved changes' : '');
  }

  function field(key, label, type, help, unit) {
    const id = `cfg-${key}`;
    const def = fmtDefault(defaults[key], type, key, unit);
    const err = h('span', { class: 'field__err', role: 'alert' });
    let input;
    if (type === 'bool') {
      input = h('input', { type: 'checkbox', id, class: 'switch__input', checked: model[key] === true });
      input.addEventListener('change', () => { model[key] = input.checked; mark(key, ''); changed(); });
      marks.set(key, { input, err });
      return h('div', { class: 'field' }, h('label', { class: 'switch' },
        h('span', { class: 'switch__text' }, h('span', { class: 'switch__label' }, label),
          h('span', { class: 'switch__desc' }, [help, def && `Default: ${def}.`].filter(Boolean).join(' '))),
        input, h('span', { class: 'switch__track' }, h('span', { class: 'switch__thumb' }))), err);
    }
    const typed = (value, problem) => {
      if (problem) local.set(key, problem); else { local.delete(key); model[key] = value; }
      mark(key, problem);
      changed();
    };
    if (type === 'enum') {
      input = select(ENUMS[key], model[key], (v) => typed(v, ''), { id });
    } else if (type === 'cores') {
      input = h('input', { type: 'text', id, class: 'input', value: fmtCores(model[key]), placeholder: 'every core', autocomplete: 'off', spellcheck: false });
      input.addEventListener('input', () => {
        try { typed(parseCores(input.value), ''); } catch (e) { typed(null, e.message); }
      });
    } else {
      const int = type === 'int';
      input = h('input', { type: 'number', id, class: 'input num', value: num(model[key]) ?? '', step: int ? '1' : 'any', inputMode: int ? 'numeric' : 'decimal' });
      input.addEventListener('input', () => {
        const t = input.value.trim(), n = Number(t);
        const ok = t !== '' && Number.isFinite(n) && (!int || Number.isInteger(n));
        typed(n, ok ? '' : int ? 'A whole number is needed here.' : 'A number is needed here.');
      });
    }
    marks.set(key, { input, err });
    return h('div', { class: `field${type === 'cores' ? ' field--wide' : ''}` }, h('label', { class: 'field__label', for: id }, label),
      unit ? h('span', { class: 'field__unit' }, input, h('span', {}, unit)) : input, err,
      (help || def) && h('span', { class: 'field__def' }, [help, def && `Default: ${def}.`].filter(Boolean).join(' ')));
  }

  function tiers() {
    if (!Array.isArray(model.hardening_tiers)) model.hardening_tiers = [];
    const list = model.hardening_tiers;
    const box = h('ol', { class: 'tiers' });
    const redraw = () => {
      for (const key of [...marks.keys()]) if (key.startsWith('hardening_tiers.')) marks.delete(key);
      box.replaceWith(tiers());
      changed();
    };
    list.forEach((t, i) => {
      const tier = isObj(t) ? t : (list[i] = { ...NEW_TIER });
      const n = i + 1;
      const err = h('span', { class: 'field__err', role: 'alert' });
      const picks = TIER_FIELDS.map(([key, label]) => {
        const el = select(ENUMS[key], tier[key], (v) => {
          tier[key] = v;
          mark(`hardening_tiers.${i}.${key}`, '');
          mark(`hardening_tiers.${i}`, '');
          if (key === 'backend') minutes.disabled = v !== 'mprime';
          changed();
        }, { 'aria-label': `Tier ${n}: ${label}` });
        marks.set(`hardening_tiers.${i}.${key}`, { input: el, err });
        return el;
      });
      // the minutes per FFT size are Prime95's: another backend ignores them
      const minutes = picks[TIER_FIELDS.findIndex(([key]) => key === 'torture_minutes')];
      minutes.disabled = tier.backend !== 'mprime';
      marks.set(`hardening_tiers.${i}`, { input: picks[0], err });
      box.append(h('li', { class: 'tier' },
        h('span', { class: 'tier__n' }, `Tier ${n}`),
        picks,
        h('span', { class: 'tier__btns' },
          h('button', { type: 'button', class: 'btn btn--ghost btn--icon', title: 'Move up', 'aria-label': `Move tier ${n} up`, disabled: i === 0,
            onclick: () => { [list[i - 1], list[i]] = [list[i], list[i - 1]]; redraw(); } }, icon('up')),
          h('button', { type: 'button', class: 'btn btn--ghost btn--icon', title: 'Move down', 'aria-label': `Move tier ${n} down`, disabled: i === list.length - 1,
            onclick: () => { [list[i + 1], list[i]] = [list[i], list[i + 1]]; redraw(); } }, icon('down')),
          h('button', { type: 'button', class: 'btn btn--ghost btn--icon', title: 'Remove', 'aria-label': `Remove tier ${n}`,
            onclick: () => { list.splice(i, 1); redraw(); } }, icon('remove'))),
        err));
    });
    box.append(h('li', {}, h('button', { type: 'button', class: 'btn btn--sm', onclick: () => { list.push({ ...NEW_TIER }); redraw(); } }, 'Add tier')));
    return box;
  }

  function render() {
    local = new Map();
    marks = new Map();
    if (!model) {
      form.replaceChildren(h('p', { class: 'empty' }, 'The config is not loaded.'),
        h('button', { type: 'button', class: 'btn', onclick: load }, 'Try again'));
      return;
    }
    // switches in one column, values in the grid; a group may hold both
    const group = ([title, fields]) => {
      const bools = fields.filter((f) => f[2] === 'bool'), values = fields.filter((f) => f[2] !== 'bool');
      return h('fieldset', { class: 'cfg-group' }, h('legend', {}, title),
        bools.length ? h('div', { class: 'cfg-bools' }, bools.map((f) => field(...f))) : '',
        values.length ? h('div', { class: 'cfg-grid' }, values.map((f) => field(...f))) : '');
    };
    const groups = GROUPS.map(group);
    const advanced = h('details', { class: 'cfg-advanced disc', open: advancedOpen, ontoggle: (e) => { advancedOpen = e.currentTarget.open; } },
      h('summary', {}, 'Advanced'), h('div', { class: 'cfg-groups' }, ADVANCED.map(group)));
    groups.push(h('fieldset', { class: 'cfg-group cfg-group--wide' }, h('legend', {}, 'Hardening tiers'),
      h('p', { class: 'hint' }, 'Run in order on every confirmed core. Each tier names a backend, an instruction set, an FFT preset, a profile and, for Prime95, the minutes on each FFT size (Prime95’s default is 1; more reaches sizes that fail only after a while, and the tier takes that much longer). Spectrum is light load (bursts, idle watch); curve runs frequency-capped tests below the top of the voltage/frequency curve.'),
      tiers()));
    form.replaceChildren(h('div', { class: 'cfg-groups' }, groups, advanced),
      h('div', { class: 'cfg-bar' },
        h('div', { class: 'form-msg cfg-bar__msg', id: 'config-bar-msg', role: 'status' }),
        h('button', { type: 'submit', class: 'btn btn--primary', id: 'config-save' }, 'Save config'),
        h('button', { type: 'button', class: 'btn', onclick: resetDefaults }, 'Reset to defaults'),
        h('button', { type: 'button', class: 'btn btn--ghost', onclick: load }, 'Reload'),
        h('span', { id: 'config-dirty', class: 'hint' })));
    say(bar.tone, bar.text, bar.list);
    changed();
    gate();
  }

  /** Saving needs a paired device: the buttons say so instead of failing. */
  function gate() {
    const why = generalGate();
    for (const b of [$('#config-save'), $('#config-save-raw')]) if (b) b.disabled = !!why || busy;
    setWhy($('#config-why'), why);
  }

  function adopt(cfg) {
    model = isObj(cfg) ? clone(cfg) : null;
    saved = JSON.stringify(model);
    render();
    raw.value = model ? rawText(model) : '';
  }

  async function load() {
    try {
      const d = await getJSON('/api/config');
      S.cfg = isObj(d) ? d : null;
      defaults = isObj(d?.defaults) ? d.defaults : {};
      bar = { tone: '', text: '', list: [] };
      adopt(d?.config);
    } catch (e) {
      if (!model) render();
      say('bad', `Could not load the config: ${e.message}`);
    }
  }

  function resetDefaults() {
    if (!isObj(defaults) || !Object.keys(defaults).length) return say('bad', 'No defaults are known yet.');
    model = clone(defaults);
    bar = { tone: '', text: 'The form shows the defaults. Not saved yet.', list: [] };
    render();
  }

  /** The label a field path is known by on this page. */
  function labelOf(path) {
    const tier = /^hardening_tiers\.(\d+)(?:\.(\w+))?$/.exec(path);
    if (tier) {
      const sub = TIER_FIELDS.find(([key]) => key === tier[2]);
      return `Tier ${Number(tier[1]) + 1}${sub ? `, ${sub[1]}` : ''}`;
    }
    return Object.hasOwn(LABELS, path) ? LABELS[path] : '';
  }

  /**
   * Shows `[{ field, message }]` at the fields. Returns the messages that have no field on
   * this form (they go into the bar) and the first field that was marked.
   */
  function place(issues) {
    const loose = [];
    let first = null;
    for (const x of arr(issues).filter(isObj)) {
      const path = str(x.field), message = typo(x.message) || 'Not accepted.';
      const key = marks.has(path) ? path : (/^(hardening_tiers\.\d+)\./.exec(path)?.[1] ?? '');
      if (key && mark(key, message)) first ??= marks.get(key).input;
      else loose.push(labelOf(path) ? `${labelOf(path)}: ${message}` : message);
    }
    return { loose, first };
  }

  function reveal(input) {
    if (!input) return;
    (input.closest('.field, .tier') ?? input).scrollIntoView({ block: 'center' });
    input.focus({ preventScroll: true });
  }

  async function save(body, fromRaw) {
    if (busy) return;
    const tell = fromRaw ? (tone, text) => sayRaw(tone, text) : say;
    if (!isPaired()) return tell('bad', 'Not saved: this device is read-only. Pair it first.');
    busy = true;
    gate();
    tell('', 'Saving…');
    try {
      const r = await signed('PUT', '/api/config', body);
      if (r.ok) {
        S.cfg = { config: r.data?.config ?? body, defaults };
        bar = { tone: 'ok', text: 'Saved. It applies to the next session.', list: [] };
        adopt(r.data?.config ?? body);
        const notes = place(r.data?.warnings); // warnings come in the same shape: shown where they belong
        if (arr(r.data?.warnings).length) say('ok', 'Saved, with notes from the tuner. It applies to the next session.', notes.loose);
        if (fromRaw) sayRaw('ok', 'Saved. The form above shows it.');
      } else if (r.status === 400 && arr(r.data?.errors).some(isObj)) {
        clearMarks();
        const { loose, first } = place(r.data.errors);
        const n = arr(r.data.errors).filter(isObj).length;
        say('bad', `Not saved: the tuner did not accept ${n === 1 ? 'one value' : `${n} values`}.${first ? ' Each is marked at its field.' : ''}`, loose);
        if (fromRaw) sayRaw('bad', 'Not saved: the tuner did not accept every value. The form above marks them.');
        else reveal(first);
      } else {
        tell('bad', `Not saved. ${failText(r)}`);
      }
    } catch (e) {
      tell('bad', `Not saved: ${e.message}`);
    } finally {
      busy = false;
      gate();
    }
  }

  function parseRaw() {
    let v;
    try { v = JSON.parse(raw.value); } catch (e) { sayRaw('bad', `The JSON does not parse: ${e.message}`); return null; }
    if (!isObj(v)) { sayRaw('bad', 'The config must be a JSON object.'); return null; }
    // the hidden keys come from the config as loaded, whatever the text says
    for (const k of HIDDEN) {
      delete v[k];
      if (model && Object.hasOwn(model, k)) v[k] = model[k];
    }
    return v;
  }

  form.addEventListener('submit', (e) => {
    e.preventDefault();
    if (!model) return;
    if (local.size) {
      const first = [...local.keys()][0];
      say('bad', `Not saved: ${local.size === 1 ? 'one field needs' : `${local.size} fields need`} another value. ${local.size === 1 ? 'It is' : 'They are'} marked.`);
      return reveal(marks.get(first)?.input);
    }
    clearMarks();
    save(model, false);
  });
  rawBox.addEventListener('toggle', () => { if (rawBox.open && model) raw.value = rawText(model); });
  $('#config-raw-to-form').addEventListener('click', () => {
    const v = parseRaw();
    if (!v) return;
    model = v;
    bar = { tone: '', text: 'The JSON is loaded into the form. Not saved yet.', list: [] };
    render();
    sayRaw('', 'Loaded into the form above. Not saved yet.');
  });
  $('#config-save-raw').addEventListener('click', () => { const v = parseRaw(); if (v) save(v, true); });
  load();
  return { gate, reload: load };
}
