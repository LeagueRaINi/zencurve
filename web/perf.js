// The Performance section of the BIOS entry sheet: the tuner's own benchmark at stock and
// at the tuned values (docs/api.md, `session.bench`). Stock alone while the session runs,
// nothing when a session has no benchmark. Scores are throughput on this machine and mean
// nothing on another one, so only their change is put forward.
// Round G: the tuner also compares what each core gained alone with what the others gained
// per count (`perf` per core in /api/results). A core far below that is checked again at
// shallower offsets ("clock check"), and if it is faster there, that offset is its value.
import { h, isObj, obj, arr, num, fmtOff } from './util.js';
import { setWhy } from './state.js';

const THIN = '\u202f'; // between a number and its suffix, never a break
const UNITS = [['', 1], ['k', 1e3], ['M', 1e6], ['G', 1e9]];

/**
 * 3.35 M, 441 k, 35.3 k, 512, 12.8, 0.482: three significant digits and a suffix, never a group
 * separator (a space or a comma in a long number reads as a decimal point to many owners).
 */
export function fmtScore(v) {
  const n = num(v);
  if (n == null) return '—';
  const a = Math.abs(n);
  let i = UNITS.length - 1;
  while (i > 0 && a < UNITS[i][1]) i--;
  // 999 600 is 1.00 M, not 1000 k
  if (i < UNITS.length - 1 && Number((a / UNITS[i][1]).toPrecision(3)) >= 1000) i++;
  const text = Number((a / UNITS[i][1]).toPrecision(3)).toPrecision(3);
  return `${n < 0 ? '−' : ''}${text}${UNITS[i][0] ? `${THIN}${UNITS[i][0]}` : ''}`;
}
/** The score as measured, for a tooltip: every digit, no separator. */
const exactNum = (n) => (Math.abs(n) >= 1000 ? Math.round(n) : n).toString().replace('-', '−');
const exactScore = (v) => (num(v) == null ? null : `Score ${exactNum(num(v))}`);

const signedText = (text, n) => (/[1-9]/.test(text) ? `${n > 0 ? '+' : '−'}${text}` : text);
/** +5.2 %, −0.8 %, 0.0 %; null when either side is missing. */
function pctText(from, to) {
  if (from == null || to == null || !(from > 0)) return null;
  const p = (to / from - 1) * 100;
  return `${signedText(Math.abs(p).toFixed(Math.abs(p) < 10 ? 1 : 0), p)} %`;
}
function diffText(from, to, digits) {
  if (from == null || to == null) return '';
  return signedText(Math.abs(to - from).toFixed(digits), to - from);
}
const tone = (from, to) => (from == null || to == null || to === from ? null : to > from ? 'up' : 'down');

/** One BenchSummary, read defensively: { all, single: Map<core, result>, best: [core, result] } or null. */
function summary(s) {
  if (!isObj(s)) return null;
  const ok = (r) => isObj(r) && num(r.score) != null;
  const all = ok(s.all_core) ? s.all_core : null;
  const single = new Map(Object.entries(obj(s.single_core)).map(([k, v]) => [Number(k), v])
    .filter(([k, v]) => Number.isInteger(k) && ok(v)).sort((a, b) => a[0] - b[0]));
  if (!all && !single.size) return null;
  const best = [...single].reduce((top, e) => (!top || e[1].score > top[1].score ? e : top), null);
  return { all, single, best };
}

/**
 * `{ stock, tuned, margin }` of a session's `bench`, or null when there is nothing to show.
 * `margin` is in counts, the unit of the sheet's margin (`bench.margin`); `margin_steps`
 * is in fine steps and is not comparable with it.
 */
export function benchModel(bench) {
  if (!isObj(bench)) return null;
  const stock = summary(bench.stock), tuned = summary(bench.tuned);
  return stock || tuned ? { stock, tuned, margin: num(bench.margin) } : null;
}

/** The lines for the copied text: the benchmark when both runs exist, and every value the clock check changed. */
export function benchLine(bench, cores) {
  const b = benchModel(bench);
  if (!b?.stock || !b.tuned) return '';
  const part = (name, from, to) => (from && to ? `${name} ${fmtScore(from.score)} → ${fmtScore(to.score)} (${pctText(from.score, to.score)})` : '');
  const parts = [part('all cores', b.stock.all, b.tuned.all), part('best single core', b.stock.best?.[1], b.tuned.best?.[1])].filter(Boolean);
  const lines = parts.length ? [`Benchmark, stock → tuned${b.margin != null ? ` at margin ${b.margin}` : ''}: ${parts.join('; ')}.`] : [];
  for (const p of perfRows(cores)) {
    if (p.recommended != null) lines.push(`Core ${p.core}: ${fmtOff(p.recommended)} instead of ${fmtOff(p.offset)}, because the benchmark measured it faster there.`);
  }
  return lines.join('\n');
}

/** The `perf` objects of a sheet's rows, read defensively: [{ core, offset, gain, expected, suspect, checked, recommended, checks }]. */
export function perfRows(cores) {
  return arr(cores).filter((c) => isObj(c) && isObj(c.perf) && num(c.core) != null).map((c) => ({
    core: num(c.core), offset: num(c.perf.offset), gain: num(c.perf.gain_mhz), expected: num(c.perf.expected_mhz),
    suspect: c.perf.suspect === true, checked: c.perf.checked === true, recommended: num(c.perf.recommended),
    checks: arr(c.perf.clock_check).filter((m) => isObj(m) && num(m.offset) != null && num(m.score) != null),
  }));
}

const mhzGain = (v) => (v == null ? '—' : signedText(Math.abs(v).toFixed(0), v));
/** A table cell with a score, compact, the exact value in its tooltip. */
const scoreTd = (v, attrs) => h('td', { ...attrs, title: exactScore(v) }, fmtScore(v));
const WHAT_IT_MEANS = 'Slowing its own clock: with too little voltage a core keeps itself stable by running slower, so a deeper offset makes it slower instead of faster.';

/** The clock check of one suspect core: what was found in plain words, and the measurements. */
function clockCheck(p, stock, tuned, running) {
  const at = fmtOff(p.offset), stockMhz = num(stock?.effective_mhz);
  const found = `At ${at} it gained ${mhzGain(p.gain).replace('+', '')} MHz over stock where about ${p.expected?.toFixed(0) ?? '?'} MHz was expected from the other cores.`;
  // every measurement: the tuned benchmark's own run first, then the clock check's
  const runs = [...(num(tuned?.score) != null ? [{ offset: p.offset, score: tuned.score, effective_mhz: tuned.effective_mhz, first: true }] : []), ...p.checks];
  const best = runs.reduce((top, m) => (num(m.score) > (num(top?.score) ?? -Infinity) ? m : top), null);
  let head, text, quiet = false;
  if (p.recommended != null) {
    head = `Core ${p.core} is faster at ${fmtOff(p.recommended)} than at ${at}`;
    text = `${found} Measured again at shallower offsets, it was fastest at ${fmtOff(p.recommended)}: it had been slowing its own clock. The sheet gives ${fmtOff(p.recommended)} for this core.`;
  } else if (p.checked) {
    const again = num(p.checks[0]?.effective_mhz), gainAgain = again != null && stockMhz != null ? again - stockMhz : null;
    const normal = gainAgain != null && p.expected != null && gainAgain >= 0.4 * p.expected;
    quiet = true;
    head = normal ? `Core ${p.core} was measured again: normal` : `Core ${p.core} gains less than the other cores`;
    text = normal
      ? `${found} Measured again it gained ${mhzGain(gainAgain).replace('+', '')} MHz, so the first run was a one-off. Its value stays.`
      : `${found} No shallower offset was more than 1 % faster, so it is not slowing its own clock and its value stays.`;
  } else {
    head = `Core ${p.core} gained less than expected`;
    text = running ? `${found} The tuner now measures it at shallower offsets, to see whether it is slowing its own clock.`
      : `${found} The check at shallower offsets did not finish, so its value is unchanged. “Check performance again” runs it.`;
  }
  const table = runs.length > 1 ? h('table', { class: 'perf__table perf__table--check' },
    h('thead', {}, h('tr', {}, th('Offset'), th('MHz'), th('Gain'), th('Score'))),
    h('tbody', {}, runs.map((m) => {
      const mhz = num(m.effective_mhz), on = p.recommended != null && m.offset === p.recommended;
      return h('tr', { 'data-on': on ? 'true' : null },
        h('th', { scope: 'row' }, fmtOff(m.offset), m.first ? h('small', {}, 'first run') : on ? h('small', {}, 'on the sheet') : ''),
        td(mhz == null ? '—' : mhz.toFixed(0)), td(mhz == null || stockMhz == null ? '—' : mhzGain(mhz - stockMhz)),
        scoreTd(m.score, { class: 'perf__delta', 'data-tone': m === best ? 'up' : null }));
    }))) : '';
  return h('div', { class: 'perf__check', 'data-quiet': quiet ? 'true' : null },
    h('strong', { class: 'perf__check-head' }, head), h('p', {}, text),
    p.recommended != null || !p.checked ? h('p', { class: 'hint' }, WHAT_IT_MEANS) : '', table);
}

const METRICS = [
  ['Score', 'score', fmtScore, (a, b) => pctText(a, b) ?? ''],
  ['Clock, MHz', 'effective_mhz', (v) => (num(v) == null ? '—' : num(v).toFixed(0)), (a, b) => diffText(a, b, 0)],
  ['Power, W', 'package_w', (v) => (num(v) == null ? '—' : num(v).toFixed(1)), (a, b) => diffText(a, b, 1)],
  ['Max temp, °C', 'max_temp_c', (v) => (num(v) == null ? '—' : num(v).toFixed(1)), (a, b) => diffText(a, b, 1)],
];

const th = (text, attrs) => h('th', { scope: 'col', ...attrs }, text);
const td = (text, attrs) => h('td', attrs, text);

/** Stock | Tuned | Change for one load (all cores, or the best core alone). */
function block(title, from, to, both) {
  const rows = METRICS.filter(([, key]) => num(from?.[key]) != null || num(to?.[key]) != null).map(([label, key, fmt, change]) => {
    const a = num(from?.[key]), b = num(to?.[key]), cell = key === 'score' ? scoreTd : (v) => td(fmt(v));
    return h('tr', {}, h('th', { scope: 'row' }, label), cell(a),
      both ? [cell(b), td(change(a, b), { class: 'perf__delta', 'data-tone': key === 'score' ? tone(a, b) : null })] : '');
  });
  return rows.length ? h('tbody', {}, h('tr', { class: 'perf__group' }, h('th', { scope: 'rowgroup', colSpan: both ? 4 : 2 }, title)), rows) : '';
}

/**
 * One load's headline. With both runs the change leads, in score and in clock (+4.0 %, +212 MHz),
 * and the scores follow small; with one run its score, compact, and its clock.
 */
function stat(label, from, to, both, sub) {
  const a = num(from?.score), b = num(to?.score);
  if (a == null && b == null) return '';
  const change = both ? pctText(a, b) : null;
  const ma = num(from?.effective_mhz), mb = num(to?.effective_mhz);
  const clock = change ? (ma != null && mb != null ? `${mhzGain(mb - ma)} MHz` : '') : (ma ?? mb) != null ? `${(ma ?? mb).toFixed(0)} MHz` : '';
  const exact = change ? `Score ${exactNum(a)} → ${exactNum(b)}` : exactScore(a ?? b);
  return h('div', { class: 'stat' }, h('span', { class: 'stat__label' }, label),
    h('span', { class: 'stat__num num', 'data-tone': change ? tone(a, b) : null, title: change ? null : exact }, change ?? fmtScore(a ?? b)),
    clock ? h('span', { class: 'stat__aside num', 'data-tone': change ? tone(ma, mb) : null }, clock) : '',
    h('span', { class: 'stat__sub', title: change ? exact : null }, change ? `score ${fmtScore(a)} → ${fmtScore(b)}` : sub));
}

/**
 * Fills `box` (hidden when there is no benchmark).
 * `ctx`: `sheetMargin` the margin the sheet shows; `running` the session can still produce
 * a tuned run; `final` the sheet's values are final (I9: a tuned run of values that became
 * provisional again says so); `cores` the sheet's rows (their `perf`); `recheck` null or
 * `{ off, seconds, perCore }` for the "Check performance again" hold, which calls `onRecheck`.
 */
export function renderPerformance(box, bench, ctx, onRecheck) {
  const b = benchModel(bench);
  const key = JSON.stringify([b ? [bench.stock, bench.tuned, b.margin] : null, ctx]);
  if (box.dataset.key === key) return;
  box.dataset.key = key;
  box.hidden = !b;
  if (!b) return box.replaceChildren();
  const perf = new Map(perfRows(ctx.cores).map((p) => [p.core, p]));
  const suspects = [...perf.values()].filter((p) => p.suspect);
  const both = !!(b.stock && b.tuned);
  const one = b.stock ?? b.tuned, other = both ? b.tuned : null;
  const which = b.stock ? 'stock' : 'tuned';

  // The best core alone: the fastest at stock against the fastest tuned, which need not be the same core.
  const bestFrom = one.best, bestTo = other?.best ?? null;
  const bestName = !bestFrom ? '' : bestTo && bestTo[0] !== bestFrom[0] ? `core ${bestFrom[0]} at stock, core ${bestTo[0]} tuned` : `core ${bestFrom[0]}`;

  const notes = [];
  if (both) {
    notes.push(`Measured by the tuner’s benchmark: at stock before the search, then with every core at its validated offset less ${b.margin != null ? `a margin of ${b.margin}` : 'the benchmark’s margin'}. Scores compare only on this machine.`);
    if (b.margin != null && ctx.sheetMargin != null && ctx.sheetMargin !== b.margin) {
      notes.push(`This sheet shows margin ${ctx.sheetMargin}: ${ctx.sheetMargin > b.margin ? 'closer to stock than' : 'further from stock than'} the values the tuned run measured.`);
    }
    if (!ctx.final && !ctx.running) notes.push('The values on this sheet are provisional again: the tuned run measured an earlier set.');
  } else if (b.stock) {
    notes.push(ctx.running
      ? (ctx.rechecking ? 'The stock run of the tuner’s benchmark. The tuned run is being measured again.'
        : 'The stock run of the tuner’s benchmark. The tuned run follows once validation has passed in one clean pass.')
      : 'The stock run of the tuner’s benchmark. This session has no tuned run: that takes a clean validation pass.');
  }

  // Every core alone. With both runs: what each gained in clock over stock, at which offset; a core that
  // gained much less than the others expect carries a quiet mark and is explained under the table.
  const cores = [...new Set([...one.single.keys(), ...(other?.single.keys() ?? [])])].sort((x, y) => x - y);
  const gains = both && cores.some((c) => perf.get(c)?.gain != null);
  const perCore = cores.length ? h('details', { class: 'perf__cores disc', open: suspects.length > 0 },
    h('summary', {}, `Every core alone (${cores.length})`),
    h('table', { class: `perf__table perf__table--cores${gains ? ' perf__table--gains' : ''}` },
      h('thead', {}, h('tr', {}, th('Core'), gains ? th('Offset') : '',
        both ? [th('Stock'), th('Tuned'), th('Change')] : th(which === 'stock' ? 'Stock' : 'Tuned'), th(gains ? 'Gain' : 'MHz'))),
      h('tbody', {}, cores.map((c) => {
        const a = one.single.get(c), z = other?.single.get(c), p = perf.get(c);
        const sa = num(a?.score), sz = num(z?.score), mhz = num((z ?? a)?.effective_mhz);
        return h('tr', { 'data-suspect': p?.suspect ? 'true' : null }, h('th', { scope: 'row' }, String(c)),
          gains ? td(p?.offset == null ? '—' : fmtOff(p.offset)) : '', scoreTd(sa),
          both ? [scoreTd(sz), td(pctText(sa, sz) ?? '', { class: 'perf__delta', 'data-tone': tone(sa, sz) })] : '',
          gains ? td([p?.suspect ? h('i', { class: 'perf__mark', role: 'img', 'aria-label': 'much less than expected' }) : '', mhzGain(p?.gain ?? null)])
            : td(mhz == null ? '—' : mhz.toFixed(0)));
      }))),
    gains ? h('p', { class: 'hint' }, `Gain: how many MHz faster the core’s clock ran alone, tuned over stock.${suspects.length ? ' The marked core gained much less than the others did per count of offset.' : ''}`) : '') : '';

  const recheck = ctx.recheck ? h('div', { class: 'rowline rowline--stack perf__recheck' },
    h('div', { class: 'switch__text' }, h('span', { class: 'switch__label' }, 'Check performance again'),
      h('span', { class: 'switch__desc' }, `Runs the tuned benchmark again${ctx.recheck.seconds ? ` (about ${Math.ceil(ctx.recheck.seconds / 60)} min on these ${cores.length} cores)` : ''} `
        + `and, for a core that gains much less than the others, a check at shallower offsets${ctx.recheck.perCore ? ` (about ${Math.ceil(ctx.recheck.perCore / 60)} min each)` : ''}. `
        + 'A value changes only where a core turns out faster at a shallower offset. Until it has finished, the values count as not final.')),
    h('div', { class: 'rowline__ctl' }, h('button', { type: 'button', class: 'btn', 'data-hold': '', disabled: !!ctx.recheck.off, onhold: onRecheck },
      h('span', { class: 'hold-fill' }), h('span', { class: 'btn__label' }, 'Hold to check performance again'))),
    h('p', { class: 'why perf__why' })) : '';

  box.replaceChildren(
    h('header', { class: 'card__header' }, h('h3', { class: 'card__title' }, 'Performance'),
      h('span', { class: 'card__note' }, both ? 'stock → tuned' : which === 'stock' ? 'stock only' : 'tuned only')),
    h('div', { class: 'stats perf__stats' },
      stat('All cores', one.all, other?.all, both, `${which} score`),
      stat('Best single core', bestFrom?.[1], bestTo?.[1], both, `${which} score, ${bestName}`)),
    h('table', { class: 'perf__table' },
      h('thead', {}, h('tr', {}, h('td'), both ? [th('Stock'), th('Tuned'), th('Change')] : th(which === 'stock' ? 'Stock' : 'Tuned'))),
      block('All cores', one.all, other?.all, both),
      block(`Best single core · ${bestName}`, bestFrom?.[1], bestTo?.[1], both)),
    perCore,
    ...suspects.map((p) => clockCheck(p, one.single.get(p.core), other?.single.get(p.core), ctx.running)),
    ...notes.map((n) => h('p', { class: 'hint' }, n)),
    recheck);
  if (ctx.recheck) setWhy(box.querySelector('.perf__why'), ctx.recheck.off === true ? '' : ctx.recheck.off); // "pair this device" with its link
}
