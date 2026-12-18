// The offset track and everything built from it: one lane per core (a dense grid of mini
// tracks for many cores) and the core detail with its offset history and core actions.
//
// A track runs from the core's baseline (left) to the session's max offset (right). The
// proven best is the fill, the offset under test is the marker that moves along it, and
// failures, crashes and thermal stops are ticks at the offsets where they happened.
import { $, h, isObj, obj, arr, num, str, clamp, setText, setAttr, setClass, show, flash, typo, fmtOff, fmtDur, fmtTime, coreRanges } from './util.js';
import {
  S, getJSON, command, daemonState, session, sessionStopped, sessionLive, coreRows, valuesFinal,
  trackEnd, generalGate, setWhy, contradicted, contradictionText,
} from './state.js';
import { coverageWords } from './check.js';

// A core's own state between tests. What a running test does is the tuner's sentence on
// the Status screen (`test.label`); nothing here rephrases it, so the two cannot disagree.
const PHASES = {
  not_started: 'not started', coarse_search: 'coarse search', fine_search: 'fine search', settled: 'settled',
  confirming: 'confirming', confirmed: 'confirmed', failed_confirm: 'failed confirm',
  backoff_preconfirm: 'backing off', backoff_confirming: 'backing off',
  hardening_t1: 'hardening', hardening_t2: 'hardening', hardened: 'hardened', excluded: 'excluded',
};
const desktop = matchMedia('(min-width: 1024px)');
export function phaseLabel(p) {
  const k = str(p);
  if (Object.hasOwn(PHASES, k)) return PHASES[k];
  return /^hardening_t\d+$/.test(k) ? 'hardening' : k ? k.replace(/_/g, ' ') : 'unknown';
}
const SEARCHING = /^(coarse_search|fine_search|settled|confirming|failed_confirm|backoff_\w+|hardening_t\d+)$/;
const TICK_VERDICTS = new Set(['fail', 'crash', 'thermal']);

// ------------------------------------------------------------------ track

function makeTrack(big) {
  const fill = h('div', { class: 'track__fill' }), mark = h('div', { class: 'track__mark' });
  const ticks = h('div', { class: 'track__ticks' });
  const el = h('div', { class: big ? 'track track--big' : 'track' },
    h('div', { class: 'track__rail' }), fill, h('div', { class: 'track__pulse' }), ticks, mark);
  return { el, fill, mark, ticks, tickKey: null, div: null, f: null, m: null };
}

/** Range of a track: baseline to max offset, widened by every offset that must be on it. */
function rangeOf(row, extra) {
  const base = num(row.baseline) ?? 0;
  let max = trackEnd();
  const dir = max < base ? -1 : 1;
  for (const v of [num(row.best), num(row.current), ...extra]) if (v != null && (v - max) * dir > 0) max = v;
  return { base, max };
}
const posOf = (range, off) => (off == null || range.max === range.base ? 0 : clamp((off - range.base) / (range.max - range.base), 0, 1));

function setTrack(t, range, { best, cur, mark, final, ticks }) {
  const f = posOf(range, best).toFixed(4);
  if (f !== t.f) { t.f = f; t.fill.style.transform = `scaleX(${f})`; }
  const m = (posOf(range, cur) * 100).toFixed(2);
  if (m !== t.m) { t.m = m; t.mark.style.transform = `translateX(${m}%)`; }
  t.el.classList.toggle('has-mark', !!mark);
  setAttr(t.el, 'data-final', final ? 'true' : 'false');
  const div = (Math.abs(range.max - range.base) / 10 || 1).toFixed(3);
  if (div !== t.div) { t.div = div; t.el.style.setProperty('--div', div); }
  const key = `${range.base}|${range.max}|${ticks.map((k) => `${k.off}${k.v[0]}`).join(',')}`;
  if (key !== t.tickKey) {
    t.tickKey = key;
    t.ticks.replaceChildren(...ticks.map((k) => {
      const el = h('i', { class: 'track__tick', 'data-v': k.v });
      el.style.left = `${(posOf(range, k.off) * 100).toFixed(2)}%`;
      return el;
    }));
  }
}

function uniqueTicks(list, withPass) {
  const seen = new Set(), out = [];
  for (const k of list) {
    if (k.off == null || (!withPass && !TICK_VERDICTS.has(k.v)) || (withPass && k.v !== 'pass' && !TICK_VERDICTS.has(k.v))) continue;
    const id = `${k.off}|${k.v}`;
    if (!seen.has(id)) { seen.add(id); out.push(k); }
  }
  return out;
}

// ------------------------------------------------------------------ lanes

const lanes = new Map();

function makeLane(core, index) {
  const t = makeTrack(false);
  const k = {
    t, id: h('span', { class: 'lane__id' }, String(core)), meta: h('span', { class: 'lane__meta' }),
    num: h('span', { class: 'lane__num' }), metaKey: null,
  };
  k.btn = h('a', { class: 'lane', href: `#/cores/${core}` }, k.id, h('span', { class: 'lane__mid' }, t.el, k.meta), k.num);
  k.btn.style.setProperty('--i', String(index));
  k.el = h('li', {}, k.btn);
  return k;
}

/** The core's CPPC rating and rank from /api/system (1 = best; both null when the tuner could not read them). */
function rankOf(core) {
  const all = arr(obj(obj(S.system).cpu).cores).filter(isObj);
  const c = all.find((x) => num(x.core) === core), rank = num(c?.rank);
  // equal ratings share a rank (dense: 196, 196, 191 -> 1, 1, 2): the cores this one shares it with. "Rank 2 of 8" only
  // reads right while no two cores share one: `of` is null otherwise.
  const ranks = all.map((x) => num(x.rank)).filter((r) => r != null);
  const tied = rank == null ? [] : all.filter((x) => num(x.rank) === rank && num(x.core) !== core).map((x) => num(x.core)).filter((x) => x != null);
  return { rating: num(c?.rating), rank, of: new Set(ranks).size === all.length ? all.length : null, tied };
}
/** "tied with core 1", "tied with cores 1, 4": where a rank is shared, said where there is room. */
const tiedWords = (tied) => (tied.length ? `tied with core${tied.length > 1 ? 's' : ''} ${coreRanges(tied)}` : '');

/** Every core of /api/system with its rating and rank, by core; empty when the tuner reads no rating at all. */
function systemRanks() {
  const cores = arr(obj(obj(S.system).cpu).cores).filter((c) => isObj(c) && num(c.core) != null);
  if (!cores.some((c) => num(c.rating) != null && num(c.rank) != null)) return [];
  return cores.map((c) => ({ core: num(c.core), rating: num(c.rating), rank: num(c.rating) == null ? null : num(c.rank) }))
    .sort((a, b) => a.core - b.core);
}

let ranksKey = null;
function renderRanks(list) {
  const el = $('#core-ranks');
  show(el, list.length > 0);
  const key = JSON.stringify(list);
  if (key === ranksKey) return;
  ranksKey = key;
  el.replaceChildren(...list.map(({ core, rating, rank }) => {
    const tie = rank == null ? '' : tiedWords(list.filter((x) => x.rank === rank && x.core !== core).map((x) => x.core));
    return h('li', {},
      h('a', { class: 'crank', href: `#/cores/${core}`, 'aria-label': `Core ${core}: ${rating == null ? 'no rating' : `rating ${rating}, rank ${rank}${tie ? `, ${tie}` : ''}`}. Open details` },
        h('span', { class: 'lane__id' }, String(core)),
        h('span', { class: 'crank__rating' }, rating == null ? 'no rating' : ['rating ', h('b', { class: 'num' }, String(rating)), tie ? ` · ${tie}` : '']),
        rank != null ? h('span', { class: `lane__rank num${rank === 1 ? ' is-top' : ''}` }, rank === 1 ? '★ #1' : `#${rank}`) : h('span')));
  }));
}

function plural(n, word) {
  return `${n} ${word}${n === 1 ? '' : word.endsWith('sh') ? 'es' : 's'}`;
}

export function renderLanes() {
  const list = $('#lanes');
  const seen = new Set();
  const rows = coreRows().sort((a, b) => a.core - b.core).filter((r) => !seen.has(r.core) && seen.add(r.core));
  const dense = rows.length > 32, compact = !dense && rows.length > 16;
  setClass(list, `lanes${dense ? ' lanes--dense' : compact ? ' lanes--compact' : ''}`);
  setAttr($('#axis'), 'data-dense', dense ? 'true' : null);
  show($('#lanes-legend'), rows.length > 0);

  const sess = session(), stopped = sessionStopped(), final = valuesFinal();
  const detected = arr(obj(obj(S.system).cpu).cores).length;
  // without lanes, the cores as /api/system knows them: their factory rating and rank, at any time
  const ranked = rows.length ? [] : systemRanks();
  renderRanks(ranked);
  setText($('#cores-count'), rows.length ? String(rows.length) : ranked.length ? String(ranked.length) : '');
  const empty = $('#cores-empty');
  show(empty, !rows.length);
  if (!rows.length) {
    setText(empty, !S.status ? 'Waiting for the tuner…'
      : sess ? `${stopped ? 'This session’s per-core state is not available here.' : 'No per-core data yet.'}${ranked.length ? ' Each core’s factory rating:' : ''}`
        : ranked.length ? 'No session yet: each core gets a lane here once one runs. Until then, the rating each core got at the factory. Windows and Linux give light work to the highest-rated cores first.'
          : `No session yet${detected ? `: ${detected} cores detected` : ''}. Each core gets a lane here once a session runs.`);
  }
  show($('#axis'), rows.length > 0 && !dense);
  const fin = $('#cores-final');
  // a value a later test failed is not final (round L): the header says which
  const contra = final ? contradicted() : new Map(), contraCores = [...contra.keys()].sort((a, b) => a - b);
  show(fin, rows.length > 0);
  setAttr(fin, 'data-tone', final && !contra.size ? 'ok' : stopped && !final ? null : 'warn');
  setText($('#cores-final-text'), contra.size ? `Not final: core${contraCores.length > 1 ? 's' : ''} ${coreRanges(contraCores)}`
    : final ? 'Final: validated' : stopped ? 'Stopped session' : 'Provisional');

  const running = daemonState() === 'running' && !S.stale;
  const mhz = obj(obj(S.status?.telemetry).core_mhz);
  // An all-core stage loads every lane: one indicator in the header instead of a pulse on each.
  const loaded = running ? rows.filter((r) => r.in_test === true).length : 0;
  const single = loaded === 1;
  const all = loaded > 4;
  setAttr(list, 'data-all', all ? 'true' : null);
  show($('#cores-load'), all);
  setText($('#cores-load-text'), `${loaded} under load`);
  let axisRange = null;
  rows.forEach((r, i) => {
    let k = lanes.get(r.core);
    if (!k) { k = makeLane(r.core, i); lanes.set(r.core, k); }
    if (list.children[i] !== k.el) list.insertBefore(k.el, list.children[i] ?? null);
    const phase = str(r.phase), excluded = phase === 'excluded', testing = r.in_test === true;
    const best = num(r.best), cur = num(r.current);
    const ticks = uniqueTicks(S.hist?.byCore.get(r.core) ?? [], false);
    const range = rangeOf(r, ticks.map((x) => x.off));
    if (!axisRange) axisRange = range;
    const probing = !excluded && !stopped && (testing || SEARCHING.test(phase)) && cur != null;
    setTrack(k.t, range, { best, cur, mark: probing, final: final && !contra.has(r.core), ticks });
    setClass(k.btn, `lane${testing && running ? ' is-load' : ''}${excluded ? ' is-excluded' : ''}${k.btn.classList.contains('glitch') ? ' glitch' : ''}`);
    setAttr(k.btn, 'aria-current', S.core === r.core ? 'true' : null);
    setText(k.num, excluded ? 'excluded' : fmtOff(best));
    k.num.classList.toggle('is-none', best == null && !excluded);

    const crashes = num(r.crash_count) || 0, thermal = num(r.thermal_aborts) || 0;
    const clock = testing ? num(mhz[String(r.core)]) : null;
    const alone = testing && single; // the one core of a single-core test: the Status screen says what the test is
    const trying = probing && cur !== best && cur !== range.base;
    const { rank, tied } = rankOf(r.core);
    const metaKey = [phase, alone, trying ? cur : '', crashes, thermal, clock == null ? '' : Math.round(clock / 10), rank, tied.join(',')].join('|');
    if (metaKey !== k.metaKey && !dense) {
      k.metaKey = metaKey;
      k.meta.replaceChildren(
        rank != null ? h('span', { class: `lane__rank num${rank === 1 ? ' is-top' : ''}`, title: `Rank ${rank} of the CPU’s cores${tied.length ? `, ${tiedWords(tied)}` : ''}` }, rank === 1 ? '★ #1' : `#${rank}`) : '',
        h('span', {}, alone ? 'in test' : phaseLabel(phase)),
        trying ? h('b', {}, `at ${fmtOff(cur)}`) : '',
        crashes ? h('span', { class: 'is-bad' }, plural(crashes, 'crash')) : '',
        thermal ? h('span', { class: 'is-warn' }, plural(thermal, 'thermal stop')) : '',
        clock != null ? h('span', { class: 'num lane__clock' }, `${Math.round(clock)} MHz`) : '');
    }
    setAttr(k.btn, 'aria-label', `Core ${r.core}${rank != null ? `, rank ${rank}${tied.length ? `, ${tiedWords(tied)}` : ''}` : ''}: ${alone ? 'in test' : phaseLabel(phase)}, proven best ${fmtOff(best)}${trying ? `, testing ${fmtOff(cur)}` : ''}`
      + `${crashes ? `, ${plural(crashes, 'crash')}` : ''}${thermal ? `, ${plural(thermal, 'thermal stop')}` : ''}${contra.has(r.core) ? ', not final: a later test failed it' : final ? ', final' : excluded ? '' : ', provisional'}. Open details`);
  });
  for (const [c, k] of lanes) if (!seen.has(c)) { k.el.remove(); lanes.delete(c); }
  if (axisRange) {
    setText($('#axis-a'), fmtOff(axisRange.base));
    setText($('#axis-b'), fmtOff(axisRange.max));
  }
  if (S.core != null) renderCore();
}

/**
 * One core's part in a test (docs/api.md, /api/sessions/{id}). `v`: how the core did, a
 * single-core test's verdict or, in a test of several cores, its own `per_core` entry.
 * `blamed`: the core the tuner charged with the result and backed off, which is not always
 * the core that failed (stage 4 charges the most aggressive core; a machine check naming a
 * core charges it even on a pass). `tick`: the verdict this core's lane marks at its offset
 * in the test, or '': the charged core's, else a single-core test's own (thermal stops, and
 * crashes recorded before `blamed` existed).
 */
export function corePart(t, core) {
  const verdict = str(t.verdict), cores = arr(t.cores).map(num).filter((c) => c != null), blamed = num(t.blamed);
  const pc = isObj(t.per_core) ? t.per_core : null;
  // '' = not judged: when one core fails, the tool stops the others' loads at once and they are
  // absent from `per_core`; without a per-core report, a result charged to one core is not the others'
  const v = cores.length <= 1 ? verdict
    : pc ? str(pc[String(core)]) || (verdict === 'pass' ? 'pass' : '')
      : blamed == null || verdict === 'pass' ? verdict : '';
  // the core a failure of several cores is put on in words: the one the report names, else the one charged
  const failed = Object.keys(obj(pc)).find((c) => /^\d{1,4}$/.test(c) && (pc[c] === 'fail' || pc[c] === 'crash'));
  const named = failed != null ? Number(failed) : blamed;
  const tick = blamed === core ? (TICK_VERDICTS.has(verdict) ? verdict : 'fail')
    : blamed == null && cores.length === 1 && cores[0] === core && TICK_VERDICTS.has(verdict) ? verdict : '';
  return { v, blamed, named, tick, report: pc != null };
}

/** A finished test plays on its lanes: a sweep of the accent for a pass, a glitch for a failure, each core by its own verdict. */
function animateTest(t) {
  arr(t.cores).map(num).filter((c) => c != null).slice(0, 128).forEach((c, i) => {
    const { v } = corePart(t, c);
    if (v !== 'pass' && v !== 'fail' && v !== 'crash') return;
    const k = lanes.get(c);
    if (!k) return;
    setTimeout(() => (v === 'pass' ? flash(k.t.el, 'sweep') : flash(k.btn, 'glitch')), Math.min(i, 24) * 14);
    if (c === S.core && detail) flash(v === 'pass' ? detail.t.el : $('#cs-track'), v === 'pass' ? 'sweep' : 'glitch');
  });
}

// ------------------------------------------------------------------ session test history (ticks)

let histTimer = 0, histKey = null, histSeq = 0, seenTests = null, seenSid = null;

/** Called on every status: refetches the session's tests when a test started or ended. */
export function watchHistory() {
  const sess = session();
  const key = sess ? `${str(sess.id)}|${str(obj(S.status?.test).id)}|${daemonState()}` : '';
  if (key === histKey) return;
  histKey = key;
  clearTimeout(histTimer);
  histTimer = setTimeout(loadHistory, 250);
}

/** A test's marks on the lanes: an offset pinned on the core the tuner charged (it may not have been under load), else a single-core test on its core. */
function addMarks(byCore, t) {
  for (const core of new Set([...arr(t.cores).map(num), num(t.blamed)])) {
    if (core == null) continue;
    const { tick } = corePart(t, core), off = num(obj(t.co)[String(core)]);
    if (!tick || off == null) continue;
    if (!byCore.has(core)) byCore.set(core, []);
    byCore.get(core).push({ off, v: tick });
  }
}

// A session made by "Validate again" carries its values and crash counts over from the session named by
// `validated_from` (which may be one too): that session's tests hold the failures and crashes behind them. A finished
// session no longer changes, so its tests are fetched once per core filter.
const pastSessions = new Map(); // `<sid>|<core or ''>` -> Promise<{ tests, from }>
function pastSession(sid, core) {
  const key = `${sid}|${core ?? ''}`;
  if (!pastSessions.has(key)) {
    const p = getJSON(`/api/sessions/${sid}?${core == null ? 'limit=0' : `core=${core}`}`)
      .then((d) => ({ tests: arr(obj(d).tests).filter(isObj), from: num(obj(d).validated_from) }));
    p.catch(() => pastSessions.delete(key)); // a failed load is tried again next time
    pastSessions.set(key, p);
  }
  return pastSessions.get(key);
}
/** The sessions a validate-again session came from, newest first: [{ sid, tests }]; `core` limits their tests to that core's. */
async function pastChain(from, core) {
  const out = [], seen = new Set();
  while (from != null && !seen.has(from)) {
    seen.add(from);
    const p = await pastSession(from, core);
    out.push({ sid: from, tests: p.tests });
    from = p.from;
  }
  return out;
}

async function loadHistory() {
  const seq = ++histSeq;
  const sess = session(), sid = num(sess?.id);
  if (sid == null) { S.hist = null; seenTests = null; seenSid = null; return renderLanes(); }
  let d, past = [];
  try {
    // every test of the session: the marks of a long session's early crashes and failures must not fall off a newest-200 list
    [d, past] = await Promise.all([getJSON(`/api/sessions/${sid}?limit=0`).then(obj), pastChain(num(sess.validated_from), null)]);
  } catch { return; } // the next test change retries
  if (seq !== histSeq) return;
  const byCore = new Map(), fresh = [];
  const first = seenSid !== sid;
  if (first) { seenTests = new Set(); seenSid = sid; }
  for (const t of arr(d.tests).filter(isObj)) {
    const id = num(t.id);
    if (id != null && !seenTests.has(id)) { seenTests.add(id); if (!first) fresh.push(t); }
    addMarks(byCore, t);
  }
  for (const p of past) for (const t of p.tests) addMarks(byCore, t);
  S.hist = { sid, byCore };
  renderLanes();
  for (const t of fresh.slice(0, 4)) animateTest(t);
  if (S.core != null) loadCoreHistory();
}

// ------------------------------------------------------------------ core detail

let detail = null; // { t, tests, pick, pickEl, seq }

function ensureDetail() {
  if (detail) return detail;
  const t = makeTrack(true);
  const pickEl = h('div', { class: 'track__pick' });
  t.el.append(pickEl);
  $('#cs-track-inner').replaceWith(t.el);
  t.el.id = 'cs-track-inner';
  detail = { t, pickEl, tests: null, past: [], pick: null, seq: 0, range: { base: 0, max: -50 }, histKey: null, scaleKey: null };
  return detail;
}

const rowOf = (core) => coreRows().find((r) => r.core === core) ?? null;

/** On a phone the sheet is modal: the page behind it is inert. On desktop it is a panel beside the page. */
function setModal(open) {
  const modal = open && !desktop.matches;
  setAttr($('#core-sheet'), 'aria-modal', modal ? 'true' : null);
  $('.shell').inert = modal;
}

let opener = null;
export function openCore(core) {
  const d = ensureDetail();
  const fresh = S.core == null, other = S.core !== core;
  if (other) { d.tests = null; d.past = []; d.pick = null; d.histKey = null; }
  S.core = core;
  const sheet = $('#core-sheet');
  if (fresh) opener = document.activeElement instanceof HTMLElement && document.activeElement !== document.body ? document.activeElement : null;
  show(sheet, true);
  show($('#scrim'), true);
  document.body.dataset.sheet = 'open';
  setModal(true);
  renderLanes();
  // a core opens at its top: its numbers and controls, never the middle of the last core's history
  if (other) $('.sheet__body', sheet).scrollTop = 0;
  loadCoreHistory();
  if (fresh || !sheet.contains(document.activeElement)) $('#cs-title').focus({ preventScroll: true }); // keyboard and screen reader land in the sheet
}

export function closeCore() {
  if (S.core == null) return;
  const core = S.core;
  S.core = null;
  const sheet = $('#core-sheet');
  const hadFocus = sheet.contains(document.activeElement) || document.activeElement === document.body;
  show(sheet, false);
  show($('#scrim'), false);
  sheet.classList.remove('is-open', 'is-back');
  sheet.style.transform = '';
  delete document.body.dataset.sheet;
  setModal(false);
  renderLanes();
  // focus goes back to where the sheet was opened from: that core's lane
  if (hadFocus) (opener?.isConnected ? opener : lanes.get(core)?.btn)?.focus({ preventScroll: true });
  opener = null;
}

async function loadCoreHistory() {
  const d = ensureDetail(), sess = session(), core = S.core, sid = num(sess?.id);
  if (core == null || sid == null) return;
  const seq = ++d.seq;
  try {
    const [data, past] = await Promise.all([getJSON(`/api/sessions/${sid}?core=${core}`), pastChain(num(sess.validated_from), core)]);
    if (seq !== d.seq || S.core !== core) return;
    d.tests = arr(obj(data).tests).filter(isObj);
    d.past = past; // the sessions this one validated again: their tests come after its own
    d.error = '';
  } catch (e) {
    if (seq !== d.seq) return;
    d.error = `Could not load the history: ${e.message}`;
  }
  renderCore();
}

function testsOffsets(d, core) {
  const at = (t) => ({ off: num(obj(t.co)[String(core)]), v: str(t.verdict), single: arr(t.cores).length === 1 });
  return [...arr(d.tests).map(at), ...arr(d.past).flatMap((p) => p.tests.map(at))];
}

function setPick(off) {
  const d = ensureDetail();
  const lo = Math.min(d.range.base, d.range.max), hi = Math.max(d.range.base, d.range.max);
  d.pick = clamp(Math.round(off), lo, hi);
  renderCore();
}

export function renderCore() {
  const core = S.core;
  if (core == null) return;
  const d = ensureDetail(), r = rowOf(core);
  setText($('#cs-title'), `Core ${core}`);
  setAttr($('#cs-test'), 'href', `#/results/test/${core}`); // "Run a test" opens with this core chosen
  const phase = str(r?.phase), excluded = phase === 'excluded', testing = r?.in_test === true;
  const final = valuesFinal(), stopped = sessionStopped();
  setText($('#cs-phase-text'), !r ? 'not part of the current session' : `${phaseLabel(phase)}${testing ? ' · in test now' : ''}`);
  setAttr($('#cs-phase'), 'data-tone', testing ? 'ok' : null);
  setAttr($('#cs-phase'), 'data-live', testing && !S.stale ? 'true' : null);
  const best = num(r?.best), cur = num(r?.current), base = num(r?.baseline);
  // a later test failed this core's value on the sheet: not final, and the sheet says why (round L)
  const ct = final ? contradicted().get(core) : null;
  setText($('#cs-best'), fmtOff(best));
  setText($('#cs-best-sub'), !r || excluded ? '' : best == null ? 'none yet' : ct ? 'not final' : final ? 'final' : 'provisional');
  show($('#cs-contra'), !!ct);
  if (ct) {
    setText($('#cs-contra-text'), contradictionText(core, ct).replace(/^Not final: a/, 'A'));
    setText($('#cs-contra-tool'), typo(str(ct.message)));
  }
  setText($('#cs-cur-label'), testing ? 'Under test' : 'Applied now');
  setText($('#cs-cur'), fmtOff(stopped ? base : cur));
  setText($('#cs-cur-sub'), testing ? 'this test' : stopped ? 'session stopped' : '');
  setText($('#cs-base'), fmtOff(base));
  // a core unstable at 0 has its floor raised into positive offsets: more voltage than stock
  setText($('#cs-base-sub'), base == null || base === 0 ? 'stock' : base > 0 ? 'above stock' : 'from the BIOS');
  const note = typo(str(r?.note));
  show($('#cs-note'), !!note);
  setText($('#cs-note'), note);
  const rk = rankOf(core);
  show($('#cs-rank'), rk.rating != null && rk.rank != null);
  setText($('#cs-rank-num'), `Rating ${rk.rating} · rank ${rk.rank}${rk.of ? ` of ${rk.of}` : ''}${rk.tied.length ? `, ${tiedWords(rk.tied)}` : ''}`);
  $('#cs-rank').classList.toggle('is-top', rk.rank === 1);

  const hist = testsOffsets(d, core);
  const ticks = uniqueTicks(hist.filter((x) => x.single), true);
  d.range = rangeOf(r ?? {}, ticks.map((x) => x.off));
  if (d.pick == null) d.pick = clamp(best ?? cur ?? d.range.base, Math.min(d.range.base, d.range.max), Math.max(d.range.base, d.range.max));
  const probing = !!r && !excluded && !stopped && (testing || SEARCHING.test(phase)) && cur != null;
  setTrack(d.t, d.range, { best, cur, mark: probing, final: final && !ct, ticks });
  d.pickEl.style.transform = `translateX(${(posOf(d.range, d.pick) * 100).toFixed(2)}%)`;
  setText($('#cs-from'), fmtOff(d.pick));
  const slider = $('#cs-track');
  setAttr(slider, 'aria-valuemin', Math.min(d.range.base, d.range.max));
  setAttr(slider, 'aria-valuemax', Math.max(d.range.base, d.range.max));
  setAttr(slider, 'aria-valuenow', d.pick);
  setAttr(slider, 'aria-valuetext', `retest from ${fmtOff(d.pick)}`);

  const scaleKey = `${d.range.base}|${d.range.max}`;
  if (scaleKey !== d.scaleKey) {
    d.scaleKey = scaleKey;
    // both ends, and the round tens between them that keep clear of the ends (a +4 floor: +4, −10 … −40, −50)
    const { base: a, max: b } = d.range, marks = [a];
    for (let v = Math.ceil(Math.min(a, b) / 10) * 10; v <= Math.max(a, b); v += 10) if (Math.abs(v - a) >= 5 && Math.abs(v - b) >= 5) marks.push(v);
    if (b !== a) marks.push(b);
    $('#cs-scale').replaceChildren(...marks.map((v) => {
      const el = h('span', {}, fmtOff(v));
      el.style.left = `${(posOf(d.range, v) * 100).toFixed(2)}%`;
      return el;
    }));
  }

  // Controls: disabled with the reason, never hidden.
  const gate = generalGate();
  const live = sessionLive();
  const st = daemonState();
  const sessWhy = live ? '' : !session() || stopped ? 'Core actions need a running session: there is none.'
    : `Core actions need a running, waiting or paused session; this one is ${st === 'complete' ? 'complete' : st || 'not active'}.`;
  const others = coreRows().filter((x) => str(x.phase) !== 'excluded').length;
  const why = [];
  const base0 = gate || sessWhy || (!r ? 'This core is not part of the session.' : '');
  if (base0) why.push(base0);
  const retestOff = base0 || (excluded ? 'An excluded core cannot be retested: include it first.' : '');
  const excludeOff = base0 || (!excluded && others <= 1 ? 'The last core that is not excluded cannot be excluded.' : '');
  if (!base0 && retestOff) why.push(retestOff);
  if (!base0 && excludeOff) why.push(excludeOff);
  $('#cs-retest').disabled = !!retestOff || busy;
  $('#cs-from-dec').disabled = $('#cs-from-inc').disabled = !!retestOff;
  $('#cs-exclude').disabled = !!excludeOff || busy;
  $('#cs-include').disabled = !!base0 || busy;
  show($('#cs-exclude'), !excluded);
  show($('#cs-include'), excluded);
  setText($('#cs-excl-label'), excluded ? 'This core is excluded' : 'Exclude this core');
  setText($('#cs-excl-desc'), excluded
    ? 'It stays at its baseline and is never the core under test. Including it starts its search from scratch.'
    : 'It goes back to its baseline and leaves the session. All-core stages still stress it, at the baseline.');
  setWhy($('#cs-why'), why[0] === 'unpaired' ? 'unpaired' : why.join(' '));

  const clock = num(obj(obj(S.status?.telemetry).core_mhz)[String(core)]);
  const meta = [
    ['Clock now', clock == null ? '—' : `${Math.round(clock)} MHz`],
    ['Tested', fmtDur(r?.tested_s)],
    ['Crashes', String(num(r?.crash_count) ?? '—')],
    ['Thermal stops', String(num(r?.thermal_aborts) ?? '—')],
  ];
  const metaBox = $('#cs-meta');
  if (metaBox.childElementCount !== meta.length) metaBox.replaceChildren(...meta.map(([k]) => h('div', {}, h('dt', {}, k), h('dd', {}))));
  meta.forEach(([, v], i) => setText(metaBox.children[i].lastElementChild, v));

  const past = arr(d.past), total = (d.tests?.length ?? 0) + past.reduce((n, p) => n + p.tests.length, 0);
  const hk = d.error || (d.tests ? `${total}|${str(d.tests[0]?.id)}|${str(d.tests[0]?.verdict)}` : 'loading');
  if (hk !== d.histKey) {
    d.histKey = hk;
    setText($('#cs-hist-count'), total ? String(total) : '');
    $('#cs-hist').replaceChildren(...(d.error ? [h('li', { class: 'empty' }, d.error)]
      : !d.tests ? [h('li', { class: 'empty' }, session() ? 'Loading…' : 'No session.')]
        : !total ? [h('li', { class: 'empty' }, 'No test has stressed this core yet.')]
          // a validate-again session's own tests, then those of the session(s) it took the values from
          : [...d.tests.map((t) => histRow(t, core)), ...past.flatMap((p) => p.tests.length
            ? [h('li', { class: 'hist__from' }, `Session ${p.sid}, whose values were validated again`), ...p.tests.map((t) => histRow(t, core))] : [])]));
  }
}

/** One test in a core's history: this core's own verdict, its offset, the tuner's words. */
function histRow(t, core) {
  // This core's own verdict. A result the tuner charged to another core is said quietly here;
  // a core charged although its own load passed says it was backed off.
  const { v: own, blamed, named, tick, report } = corePart(t, core);
  const verdict = str(t.verdict);
  const [v, word] = blamed === core && !own && verdict === 'crash' ? ['crash', 'crash']
    : blamed === core && (own === 'pass' || !own) ? [tick, 'backed off']
      : !own && named != null && named !== core ? ['other', `core ${named} ${verdict === 'crash' ? 'crashed' : 'failed'}`]
        : [own || verdict || 'unknown', own || verdict || 'unknown'];
  // why: who failed, and who paid for it when those differ
  const note = blamed === core ? (named != null && named !== core ? `Core ${named} failed; this core was backed off for it.` : '')
    : report && !own && named != null && named !== core && verdict !== 'crash' ? `Its load was stopped when core ${named} failed.${blamed != null && blamed !== named ? ` Core ${blamed} was backed off for it.` : ''}`
      : blamed == null || (v === 'other' && named === blamed) ? ''
        : verdict === 'pass' ? `Core ${blamed} was backed off: the hardware reported an error on it.` : `Core ${blamed} was backed off for it.`;
  // how far its load got through its sizes (round L `coverage`): one full pass, or where it failed
  const st = { pass: 'passed', fail: 'failed', crash: 'crashed' }[v] ?? '';
  // a timed test covers part of the set by design: only a full pass's goal is said
  const cov = st ? coverageWords(t.coverage, st, t.coverage_goal === 'full_pass' ? 'full_pass' : null) : null;
  const covText = cov ? [cov.at, cov.words].filter(Boolean).join(', ') : '';
  return h('li', {},
    h('time', {}, fmtTime(t.started_at)),
    h('span', { class: 'off' }, fmtOff(obj(t.co)[String(core)])),
    h('span', { class: 'v', 'data-v': v }, word),
    h('span', { class: 'what' }, typo(t.label) || `Test ${str(t.id)}`,
      covText ? h('small', { class: 'cov', 'data-tone': cov.tone }, covText.charAt(0).toUpperCase() + covText.slice(1)) : '',
      t.message ? h('small', {}, typo(t.message)) : '', note ? h('small', {}, note) : ''));
}

let busy = false;
async function coreAction(body, okText) {
  const core = S.core;
  if (core == null || busy) return;
  busy = true;
  renderCore();
  await command('POST', `/api/session/cores/${core}`, body, okText);
  busy = false;
  renderCore();
  // the held button may be gone or disabled now: focus must not fall out of the sheet
  const a = document.activeElement;
  if (S.core != null && (!a || a === document.body || a.disabled || a.hidden)) {
    const next = body.action === 'exclude' && !$('#cs-include').hidden ? $('#cs-include') : body.action === 'include' && !$('#cs-exclude').hidden ? $('#cs-exclude') : $('#cs-title');
    next.focus({ preventScroll: true });
  }
}

/** The sheet's head is its handle on a phone: dragged down far enough, the sheet closes. */
function initSheetDrag() {
  const sheet = $('#core-sheet'), head = $('#cs-head');
  let drag = null;
  head.addEventListener('pointerdown', (e) => {
    if (desktop.matches || e.button !== 0 || e.target.closest('a, button')) return;
    drag = { id: e.pointerId, y: e.clientY, dy: 0 };
    head.setPointerCapture(e.pointerId);
    sheet.classList.remove('is-back');
    sheet.classList.add('is-open');
  });
  head.addEventListener('pointermove', (e) => {
    if (!drag || e.pointerId !== drag.id) return;
    drag.dy = Math.max(0, e.clientY - drag.y);
    sheet.style.transform = `translateY(${drag.dy}px)`;
  });
  const end = (e) => {
    if (!drag || e.pointerId !== drag.id) return;
    const far = drag.dy > 90;
    drag = null;
    if (far) { location.hash = '#/cores'; return; }
    sheet.classList.add('is-back');
    sheet.style.transform = '';
    setTimeout(() => sheet.classList.remove('is-back'), 220);
  };
  head.addEventListener('pointerup', end);
  head.addEventListener('pointercancel', end);
}

export function initLanes() {
  initSheetDrag();
  $('#core-sheet').addEventListener('animationend', (e) => { if (e.target === e.currentTarget) e.currentTarget.classList.add('is-open'); });
  desktop.addEventListener('change', () => setModal(S.core != null));
  const slider = $('#cs-track');
  const fromPointer = (e) => {
    const d = ensureDetail();
    const box = d.t.el.getBoundingClientRect();
    setPick(d.range.base + clamp((e.clientX - box.left) / box.width, 0, 1) * (d.range.max - d.range.base));
  };
  slider.addEventListener('pointerdown', (e) => {
    if (e.button !== 0) return;
    slider.setPointerCapture(e.pointerId);
    fromPointer(e);
  });
  slider.addEventListener('pointermove', (e) => { if (slider.hasPointerCapture(e.pointerId)) fromPointer(e); });
  const step = (away) => {
    const d = ensureDetail();
    const dir = d.range.max < d.range.base ? -1 : 1;
    setPick((d.pick ?? d.range.base) + (away ? dir : -dir));
  };
  slider.addEventListener('keydown', (e) => {
    const d = ensureDetail();
    if (e.key === 'ArrowRight' || e.key === 'ArrowUp') step(true);
    else if (e.key === 'ArrowLeft' || e.key === 'ArrowDown') step(false);
    else if (e.key === 'Home') setPick(d.range.base);
    else if (e.key === 'End') setPick(d.range.max);
    else return;
    e.preventDefault();
  });
  $('#cs-from-dec').addEventListener('click', () => step(false));
  $('#cs-from-inc').addEventListener('click', () => step(true));
  $('#cs-retest').addEventListener('hold', () => {
    const from = ensureDetail().pick;
    coreAction({ action: 'retest', from }, `Core ${S.core}: search restarts at ${fmtOff(from)}. Results are provisional until a clean validation pass.`);
  });
  $('#cs-exclude').addEventListener('hold', () => coreAction({ action: 'exclude' }, `Core ${S.core} excluded: back at its baseline.`));
  $('#cs-include').addEventListener('click', () => coreAction({ action: 'include' }, `Core ${S.core} included again.`));
  $('#scrim').addEventListener('click', () => { location.hash = '#/cores'; });
  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape' && S.core != null) location.hash = '#/cores';
  });
}
