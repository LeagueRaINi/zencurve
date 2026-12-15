// Tuner config editor: a form for the common TunerConfig fields (crates/zc-tuner/src/config.rs)
// plus a raw JSON editor for everything. Fields the form does not know stay in the model
// untouched, so a save never drops them.
import { $, h, isObj, arr, num, str, setText } from './util.js';
import { S, getJSON, failText, generalGate, setWhy } from './state.js';
import { signed, isPaired } from './auth.js';

const ENUMS = {
  direction: [[-1, 'negative (undervolt)'], [1, 'positive']],
  test_order: [['sequential', 'sequential'], ['round_robin', 'round robin'], ['weakest_first', 'weakest first'],
    ['ccd_alternating', 'CCD alternating'], ['ccd_round_robin', 'CCD round robin']],
  backend: [['mprime', 'mprime'], ['y_cruncher', 'y-cruncher'], ['stressapptest', 'stressapptest']],
  stress_mode: [['sse', 'SSE'], ['avx', 'AVX'], ['avx2', 'AVX2'], ['avx512', 'AVX-512']],
  fft_preset: [['smallest', 'smallest'], ['small', 'small'], ['large', 'large'], ['huge', 'huge'], ['all', 'all'],
    ['moderate', 'moderate'], ['heavy', 'heavy'], ['heavy_short', 'heavy short']],
  profile: [['sustained', 'sustained'], ['spectrum', 'spectrum'], ['curve', 'curve']],
};

const GROUPS = [
  ['Search', [
    ['start_offset', 'Start offset', 'int'],
    ['max_offset', 'Max offset', 'int', 'Most aggressive offset tried; clamped to the CPU’s CO range.'],
    ['coarse_step', 'Coarse step', 'int'],
    ['fine_step', 'Fine step', 'int'],
    ['direction', 'Direction', 'enum'],
    ['test_order', 'Test order', 'enum'],
    ['cores_to_test', 'Cores to test', 'cores', 'Empty = every core. BIOS core numbers, e.g. 0-3, 6'],
  ]],
  ['Durations, seconds', [
    ['search_duration_seconds', 'Search test', 'int'],
    ['confirm_duration_seconds', 'Confirm test', 'int'],
    ['validate_duration_seconds', 'Validation test', 'int'],
    ['soak_duration_seconds', 'Soak (stage 7)', 'int'],
  ]],
  ['Stress', [
    ['backend', 'Backend', 'enum'],
    ['stress_mode', 'Instruction set', 'enum'],
    ['fft_preset', 'FFT preset', 'enum'],
  ]],
  ['Thermal', [
    ['max_temperature_c', 'Max temperature, °C', 'float'],
    ['thermal_cooldown_seconds', 'Cooldown after a thermal stop, s', 'float'],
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

const NEW_TIER = { backend: 'mprime', stress_mode: 'sse', fft_preset: 'small', profile: 'sustained' };
const ICONS = { up: 'm6 14 6-6 6 6', down: 'm6 10 6 6 6-6', remove: 'M6 6l12 12M18 6 6 18' };

function icon(name) {
  const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
  svg.setAttribute('viewBox', '0 0 24 24');
  svg.setAttribute('class', 'ico');
  svg.setAttribute('aria-hidden', 'true');
  const path = document.createElementNS('http://www.w3.org/2000/svg', 'path');
  path.setAttribute('d', ICONS[name]);
  svg.append(path);
  return svg;
}
const clone = (v) => JSON.parse(JSON.stringify(v ?? null));

function parseCores(text) {
  const t = text.trim();
  if (!t) return null;
  const out = [];
  for (const part of t.split(/[\s,]+/).filter(Boolean)) {
    const m = /^(\d+)(?:\s*[-–]\s*(\d+))?$/.exec(part);
    if (!m) throw new Error(`“${part}” is not a core number or range`);
    const a = Number(m[1]), b = m[2] == null ? a : Number(m[2]);
    if (b < a || b - a > 1024) throw new Error(`bad range “${part}”`);
    for (let c = a; c <= b; c++) if (!out.includes(c)) out.push(c);
  }
  return out;
}

const fmtCores = (v) => (Array.isArray(v) ? v.join(', ') : '');

function fmtDefault(v, type, key) {
  if (v === undefined) return '';
  if (type === 'bool') return v === true ? 'on' : v === false ? 'off' : str(v);
  if (type === 'cores') return Array.isArray(v) ? v.join(', ') : 'every core';
  if (type === 'enum') {
    const hit = (ENUMS[key] || []).find(([val]) => val === v);
    return hit ? hit[1] : str(v);
  }
  return str(v);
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
  const msg = $('#config-msg');
  let model = null, defaults = {}, saved = '', invalid = new Set(), busy = false;

  function say(tone, text, list) {
    msg.dataset.tone = tone;
    msg.replaceChildren(text ? h('p', {}, text) : '', arr(list).length ? h('ul', {}, arr(list).map((e) => h('li', {}, str(e)))) : '');
  }

  function changed() {
    if (rawBox.open && model) raw.value = JSON.stringify(model, null, 2);
    const dirty = model && JSON.stringify(model) !== saved;
    setText($('#config-dirty'), dirty ? 'Unsaved changes' : '');
  }

  function field(key, label, type, help) {
    const id = `cfg-${key}`;
    const def = fmtDefault(defaults[key], type, key);
    let input;
    if (type === 'bool') {
      input = h('input', { type: 'checkbox', id, class: 'switch__input', checked: model[key] === true });
      input.addEventListener('change', () => { model[key] = input.checked; changed(); });
      return h('label', { class: 'switch' },
        h('span', { class: 'switch__text' }, h('span', { class: 'switch__label' }, label),
          h('span', { class: 'switch__desc' }, [help, def && `Default ${def}.`].filter(Boolean).join(' '))),
        input, h('span', { class: 'switch__track' }, h('span', { class: 'switch__thumb' })));
    }
    if (type === 'enum') {
      input = select(ENUMS[key], model[key], (v) => { model[key] = v; changed(); }, { id });
    } else if (type === 'cores') {
      input = h('input', { type: 'text', id, class: 'input', value: fmtCores(model[key]), placeholder: 'every core', autocomplete: 'off', spellcheck: false });
      input.addEventListener('input', () => {
        try {
          model[key] = parseCores(input.value);
          invalid.delete(key);
          input.removeAttribute('aria-invalid');
        } catch {
          invalid.add(key);
          input.setAttribute('aria-invalid', 'true');
        }
        changed();
      });
    } else {
      const int = type === 'int';
      input = h('input', { type: 'number', id, class: 'input num', value: num(model[key]) ?? '', step: int ? '1' : 'any', inputMode: int ? 'numeric' : 'decimal' });
      input.addEventListener('input', () => {
        const t = input.value.trim(), n = Number(t);
        const ok = t !== '' && Number.isFinite(n) && (!int || Number.isInteger(n));
        if (ok) { model[key] = n; invalid.delete(key); input.removeAttribute('aria-invalid'); }
        else { invalid.add(key); input.setAttribute('aria-invalid', 'true'); }
        changed();
      });
    }
    return h('div', { class: `field${type === 'cores' ? ' field--wide' : ''}` }, h('label', { class: 'field__label', for: id }, label), input,
      (help || def) && h('span', { class: 'field__def' }, [help, def && `Default ${def}`].filter(Boolean).join(' ')));
  }

  function tiers() {
    if (!Array.isArray(model.hardening_tiers)) model.hardening_tiers = [];
    const list = model.hardening_tiers;
    const box = h('ol', { class: 'tiers' });
    const redraw = () => { box.replaceWith(tiers()); changed(); };
    list.forEach((t, i) => {
      const tier = isObj(t) ? t : (list[i] = { ...NEW_TIER });
      const n = i + 1;
      const pick = (key, label) => select(ENUMS[key], tier[key], (v) => { tier[key] = v; changed(); }, { 'aria-label': `Tier ${n} ${label}` });
      box.append(h('li', { class: 'tier' },
        h('span', { class: 'tier__n' }, String(n)),
        pick('backend', 'backend'), pick('stress_mode', 'instruction set'), pick('fft_preset', 'FFT preset'), pick('profile', 'profile'),
        h('span', { class: 'tier__btns' },
          h('button', { type: 'button', class: 'btn btn--ghost btn--icon', title: 'Move up', 'aria-label': `Move tier ${n} up`, disabled: i === 0,
            onclick: () => { [list[i - 1], list[i]] = [list[i], list[i - 1]]; redraw(); } }, icon('up')),
          h('button', { type: 'button', class: 'btn btn--ghost btn--icon', title: 'Move down', 'aria-label': `Move tier ${n} down`, disabled: i === list.length - 1,
            onclick: () => { [list[i + 1], list[i]] = [list[i], list[i + 1]]; redraw(); } }, icon('down')),
          h('button', { type: 'button', class: 'btn btn--ghost btn--icon', title: 'Remove', 'aria-label': `Remove tier ${n}`,
            onclick: () => { list.splice(i, 1); redraw(); } }, icon('remove')))));
    });
    box.append(h('li', {}, h('button', { type: 'button', class: 'btn btn--sm', onclick: () => { list.push({ ...NEW_TIER }); redraw(); } }, 'Add tier')));
    return box;
  }

  function render() {
    invalid = new Set();
    if (!model) {
      form.replaceChildren(h('p', { class: 'empty' }, 'Config not loaded.'),
        h('button', { type: 'button', class: 'btn', onclick: load }, 'Retry'));
      return;
    }
    const groups = GROUPS.map(([title, fields]) => h('fieldset', { class: 'cfg-group' },
      h('legend', {}, title),
      h('div', { class: fields[0][2] === 'bool' ? 'cfg-bools' : 'cfg-grid' }, fields.map((f) => field(...f)))));
    groups.push(h('fieldset', { class: 'cfg-group cfg-group--wide' }, h('legend', {}, 'Hardening tiers'),
      h('p', { class: 'hint' }, 'Run in order on every confirmed core: backend, instruction set, FFT preset, profile. Spectrum = light load (bursts, idle watch); curve = frequency-capped tests below the top of the voltage/frequency curve.'),
      tiers()));
    form.replaceChildren(h('div', { class: 'cfg-groups' }, groups),
      h('div', { class: 'cfg-bar' },
        h('button', { type: 'submit', class: 'btn btn--primary', id: 'config-save' }, 'Save config'),
        h('button', { type: 'button', class: 'btn', onclick: resetDefaults }, 'Reset to defaults'),
        h('button', { type: 'button', class: 'btn btn--ghost', onclick: load }, 'Reload'),
        h('span', { id: 'config-dirty', class: 'hint' })));
    changed();
    gate();
  }

  /** Saving needs a paired device: the buttons say so instead of failing. */
  function gate() {
    const why = generalGate();
    for (const b of [$('#config-save'), $('#config-save-raw')]) if (b) b.disabled = !!why || busy;
    setWhy($('#config-why'), why === 'unpaired' ? 'unpaired' : why);
  }

  function adopt(cfg) {
    model = isObj(cfg) ? clone(cfg) : null;
    saved = JSON.stringify(model);
    render();
    raw.value = model ? JSON.stringify(model, null, 2) : '';
  }

  async function load() {
    try {
      const d = await getJSON('/api/config');
      S.cfg = isObj(d) ? d : null;
      defaults = isObj(d?.defaults) ? d.defaults : {};
      adopt(d?.config);
      say('', '');
    } catch (e) {
      if (!model) render();
      say('bad', `Could not load the config: ${e.message}`);
    }
  }

  function resetDefaults() {
    if (!isObj(defaults) || !Object.keys(defaults).length) return say('bad', 'No defaults known yet.');
    model = clone(defaults);
    render();
    say('', 'Form reset to the defaults. Not saved yet.');
  }

  async function save(body) {
    if (busy) return;
    if (!isPaired()) return say('bad', 'Not saved: this device is read-only. Pair it first.');
    busy = true;
    gate();
    say('', 'Saving…');
    try {
      const r = await signed('PUT', '/api/config', body);
      if (r.ok) {
        S.cfg = { config: r.data?.config ?? body, defaults };
        adopt(r.data?.config ?? body);
        say('ok', 'Saved. It applies to the next session.', r.data?.warnings);
      } else if (r.code === 'unpaired') {
        say('bad', 'Not saved: this device is no longer paired.');
      } else {
        say('bad', r.status === 400 ? `The daemon rejected the config: ${str(r.data?.error) || 'no details'}` : `Not saved. ${failText(r)}`, r.data?.errors);
      }
    } catch (e) {
      say('bad', `Not saved: ${e.message}`);
    } finally {
      busy = false;
      gate();
    }
  }

  function parseRaw() {
    let v;
    try { v = JSON.parse(raw.value); } catch (e) { say('bad', `The JSON does not parse: ${e.message}`); return null; }
    if (!isObj(v)) { say('bad', 'The config must be a JSON object.'); return null; }
    return v;
  }

  form.addEventListener('submit', (e) => {
    e.preventDefault();
    if (!model) return;
    if (invalid.size) return say('bad', 'Fix the highlighted fields first.', [...invalid]);
    save(model);
  });
  rawBox.addEventListener('toggle', () => { if (rawBox.open && model) raw.value = JSON.stringify(model, null, 2); });
  $('#config-raw-to-form').addEventListener('click', () => {
    const v = parseRaw();
    if (!v) return;
    model = v;
    render();
    say('', 'Loaded into the form. Not saved yet.');
  });
  $('#config-save-raw').addEventListener('click', () => { const v = parseRaw(); if (v) save(v); });
  load();
  return { gate, reload: load };
}
