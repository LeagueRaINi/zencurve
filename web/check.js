// "Run a test" (#/results/test): a load the owner chooses, on the cores and at the offsets
// he chooses, without a BIOS change. The tuner calls it a check (POST/DELETE /api/check,
// GET /api/checks, `check` in /api/status); here it is a test run. The machine may crash
// during one: that is a result, recorded on the next boot, and the page says so.
import { $, $$, h, isObj, obj, arr, num, str, setText, setAttr, show, store, typo, fmtOff, parseOff, fmtDur, fmtClock, fmtDateTime, coreRanges, unitName } from './util.js';
import { S, getJSON, command, generalGate, setWhy, daemonState, session, sessionLive, machineInfo, announce } from './state.js';
import { fmtScore } from './perf.js';

const SEEN_KEY = 'zencurve.check.seen'; // the newest ended run this device has shown on this screen
const BIOS_KEY = 'zencurve.check.bios'; // { "<machine id>": { "<core>": offset } }: what the owner typed as his BIOS values
const MINUTES = [1, 2, 3, 5, 10, 15, 20, 30, 45, 60, 90, 120];

const ALL_SHAPES = ['sustained', 'spectrum', 'transitions'];
const P95 = (mode, fft, desc) => ({ id: `mprime-${mode}-${fft}`, name: `Prime95 ${mode.toUpperCase()}, ${fft} FFT`, spec: { backend: 'mprime', mode, fft }, shapes: ALL_SHAPES, desc });
// Plain names for what the tuner can run. `spec` is the tuner's stress spec; zencurve's own load and y-cruncher do not use mode and FFT.
const TESTS = [
  // its own load is bursty already: no extra burst shape, and "sustained" is its patterns back to back
  { id: 'zencurve', name: 'zencurve bursts', spec: { backend: 'zencurve', mode: 'avx2', fft: 'small' }, shapes: ['sustained', 'transitions'],
    names: { sustained: ['All patterns', 'Its patterns one after another for the whole time.'] },
    desc: 'zencurve’s own load: sharp bursts after deep idle, rapid on and off, ramps. Light and bursty, like a desktop in use.' },
  P95('avx2', 'small', 'Heavy sustained load on the core itself, with little memory. What the search and the validation run.'),
  P95('avx2', 'large', 'Heavy sustained load that also works the memory.'),
  P95('sse', 'small', 'Lighter instructions, so the core runs at a higher clock than under AVX2.'),
  P95('sse', 'large', 'Lighter instructions at a higher clock, and the memory works too.'),
  { id: 'y_cruncher', name: 'y-cruncher', spec: { backend: 'y_cruncher', mode: 'avx2', fft: 'small' }, shapes: ALL_SHAPES,
    desc: 'Sustained mixed computing, other code than Prime95: it finds errors Prime95 can miss.' },
  { id: 'memory', name: 'Memory (stressapptest)', memory: true, shapes: [], desc: 'A memory test with the chosen cores busy.' },
  { id: 'bench', name: 'Benchmark', bench: true, shapes: [],
    desc: 'The tuner’s single-core benchmark: each chosen core alone at its offset, as long as the tuner’s own benchmark runs it. It measures the clock against stock; it is not a stability test.' },
];
const SHAPES = {
  sustained: ['Sustained', 'Full load for the whole time.'],
  spectrum: ['Bursts', 'Short bursts of load, then an idle watch: light load near the top clock. One core at a time only.'],
  transitions: ['On/off', 'Rapid switching between load and idle.'],
};
const RECENT_MS = 12 * 3600 * 1000; // a run that ended longer ago is history, not "the last run"
/** 5 min, 2 min 12 s, 1 h 20 min: a duration without idle zeros. */
const dur = (s) => fmtDur(s).replace(/ 00 s$/, '').replace(/ 00 min$/, '');
const sameSpec = (a, b) => isObj(a) && isObj(b) && a.backend === b.backend && (a.backend !== 'mprime' || (a.mode === b.mode && a.fft === b.fft));
const testOf = (w) => (obj(w).kind === 'memory' ? TESTS.find((t) => t.memory) : obj(w).kind === 'bench' ? TESTS.find((t) => t.bench)
  : TESTS.find((t) => t.spec && sameSpec(t.spec, obj(w).spec)));
const isBench = (w) => obj(w).kind === 'bench';
/** Prime95 and y-cruncher go through a set of units (FFT sizes, component tests): they can run "one full pass" of it. */
const hasPass = (w) => obj(w).kind === 'stress' && ['mprime', 'y_cruncher'].includes(str(obj(obj(w).spec).backend));

/**
 * How far a test got through its load's set (round L, `coverage {units_done, full_pass, last_unit}` of a step or a
 * session's test), in words: { at, words, tone } or null. `at`: where it failed ("at FFT 5600K"); `words`: "one full
 * pass (26 FFT sizes)", "stopped after 17 FFT sizes, before one full pass", "3 FFT sizes, not a full pass", "9 FFT
 * sizes done". `state` as a step's (passed, failed, crashed, stopped, error); `goal` its `coverage_goal`.
 */
export function coverageWords(cov, state, goal, pin = null) {
  // one pinned FFT size runs that size the whole time: no pass to speak of
  if (pin != null) return state === 'failed' || state === 'crashed' ? { at: `at FFT ${pin}K`, words: '', tone: null } : state === 'passed' ? { at: '', words: `FFT ${pin}K only`, tone: null } : null;
  if (!isObj(cov)) {
    return goal === 'full_pass' && ['passed', 'failed', 'crashed', 'stopped', 'error'].includes(state) ? { at: '', words: 'coverage unknown', tone: null } : null;
  }
  const done = arr(cov.units_done).filter((u) => typeof u === 'string'), last = str(cov.last_unit), n = done.length;
  const fft = [...done, last].filter(Boolean).every((u) => /^\d+K$/.test(u));
  const units = `${n} ${fft ? 'FFT size' : 'test'}${n === 1 ? '' : 's'}`;
  if ((state === 'failed' || state === 'crashed') && last) return { at: `at ${unitName(last)}`, words: n ? `${units} done before it` : '', tone: null };
  if (cov.full_pass === true) return { at: '', words: `one full pass (${units})`, tone: 'ok' };
  if (state === 'passed') {
    // a session's tests carry no goal: a timed test covers part of the set by design, said without alarm
    return goal === 'full_pass' ? { at: '', words: `stopped after ${units}, before one full pass`, tone: 'warn' }
      : { at: '', words: goal === 'timed' ? `${units}, not a full pass` : `${units} covered`, tone: null };
  }
  return n ? { at: '', words: `${units} done`, tone: null } : null;
}
const covSpan = (c) => (c?.words ? h('span', { class: 'tstep__cov', 'data-tone': c.tone }, c.words) : '');
/** GET /api/checks `limits.pass_minutes` of a load's spec ("avx2/large", "y_cruncher/avx2"): { nominal_minutes, cap_minutes } at 1 min per FFT size. */
function passMinutes(w) {
  const sp = obj(obj(w).spec);
  return obj(obj(obj(C.limits).pass_minutes)[sp.backend === 'y_cruncher' ? `y_cruncher/${str(sp.mode)}` : `${str(sp.mode)}/${str(sp.fft)}`]);
}
/**
 * The cap of a full pass, minutes: max(the step's minutes, the cap of its load × Prime95's minutes on each FFT size).
 * The cap is the tuner's for that load (`limits.pass_minutes`), else its general one; null when unknown.
 */
function passCap(minutes, w, fallback = null) {
  const cap = num(passMinutes(w).cap_minutes) ?? fallback ?? num(obj(C.limits).full_pass_cap_minutes);
  return cap == null ? null : Math.max(cap * tortureOf(w), minutes ?? 0);
}
/** How long one pass of a load takes on one core, minutes, when the tuner knows it. */
function passNominal(w) {
  const n = num(passMinutes(w).nominal_minutes);
  return n == null ? null : n * tortureOf(w);
}
/** The load of a recheck's first stage. */
const RECHECK_FULL_PASS = { kind: 'stress', spec: { backend: 'mprime', mode: 'avx2', fft: 'large' } };
/** A step's length in seconds: its own `seconds` (a benchmark, the Curve Shaper check), else its minutes. */
const stepSeconds = (s, k) => num(obj(s).seconds) ?? (num(obj(s).minutes) ?? num(k.minutes) ?? 0) * 60;
/** How long a run loads each core (or all of them), in words: "5 min", "20 s". */
function runLength(k) {
  const first = arr(k.steps).find(isObj);
  return num(first?.seconds) != null ? `${num(first.seconds)} s` : `${num(k.minutes) ?? '?'} min`;
}

/** "zencurve bursts", "Prime95 AVX2, small FFT, on/off": a run's load in the words of the form. */
function workloadName(w) {
  const t = testOf(w), shape = str(obj(w).shape), pin = pinOf(w);
  // one pinned size says which, not the range it lies in
  if (pin != null) return `Prime95 ${str(obj(obj(w).spec).mode).toUpperCase()}, FFT ${pin}K only${shape && shape !== 'sustained' && Object.hasOwn(SHAPES, shape) ? `, ${SHAPES[shape][0].toLowerCase()}` : ''}`;
  if (!t) {
    const sp = obj(obj(w).spec);
    return [str(sp.backend).replace(/_/g, '-') || 'unknown test', str(sp.mode).toUpperCase(), sp.fft ? `${str(sp.fft).replace(/_/g, ' ')} FFT` : ''].filter(Boolean).join(' ') + knobsName(w);
  }
  if (!shape || shape === 'sustained' || !Object.hasOwn(SHAPES, shape)) return t.name + knobsName(w);
  // "zencurve bursts with idle watch", not "zencurve bursts, bursts"
  return (shape === 'spectrum' && /bursts$/.test(t.name) ? `${t.name} with idle watch` : `${t.name}, ${SHAPES[shape][0].toLowerCase()}`) + knobsName(w);
}
/** Prime95's knobs of a load (`torture_minutes`, `fft_pin_k` in its spec): ", 3 min per FFT size"; a pinned size names the load. */
const pinOf = (w) => num(obj(obj(w).spec).fft_pin_k);
const tortureOf = (w) => num(obj(obj(w).spec).torture_minutes) ?? 1;
function knobsName(w) {
  const tm = tortureOf(w);
  return tm !== 1 ? `, ${tm} min per FFT size` : '';
}
/** "5600K" → 5600, "9M" → 9216: an FFT size as Prime95 reports it, in K. */
const sizeK = (u) => { const m = /^(\d+)([KM])$/.exec(str(u)); return m ? Number(m[1]) * (m[2] === 'M' ? 1024 : 1) : null; };

// The form. `co`: core -> offset, or null for "as now" (the tuner keeps what the core holds).
// `touched`: the owner changed something, so nothing is filled in by itself any more.
const F = { ready: false, touched: false, cores: new Set(), co: new Map(), source: '', mode: 'each', keep: false, test: 'zencurve', shape: 'sustained',
  custom: null, minutes: 5, cover: 'timed', torture: 1, pinOn: false, pin: null, plan: 'high_performance', note: '', busy: false };

// Windows' power plans a test can run under (`power_plan`); a run stored before the choice existed ran balanced.
const PLANS = { high_performance: 'High performance', balanced: 'Balanced' };
const planName = (p) => PLANS[str(p)] ?? PLANS.balanced;
/** A step's plan in words, its own when it has one, else its run's. */
const stepPlan = (s, k) => planName(s?.power_plan ?? k.power_plan);
const C = { list: [], current: {}, presets: {}, limits: {}, loaded: false, loading: false, err: '', key: '', sheet: null, open: false, wantCore: null,
  listKey: '', runKey: '', coresKey: '', recheckCtx: null };

// "Recheck these values" (the tuner's preset `recheck`): every core alone at its sheet value under zencurve's
// own load, then all together if no core failed, else Prime95 at the same value on each core that failed.
const isRecheck = (k) => str(obj(k).preset) === 'recheck';
/** The preset's minutes as the tuner reports them (GET /api/checks `presets.recheck`), each null until known. */
function recheckMinutes() {
  const p = obj(C.presets.recheck);
  // round L: Prime95 AVX2 large first, each core until one full pass, at least and at most these (the load's own cap
  // where the tuner gives one); null where the tuner has no full-pass stage
  const fullPass = num(p.full_pass_minutes), presetCap = num(p.full_pass_cap_minutes);
  return { alone: num(p.alone_minutes), pair: num(p.pair_minutes), together: num(p.together_minutes), control: num(p.control_minutes),
    fullPass, fullPassCap: presetCap == null ? null : passCap(fullPass, RECHECK_FULL_PASS, presetCap) };
}
// "Check Curve Shaper" (preset `curve_shaper`): does this CPU act on it? Three short steps on the best-rated core.
const isShaper = (k) => str(obj(k).preset) === 'curve_shaper';
export const shaperOffset = () => num(obj(C.presets.curve_shaper).offset) ?? 10;
/** A Curve Shaper check's step in words, by its role. */
const SHAPER_STEPS = {
  baseline: () => 'Curve Shaper at 0',
  reference: () => `Curve Optimizer ${fmtOff(shaperOffset())}`,
  shaper: () => `Curve Shaper ${fmtOff(shaperOffset())}`,
};
/** A run's name: its preset, else its load in the words of the form. */
const runName = (k) => (isRecheck(k) ? 'Recheck of the sheet values' : isShaper(k) ? 'Curve Shaper check' : workloadName(k.workload));

const check = () => (isObj(S.status?.check) ? S.status.check : null);
/** The run in progress, or null. */
export const runningCheck = () => (str(check()?.state) === 'running' ? check() : null);

/** Every core this CPU has, from whatever names them. */
function allCores() {
  const set = new Set();
  const add = (o) => { for (const k of Object.keys(obj(o))) if (/^\d{1,4}$/.test(k)) set.add(Number(k)); };
  add(obj(S.status?.telemetry).core_mhz);
  add(C.current);
  add(check()?.restore);
  for (const r of arr(S.status?.cores)) if (isObj(r) && num(r.core) != null) set.add(r.core);
  for (const r of arr(sheetRows())) if (num(r.core) != null) set.add(r.core);
  return [...set].sort((a, b) => a - b);
}
const range = () => {
  const r = arr(obj(obj(S.system).smu).co_range).map(num);
  return r.length === 2 && r[0] != null && r[1] != null ? r : [-50, 30];
};
const sheetRows = () => arr((S.results ?? C.sheet)?.cores).filter(isObj);
/** The sheet's values, core -> offset; empty without a sheet. */
function sheetValues() {
  const m = new Map();
  for (const r of sheetRows()) if (num(r.core) != null && num(r.recommended_bios) != null) m.set(r.core, r.recommended_bios);
  return m;
}
const machineKey = () => String(num(machineInfo().id) ?? 0);
function biosValues() {
  try {
    const all = obj(JSON.parse(store.get(BIOS_KEY) ?? '{}'));
    return new Map(Object.entries(obj(all[machineKey()])).filter(([k, v]) => /^\d{1,4}$/.test(k) && Number.isInteger(v)).map(([k, v]) => [Number(k), v]));
  } catch { return new Map(); }
}
function saveBios() {
  let all = {};
  try { all = obj(JSON.parse(store.get(BIOS_KEY) ?? '{}')); } catch { /* start over */ }
  const [lo, hi] = range();
  all[machineKey()] = Object.fromEntries([...F.co].filter(([, v]) => Number.isInteger(v) && v >= lo && v <= hi));
  store.set(BIOS_KEY, JSON.stringify(all));
}

/** Fills every core's offset from one source; the choice of cores stays. */
function fill(source) {
  const cores = allCores();
  const from = source === 'sheet' ? sheetValues() : source === 'bios' ? biosValues() : null;
  if (source === 'bios' && !from.size) {
    // nothing typed yet: what is in the form becomes the start, and every edit from now on is kept
    F.source = 'bios';
    saveBios();
    return;
  }
  for (const c of cores) F.co.set(c, source === 'zero' ? 0 : source === 'now' ? null : from.get(c) ?? null);
  F.source = source;
}

/** The first look at the form: every core (or the one the core's detail sent), the sheet's values if there are any. */
function initForm() {
  const cores = allCores();
  if (!cores.length) return;
  if (!F.ready) {
    F.ready = true;
    F.cores = new Set(cores);
  }
  if (!F.touched) fill(sheetValues().size ? 'sheet' : 'now'); // the sheet may arrive after the first look
  const core = C.wantCore;
  if (core != null && cores.includes(core)) {
    C.wantCore = null;
    F.cores = new Set([core]);
    F.note = `Core ${core} is chosen, from its detail view.`;
  }
}

/** A run of the history back into the form. */
function again(k) {
  const cores = allCores();
  F.ready = F.touched = true;
  F.cores = new Set(arr(k.cores).map(num).filter((c) => cores.includes(c)));
  for (const c of cores) F.co.set(c, num(obj(k.co)[String(c)]));
  F.source = '';
  F.mode = k.mode === 'together' ? 'together' : 'each';
  F.keep = k.keep_others === true;
  F.plan = Object.hasOwn(PLANS, str(k.power_plan)) ? k.power_plan : 'balanced';
  const m = num(k.minutes);
  F.minutes = m != null && m >= 1 && m <= 120 ? Math.round(m) : 5;
  F.cover = str(k.coverage) === 'full_pass' ? 'full_pass' : 'timed';
  F.torture = tortureOf(k.workload);
  F.pin = pinOf(k.workload);
  F.pinOn = F.pin != null;
  if (F.torture !== 1 || F.pinOn) $('#t-p95').open = true;
  // a test or load shape this form does not offer runs again exactly as it was
  let t = testOf(k.workload);
  const shape = str(obj(k.workload).shape) || 'sustained';
  if (t && !t.memory && !t.shapes.includes(shape)) t = null;
  F.custom = t ? null : k.workload;
  if (t) {
    F.test = t.id;
    F.shape = shape;
  }
  F.note = `Filled in from the run of ${fmtDateTime(num(k.started_at))}. Hold to start it again.`;
  renderForm();
  $('#t-start').scrollIntoView({ block: 'center', behavior: 'smooth' });
  announce(F.note);
}

const theTest = () => TESTS.find((t) => t.id === F.test) ?? TESTS[0];
function workload() {
  if (F.custom) return F.custom;
  const t = theTest();
  if (t.memory) return { kind: 'memory' };
  if (t.bench) return { kind: 'bench' };
  // Prime95's knobs, where the tuner offers them and they differ from its defaults
  const knobs = t.spec.backend === 'mprime' && p95Limits() ? {
    ...(F.torture !== 1 ? { torture_minutes: F.torture } : {}),
    ...(F.pinOn && F.pin != null ? { fft_pin_k: F.pin } : {}),
  } : {};
  return { kind: 'stress', spec: { ...t.spec, ...knobs }, shape: t.shapes.includes(F.shape) ? F.shape : 'sustained' };
}
/** GET /api/checks `limits` for Prime95's knobs: { torture: {min, max}, range: [lo, hi] K of the test's FFT range, seen }; null without them. */
function p95Limits() {
  const l = obj(C.limits), tm = obj(l.torture_minutes);
  if (num(tm.min) == null || num(tm.max) == null) return null;
  const t = theTest(), fft = str(t.spec?.fft), mode = str(t.spec?.mode);
  const r = arr(obj(l.fft_range_k)[fft]).map(num);
  const seen = arr(obj(l.fft_sizes_seen)[`${mode}/${fft}`]).map((u) => [str(u), sizeK(u)]).filter(([, k]) => k != null);
  return { torture: [num(tm.min), num(tm.max)], range: r.length === 2 && r[0] != null && r[1] != null ? r : null, seen };
}

/** What stops the start, in words, or ''. */
function problem() {
  const [lo, hi] = range();
  if (!F.cores.size) return 'Choose at least one core.';
  const sp = obj(workload().spec), lim = sp.backend === 'mprime' ? p95Limits() : null;
  if (lim && F.pinOn) {
    const [a, b] = lim.range ?? [null, null];
    if (F.pin == null || (a != null && (F.pin < a || F.pin > b))) return `Type one FFT size${a != null ? ` from ${a}K to ${b}K` : ''}, or switch “One FFT size only” off.`;
  }
  for (const [c, v] of F.co) {
    if (v != null && (!Number.isInteger(v) || v < lo || v > hi)) return `Core ${c}: an offset is a whole number from ${fmtOff(lo)} to ${fmtOff(hi)}.`;
  }
  return '';
}
/** What stops any run from starting now, or '' (the form adds its own problems). */
export function runGate() {
  const gate = generalGate();
  if (gate) return gate;
  if (runningCheck()) return 'A test of yours is running.';
  if (sessionLive()) return 'A tuning session is active. A test of your own runs with a completed session or none.';
  const st = daemonState();
  if (st === 'starting' || st === 'fetching_tools') return 'The tuner is not ready yet.';
  if (st === 'error') return 'The tuner cannot operate until the reason on Status is fixed.';
  if (machineInfo().undecided === true) return 'Answer “Is this still the same CPU?” on Status first.';
  return '';
}
const startGate = () => runGate() || problem();

// ------------------------------------------------------------------ the form

function coreRow(c) {
  const [lo, hi] = range();
  // text, not a number field: a positive offset shows its "+" (a number field cannot), and "+4", "4", "−23" all parse
  const input = h('input', { class: 'input num tcore__in', type: 'text', placeholder: 'as now',
    'aria-label': `Offset of core ${c}, from ${fmtOff(lo)} to ${fmtOff(hi)}`, autocomplete: 'off', autocapitalize: 'off', enterKeyHint: 'done' });
  input.spellcheck = false;
  const set = (v) => {
    F.co.set(c, v);
    F.touched = true;
    if (F.source === 'bios') saveBios(); else F.source = '';
    F.note = '';
    renderForm();
  };
  input.addEventListener('input', () => set(parseOff(input.value)));
  input.addEventListener('blur', () => renderForm()); // what was typed comes back signed: "4" reads "+4"
  const step = (d) => {
    const own = F.co.get(c);
    const now = Number.isFinite(own) ? own : num(C.current[String(c)]) ?? 0;
    set(Math.min(hi, Math.max(lo, Math.round(now) + d)));
  };
  return h('li', { class: 'tcore', 'data-core': String(c) },
    h('button', { type: 'button', class: 'chip tcore__pick', 'aria-pressed': 'false', onclick: () => {
      if (F.cores.has(c)) F.cores.delete(c); else F.cores.add(c);
      F.touched = true;
      F.note = '';
      renderForm();
    } }, `Core ${c}`),
    h('div', { class: 'stepper', role: 'group', 'aria-label': `Offset of core ${c}` },
      h('button', { type: 'button', class: 'btn btn--icon', 'aria-label': `Core ${c}: one count lower`, onclick: () => step(-1) }, '−'),
      input,
      h('button', { type: 'button', class: 'btn btn--icon', 'aria-label': `Core ${c}: one count higher`, onclick: () => step(1) }, '+')));
}

function renderForm() {
  const cores = allCores();
  const running = !!runningCheck();
  show($('#tform'), cores.length > 0);
  if (!cores.length) return;
  const list = $('#t-cores');
  const ckey = cores.join(',');
  if (C.coresKey !== ckey) {
    C.coresKey = ckey;
    list.replaceChildren(...cores.map(coreRow));
  }
  const [lo, hi] = range();
  // a benchmark runs each core alone, under Balanced as the stock benchmark did, as long as the tuner's own does
  const bench = isBench(workload());
  const together = F.mode === 'together' && !bench;
  for (const li of list.children) {
    const c = Number(li.dataset.core), on = F.cores.has(c), v = F.co.get(c) ?? null;
    // in "each" without "keep", only the core under test carries its offset: the others' fields do not count
    const counts = on || together || F.keep;
    setAttr(li, 'data-on', on ? 'true' : null);
    setAttr(li.querySelector('.tcore__pick'), 'aria-pressed', on ? 'true' : 'false');
    const input = li.querySelector('.tcore__in');
    // a value that does not parse stays as typed, so it can be corrected
    if (document.activeElement !== input && !Number.isNaN(v)) input.value = v == null ? '' : fmtOff(v);
    const now = num(C.current[String(c)]);
    input.placeholder = now == null ? 'as now' : `now ${fmtOff(now)}`;
    setAttr(input, 'aria-invalid', v != null && (!Number.isInteger(v) || v < lo || v > hi) ? 'true' : null);
    for (const el of li.querySelectorAll('.stepper .btn, .tcore__in')) el.disabled = !counts;
  }
  setText($('#t-count'), `${F.cores.size} of ${cores.length} chosen`);
  const sheet = sheetValues().size > 0;
  for (const b of $$('#t-source .segmented__item')) {
    setAttr(b, 'aria-checked', b.dataset.source === F.source ? 'true' : 'false');
    if (b.dataset.source === 'sheet') b.disabled = !sheet;
  }
  setText($('#t-source-note'), F.source === 'sheet' ? 'The values of the BIOS entry sheet, at its safety margin.'
    : F.source === 'bios' ? 'Type the values you entered in the BIOS. This device keeps them for the next time.'
      : F.source === 'now' ? 'Every core keeps the offset it holds right now.'
        : F.source === 'zero' ? 'Every core at 0: the load alone, without an undervolt.'
          : 'Your own values. An empty field keeps what the core holds now.');

  const sel = $('#t-test');
  const wantOpts = TESTS.length + (F.custom ? 1 : 0);
  if (sel.options.length !== wantOpts || sel.dataset.custom !== JSON.stringify(F.custom)) {
    sel.dataset.custom = JSON.stringify(F.custom);
    sel.replaceChildren(...(F.custom ? [h('option', { value: '' }, `As in that run: ${workloadName(F.custom)}`)] : []),
      ...TESTS.map((t) => h('option', { value: t.id }, t.name)));
  }
  sel.value = F.custom ? '' : theTest().id;
  const t = F.custom ? null : theTest();
  setText($('#t-test-desc'), t ? t.desc : 'The same load as in that run.');
  const shapes = t ? t.shapes : [];
  if (t && !shapes.includes(F.shape)) F.shape = 'sustained';
  if (together && F.shape === 'spectrum') F.shape = 'sustained';
  show($('#t-shape-row'), shapes.length > 1);
  const shapeName = (s) => t?.names?.[s] ?? SHAPES[s];
  for (const b of $$('#t-shape .segmented__item')) {
    show(b, shapes.includes(b.dataset.shape));
    setText(b, shapeName(b.dataset.shape)[0]);
    setAttr(b, 'aria-checked', b.dataset.shape === F.shape ? 'true' : 'false');
    b.disabled = b.dataset.shape === 'spectrum' && together;
  }
  setText($('#t-shape-desc'), `${shapeName(F.shape)[1]}${together && shapes.includes('spectrum') ? ' Bursts run on one core at a time: choose “Each alone” for them.' : ''}`);
  for (const b of $$('#t-mode .segmented__item')) {
    setAttr(b, 'aria-checked', b.dataset.mode === (together ? 'together' : 'each') ? 'true' : 'false');
    b.disabled = bench && b.dataset.mode === 'together';
  }
  setText($('#t-mode-desc'), bench ? 'A benchmark runs one chosen core at a time, the others idle: its clock compares with the stock run of that core. “Together” is not offered for it.'
    : together ? 'Every chosen core is loaded at once. The cores not chosen idle at their offsets, as they would with these values in the BIOS.'
      : 'One chosen core at a time, the others idle: a failure is that core’s.');
  show($('#t-keep-row'), !together);
  $('#t-keep').checked = F.keep;
  const plan = bench ? 'balanced' : F.plan;
  for (const b of $$('#t-plan .segmented__item')) {
    setAttr(b, 'aria-checked', b.dataset.plan === plan ? 'true' : 'false');
    b.disabled = bench && b.dataset.plan !== plan;
  }
  setText($('#t-plan-desc'), bench ? 'A benchmark always runs under Balanced, as the stock benchmark did, so that its clocks compare.'
    : plan === 'high_performance'
      ? 'Like Windows’ High performance plan: every awake core is asked for its highest clock at once, so light work after idle starts straight at full clock.'
      : 'The tuner’s usual setting: a core ramps its clock up when work arrives.');
  // Prime95's own knobs: minutes on each FFT size, one FFT size only (where the tuner offers them)
  const lim = t?.spec?.backend === 'mprime' ? p95Limits() : null;
  show($('#t-p95'), !!lim);
  const pinned = !!lim && F.pinOn;
  if (lim) {
    const [tmin, tmax] = lim.torture;
    if (F.torture < tmin || F.torture > tmax) F.torture = 1;
    for (const b of $$('#t-torture .segmented__item')) {
      const m = Number(b.dataset.torture);
      show(b, m >= tmin && m <= tmax);
      setAttr(b, 'aria-checked', m === F.torture ? 'true' : 'false');
    }
    setText($('#t-torture-desc'), pinned ? `With one FFT size only, Prime95 starts that size again every ${F.torture} min.`
      : F.torture === 1 ? 'Prime95’s default: one minute on each FFT size, then the next.'
        : `${F.torture} min on each FFT size before the next: a size that fails only after a few minutes there is reached. A full pass takes about ${F.torture} times as long.`);
    $('#t-pin').checked = F.pinOn;
    setText($('#t-pin-desc'), pinned && F.pin != null ? `Prime95 runs FFT ${F.pin}K for the whole time, for example the size a test failed at. Not with one full pass.`
      : 'Prime95 runs one FFT size for the whole time instead of going through its range, for example the size a test failed at.');
    show($('#t-pin-row'), pinned);
    show($('#t-pin-range'), pinned);
    const pick = $('#t-pin-seen');
    const key = JSON.stringify(lim.seen);
    if (pick.dataset.key !== key) {
      pick.dataset.key = key;
      pick.replaceChildren(h('option', { value: '' }, 'Sizes Prime95 ran here'), ...lim.seen.map(([u, k]) => h('option', { value: String(k) }, u)));
    }
    // a fresh machine has none on record: the typed size is all there is
    show(pick, lim.seen.length > 0);
    pick.value = lim.seen.some(([, k]) => k === F.pin) ? String(F.pin) : '';
    const pinIn = $('#t-pin-k');
    if (document.activeElement !== pinIn) pinIn.value = F.pin == null ? '' : String(F.pin);
    const [a, b] = lim.range ?? [null, null];
    setAttr(pinIn, 'aria-invalid', pinned && (F.pin == null ? pinIn.value.trim() !== '' : a != null && (F.pin < a || F.pin > b)) ? 'true' : null);
    setText($('#t-pin-range'), a != null ? `From ${a}K to ${b}K in Prime95’s ${str(t.spec.fft)} range.${lim.seen.length ? ' The list holds the sizes Prime95 ran on this machine.' : ''}` : '');
    setText($('#t-p95-now'), pinned ? `· FFT ${F.pin ?? '?'}K only${F.torture !== 1 ? `, ${F.torture} min` : ''}` : F.torture !== 1 ? `· ${F.torture} min per FFT size` : '');
  }
  // "one full pass" for Prime95 and y-cruncher: every FFT size (every test) once, at least the minutes, at most the cap.
  // Only a sustained load has a pass (the tuner refuses it with bursts or on/off), and one pinned size runs for its
  // minutes: either puts the choice back to minutes.
  const passable = hasPass(workload()) && str(workload().shape) === 'sustained';
  if (!passable || pinned) F.cover = 'timed';
  const full = F.cover === 'full_pass';
  show($('#t-cover-row'), passable && !bench);
  for (const b of $$('#t-cover .segmented__item')) {
    setAttr(b, 'aria-checked', b.dataset.cover === F.cover ? 'true' : 'false');
    b.disabled = b.dataset.cover === 'full_pass' && pinned;
  }
  const sizes = str(obj(workload().spec).backend) === 'y_cruncher' ? 'every one of y-cruncher’s tests' : 'every FFT size of Prime95’s range';
  setText($('#t-cover-desc'), pinned ? 'One FFT size runs for the minutes below: one full pass does not apply to it.'
    : full ? `Runs until it has gone through ${sizes} once, so a size that fails is reached. The minutes below are the least.`
      : `A fixed time. Prime95 and y-cruncher go through their sizes in turn: a short run covers only some of them.`);
  show($('#t-minutes-row'), !bench);
  setText($('#t-minutes'), String(F.minutes));
  setText($('#t-minutes-label'), `${together ? 'Minutes in all' : 'Minutes per core'}${full ? ', at least' : ''}`);
  $('#t-min-dec').disabled = F.minutes <= MINUTES[0];
  $('#t-min-inc').disabled = F.minutes >= MINUTES[MINUTES.length - 1];

  const n = F.cores.size;
  const benchSecs = num(obj(obj(S.cfg).config).bench_single_core_seconds);
  const total = bench ? (benchSecs == null ? null : n * benchSecs) : (together ? 1 : n) * F.minutes * 60;
  setText($('#t-bench-total'), !bench || !n ? '' : total == null ? `${n === 1 ? 'One core' : `${n} cores, one at a time`}, each as long as the tuner’s benchmark runs it.`
    : n === 1 ? `One core for ${dur(total)}.` : `${n} cores, one at a time, ${benchSecs} s each: ${dur(total)} in all.`);
  show($('#t-bench-row'), bench && n > 0);
  const cap = full ? passCap(F.minutes, workload()) : null, pass = full ? passNominal(workload()) : null;
  setText($('#t-total'), !n || bench ? '' : full
    ? `${together ? `${n === 1 ? 'One core' : `${n} cores together`} until each has done one full pass` : n === 1 ? 'One core until one full pass' : `${n} cores, one at a time, each until one full pass`}${pass != null ? ` (a pass takes about ${dur(Math.round(pass) * 60)})` : ''}: at least ${F.minutes} min${cap ? `, at most ${cap} min${together || n === 1 ? '' : ` each, up to ${dur((together ? 1 : n) * cap * 60)} in all`}` : ''}.`
    : together ? `${n === 1 ? 'One core' : `${n} cores together`} for ${dur(total)}.`
      : n === 1 ? `One core for ${dur(total)}.` : `${n} cores, one at a time, ${F.minutes} min each: ${dur(total)} in all.`);
  const gate = startGate();
  const start = $('#t-start');
  start.disabled = !!gate || F.busy;
  setWhy($('#t-why'), gate);
  setText($('#t-note'), gate ? '' : F.note);
  show($('#tform-body'), !running);
  show($('#tform-busy'), running);
}

async function start() {
  if (F.busy || startGate()) return;
  const w = workload(), bench = isBench(w);
  const together = F.mode === 'together' && !bench;
  const co = {};
  for (const [c, v] of F.co) if (v != null && (together || F.keep || F.cores.has(c))) co[String(c)] = v;
  // a benchmark has no minutes (as long as the tuner's own) and always runs under Balanced
  const body = { cores: [...F.cores].sort((a, b) => a - b), co, mode: together ? 'together' : 'each', keep_others: !together && F.keep, workload: w,
    ...(bench ? {} : { minutes: F.minutes }), power_plan: bench ? 'balanced' : F.plan,
    ...(hasPass(w) && F.cover === 'full_pass' && str(w.shape) === 'sustained' ? { coverage: 'full_pass' } : {}) };
  F.busy = true;
  F.note = '';
  renderForm();
  const r = await command('POST', '/api/check', body, 'The test runs. Its progress is on this screen and on Status.');
  F.busy = false;
  if (r?.ok) {
    await loadChecks();
    $('#test-page').scrollIntoView({ block: 'start' });
  }
  renderCheck();
}

export async function stopCheck() {
  if (F.busy) return;
  F.busy = true;
  renderCheck();
  await command('DELETE', '/api/check', undefined, 'The test was stopped. Every core has the value it had before.');
  F.busy = false;
  await loadChecks();
  renderCheck();
}

// ------------------------------------------------------------------ a run and its steps

/**
 * Seconds left of the running step and of the whole run, against the tuner's clock. A step has
 * its own minutes in a preset; while a recheck's cores still run alone, its rest counts as the
 * path where no core fails (all together next).
 */
function timeLeft(k) {
  const t = isObj(S.status?.test) ? S.status.test : null;
  // a full-pass step runs at least `duration_s`, at most `full_pass_cap_s`: it ends once the pass is done
  const cap = num(t?.full_pass_cap_s), dur = cap ?? num(t?.duration_s), base = num(t?.elapsed_s);
  if (dur == null || base == null) return null;
  const el = Math.min(dur, base + (S.stale ? 0 : (performance.now() - S.statusPerf) / 1000));
  const steps = arr(k.steps).filter(isObj);
  // what is left of the run: each pending step's length, a full-pass step's cap (so the total is the most it takes)
  let upTo = cap != null;
  let rest = steps.filter((s) => str(s.state) === 'pending').reduce((sum, s) => {
    if (s.coverage_goal !== 'full_pass') return sum + stepSeconds(s, k);
    const most = passCap(num(s.minutes) ?? num(k.minutes), s.workload ?? k.workload, s.role === 'full_pass' ? recheckMinutes().fullPassCap : null);
    upTo = true;
    return sum + (most ?? num(s.minutes) ?? 0) * 60;
  }, 0);
  if (isRecheck(k) && steps.every((s) => ['alone', 'full_pass'].includes(str(s.role)))) {
    const m = recheckMinutes();
    rest += ((m.pair ?? 0) + (m.together ?? 0)) * 60;
  }
  return { step: dur - el, all: dur - el + rest, p: dur > 0 ? el / dur : 0, el, full: cap != null, upTo };
}
/** "3:12 left", or for a full pass "12:03 so far, at most 32:57 left". */
const leftWords = (left) => (left.full ? `${fmtClock(Math.floor(left.el))} so far, at most ${fmtClock(Math.ceil(left.step))} left` : `${fmtClock(Math.ceil(left.step))} left`);
/** The countdown inside a running step's words; tickRun() keeps it current. */
const liveLeft = (left) => h('span', { class: 'tstep__left' }, left ? leftWords(left) : '');

const STEP_TONE = { passed: 'ok', failed: 'bad', crashed: 'bad', error: 'warn', running: 'live' };
/** +179, −3.1, 0.0: a change with its sign. */
const signedNum = (v, digits) => {
  const t = Math.abs(v).toFixed(digits);
  return /[1-9]/.test(t) ? `${v > 0 ? '+' : '−'}${t}` : t;
};
/**
 * What a passed benchmark or Curve Shaper step measured, or '': "5731 MHz, +179 MHz (+3.3 %) · score 455 k"
 * (the change against this core's stock benchmark, when the machine has one), "Vcore 1.243 V".
 */
function measured(s) {
  const mhz = num(s.effective_mhz), d = num(s.delta_mhz), p = num(s.delta_pct), score = num(s.score), v = num(s.vcore_v);
  const parts = [];
  if (mhz != null) parts.push(`${mhz.toFixed(0)} MHz${d != null ? `, ${signedNum(d, 0)} MHz${p != null ? ` (${signedNum(p, 1)} %)` : ''}` : ''}`);
  if (score != null) parts.push(`score ${fmtScore(score)}`);
  if (v != null) parts.push(`Vcore ${v.toFixed(3)} V`);
  return parts.length ? h('span', { class: 'tstep__meas num', title: score != null ? `Score ${Math.round(score)}` : null }, parts.join(' · ')) : '';
}
function stepText(s, k, left) {
  const ran = num(s.ran_s), after = ran == null || ran < 1 ? '' : ` after ${dur(ran)}`;
  const blamed = arr(s.failed_cores).map(num).filter((c) => c != null);
  const who = num(s.core) == null && blamed.length ? `: core${blamed.length > 1 ? 's' : ''} ${coreRanges(blamed)}` : '';
  const state = str(s.state), cov = coverageWords(s.coverage, state, s.coverage_goal, pinOf(s.workload ?? k.workload));
  const at = cov?.at ? ` ${cov.at}` : '', tail = covSpan(cov) ? [', ', covSpan(cov)] : [];
  switch (state) {
    case 'passed': {
      const text = `passed${ran == null ? '' : `, ${dur(ran)}`}`, m = measured(s);
      return [text, ...tail, m];
    }
    case 'failed': return [`failed${who}${at}${after}`, ...tail];
    // the tuner knows a crash only to its last sign of life, written every 30 s
    case 'crashed': return [ran == null ? 'the machine crashed' : ran < 30 ? 'the machine crashed within 30 s' : `the machine crashed after about ${dur(ran)}`, at && `,${at}`, ...tail];
    case 'stopped': return [`stopped${after}`, ...tail];
    case 'error': return [`could not be tested${after}`, ...tail];
    case 'running': return left ? ['running, ', liveLeft(left)] : 'running';
    case 'pending': return 'waiting';
    case 'not_run': return 'not run';
    default: return str(s.state).replace(/_/g, ' ') || 'unknown';
  }
}

/**
 * A recheck in plain words, one line per core: how it did alone under zencurve's load and, when it
 * failed there, under Prime95 at the same value ("zencurve failed after 2 min 10 s; Prime95 passed
 * 5 min at the same value"); then all cores together.
 */
function recheckList(k, left) {
  const steps = arr(k.steps).filter(isObj), co = obj(k.co);
  const control = new Map(steps.filter((s) => s.role === 'control').map((s) => [num(s.core), s]));
  const ran = (s) => num(s.ran_s);
  const how = (s, tool) => {
    const r = ran(s), after = r == null || r < 1 ? '' : ` after ${dur(r)}`;
    const cov = coverageWords(s.coverage, str(s.state), s.coverage_goal, pinOf(s.workload ?? k.workload)), at = cov?.at ? ` ${cov.at}` : '';
    // a full pass says so; a timed step's part of a pass would only add noise to the line
    const tail = cov?.words && (s.coverage_goal === 'full_pass' || cov.tone) ? `, ${cov.words}` : '';
    switch (str(s.state)) {
      case 'passed': return `${tool} passed${r == null ? '' : ` ${dur(r)}`}${tail}`;
      case 'failed': return `${tool} failed${at}${after}`;
      case 'crashed': return `the machine crashed under ${tool}${r == null ? '' : r < 30 ? ' within 30 s' : ` after about ${dur(r)}`}${at && `,${at}`}`;
      case 'stopped': return `${tool} stopped${after}`;
      case 'error': return `${tool} gave no result${after}`;
      case 'running': return [`${tool} running, `, liveLeft(left)];
      case 'pending': return `${tool} waiting`;
      case 'not_run': return `${tool} not run`;
      default: return `${tool}: ${str(s.state).replace(/_/g, ' ')}`;
    }
  };
  // each load's outcome in its own colour: zencurve may fail where Prime95 at the same value passes
  const part = (s, ...kids) => h('span', { class: 'tstep__part', 'data-tone': STEP_TONE[str(s.state)] ?? null }, ...kids);
  // round L: Prime95 AVX2 large until one full pass comes first, on every core
  const full = new Map(steps.filter((s) => s.role === 'full_pass').map((s) => [num(s.core), s]));
  const lines = steps.filter((s) => s.role === 'alone').map((s) => {
    const core = num(s.core), c = control.get(core), f = full.get(core);
    let text = how(s, 'zencurve'), state = str(s.state);
    if (c || f) {
      const ctl = c && (str(c.state) === 'pending' ? 'Prime95 at the same value next' : how(c, 'Prime95'));
      text = [
        f ? [part(f, how(f, 'Prime95 AVX2 large')), '; '] : '',
        part(s, text),
        c ? ['; ', part(c, ctl, str(c.state) === 'pending' || str(c.state) === 'running' ? '' : ' at the same value')] : ''].flat();
      state = [f, s, c].some((x) => x && str(x.state) === 'running') ? 'running' : '';
    }
    const msg = [stepPlan(s, k), f?.message, s.message, c?.message].filter(Boolean).map(typo).join(' · ');
    return h('li', { class: 'tstep', 'data-tone': STEP_TONE[state] ?? null },
      h('span', { class: 'tstep__what' }, 'Core ', h('b', {}, String(core))),
      h('span', { class: 'tstep__off num' }, fmtOff(num(co[String(core)]))),
      h('span', { class: 'tstep__state' }, text, msg ? h('small', {}, msg) : ''));
  });
  // a step of several cores: how it went, and which of them failed
  const group = (label, s, text, small) => h('li', { class: 'tstep', 'data-tone': s ? STEP_TONE[str(s.state)] ?? null : null },
    h('span', { class: 'tstep__what' }, label), h('span', { class: 'tstep__off num' }),
    h('span', { class: 'tstep__state' }, text, h('small', {}, small.filter(Boolean).map(typo).join(' · '))));
  const blamedOf = (s) => {
    const blamed = arr(s.failed_cores).map(num).filter((c) => c != null);
    return str(s.state) === 'failed' && blamed.length ? `: core${blamed.length > 1 ? 's' : ''} ${coreRanges(blamed)}` : '';
  };
  // the best-rated cores together (where Windows puts light work first), once no core failed alone
  const pair = steps.find((s) => s.role === 'pair');
  if (pair) lines.push(group('Best cores together', pair, [how(pair, 'zencurve'), blamedOf(pair)], [`cores ${coreRanges(arr(pair.cores))}`, stepPlan(pair, k), pair.message]));
  const together = steps.find((s) => s.role === 'together');
  const done = steps.filter((s) => ['alone', 'full_pass'].includes(s.role)).every((s) => !['pending', 'running'].includes(str(s.state)));
  // all together: once no core failed alone; before that it is what comes next if none does
  if (together || (!done && str(k.state) === 'running')) {
    const text = together ? [how(together, 'zencurve'), blamedOf(together)]
      : `next, if no core fails alone${recheckMinutes().pair != null ? ', after the best-rated cores together' : ''}`;
    lines.push(group('All together', together, text, [together ? stepPlan(together, k) : '', together?.message]));
  } else if (str(k.state) !== 'running' && !steps.some((s) => s.role === 'control')) {
    // ended before the cores ran together (and not for a core that failed alone): said, so 7 passes never read as a pass
    lines.push(group('All together', null, 'not run', ['The recheck ended before it, so it is not a pass.']));
  }
  return h('ol', { class: 'tsteps' }, lines);
}

/** One line per step: what ran, at which offset, and how it ended. */
function stepList(k, left) {
  if (isRecheck(k)) return recheckList(k, left);
  const co = obj(k.co), restore = obj(k.restore), shaper = isShaper(k);
  return h('ol', { class: 'tsteps' }, arr(k.steps).filter(isObj).map((s) => {
    const core = num(s.core), state = str(s.state), cores = arr(s.cores).length ? s.cores : k.cores;
    // the Curve Shaper check holds every core at 0; its reference step puts the offset on the loaded core
    const off = shaper ? (s.role === 'reference' ? shaperOffset() : 0) : core == null ? null : num(co[String(core)]) ?? num(restore[String(core)]);
    const phase = shaper ? SHAPER_STEPS[str(s.role)]?.() : '';
    return h('li', { class: 'tstep', 'data-tone': STEP_TONE[state] ?? null },
      h('span', { class: 'tstep__what' }, core == null ? `Core${arr(cores).length === 1 ? '' : 's'} ${coreRanges(cores)} together` : ['Core ', h('b', {}, String(core))]),
      h('span', { class: 'tstep__off num' }, core == null ? '' : fmtOff(off)),
      h('span', { class: 'tstep__state' }, phase ? `${phase}: ` : '', stepText(s, k, state === 'running' ? left : null),
        h('small', {}, [stepPlan(s, k), s.message].filter(Boolean).map(typo).join(' · '))));
  }));
}

/** The offsets a run was asked for, when its steps do not show them all (together, or with the others kept). */
function offsetsLine(k) {
  const entries = Object.entries(obj(k.co)).map(([c, v]) => [Number(c), num(v)]).filter(([c, v]) => Number.isFinite(c) && v != null).sort((a, b) => a[0] - b[0]);
  if (!entries.length || (k.mode !== 'together' && k.keep_others !== true)) return '';
  return h('ul', { class: 'co-map', 'aria-label': 'Offsets of this run' },
    entries.map(([c, v]) => h('li', { class: arr(k.cores).includes(c) ? 'on' : '' }, String(c), h('b', {}, fmtOff(v)))));
}

function what(k) {
  if (isRecheck(k)) {
    const steps = arr(k.steps).filter(isObj), m = recheckMinutes();
    const mins = (role, known) => num(steps.find((s) => s.role === role)?.minutes) ?? known;
    const alone = mins('alone', m.alone), pair = mins('pair', m.pair), together = mins('together', m.together);
    const full = steps.some((s) => s.role === 'full_pass') ? `Prime95 AVX2 large on each core alone until one full pass${m.fullPassCap ? ` (at most ${m.fullPassCap} min)` : ''}, then ` : '';
    return `Recheck of the sheet values · ${full}zencurve’s own load, each core alone${alone ? ` ${alone} min` : ''}, then${pair ? ` the best-rated cores together ${pair} min and` : ''} all together${together ? ` ${together} min` : ''} or Prime95 on a core that failed · ${planName(k.power_plan)}`;
  }
  if (isShaper(k)) {
    const s = arr(k.steps).find(isObj);
    return `Curve Shaper check · core ${num(s?.core) ?? '?'} alone under Prime95 SSE at a capped clock, three steps of ${runLength(k)} · ${planName(k.power_plan)}`;
  }
  return `${workloadName(k.workload)} · ${k.mode === 'together' ? 'together' : 'each alone'}${k.keep_others === true ? ', others keep their offsets' : ''} · ${lengthWords(k)}${k.mode === 'together' ? '' : ' per core'} · ${planName(k.power_plan)}`;
}
/** A run's length per core (or in all): "5 min", "one full pass, at least 5 min". */
const lengthWords = (k) => (str(k.coverage) === 'full_pass' ? `one full pass, at least ${runLength(k)}` : runLength(k));

const HEADS = {
  passed: ['ok', 'Passed', 'Every chosen core ran without an error. A pass covers this load for this long: it is not a validation.'],
  failed: ['bad', 'Failed', ''],
  crashed: ['bad', 'The machine crashed during this test', ''],
  stopped: ['quiet', 'Stopped before the end', 'This is not a pass.'],
  error: ['warn', 'Not finished', 'This is not a pass.'],
};
const BACK = 'Every core has the value it had before the test.';

/** The cores a run's steps in `state` name, each once: a step's `failed_cores`, else its own core. */
function coresIn(k, state) {
  const steps = arr(k.steps).filter((s) => str(obj(s).state) === state);
  return [...new Set(steps.flatMap((s) => (arr(s.failed_cores).length ? arr(s.failed_cores) : [s.core]).map(num)).filter((c) => c != null))].sort((a, b) => a - b);
}
const coresWord = (cores) => `core${cores.length > 1 ? 's' : ''} ${coreRanges(cores)}`;
/** What could not be tested in a run that ended `error`, in a few words ("core 0", "Curve Shaper +10"), or ''. */
function untested(k) {
  const steps = arr(k.steps).filter((s) => str(obj(s).state) === 'error');
  if (isShaper(k)) return steps.map((s) => SHAPER_STEPS[str(s.role)]?.()).filter(Boolean).join(', ');
  const cores = coresIn(k, 'error');
  if (cores.length) return coresWord(cores);
  return steps.length ? 'the cores together' : '';
}
/** A run that ended `error` though no step did (the cores could not be set back): its reason says what. */
const restoreOnly = (k) => str(k.state) === 'error' && !arr(k.steps).some((s) => str(obj(s).state) === 'error');
/** The reason as a head: "Core 3 could not be set back to −20: …" without its full stop. */
const reasonHead = (k) => typo(str(k.reason)).replace(/\.$/, '');
/** A Curve Shaper verdict as a run's head: [tone, head, badge class, badge word]. */
const SHAPER_HEADS = {
  works: ['ok', 'Curve Shaper: works on this CPU', 'badge--accent', 'works'],
  no_effect: ['quiet', 'Curve Shaper: no effect on this CPU', '', 'no effect'],
  unclear: ['warn', 'Curve Shaper: effect unclear', 'badge--warning', 'unclear'],
  unmeasurable: ['warn', 'Curve Shaper: could not be measured', 'badge--warning', 'not measured'],
  refused: ['warn', 'Curve Shaper: refused by the firmware', 'badge--warning', 'refused'],
};
/** A Curve Shaper check's verdict, as the tuner recorded it on the run (`curve_shaper`); null without one. */
const shaperHead = (k) => (isShaper(k) ? SHAPER_HEADS[str(obj(k.curve_shaper).verdict)] ?? null : null);

/**
 * A run's outcome in plain words, before any step: [tone, head, text]. "Not finished: core 0 could not be
 * tested", "Failed: cores 3 and 6". A run that is not a pass never reads like one.
 */
function outcome(k) {
  const state = str(k.state), [tone, head, text] = HEADS[state] ?? ['quiet', state.replace(/_/g, ' ') || 'Unknown', ''];
  const verdict = shaperHead(k);
  if (verdict) return [verdict[0], verdict[1], ''];
  if (restoreOnly(k)) return [tone, reasonHead(k) || head, 'Every step ran to its end. Restarting the PC puts every core back at its BIOS value.'];
  if (state === 'failed') {
    const bad = coresIn(k, 'failed');
    return [tone, bad.length ? `${head}: ${coresWord(bad)}` : head, text];
  }
  if (state === 'error') {
    const who = untested(k);
    return [tone, `${head}: ${who} could not be tested`, text];
  }
  return [tone, head, text];
}

/** What a crash says, in one sentence: it is a result, not an accident. */
function crashMeans(k) {
  const s = arr(k.steps).find((x) => str(obj(x).state) === 'crashed'), core = num(obj(s).core);
  const off = core == null ? null : num(obj(k.co)[String(core)]) ?? num(obj(k.restore)[String(core)]);
  return core == null || off == null ? 'That is the result: these values do not hold under this load.'
    : `That is the result: core ${core} does not hold ${fmtOff(off)} under this load.`;
}

/** The newest run, if it is on top of the screen: while it runs, and for some hours after it ended. */
function topRun() {
  const k = check();
  if (!k) return null;
  const ended = num(k.ended_at) ?? num(k.started_at);
  return str(k.state) === 'running' || (ended != null && Date.now() + S.skew - ended < RECENT_MS) ? k : null;
}

/** The newest run: live while it runs, its outcome afterwards. */
function renderRun() {
  const box = $('#trun'), k = topRun();
  show(box, !!k);
  if (!k) return;
  const state = str(k.state), running = state === 'running';
  const left = running ? timeLeft(k) : null;
  const key = JSON.stringify([k, generalGate(), F.busy, S.stale]);
  if (C.runKey !== key) {
    C.runKey = key;
    const steps = arr(k.steps).filter(isObj);
    const at = steps.findIndex((s) => str(s.state) === 'running');
    const cur = steps[at];
    let [tone, head, text] = running ? ['ok', '', ''] : outcome(k);
    if (isRecheck(k) && state === 'passed') {
      text = `Every core passed zencurve’s own load alone${arr(k.steps).some((s) => obj(s).role === 'pair') ? ', the best-rated cores together' : ''} and all together. A pass covers this load for this long: it is not a validation.`;
    }
    if (isShaper(k)) text = ''; // its reason is the verdict, or why it has none
    if (isBench(k.workload) && state === 'passed') text = 'Every chosen core was measured. A benchmark measures the clock and the work done; it is not a stability test.';
    const gate = generalGate();
    box.replaceChildren(
      h('header', { class: 'card__header' }, h('h3', { class: 'card__title' }, running ? 'Running now' : 'Last run'),
        h('span', { class: 'card__note' }, running ? `started ${fmtDateTime(num(k.started_at))}` : fmtDateTime(num(k.ended_at) ?? num(k.started_at)))),
      running
        ? h('div', { class: 'trun__live' },
          h('div', { class: 'trun__now' },
            h('strong', { class: 'trun__head' }, !cur ? 'Starting…'
              : cur.role === 'pair' ? `Best cores together: cores ${coreRanges(arr(cur.cores))}`
                : num(cur.core) == null ? `Core${arr(k.cores).length === 1 ? '' : 's'} ${coreRanges(k.cores)} together`
                  : `Core ${cur.core}${cur.role === 'control' ? ' under Prime95' : isShaper(k) ? `, ${SHAPER_STEPS[str(cur.role)]?.() ?? ''}` : ''}${steps.length > 1 ? `, ${at + 1} of ${steps.length}` : ''}`),
            h('span', { class: 'trun__left num', id: 'trun-left' })),
          h('div', { class: 'progress', id: 'trun-bar', role: 'progressbar', 'aria-label': 'This step', 'aria-valuemin': '0', 'aria-valuemax': '100' }, h('i', {})),
          h('p', { class: 'hint' }, what(k)))
        : h('div', { class: 'notice', 'data-tone': tone }, h('strong', { class: 'notice__head' }, head),
          h('p', { class: 'notice__text' }, (restoreOnly(k) ? [text] // its reason is the head, and the cores were not all set back
            : [typo(k.reason), text, ...(state === 'crashed' ? [crashMeans(k), 'The restart put every core back at its BIOS value.'] : [BACK])]).filter(Boolean).join(' '))),
      running ? '' : h('p', { class: 'hint' }, what(k)),
      // a run that passed everywhere needs one line; anything else shows every step
      state === 'passed' && steps.length > 1 && steps.every((s) => str(s.state) === 'passed')
        ? h('details', { class: 'tfold disc' }, h('summary', {}, `${k.preset ? 'Every step' : 'Every core'} (${steps.length})`), stepList(k, null)) : stepList(k, left),
      offsetsLine(k),
      running
        ? h('div', { class: 'trun__ctl' },
          h('p', { class: 'hint' }, 'The machine can crash during a test. It then restarts by itself and the crash is recorded here as the result.'),
          h('button', { type: 'button', class: 'btn', 'data-hold': '', disabled: !!gate || F.busy, onhold: stopCheck },
            h('span', { class: 'hold-fill' }), h('span', { class: 'btn__label' }, isRecheck(k) ? 'Hold to stop the recheck' : isShaper(k) ? 'Hold to stop the check' : 'Hold to stop the test')))
        : againControl(k));
  }
  if (running) tickRun(k);
}

/** "Run again" fills the form with a run of one's own; a recheck starts again on a hold, at the values it had. */
function againControl(k) {
  if (!isRecheck(k) && !isShaper(k)) return h('div', { class: 'actions' }, h('button', { type: 'button', class: 'btn btn--sm', onclick: () => again(k) }, 'Run again'));
  const gate = runGate();
  return h('div', { class: 'actions' },
    h('button', { type: 'button', class: 'btn btn--sm', 'data-hold': '', disabled: !!gate || F.busy, onhold: isShaper(k) ? startShaper : () => startRecheck(obj(k.co)) },
      h('span', { class: 'hold-fill' }), h('span', { class: 'btn__label' }, isShaper(k) ? 'Hold to check again' : 'Hold to recheck again')));
}

/** "Check Curve Shaper" (Settings, Diagnostics; "check again" here): the tuner's preset, watched on this screen. */
export async function startShaper() {
  if (F.busy || runGate()) return;
  F.busy = true;
  renderCheck();
  const r = await command('POST', '/api/curve-shaper/check', {}, 'The Curve Shaper check runs, about a minute. Its progress is on the Run a test screen.');
  F.busy = false;
  if (r?.ok) await loadChecks();
  renderCheck();
}

/** Once a second: the countdowns of the running step. */
function tickRun(k) {
  const left = timeLeft(k);
  const el = $('#trun-left');
  if (!el) return;
  setText(el, left ? `${leftWords(left)}${arr(k.steps).length > 1 || isRecheck(k) ? ` · ${left.upTo ? 'at most ' : ''}${dur(Math.ceil(left.all / 60) * 60)} in all` : ''}` : '');
  const bar = $('#trun-bar');
  if (left) {
    bar.firstElementChild.style.setProperty('--p', left.p.toFixed(4));
    setAttr(bar, 'aria-valuenow', Math.round(left.p * 100));
  }
  if (left) for (const s of $$('.tstep__left', $('#trun'))) setText(s, leftWords(left));
}

const BADGE = { passed: ['badge--accent', 'passed'], failed: ['badge--danger', 'failed'], crashed: ['badge--danger', 'crashed'], stopped: ['', 'stopped'],
  error: ['badge--warning', 'not finished'], running: ['badge--accent', 'running'] };

function renderHist() {
  const newest = num(topRun()?.id);
  const older = C.list.filter((k) => isObj(k) && num(k.id) !== newest);
  const key = JSON.stringify([older, C.err, C.loaded]);
  if (C.listKey === key) return;
  C.listKey = key;
  show($('#thist-box'), C.loaded || !!C.err);
  setText($('#thist-count'), older.length ? String(older.length) : '');
  $('#thist').replaceChildren(...(C.err ? [h('li', { class: 'empty' }, C.err)]
    : !older.length ? [h('li', { class: 'empty' }, newest != null ? 'No earlier runs on this machine.' : 'No test has run on this machine yet.')]
      : older.map((k) => {
        const state = str(k.state), [cls, word] = shaperHead(k)?.slice(2) ?? BADGE[state] ?? ['', state.replace(/_/g, ' ')];
        const bad = [...new Set(arr(k.steps).flatMap((s) => arr(obj(s).failed_cores)).map(num).filter((c) => c != null))];
        const who = state === 'error' && !shaperHead(k) ? untested(k) : '';
        return h('li', {}, h('details', { class: 'trow disc' },
          h('summary', {},
            h('span', { class: 'trow__text' }, h('span', { class: 'trow__title' }, runName(k)),
              h('span', { class: 'trow__sub' }, isRecheck(k) ? `${fmtDateTime(num(k.started_at))} · ${arr(k.cores).length} cores at their sheet values · ${planName(k.power_plan)}`
                : isShaper(k) ? `${fmtDateTime(num(k.started_at))} · core ${arr(k.cores)[0] ?? '?'} · three steps of ${runLength(k)}`
                  : `${fmtDateTime(num(k.started_at))} · ${arr(k.cores).length === 1 ? `core ${k.cores[0]}` : `${arr(k.cores).length} cores`} ${k.mode === 'together' ? 'together' : 'each alone'} · ${lengthWords(k)} · ${planName(k.power_plan)}`)),
            h('span', { class: `badge ${cls}` }, bad.length && (state === 'failed' || state === 'crashed') ? `${word}: ${coresWord(bad)}` : who ? `${word}: ${who}` : word)),
          h('div', { class: 'trow__body' },
            k.reason ? h('p', { class: 'trow__reason' }, typo(k.reason)) : '',
            stepList(k, null), offsetsLine(k), againControl(k))));
      })));
}

// ------------------------------------------------------------------ "Recheck these values" on the Results sheet

/** Starts the recheck at `co`, the values the sheet shows; the run is then watched on this screen. */
async function startRecheck(co) {
  if (F.busy || runGate()) return;
  F.busy = true;
  renderCheck();
  renderRecheck();
  const r = await command('POST', '/api/check', { preset: 'recheck', co, power_plan: 'high_performance' }, 'The recheck runs. Its progress is on the Run a test screen and on Status.');
  F.busy = false;
  if (r?.ok) {
    await loadChecks();
    location.hash = '#/results/test';
  }
  renderCheck();
  renderRecheck();
}

/**
 * The sheet's "Recheck these values" row. `ctx` (from the sheet, kept for re-renders): `show` on the current
 * session's final sheet, `co` the values it shows, by core. Its one line says what the recheck does and how
 * long it takes, from the minutes the tuner reports; until they are known it says it without them.
 */
export function renderRecheck(ctx) {
  if (ctx) C.recheckCtx = ctx;
  const c = C.recheckCtx, row = $('#recheck-row');
  show(row, !!c?.show);
  if (!c?.show) return;
  if (!C.loaded && !C.loading) { C.loading = true; loadChecks().finally(() => { C.loading = false; }); }
  const n = Object.keys(c.co).length, m = recheckMinutes();
  // round L: Prime95 AVX2 large until one full pass first, so the total is the most it can take
  const fullPass = m.fullPassCap != null;
  const total = m.alone != null && m.together != null ? (n * ((fullPass ? m.fullPassCap : 0) + m.alone) + (m.pair ?? 0) + m.together) * 60 : null;
  setText($('#recheck-desc'), `${fullPass ? `First Prime95 AVX2 large on each core alone at its sheet value until one full pass of its FFT sizes (at most ${m.fullPassCap} min each). Then ` : ''}zencurve’s own load on each core alone${fullPass ? '' : ' at its sheet value'}${m.alone ? `, ${m.alone} min each` : ''}; if no core fails, the two best-rated cores together${m.pair ? ` for ${m.pair} min` : ''} (where Windows puts light work first), then all cores together${m.together ? ` for ${m.together} min` : ''}; a core that fails zencurve’s load alone is tried with Prime95${m.control ? ` for ${m.control} min` : ''} at the same value instead. All under the High performance plan.${total ? ` ${fullPass ? 'At most about' : 'About'} ${dur(total)} for ${n} cores.` : ''}`);
  const gate = runGate() || (!n ? 'This sheet has no values to recheck.' : '');
  $('#recheck-start').disabled = !!gate || F.busy;
  setWhy($('#recheck-why'), gate);
  // the newest recheck's outcome, one line, with the way to it
  const last = C.list.find(isRecheck), box = $('#recheck-last');
  show(box, !!last);
  if (last) {
    const s = str(last.state), when = fmtDateTime(num(last.ended_at) ?? num(last.started_at));
    const who = s === 'error' ? untested(last) : '';
    const word = { running: 'running now', passed: 'passed', failed: 'failed', crashed: 'the machine crashed', stopped: 'stopped before the end, not a pass',
      error: who ? `not finished, ${who} could not be tested` : `not finished (${reasonHead(last) || 'no reason given'})` }[s] ?? s;
    const key = `${num(last.id)}|${s}|${when}|${who}`;
    if (box.dataset.key !== key) {
      box.dataset.key = key;
      box.replaceChildren(`Last recheck: ${word}${s === 'running' ? '' : `, ${when}`}. `, h('a', { href: '#/results/test' }, s === 'running' ? 'Watch it' : 'See every core'));
    }
  }
}

// ------------------------------------------------------------------ loading and the page

let loadSeq = 0;
async function loadChecks() {
  const seq = ++loadSeq;
  try {
    const d = await getJSON('/api/checks?limit=20');
    if (seq !== loadSeq) return;
    C.list = arr(obj(d).checks).filter(isObj);
    C.current = obj(obj(d).current);
    C.presets = obj(obj(d).presets);
    C.limits = obj(obj(d).limits);
    C.err = '';
  } catch (e) {
    if (seq !== loadSeq) return;
    C.err = `The earlier runs could not be loaded: ${e.message}`;
  }
  C.loaded = true;
  if (C.open) renderCheck();
  renderRecheck();
}

/** The route opened this screen; `core` when a core's detail sent the owner here. */
export async function openCheck(core) {
  C.open = true;
  C.wantCore = core;
  renderCheck();
  const jobs = [loadChecks()];
  if (!S.results && session()) jobs.push(getJSON('/api/results').then((r) => { C.sheet = r; }, () => {}));
  await Promise.all(jobs);
  if (C.open) renderCheck();
}
export function closeCheck() {
  C.open = false;
}

/** Every status: the run on this screen, and the history when a run started or ended. */
export function renderCheck() {
  renderRecheck(); // the sheet's row follows the tuner's state too
  const k = check();
  const key = `${num(k?.id)}:${str(k?.state)}`;
  if (C.key !== key) {
    const first = C.key === '';
    C.key = key;
    if (!first && (C.open || C.loaded)) loadChecks(); // the list and what the cores hold changed
  }
  if (!C.open) return;
  if (!F.ready || !F.touched || C.wantCore != null) initForm();
  if (k && str(k.state) !== 'running') store.set(SEEN_KEY, String(num(k.id) ?? '')); // its outcome is on screen now
  renderRun();
  renderForm();
  renderHist();
}

/** Once a second while the screen is open and a run is under way. */
export function tickCheck() {
  const k = runningCheck();
  if (C.open && k) tickRun(k);
}

// ------------------------------------------------------------------ for the Status screen

/** One line under the hero: which step of the run this test is, and how long the run still takes. */
export function checkLine() {
  const k = runningCheck();
  if (!k) return '';
  const steps = arr(k.steps).filter(isObj), at = steps.findIndex((s) => str(s.state) === 'running');
  const left = timeLeft(k);
  return [isRecheck(k) ? 'Your recheck' : isShaper(k) ? 'Curve Shaper check' : 'Your test', steps.length > 1 && at >= 0 ? `step ${at + 1} of ${steps.length}` : runName(k),
    left && steps.length > 1 ? `${left.upTo ? 'at most' : 'about'} ${dur(Math.ceil(left.all / 60) * 60)} left` : ''].filter(Boolean).join(' · ');
}

/** A run that ended while nobody looked at this screen says so on Status, once (a crash above all). */
export function checkNotice() {
  const k = check(), state = str(k?.state);
  if (!k || state === 'running' || state === 'stopped' || !Object.hasOwn(HEADS, state)) return null;
  const ended = num(k.ended_at);
  if (store.get(SEEN_KEY) === String(num(k.id) ?? '') || ended == null || Date.now() + S.skew - ended > RECENT_MS) return null;
  const [tone, head] = outcome(k), noun = isRecheck(k) ? 'recheck' : isShaper(k) ? 'Curve Shaper check' : 'test';
  return { tone, head: state === 'passed' && !isShaper(k) ? `Your ${noun} passed` : state === 'failed' ? head.replace(/^Failed/, `Your ${noun} failed`) : head,
    text: typo(k.reason) || `${runName(k)}, ${fmtDateTime(num(k.started_at))}.`, link: ['#/results/test', `Open the ${noun}`] };
}

export function initCheck() {
  $('#t-source').addEventListener('click', (e) => {
    const b = e.target.closest('[data-source]');
    if (!b || b.disabled) return;
    fill(b.dataset.source);
    F.touched = true;
    F.note = '';
    renderForm();
  });
  $('#t-all').addEventListener('click', () => { F.cores = new Set(allCores()); F.touched = true; F.note = ''; renderForm(); });
  $('#t-none').addEventListener('click', () => { F.cores = new Set(); F.touched = true; F.note = ''; renderForm(); });
  $('#t-test').addEventListener('change', (e) => {
    if (e.target.value) { F.test = e.target.value; F.custom = null; }
    renderForm();
  });
  $('#t-shape').addEventListener('click', (e) => {
    const b = e.target.closest('[data-shape]');
    if (b && !b.disabled) { F.shape = b.dataset.shape; renderForm(); }
  });
  $('#t-mode').addEventListener('click', (e) => {
    const b = e.target.closest('[data-mode]');
    if (b) { F.mode = b.dataset.mode; renderForm(); }
  });
  $('#t-keep').addEventListener('change', (e) => { F.keep = e.target.checked; renderForm(); });
  $('#t-plan').addEventListener('click', (e) => {
    const b = e.target.closest('[data-plan]');
    if (b) { F.plan = b.dataset.plan; F.touched = true; renderForm(); }
  });
  const minutes = (d) => {
    const i = MINUTES.indexOf(F.minutes);
    const at = i >= 0 ? i + d : MINUTES.findIndex((m) => m > F.minutes) - (d < 0 ? 1 : 0);
    F.minutes = MINUTES[Math.min(MINUTES.length - 1, Math.max(0, at))];
    renderForm();
  };
  $('#t-cover').addEventListener('click', (e) => {
    const b = e.target.closest('[data-cover]');
    if (b && !b.disabled) { F.cover = b.dataset.cover; F.touched = true; renderForm(); }
  });
  $('#t-torture').addEventListener('click', (e) => {
    const b = e.target.closest('[data-torture]');
    if (b) { F.torture = Number(b.dataset.torture); F.touched = true; renderForm(); }
  });
  $('#t-pin').addEventListener('change', (e) => { F.pinOn = e.target.checked; F.touched = true; renderForm(); });
  $('#t-pin-seen').addEventListener('change', (e) => {
    if (e.target.value) { F.pin = Number(e.target.value); F.touched = true; renderForm(); }
  });
  $('#t-pin-k').addEventListener('input', (e) => {
    const v = e.target.value.trim().replace(/k$/i, '');
    F.pin = /^\d{1,5}$/.test(v) ? Number(v) : sizeK(e.target.value.trim().toUpperCase());
    F.touched = true;
    renderForm();
  });
  $('#t-min-dec').addEventListener('click', () => minutes(-1));
  $('#t-min-inc').addEventListener('click', () => minutes(1));
  $('#t-start').addEventListener('hold', start);
  $('#recheck-start').addEventListener('hold', () => { if (C.recheckCtx?.show) startRecheck(C.recheckCtx.co); });
  $('#tform').addEventListener('submit', (e) => e.preventDefault());
}
