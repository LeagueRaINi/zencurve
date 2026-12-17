// Settings, Diagnostics: one text report from the tuner (GET /api/diagnostics, docs/api.md),
// shown as it came, with Copy and Download. It carries serial numbers and the journal, so
// the request is signed: an unpaired device gets the pairing hint instead.
import { $, h, isObj, obj, num, str, setText, setAttr, show, copyText, fmtTime, fmtDateTime, fmtOff, typo } from './util.js';
import { S, generalGate, setWhy, failText } from './state.js';
import { signed } from './auth.js';
import { runGate, startShaper, shaperOffset } from './check.js';

const D = { text: '', info: '', at: 0, busy: false, since: 0, error: '', copied: 0 };

const two = (n) => String(n).padStart(2, '0');
function fileName() {
  const host = (str(obj(obj(S.system).network).hostname) || location.hostname).replace(/[^A-Za-z0-9.-]+/g, '-').replace(/^-+|-+$/g, '') || 'tuner';
  const d = new Date(D.at);
  return `zencurve-diagnostics-${host}-${d.getFullYear()}-${two(d.getMonth() + 1)}-${two(d.getDate())}-${two(d.getHours())}${two(d.getMinutes())}.txt`;
}
const sizeText = (n) => (n < 1024 ? `${n} bytes` : n < 1024 * 1024 ? `${Math.round(n / 1024)} KB` : `${(n / 1024 / 1024).toFixed(1)} MB`);

export function renderDiagnostics() {
  renderShaper();
  renderExchange();
  const gate = generalGate();
  const run = $('#diag-run');
  run.disabled = !!gate || D.busy;
  setText(run, D.busy ? 'Collecting…' : D.text ? 'Run again' : 'Run diagnostics');
  setWhy($('#diag-why'), gate);
  show($('#diag-copy'), !!D.text);
  show($('#diag-save'), !!D.text);
  const state = $('#diag-state');
  state.dataset.tone = D.error ? 'bad' : '';
  setText(state, D.busy ? `The tuner collects the report: ${Math.max(0, Math.round((performance.now() - D.since) / 1000))} s. That takes a few seconds, 90 at the most.`
    : D.error ? D.error
      : D.text ? `${D.info}, fetched ${fmtTime(D.at)}. It contains this PC’s serial numbers: look it over before you post it.` : '');
}

// ---- the Curve Shaper (`/api/system` `curve_shaper`): can the tuner write it, and does this CPU act on it

const VERDICT = { works: ['badge--accent', 'works'], no_effect: ['', 'no effect'], unclear: ['badge--warning', 'unclear'], unmeasurable: ['badge--warning', 'not measured'],
  refused: ['badge--warning', 'refused'] };
/** The firmware answers every Curve Shaper write with "prerequisite not met" (`refused`): nothing was measured. */
const REFUSED = 'This CPU’s firmware refuses Curve Shaper changes at runtime, so zencurve cannot set or zero it here. Keep the Curve Shaper on Auto in the BIOS (or keep the same values) while tuning and when entering the results.';
const SOURCE = { cpu_driver: 'the CPU, through its driver', board_sensor: 'the board’s sensor', simulated: 'simulated' };
const mv = (a, b) => (a == null || b == null ? null : Math.round((b - a) * 1000));

/** The check's verdict in one or two sentences, with the Vcore shifts it compared. */
function verdictText(c) {
  const o = fmtOff(shaperOffset()), base = num(c.baseline_v);
  const co = mv(base, num(c.reference_v)), cs = mv(base, num(c.shaper_v));
  const shifts = co != null && cs != null ? `${o} on all 15 cells moved Vcore by ${cs} mV, Curve Optimizer ${o} by ${co} mV.` : '';
  switch (str(c.verdict)) {
    case 'works': return `It works on this CPU: ${shifts || 'the Curve Shaper moved Vcore as Curve Optimizer does.'}`;
    case 'no_effect': return `No effect on this CPU: it ignores the Curve Shaper. ${shifts}`.trim();
    case 'unclear': return `Unclear: the Curve Shaper moved Vcore, but by less than half of what Curve Optimizer did. ${shifts}`.trim();
    case 'unmeasurable': return `Could not measure: Curve Optimizer ${o} moved Vcore by less than 10 mV${co == null ? ', or there was no reading' : ''}, so there was nothing to compare with.`;
    case 'refused': return REFUSED;
    default: return 'The tuner gave a result this page does not know.';
  }
}

function renderShaper() {
  const sys = obj(S.system), cs = isObj(sys.curve_shaper) ? sys.curve_shaper : null;
  show($('#shaper-row'), !!cs);
  if (!cs) return;
  const c = isObj(cs.check) ? cs.check : null, supported = cs.supported === true;
  const badge = $('#shaper-badge'), [cls, word] = c ? VERDICT[str(c.verdict)] ?? ['', str(c.verdict)] : ['', ''];
  show(badge, supported && !!c);
  badge.className = `badge${cls ? ` ${cls}` : ''}`;
  setText(badge, word);
  setText($('#shaper-desc'), !supported ? typo(str(cs.reason)) || 'The tuner cannot write the Curve Shaper on this CPU.'
    : c ? verdictText(c)
      : 'The tuner can write the Curve Shaper on this CPU. Not checked yet: the check runs once with this machine’s first session, or now with the button.');
  const kv = $('#shaper-kv'), key = JSON.stringify(c), refused = str(c?.verdict) === 'refused';
  show(kv, supported && !!c);
  if (kv.dataset.key !== key) {
    kv.dataset.key = key;
    const o = fmtOff(shaperOffset()), volts = (v) => (num(v) == null ? 'no reading' : `${num(v).toFixed(3)} V`);
    const at = ['Checked', num(c?.at) == null ? '—' : fmtDateTime(num(c.at))];
    // a refused write measured nothing: only when the firmware said so
    const rows = !c ? [] : refused ? [at] : [['Curve Shaper at 0', volts(c.baseline_v)], [`Curve Optimizer ${o}`, volts(c.reference_v)], [`Curve Shaper ${o}`, volts(c.shaper_v)],
      ['Read from', SOURCE[str(c.source)] ?? 'unknown'], at];
    kv.replaceChildren(...rows.flatMap(([k, v]) => [h('dt', {}, k), h('dd', { class: /V$/.test(v) ? 'num' : null }, v)]));
  }
  // the check: on a CPU whose Curve Shaper can be written, whenever a test run could start
  show($('#shaper-ctl'), supported);
  const gate = supported ? runGate() : '';
  $('#shaper-check').disabled = !supported || !!gate;
  setAttr($('#shaper-check'), 'aria-describedby', gate ? 'shaper-why' : null);
  setWhy($('#shaper-why'), gate);
}

/** One line on the ZENCURVE drive (`/api/system` `exchange`): there, and when the readable copies were last written; or why not. */
function renderExchange() {
  const x = obj(S.system).exchange, el = $('#exchange-line');
  show(el, isObj(x));
  if (!isObj(x)) return;
  const at = num(x.written_at);
  el.dataset.tone = x.error ? 'warn' : '';
  const err = typo(str(x.error));
  setText(el, err ? (/ZENCURVE/.test(err) ? err : `ZENCURVE drive: ${err}`)
    : x.present !== true ? 'ZENCURVE drive: not on this stick, so no readable copies are written.'
      : at != null ? `ZENCURVE drive: present, readable copies (results, runs, this report) last written ${fmtDateTime(at)}.`
        : 'ZENCURVE drive: present, nothing written yet since the tuner started.');
}

/** Once a second: the seconds of a run in progress. */
export function tickDiagnostics() {
  if (D.busy) renderDiagnostics();
}

async function run() {
  if (D.busy || generalGate()) return;
  D.busy = true;
  D.since = performance.now();
  D.error = '';
  renderDiagnostics();
  try {
    // `slow`: controls sent meanwhile do not wait for this answer
    const r = await signed('GET', '/api/diagnostics', undefined, { slow: true });
    if (r.ok) {
      D.text = str(r.text);
      D.info = `${D.text.split('\n').length} lines, ${sizeText(new Blob([D.text]).size)}`;
      D.at = Date.now();
      // as sent: no typography, no unit joining, so that what is copied is what the tuner wrote
      $('#diag-text').textContent = D.text;
      show($('#diag-text'), true);
      if (!D.text.trim()) D.error = 'The tuner answered with an empty report.';
    } else if (r.status === 503) {
      D.error = 'Another diagnostics run is in progress on the tuner. Try again in a few seconds.';
    } else {
      D.error = `No report: ${failText(r)}`;
    }
  } catch (e) {
    D.error = `No report: ${e.message}.`;
  }
  D.busy = false;
  renderDiagnostics();
}

function say(text) {
  const el = $('#diag-msg');
  setText(el, text);
  const mine = ++D.copied;
  setTimeout(() => { if (D.copied === mine) setText(el, ''); }, 5000);
}

function copy() {
  if (!D.text) return;
  if (copyText(D.text)) return say('Copied');
  // blocked: select the report, so the system's own copy works
  const range = document.createRange();
  range.selectNodeContents($('#diag-text'));
  const sel = getSelection();
  sel.removeAllRanges();
  sel.addRange(range);
  say('Copy blocked: the report is selected, copy it from there');
}

function save() {
  if (!D.text) return;
  const url = URL.createObjectURL(new Blob([D.text], { type: 'text/plain;charset=utf-8' }));
  const a = h('a', { href: url, download: fileName(), hidden: true });
  document.body.append(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 60000);
  say(`Download started: ${a.download}`);
}

export function initDiagnostics() {
  $('#diag-run').addEventListener('click', run);
  $('#diag-copy').addEventListener('click', copy);
  $('#diag-save').addEventListener('click', save);
  $('#shaper-check').addEventListener('hold', startShaper);
  renderDiagnostics();
}
