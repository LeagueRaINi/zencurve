// The Performance section of the BIOS entry sheet: the tuner's own benchmark at stock and
// at the tuned values (docs/api.md, `session.bench`). Stock alone while the session runs,
// nothing when a session has no benchmark. Scores are throughput on this machine and mean
// nothing on another one, so only their change is put forward.
import { h, isObj, obj, num } from './util.js';

const THIN = '\u202f'; // groups thousands without breaking the number

/** 35 290, 4549, 512.4, 12.75, 0.482: as many digits as the size of the score leaves meaningful; grouped from five digits up. */
export function fmtScore(v) {
  const n = num(v);
  if (n == null) return '—';
  const a = Math.abs(n);
  const [int, frac] = n.toFixed(a >= 1000 ? 0 : a >= 100 ? 1 : a >= 10 ? 2 : 3).split('.');
  return (a >= 10000 ? int.replace(/\B(?=(\d{3})+$)/g, THIN) : int).replace('-', '−') + (frac ? `.${frac}` : '');
}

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

/** One line for the copied text, when both runs exist. */
export function benchLine(bench) {
  const b = benchModel(bench);
  if (!b?.stock || !b.tuned) return '';
  const part = (name, from, to) => (from && to ? `${name} ${fmtScore(from.score)} → ${fmtScore(to.score)} (${pctText(from.score, to.score)})` : '');
  const parts = [part('all cores', b.stock.all, b.tuned.all), part('best single core', b.stock.best?.[1], b.tuned.best?.[1])].filter(Boolean);
  return parts.length ? `Benchmark, stock → tuned${b.margin != null ? ` at margin ${b.margin}` : ''}: ${parts.join('; ')}.` : '';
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
    const a = num(from?.[key]), b = num(to?.[key]);
    return h('tr', {}, h('th', { scope: 'row' }, label), td(fmt(a)),
      both ? [td(fmt(b)), td(change(a, b), { class: 'perf__delta', 'data-tone': key === 'score' ? tone(a, b) : null })] : '');
  });
  return rows.length ? h('tbody', {}, h('tr', { class: 'perf__group' }, h('th', { scope: 'rowgroup', colSpan: both ? 4 : 2 }, title)), rows) : '';
}

function stat(label, from, to, both, sub) {
  const a = num(from?.score), b = num(to?.score);
  if (a == null && b == null) return '';
  const change = both ? pctText(a, b) : null;
  return h('div', { class: 'stat' }, h('span', { class: 'stat__label' }, label),
    h('span', { class: 'stat__num num', 'data-tone': change ? tone(a, b) : null }, change ?? fmtScore(a ?? b)),
    h('span', { class: 'stat__sub' }, change ? `${fmtScore(a)} → ${fmtScore(b)}` : sub));
}

/**
 * Fills `box` (hidden when there is no benchmark).
 * `ctx`: `sheetMargin` the margin the sheet shows; `running` the session can still produce
 * a tuned run; `final` the sheet's values are final (I9: a tuned run of values that became
 * provisional again says so).
 */
export function renderPerformance(box, bench, ctx) {
  const b = benchModel(bench);
  const key = JSON.stringify([b ? [bench.stock, bench.tuned, b.margin] : null, ctx]);
  if (box.dataset.key === key) return;
  box.dataset.key = key;
  box.hidden = !b;
  if (!b) return box.replaceChildren();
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
    if (!ctx.final) notes.push('The values on this sheet are provisional again: the tuned run measured an earlier set.');
  } else if (b.stock) {
    notes.push(ctx.running
      ? 'The stock run of the tuner’s benchmark. The tuned run follows once validation has passed in one clean pass.'
      : 'The stock run of the tuner’s benchmark. This session has no tuned run: that takes a clean validation pass.');
  }

  const cores = [...new Set([...one.single.keys(), ...(other?.single.keys() ?? [])])].sort((x, y) => x - y);
  const perCore = cores.length ? h('details', { class: 'perf__cores disc' },
    h('summary', {}, `Every core alone (${cores.length})`),
    h('table', { class: 'perf__table perf__table--cores' },
      h('thead', {}, h('tr', {}, th('Core'), both ? [th('Stock'), th('Tuned'), th('Change')] : th(which === 'stock' ? 'Stock' : 'Tuned'), th('MHz'))),
      h('tbody', {}, cores.map((c) => {
        const a = one.single.get(c), z = other?.single.get(c);
        const sa = num(a?.score), sz = num(z?.score), mhz = num((z ?? a)?.effective_mhz);
        return h('tr', {}, h('th', { scope: 'row' }, String(c)), td(fmtScore(sa)),
          both ? [td(fmtScore(sz)), td(pctText(sa, sz) ?? '', { class: 'perf__delta', 'data-tone': tone(sa, sz) })] : '',
          td(mhz == null ? '—' : mhz.toFixed(0)));
      })))) : '';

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
    ...notes.map((n) => h('p', { class: 'hint' }, n)));
}
