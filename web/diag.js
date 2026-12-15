// Settings, Diagnostics: one text report from the tuner (GET /api/diagnostics, docs/api.md),
// shown as it came, with Copy and Download. It carries serial numbers and the journal, so
// the request is signed: an unpaired device gets the pairing hint instead.
import { $, h, obj, str, setText, show, copyText, fmtTime } from './util.js';
import { S, generalGate, setWhy, failText } from './state.js';
import { signed } from './auth.js';

const D = { text: '', info: '', at: 0, busy: false, since: 0, error: '', copied: 0 };

const two = (n) => String(n).padStart(2, '0');
function fileName() {
  const host = (str(obj(obj(S.system).network).hostname) || location.hostname).replace(/[^A-Za-z0-9.-]+/g, '-').replace(/^-+|-+$/g, '') || 'tuner';
  const d = new Date(D.at);
  return `zencurve-diagnostics-${host}-${d.getFullYear()}-${two(d.getMonth() + 1)}-${two(d.getDate())}-${two(d.getHours())}${two(d.getMinutes())}.txt`;
}
const sizeText = (n) => (n < 1024 ? `${n} bytes` : n < 1024 * 1024 ? `${Math.round(n / 1024)} KB` : `${(n / 1024 / 1024).toFixed(1)} MB`);

export function renderDiagnostics() {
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
  renderDiagnostics();
}
