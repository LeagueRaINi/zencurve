// zencurve UI. Talks to zencurved per docs/api.md: the event stream for live status and log
// lines, /api/status polling as the fallback, signed requests from a paired device for every
// control. Every value from the daemon may be null or unexpected; renderers read through
// util.js guards and never throw, and when the connection drops the last data stays on
// screen, marked stale.
import {
  $, $$, h, isObj, obj, arr, num, str, setText, setAttr, show, store, initHold, typo, icon, ICON_CLOSE,
  fmtOff, fmtNum, fmtDur, fmtClock, fmtTime, fmtDateTime, coreRanges, copyText,
} from './util.js';
import {
  S, serverNow, getJSON, command, toast, announce, daemonState, session, sessionStopped, sessionLive, coreRows,
  powerOffGrace, valuesFinal, generalGate, setWhy, machineInfo, contradicted, contradictionText, contradictedHead,
} from './state.js';
import { isPaired, isRefused, onAuthChange, setClock } from './auth.js';
import { initScope, scopeKick, scopeWindow, scopeSample } from './scope.js';
import { initLanes, renderLanes, watchHistory, openCore, closeCore, phaseLabel } from './lanes.js';
import { initConfig } from './config.js';
import { renderPerformance, benchLine, perfRows } from './perf.js';
import { initDiagnostics, renderDiagnostics, tickDiagnostics } from './diag.js';
import { initCheck, renderCheck, tickCheck, openCheck, closeCheck, checkLine, checkNotice, stopCheck, renderRecheck } from './check.js';
import { initDevices, renderDevices, renderPairView, takePairFragment, loadDevices, leaveDevices, tickAdd } from './devices.js';
import { loadFans, watchFans, renderCooling, renderFanReadouts, tickCooling, fanAlerts } from './cooling.js';
import {
  initMachines, setAnswered, loadMachines, renderMachines, machines, machineById, machineName, thisMachineId,
  machineUndecided, machineQuestion, noticeBody,
} from './machines.js';

const MARGIN_KEY = 'zencurve.margin';
const SHEET_KEY = 'zencurve.sheet'; // the last final BIOS entry sheet, for when the tuner is unreachable
const TICKS_KEY = 'zencurve.entered'; // the rows ticked off as entered, per session: { session, ticks: { core: value } }
const STALE_MS = 6000; // no status for this long = connection lost
const POLL_MS = 2000;
const POLL_BUSY_MS = 5000; // while the daemon refuses the event stream: do not hammer it
const STREAM_SILENT_MS = 15000; // an open stream without a byte for this long is dead
const MAX_LOG = 5000; // log lines kept in memory
const LOG_PAGE = 400; // log lines rendered per "page"
const TABS = ['status', 'cores', 'results', 'log', 'settings'];
const SUBS = ['devices', 'power', 'cooling', 'machines', 'config', 'system', 'diagnostics'];
const TITLES = { status: 'Status', cores: 'Status', results: 'Results', log: 'Log', settings: 'Settings', pair: 'Pair this device' };
const desktop = matchMedia('(min-width: 1024px)');

const L = { // event log
  logs: [], ids: new Set(), lastId: 0, syncedId: 0, tail: null, unseen: 0, level: 'info', core: '',
  rows: LOG_PAGE, noOlder: false, coreOptsKey: null, flag: null,
};
const R = {
  err: '', key: null, margin: 3, seq: 0, timer: 0, entered: new Map(), enteredKey: '', tickMargin: null, tickNote: '',
  marginOwn: false, // the owner chose a margin: until then the sheet has the margin the tuner's benchmark ran at
  session: null, hist: null, histBench: null, // history: the results of a past session, by route
  saved: null, // { at, results } from SHEET_KEY
};
let busy = false, cfg = null, restartedAt = 0;

// ------------------------------------------------------------------ vocabulary

const STATES = {
  starting: ['Starting', 'wait'], fetching_tools: ['Fetching tools', 'wait'], idle: ['Idle', ''],
  running: ['Running', 'ok'], waiting: ['Cooling down', 'warn'], paused: ['Paused', 'warn'],
  quarantined: ['Quarantined', 'bad'], complete: ['Complete', 'ok'], error: ['Cannot operate', 'bad'],
  checking: ['Running your test', 'ok'], // a test the owner started himself (docs: "check"), with a session complete or none
};

/** [label, tone] of the daemon as a whole, with the cases the bare state does not tell apart. */
function stateInfo() {
  if (!S.status) return S.stale ? ['Offline', 'bad'] : ['Connecting', 'wait'];
  const st = daemonState();
  if (st === 'fetching_tools' && waitingForNetwork()) return ['Waiting for network', 'wait'];
  if (powerOffGrace()) return ['Powering off', 'warn'];
  if (st === 'complete' && !valuesFinal()) return ['Finished, not validated', 'warn'];
  if (st === 'complete' && contradicted().size) return ['Complete, not final', 'warn']; // a later test failed a value on the sheet
  return STATES[st] ?? [st.replace(/_/g, ' ') || 'Unknown', ''];
}

/** The tool fetcher has nothing to do but wait: the tuner PC has no network yet (docs/api.md, `tools[].state`). */
function waitingForNetwork() {
  const open = arr(S.status?.tools).filter((t) => isObj(t) && t.state !== 'verified');
  return open.length > 0 && open.every((t) => t.state === 'waiting_for_network');
}

const STEPS = { preflight: 'Preflight', searching: 'Search', validating: 'Validation', hunting: 'Crash hunt',
  paused: 'Paused', quarantined: 'Quarantined', complete: 'Complete' };
// a validate-again session hardens its cores again as validation stage 0, before stage 1
const stepName = (p) => (str(obj(p).kind) === 'validating' && num(p.stage) === 0 ? 'Hardening again'
  : Object.hasOwn(STEPS, str(obj(p).kind)) ? STEPS[str(p.kind)] : str(obj(p).kind).replace(/_/g, ' '));

/**
 * Where the whole session is, in one line: the countdown beside it is only the running
 * test's. The tuner gives no estimate for a session, so none is invented here: the line
 * says which step runs and how far it is.
 */
function sessionLine() {
  const own = checkLine(); // a test of the owner's own is no part of a session
  if (own) return own;
  const sess = session();
  if (!sess || sessionStopped()) return '';
  const p = obj(sess.phase), kind = str(p.kind);
  // The benchmark has no phase of its own: its tests say what they are (`workload.kind`).
  if (str(obj(obj(S.status?.test).workload).kind) === 'bench') {
    // a core that gained much less than the others is measured again at shallower offsets (the tuner's label says so)
    if (/^clock check/i.test(str(S.status.test.label))) return 'Clock check: is this core slowing its own clock at its offset?';
    return kind === 'preflight' || kind === 'searching' ? 'Benchmark at stock, before the search' : 'Benchmark at the tuned values, before the session finishes';
  }
  if (kind === 'preflight') return 'Step 1 of 3: stock check, every core at its baseline';
  if (kind === 'searching') {
    const rows = coreRows().filter((r) => str(r.phase) !== 'excluded');
    const done = rows.filter((r) => ['confirmed', 'hardened'].includes(str(r.phase))).length;
    return `Step 2 of 3: search${rows.length ? `, ${done} of ${rows.length} cores finished` : ''}`;
  }
  if (kind === 'validating') {
    const st = num(p.stage), of = num(p.of), index = num(p.index), from = num(sess.validated_from);
    // "Validate again": its cores harden again first (stage 0), then the stages run as in any session
    if (st === 0) {
      const rows = coreRows().filter((r) => str(r.phase) !== 'excluded');
      const done = rows.filter((r) => str(r.phase) === 'hardened').length;
      return `Validating again: hardening every core again${rows.length ? `, ${done} of ${rows.length} cores finished` : ''}, then ${of != null ? `${of} validation stages` : 'the validation'}`;
    }
    return `${from != null ? 'Validating again' : 'Step 3 of 3'}: validation${st == null ? '' : `, stage ${st}`}${index != null && of != null ? ` (${index} of ${of})` : ''}`;
  }
  if (kind === 'hunting') return 'Crash hunt: finding the core that failed validation';
  return '';
}

const BACKENDS = { mprime: 'mprime', y_cruncher: 'y-cruncher', stressapptest: 'stressapptest' };
function specText(sp) {
  if (!isObj(sp)) return '';
  const b = str(sp.backend);
  if (b === 'zencurve') return 'zencurve bursts'; // its own load: instruction set and FFT size do not apply
  return [Object.hasOwn(BACKENDS, b) ? BACKENDS[b] : b, str(sp.mode).toUpperCase(),
    sp.fft ? `${str(sp.fft).replace(/_/g, ' ')} FFT` : ''].filter(Boolean).join(' ');
}
const WORKLOADS = { single: 'single core', parallel: 'parallel, one process per core', transitions: 'load/idle transitions',
  memory: 'memory stress', soak: 'soak: kernel error watch, no load', bench: 'benchmark: continuous load, every result verified' };
function workloadText(w) {
  if (!isObj(w)) return '';
  const k = str(w.kind);
  let t = Object.hasOwn(WORKLOADS, k) ? WORKLOADS[k] : k || 'unknown workload';
  if (k === 'single' && w.spectrum === true) t += ', spectrum (bursts + idle watch)';
  if (k === 'memory' && num(w.mb_per_core) != null) t += `, ${w.mb_per_core} MB per core`;
  const spec = specText(w.spec);
  return spec ? `${t} · ${spec}` : t;
}

// ------------------------------------------------------------------ live connection

// The stream is read with fetch instead of EventSource: that shows the status code (a
// refused stream is 503 with Retry-After, docs/api.md "Connection limits") and lets every
// reconnect send Last-Event-ID, so the daemon replays the log lines that were missed.
let stream = null, pollTimer = 0, pollEvery = 0, polling = false, streamRetryAt = 0, streamDelay = 2000;
let streamBusy = false, lastEventId = null, wrongHost = '';

function parse(text) {
  try { return JSON.parse(text); } catch { return null; }
}

function streamEvent(type, data, id) {
  if (type === 'status') {
    const s = parse(data);
    if (!isObj(s)) return;
    stopPolling();
    setConn('live');
    onStatus(s);
  } else if (type === 'log') {
    const line = parse(data);
    if (isObj(line)) addLogs([line], false);
    if (id != null && /^\d+$/.test(id)) lastEventId = id;
  }
}

async function connect() {
  if (stream) return;
  if (typeof ReadableStream !== 'function' || typeof AbortController !== 'function') return startPolling();
  const me = stream = { ctl: new AbortController(), at: Date.now() };
  let retryAfter = 0;
  try {
    const headers = { Accept: 'text/event-stream' };
    if (lastEventId != null) headers['Last-Event-ID'] = lastEventId;
    const r = await fetch('/api/stream', { headers, cache: 'no-store', signal: me.ctl.signal });
    if (r.status === 503) {
      retryAfter = Math.max(5, Number(r.headers.get('Retry-After')) || 0);
      throw new Error('refused');
    }
    if (!r.ok || !r.body) throw new Error(`HTTP ${r.status}`);
    setStreamBusy(false);
    streamDelay = 2000;
    if (lastEventId == null) backfill(); // a first connection starts after the newest line: load what came before
    const reader = r.body.getReader(), decoder = new TextDecoder();
    let buf = '', type = 'message', data = '', id = null;
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      me.at = Date.now();
      buf += decoder.decode(value, { stream: true });
      for (let nl = buf.indexOf('\n'); nl >= 0; nl = buf.indexOf('\n')) {
        const line = buf.slice(0, buf[nl - 1] === '\r' ? nl - 1 : nl);
        buf = buf.slice(nl + 1);
        if (line === '') { // blank line: dispatch
          if (data) streamEvent(type, data.slice(0, -1), id);
          type = 'message'; data = ''; id = null;
        } else if (line[0] !== ':') {
          const colon = line.indexOf(':');
          const field = colon < 0 ? line : line.slice(0, colon);
          const val = colon < 0 ? '' : line.slice(colon + 1).replace(/^ /, '');
          if (field === 'event') type = val;
          else if (field === 'data') data += `${val}\n`;
          else if (field === 'id') id = val;
        }
      }
    }
    throw new Error('stream ended');
  } catch { /* handled below: every way out of the loop is a lost stream */ }
  if (stream !== me) return;
  stream = null;
  if (retryAfter) {
    setStreamBusy(true); // the daemon serves its maximum of live viewers: poll slowly, retry later
    streamRetryAt = Date.now() + retryAfter * 1000;
  } else {
    streamRetryAt = Date.now() + streamDelay;
    streamDelay = Math.min(streamDelay * 2, 30000);
    if (S.conn === 'live') setConn('reconnecting');
  }
  startPolling(); // bridge the gap; the first stream status stops it again
}

function setStreamBusy(busyNow) {
  if (streamBusy === busyNow) return;
  streamBusy = busyNow;
  if (pollTimer) { stopPolling(); startPolling(); } // switch the polling pace
  scheduleRender();
}

function startPolling() {
  const every = streamBusy ? POLL_BUSY_MS : POLL_MS;
  if (pollTimer && pollEvery === every) return;
  clearInterval(pollTimer);
  pollEvery = every;
  pollTimer = setInterval(poll, every);
  poll();
}

function stopPolling() {
  clearInterval(pollTimer);
  pollTimer = 0;
}

async function poll() {
  if (polling) return;
  polling = true;
  try {
    const s = await getJSON('/api/status');
    if (isObj(s)) {
      if (!stream) setConn('polling');
      onStatus(s);
    }
    wrongHost = '';
    await backfill();
    if (!stream && Date.now() >= streamRetryAt) connect();
  } catch (e) {
    // the banner shows the outage; the next poll retries. A 421 says why: show its text.
    wrongHost = e.status === 421 ? e.message : '';
  } finally { polling = false; }
}

async function refreshStatus() {
  try {
    const s = await getJSON('/api/status');
    if (isObj(s)) onStatus(s);
  } catch { /* live updates follow */ }
}

function setConn(mode) {
  if (S.conn === mode) return;
  S.conn = mode;
  renderConn();
}

// ------------------------------------------------------------------ status intake

// ---- a newer page on the tuner. A home-screen app on iOS is resumed from memory and never
// loads again by itself, so after the stick got a new image it would show the old UI for
// good. The tuner names the UI it serves in every status (`ui_build`); when that is no
// longer the one this page was loaded with, the page loads again.
let uiBuild = '', uiNewer = '';

/** Something of the owner's is open that a reload would take away: then a banner asks instead. */
function reloadWouldDisturb() {
  const a = document.activeElement;
  return S.core != null // the core sheet
    || !!(a && a.matches?.('input:not([type="checkbox"]), textarea, select')) // typing
    || !$('#add-device').hidden // a pairing code on screen
    || !$('#diag-text').hidden // a diagnostics report
    || !!$('#config-dirty')?.textContent // unsaved tuner config
    || !!$('.holding'); // a hold in progress
}

function reloadApp() {
  location.reload();
}

/** Reloads for the newer UI if nothing is in the way; otherwise the banner stays until it can or is tapped. */
function checkUpdate() {
  if (!uiNewer) return;
  if (!reloadWouldDisturb()) return reloadApp();
  show($('#update'), true);
}

function watchUiBuild(s) {
  const build = str(s.ui_build);
  if (!build) return; // a tuner that does not say: nothing to compare
  if (!uiBuild) uiBuild = build; // the first status after this page loaded
  else if (build !== uiBuild && build !== uiNewer) {
    uiNewer = build;
    checkUpdate();
  }
}

function onStatus(s) {
  watchUiBuild(s);
  const prev = S.status;
  S.status = s;
  S.statusPerf = performance.now();
  S.lastData = Date.now();
  const at = num(s.at);
  if (at != null) S.skew = at - Date.now();
  setClock(s.clock); // signed requests name the daemon's clock
  scopeSample(s);
  announceChanges(prev, s);
  if (S.stale) {
    S.stale = false;
    renderStale();
    announce('Connection to the tuner restored');
    loadSystem(); // the tuner may have restarted
    if (isRefused()) loadDevices(); // one accepted request clears the "not accepted" mark
  }
  // A new boot of the tuner, seen by an open page: say so, and reload what a boot decides.
  const epoch = str(obj(s.clock).epoch), was = str(obj(prev?.clock).epoch);
  if (prev && epoch && was && epoch !== was) {
    restartedAt = Date.now();
    loadSystem();
    if (isRefused()) loadDevices();
  }
  // A run that ended may change what /api/system says: the Curve Shaper check's result, the ZENCURVE drive's copies.
  if (prev && str(obj(prev.check).state) === 'running' && str(obj(s.check).state) !== 'running') loadSystem();
  // An undecided CPU, or its answer, arrives with the status (docs/api.md, `machine`).
  if (isObj(s.machine) && JSON.stringify(s.machine) !== JSON.stringify(obj(prev?.machine))) {
    if (prev) { loadSystem(); loadMachines(); queueSessions(); queueResults(0); }
  }
  const rk = resultsKey(s);
  if (rk !== R.key) { R.key = rk; queueResults(); }
  const d = obj(s.daemon), sess = obj(s.session);
  const sk = `${str(sess.id)}|${str(d.state)}|${str(sess.status)}|${str(obj(sess.phase).kind)}`;
  if (sk !== sessionsKey) {
    if (prev && str(obj(prev.session).id) !== str(sess.id)) cfg?.reload(); // a new session: its config is the saved one
    sessionsKey = sk;
    queueSessions();
  }
  watchHistory();
  watchFans();
  scheduleRender();
  scopeKick();
}

function announceChanges(prev, s) {
  const a = obj(prev?.daemon), b = obj(s.daemon);
  if (!prev || a.state !== b.state || a.reason !== b.reason) {
    announce(`Tuner: ${stateInfo()[0]}${b.reason ? `. ${typo(b.reason)}` : ''}`);
    return;
  }
  const pa = stepName(obj(prev.session).phase), pb = stepName(obj(s.session).phase);
  if (pa !== pb && pb) announce(`Session: ${pb}`);
}

// ------------------------------------------------------------------ event log

let bfRun = null, bfAgain = false;

/** The newest lines first (GET /api/events?tail), then everything after them. */
function loadTail() {
  if (!L.tail) {
    L.tail = getJSON('/api/events?tail=500').then((d) => {
      const events = arr(obj(d).events);
      addLogs(events, true);
      L.syncedId = Math.max(L.syncedId, num(obj(d).next_after) ?? 0, ...events.map((e) => obj(e).id).filter(Number.isSafeInteger));
      if (!events.length) L.noOlder = true;
      renderLogFull();
    }).catch((e) => { L.tail = null; throw e; });
  }
  return L.tail;
}

/** Fetch every line after the last contiguous id we hold (pages of 1000). */
function backfill() {
  if (bfRun) { bfAgain = true; return bfRun; }
  bfRun = (async () => {
    await loadTail();
    do {
      bfAgain = false;
      for (let page = 0; page < 50; page++) {
        const from = L.syncedId;
        const d = await getJSON(`/api/events?after=${from}&limit=1000`);
        const events = arr(obj(d).events);
        addLogs(events, true);
        const top = Math.max(from, ...events.map((e) => obj(e).id).filter(Number.isSafeInteger));
        L.syncedId = top;
        if (!events.length || top <= from) break; // a server may cap pages below 1000: stop on empty
      }
    } while (bfAgain);
  })().catch(() => {}).finally(() => { bfRun = null; });
  return bfRun;
}

async function loadOlder() {
  const btn = $('#log-older');
  const shown = L.logs.filter(logPass).length;
  if (shown > L.rows) { L.rows += LOG_PAGE; return renderLogFull(); } // already in memory
  const oldest = L.logs.length ? L.logs[0].id : 0;
  if (oldest <= 1 || L.logs.length >= MAX_LOG) { L.noOlder = true; return renderLogFull(); }
  btn.disabled = true;
  try {
    const after = Math.max(0, oldest - 501);
    const events = arr(obj(await getJSON(`/api/events?after=${after}&limit=500`)).events).filter((e) => obj(e).id < oldest);
    if (!events.length) L.noOlder = true;
    L.rows += LOG_PAGE;
    addLogs(events, true);
    renderLogFull();
  } catch (e) {
    toast('bad', `Could not load older events: ${e.message}`);
  } finally {
    btn.disabled = false;
  }
}

function addLogs(list, fromPage) {
  const added = [];
  let resort = false;
  for (const line of list) {
    const id = obj(line).id;
    if (!Number.isSafeInteger(id) || L.ids.has(id)) continue;
    L.ids.add(id);
    if (id < L.lastId) resort = true;
    else L.lastId = id;
    L.logs.push(line);
    added.push(line);
  }
  if (!fromPage) while (L.ids.has(L.syncedId + 1)) L.syncedId++;
  if (!added.length) return;
  if (resort) L.logs.sort((x, y) => x.id - y.id);
  if (L.logs.length > MAX_LOG) for (const old of L.logs.splice(0, L.logs.length - MAX_LOG)) L.ids.delete(old.id);
  if (!fromPage && S.view !== 'log') {
    const worst = added.reduce((m, l) => Math.max(m, LEVEL_RANK[l.level] ?? 0), 0);
    if (worst > (LEVEL_RANK[L.flag] ?? 0)) { L.flag = worst === 2 ? 'error' : 'warn'; renderLogFlag(); }
  }
  if (resort || added.length > 200) renderLogFull();
  else prependLogs(added, !fromPage);
  renderRecent();
}

const LEVEL_RANK = { info: 0, warn: 1, error: 2 };
function logPass(line) {
  if ((LEVEL_RANK[line.level] ?? 0) < LEVEL_RANK[L.level]) return false;
  if (L.core === 'none') return line.core == null;
  if (L.core !== '') return String(line.core) === L.core;
  return true;
}

function logRow(line, fresh) {
  const level = Object.hasOwn(LEVEL_RANK, line.level) ? line.level : 'info';
  const core = num(line.core);
  return h('li', { 'data-level': level, class: fresh ? 'is-new' : null },
    h('time', {}, fmtTime(line.at)),
    h('span', { class: 'lmsg' }, level === 'info' ? '' : h('span', { class: 'sr-only' }, `${level}: `),
      core != null ? h('span', { class: 'lcore' }, `Core ${core}`) : '', typo(line.message)));
}

function renderLogFull() {
  const log = $('#log');
  const rows = [];
  let more = false;
  for (let i = L.logs.length - 1; i >= 0; i--) {
    if (!logPass(L.logs[i])) continue;
    if (rows.length >= L.rows) { more = true; break; }
    rows.push(logRow(L.logs[i], false));
  }
  log.replaceChildren(...rows);
  if (!rows.length) log.append(h('li', { class: 'empty' }, L.logs.length ? 'No events match the filter.' : L.tail ? 'No events yet.' : 'Loading…'));
  L.unseen = 0;
  renderNewer();
  show($('#log-older'), more || (!L.noOlder && L.logs.length > 0 && L.logs[0].id > 1));
  renderLogSub();
}

let logSeg = 'events';
function renderLogSub() {
  setText($('#log-sub'), logSeg === 'sessions' ? 'Every session this stick ran, newest first'
    : L.logs.length ? `${L.logs.length} events loaded, newest first` : 'What the tuner did and why');
}

function prependLogs(lines, live) {
  const log = $('#log');
  const fresh = lines.filter(logPass);
  if (!fresh.length) return;
  const view = $('#v-log');
  const atTop = view.scrollTop < 8 || S.view !== 'log';
  const before = view.scrollHeight;
  log.querySelector('li.empty')?.remove();
  const frag = document.createDocumentFragment();
  for (let i = fresh.length - 1; i >= 0; i--) frag.append(logRow(fresh[i], live));
  log.prepend(frag);
  if (!atTop) { // the reader scrolled away: keep their place, count what arrived above
    view.scrollTop += view.scrollHeight - before;
    L.unseen += fresh.length;
    renderNewer();
  }
  while (log.childElementCount > L.rows + 200) log.lastElementChild.remove();
}

function renderNewer() {
  const b = $('#log-newer');
  setText(b, `Show ${L.unseen} newer`);
  show(b, L.unseen > 0);
}

function renderLogFlag() {
  const f = $('#log-flag');
  show(f, !!L.flag);
  setAttr(f, 'data-tone', L.flag === 'warn' ? 'warn' : null);
  setText($('#log-flag-text'), L.flag === 'error' ? ', new errors' : L.flag === 'warn' ? ', new warnings' : '');
}

function renderRecent() {
  const box = $('#recent-log');
  if (box.offsetParent === null) return;
  box.replaceChildren(...L.logs.slice(-6).reverse().map((l) => logRow(l, false)));
}

function renderCoreFilter() {
  const cores = arr(S.status?.cores).map((r) => num(obj(r).core)).filter((c) => c != null);
  const list = cores.length ? cores : arr(obj(S.system?.cpu).cores).map((r) => num(obj(r).core)).filter((c) => c != null);
  const key = list.join(',');
  if (key === L.coreOptsKey) return;
  L.coreOptsKey = key;
  const sel = $('#log-core');
  const keep = sel.value;
  sel.replaceChildren(h('option', { value: '' }, 'Every core'), h('option', { value: 'none' }, 'Not about one core'),
    ...[...new Set(list)].sort((a, b) => a - b).map((c) => h('option', { value: String(c) }, `Core ${c}`)));
  sel.value = [...sel.options].some((o) => o.value === keep) ? keep : '';
}

// ------------------------------------------------------------------ rendering

let renderQueued = false;
function scheduleRender() {
  if (renderQueued) return;
  renderQueued = true;
  requestAnimationFrame(() => {
    renderQueued = false;
    for (const fn of [renderTop, renderNotices, renderHero, renderControls, renderLanes, renderTelemetry, renderFanReadouts, renderTools, renderSystem, renderCoreFilter, renderPower, renderStockCheck, renderCooling, renderMachines, renderDiagnostics, renderCheck, renderValidateAgain]) {
      try { fn(); } catch (e) { console.warn(`zencurve: ${fn.name} skipped`, e); }
    }
  });
}

/** Seconds left of the running test or the wait, against the daemon's clock; null if neither. */
function remaining() {
  const s = S.status ?? {};
  const t = isObj(s.test) ? s.test : null;
  if (t) {
    // a full-pass test runs at least `duration_s` and at most `full_pass_cap_s`: it ends once the pass is done
    const least = num(t.duration_s), cap = num(t.full_pass_cap_s), base = num(t.elapsed_s);
    const dur = cap ?? least;
    if (dur == null || base == null) return null;
    const ticking = testing() && !S.stale;
    // without a signal the countdown stops where it stood when the signal was lost
    const upTo = S.stale && testing() ? Math.max(S.statusPerf, S.stalePerf) : performance.now();
    const el = Math.min(dur, base + (ticking || S.stale ? (upTo - S.statusPerf) / 1000 : 0));
    return { left: dur - el, el, dur, full: cap != null };
  }
  if (isObj(s.wait)) {
    const until = num(s.wait.until_at);
    if (until == null) return { left: null };
    const now = S.stale ? S.lastData + S.skew + Math.max(0, S.stalePerf - S.statusPerf) : serverNow();
    return { left: Math.max(0, (until - now) / 1000) };
  }
  return null;
}

/** The tuner runs tests: a session's, or one the owner started himself. */
const testing = () => daemonState() === 'running' || daemonState() === 'checking';

function renderTop() {
  const [label, tone] = stateInfo();
  const d = obj(S.status?.daemon);
  const top = $('#top-state');
  // the time beside the state is the running test's, and says so
  setText($('#top-state-text'), isObj(S.status?.test) && daemonState() !== 'checking' ? `${label} · test` : label);
  setAttr(top, 'data-tone', tone || null);
  setAttr(top, 'data-live', testing() && !S.stale ? 'true' : null);
  const since = num(d.since_at);
  setAttr(top, 'title', since != null ? `since ${fmtTime(since)}` : null);
  show($('#top-sim'), d.simulate === true);
  renderClock();

  const { cpu: model, bios } = sheetMachine();
  setText($('#side-machine'), [model, bios && `BIOS ${bios}`].filter(Boolean).join(' · '));
  setText($('#side-version'), d.version ? `zencurved ${str(d.version)}` : '');
}

/** The countdowns: top bar, hero, document title. Runs every second and on every status. */
function renderClock() {
  const r = remaining();
  const left = r && r.left != null ? fmtClock(Math.ceil(r.left)) : '';
  setText($('#top-state-time'), left);
  const s = S.status ?? {};
  const t = isObj(s.test) ? s.test : null, w = !t && isObj(s.wait) ? s.wait : null;
  document.title = S.status ? `${stateInfo()[0]}${left ? `${t && daemonState() !== 'checking' ? ', test' : ''} ${left}` : ''} · zencurve` : 'zencurve';
  if (!t && !w) return;
  const numEl = $('#stat-b-num');
  setText(numEl, r?.left == null ? (w ? '∞' : '—') : left);
  setAttr(numEl, 'data-long', left.length > 5 ? 'true' : null);
  if (t) {
    setText($('#stat-b-sub'), r?.full ? `${fmtClock(r.el)} so far, until one full pass`
      : r ? `${fmtClock(r.el)} of ${fmtClock(r.dur)}` : `of ${fmtClock(num(t.duration_s))}`);
    const bar = $('#test-progress'), fill = bar.firstElementChild;
    const p = r && r.dur > 0 ? r.el / r.dur : null;
    setAttr(bar, 'data-indeterminate', p == null ? 'true' : null);
    setAttr(bar, 'aria-valuenow', p == null ? null : Math.round(p * 100));
    if (p != null) {
      const id = str(t.id);
      if (bar.dataset.test !== id) { // a new test starts at zero without sweeping back
        bar.dataset.test = id;
        fill.style.transition = 'none';
        fill.style.setProperty('--p', p.toFixed(4));
        void fill.offsetWidth;
        fill.style.transition = '';
      } else fill.style.setProperty('--p', p.toFixed(4));
    }
  } else {
    setText($('#stat-b-sub'), r?.left == null ? 'no end time given' : powerOffGrace() ? 'then the machine powers off' : 'then the next test starts');
  }
}

function renderConn() {
  const map = { live: ['Live', 'ok'], polling: [streamBusy ? 'Polling: stream busy' : 'Polling', 'warn'], reconnecting: ['Reconnecting', 'wait'], connecting: ['Connecting', 'wait'] };
  const [label, tone] = S.stale ? ['Offline', 'bad'] : map[S.conn] ?? [S.conn, 'warn'];
  setText($('#conn-text'), label);
  setAttr($('#conn'), 'data-tone', tone);
  setAttr($('#conn'), 'title', S.conn === 'polling' && !S.stale ? `No live stream: status is fetched every ${pollEvery / 1000} s` : null);
  document.body.dataset.conn = S.stale ? 'offline' : S.conn;
  show($('#conn'), !!S.status || !S.stale); // never reached: the state beside it already says "Offline"
}

function renderStale() {
  setAttr(document.body, 'data-stale', S.stale ? 'true' : null);
  show($('#stale'), S.stale);
  if (S.stale) {
    setText($('#stale-text'), wrongHost ? `The tuner refused this address: ${wrongHost}`
      : S.lastData
        ? `No signal for ${fmtDur((Date.now() - S.lastData) / 1000)}. This is the last data received; the tuner may still be running. Retrying…`
        : 'Cannot reach the tuner. Retrying…');
  }
  if (!S.status) renderTop();
  renderConn();
  scopeKick();
}

// ---- notices: every stop keeps its reason on screen (I8)

function renderNotices() {
  const s = S.status ?? {}, sess = session(), st = daemonState();
  const items = [];
  // `fold`: said for information, not the reason of a stop. Such a notice shrinks to its
  // headline while another notice is on screen, so the one that blocks stays in view.
  const question = machineQuestion(); // blocks start and resume until the owner answers
  if (question) items.push(question);
  if (isRefused()) {
    items.push({ tone: 'warn', head: 'The tuner did not accept this device', link: ['#/settings/devices', 'Open Devices'],
      text: 'A control from this device was answered with “not paired”. Its key is kept. Controls are off here until the tuner accepts it again or you pair again.' });
  } else if (!isPaired()) {
    items.push({ tone: 'quiet', fold: true, head: 'Read-only: this device is not paired', text: 'It can watch. Every control needs a paired device.', link: ['#/pair', 'Pair this device'] });
  }
  if (S.homeScreenHint && isPaired()) {
    items.push({ tone: 'quiet', head: 'Adding this to your home screen?', text: 'The installed app pairs separately: scan the code again from inside it.',
      close: () => { S.homeScreenHint = false; renderNotices(); } });
  }
  items.push(...fanAlerts()); // a stopped pump is the reason the session paused; a blind curve runs at 100 % (I8)
  const own = checkNotice(); // a test of the owner's own that ended while nobody watched it: a crash above all
  if (own) items.push(own);
  if (streamBusy && !S.stale) {
    items.push({ tone: 'quiet', fold: true, head: 'Live stream busy', text: `The tuner already serves its maximum of live viewers. This page fetches the status every ${POLL_BUSY_MS / 1000} s instead and keeps retrying the stream.` });
  }
  if (sess && sessionStopped()) {
    items.push({ tone: 'warn', head: `Session ${str(sess.id)} was stopped`,
      text: `${typo(sess.status_reason) || 'No reason was recorded.'}${arr(s.cores).length ? ' Every core is back at its stock offset; its values are not final.' : ''}` });
  }
  const dreason = str(obj(s.daemon).reason);
  for (const [head, text] of [['Why the session is where it is', str(sess?.reason)], ['Why the session is in this state', sessionStopped() ? '' : str(sess?.status_reason)]]) {
    // the hero already shows daemon.reason and, for a finished session, session.reason
    if (text && text !== dreason && !(st === 'complete' && text === str(sess?.reason)) && !items.some((i) => i.raw === text)) {
      items.push({ tone: 'warn', head, text: typo(text), raw: text });
    }
  }
  if (sess && sess.validation_dirty === true && !sessionStopped() && st !== 'complete') {
    items.push({ tone: 'quiet', fold: true, head: 'Validation runs again from its first stage', text: 'An offset changed after validation began: a full clean validation pass is still to run before any value is final.' });
  }
  const failed = arr(s.tools).filter((t) => isObj(t) && t.state === 'failed');
  if (failed.length && st !== 'fetching_tools') {
    items.push({ tone: 'warn', fold: true, head: 'A stress tool failed to install', text: failed.map((t) => `${str(t.name)}: ${typo(t.error) || 'no details'}`).join(' · ') });
  }
  const sup = obj(s.supervisor);
  if (sup.lost === true) {
    items.push({ tone: 'warn', fold: true, head: 'The supervisor is gone', text: `Its port vanished: no cold power cycle can rescue a hang until it is back.${sup.armed === true ? ' It may still be armed and power the PC on by itself.' : ''}` });
  }
  if (restartedAt && Date.now() - restartedAt < 10 * 60 * 1000) {
    items.push({ tone: 'quiet', fold: true, head: `The tuner restarted at ${fmtTime(restartedAt + S.skew)}`, text: 'This page reconnected to a new start of the tuner. What happened to a running session or test is in the Log.', link: ['#/log', 'Open the Log'],
      close: () => { restartedAt = 0; renderNotices(); } }); // also cleared by opening the Log (route)
  }
  const box = $('#notices');
  const gate = generalGate();
  const key = JSON.stringify([items, gate]);
  if (box.dataset.key === key) return;
  box.dataset.key = key;
  const alone = items.length === 1;
  box.replaceChildren(...items.map((n) => {
    if (n.choices) return h('div', { class: 'notice', 'data-tone': n.tone }, noticeBody(n, gate));
    const link = n.link ? h('a', { class: 'btn btn--sm', href: n.link[0] }, n.link[1]) : '';
    const close = n.close ? h('button', { type: 'button', class: 'btn btn--ghost btn--icon btn--sm notice__close', 'aria-label': `Dismiss: ${n.head}`, onclick: n.close }, icon(ICON_CLOSE)) : '';
    if (n.fold && !alone) {
      return h('details', { class: 'notice notice--fold disc', 'data-tone': n.tone },
        h('summary', {}, h('strong', { class: 'notice__head' }, n.head), link, close), h('p', { class: 'notice__text' }, n.text));
    }
    return h('div', { class: 'notice', 'data-tone': n.tone }, h('div', { class: `notice__row${close && !link ? ' notice__row--close' : ''}` },
      h('div', {}, h('strong', { class: 'notice__head' }, n.head), h('p', { class: 'notice__text' }, n.text)),
      link && close ? h('div', { class: 'notice__ctl' }, link, close) : link || close));
  }));
}

// ---- hero: the current test, or what the tuner is doing instead

const IDLE_TEXT = {
  starting: ['Starting', 'The tuner is starting…'],
  fetching_tools: ['Fetching stress tools', 'A session can start once every tool is downloaded and verified.'],
  idle: ['Idle', 'No session runs. Start tunes every core with the saved tuner config.'],
  running: ['Planning the next test…', ''],
  waiting: ['Waiting', ''],
  paused: ['Paused', 'No test runs.'],
  quarantined: ['Quarantined', 'No test runs until you resume or stop.'],
  checking: ['Your test is starting…', ''],
  complete: ['Complete: validated', 'Every validation stage passed in one clean pass. The values on the BIOS entry sheet are final.'],
  error: ['Cannot operate', 'The tuner gave no reason.'],
};

function renderHero() {
  const s = S.status ?? {}, st = daemonState(), sess = session();
  const hero = $('#hero');
  const t = isObj(s.test) ? s.test : null, w = !t && isObj(s.wait) ? s.wait : null;
  const grace = !!w && powerOffGrace();
  const [, tone] = stateInfo();
  const reason = typo(obj(s.daemon).reason);
  // Two layouts. A test or a countdown: numbers of a fixed height, the buttons, then the
  // test in the tuner's words. Anything else: the state and its reason, then the buttons.
  const now = !!(t || w);
  let kicker = 'Tuner', title = '', sub = '', heroTone = '';
  if (!S.status) {
    title = 'Waiting for the tuner…';
  } else if (t) {
    kicker = 'Current test';
  } else if (grace) {
    kicker = 'Power off when finished';
  } else if (w) {
    kicker = st === 'waiting' ? 'Cooling down' : 'Waiting';
  } else {
    [title, sub] = IDLE_TEXT[st] ?? [stateInfo()[0], ''];
    if (st === 'fetching_tools' && waitingForNetwork()) {
      [title, sub] = ['Waiting for the network', 'The tuner PC has no network connection yet, so the stress tools cannot be downloaded. Check its network cable; the download starts by itself.'];
    }
    heroTone = tone === 'wait' || tone === 'ok' ? '' : tone;
    const contra = contradicted();
    if (st === 'complete' && !valuesFinal()) {
      title = 'Finished, not validated';
      sub = `${typo(sess?.reason) || 'Not every core passed every validation stage.'} The values stay provisional: do not enter them in the BIOS as final.`;
      heroTone = 'warn';
    } else if (st === 'complete' && contra.size) {
      // validation passed, but a test run since failed a value on the sheet: that value is not final (round L)
      const cores = [...contra.keys()].sort((a, b) => a - b);
      title = 'Complete, but not final';
      sub = cores.length === 1 ? contradictionText(cores[0], contra.get(cores[0]))
        : `Not final: ${contradictedHead(cores)} at their values on the BIOS entry sheet. Validate again before entering them in the BIOS.`;
      heroTone = 'warn';
    } else if (st === 'idle' && sess && sessionStopped()) {
      sub = 'The last session was stopped. Start begins a new one with the saved tuner config.';
    } else if ((st === 'paused' || st === 'quarantined' || st === 'error') && reason) {
      sub = reason; // the reason is the headline's body, never a footnote (I8)
    }
  }
  setText($('#hero-kicker'), kicker);
  setText($('#hero-title'), title);
  setText($('#hero-sub'), sub);
  setAttr(hero, 'data-tone', heroTone || null);
  show($('#hero-say'), !now);
  show($('#hero-now'), now);
  show($('#hero-test'), now);

  const phase = $('#hero-phase');
  const ptext = st === 'checking' ? 'Your test' : sess ? `Session ${str(sess.id) || '?'}${sessionStopped() ? ', stopped' : ''}` : '';
  setText($('#hero-phase-text'), ptext);
  setAttr(phase, 'data-tone', st === 'checking' || (sess && !sessionStopped()) ? tone || null : null);
  setAttr(phase, 'data-live', testing() && !S.stale ? 'true' : null);
  show(phase, !!ptext);
  const line = sessionLine();
  setText($('#hero-session'), line);
  show($('#hero-session'), !!line);

  show($('#stat-a'), !!t);
  setAttr($('#test-progress'), 'data-off', t ? null : 'true');
  const cap = t ? num(t.freq_cap_mhz) : null;
  const capEl = $('#test-cap');
  show(capEl, cap != null);
  if (cap != null && capEl.dataset.v !== String(cap)) {
    capEl.dataset.v = String(cap);
    capEl.replaceChildren('Frequency capped at ', h('b', { class: 'num' }, `${Math.round(cap)} MHz`), ': this test probes a point below the top of the voltage/frequency curve.');
  }
  const coBox = $('#test-co');
  let showMap = false;
  if (t) {
    const stressed = arr(t.stressed).map(num).filter((c) => c != null);
    const co = obj(t.co);
    const single = stressed.length === 1;
    // a benchmark measures, it does not probe an offset
    setText($('#stat-a-label'), !single ? 'Cores under load' : str(obj(t.workload).kind) === 'bench' ? 'Offset of this core' : 'Offset under test');
    setText($('#stat-a-num'), single ? fmtOff(co[String(stressed[0])]) : String(stressed.length || '—'));
    setText($('#stat-a-sub'), single ? `Core ${stressed[0]}` : stressed.length ? `Cores ${coreRanges(stressed)}` : '');
    setText($('#stat-b-label'), num(t.full_pass_cap_s) != null ? 'Ends at the latest in' : 'This test ends in');
    // The tuner's own words for the test (docs/api.md: `test.label` is written for people).
    setText($('#test-label'), typo(t.label) || 'A test runs');
    setText($('#test-sub'), workloadText(t.workload));
    // the offsets a multi-core test runs with; nothing to show while every one of them is 0
    const entries = Object.entries(co).map(([k, v]) => [Number(k), num(v)]).filter(([k]) => Number.isFinite(k)).sort((a, b) => a[0] - b[0]);
    showMap = !single && entries.length > 0 && entries.length <= 32 && entries.some(([, v]) => v != null && v !== 0);
    const key = showMap ? JSON.stringify([entries, stressed]) : '';
    if (coBox.dataset.key !== key) {
      coBox.dataset.key = key;
      const on = new Set(stressed);
      coBox.replaceChildren(...(showMap ? entries.map(([k, v]) => h('li', { class: on.has(k) ? 'on' : '', 'aria-label': `Core ${k}: ${fmtOff(v)}` }, String(k), h('b', {}, fmtOff(v)))) : []));
    }
  } else if (w) {
    setText($('#stat-b-label'), grace ? 'Powering off in' : 'Next test in');
    setText($('#test-label'), grace ? (valuesFinal() && !contradicted().size ? 'The session is complete and validated' : 'The session is finished') : st === 'waiting' ? 'Cooling down between tests' : 'Waiting');
    setText($('#test-sub'), grace ? 'Its results stay saved on the stick.' : typo(w.reason));
  }
  show($('#test-co-box'), showMap);
  const tools = arr(s.tools).filter(isObj);
  show($('#hero-tools'), !now && (st === 'fetching_tools' || (st === 'starting' && tools.some((x) => x.state !== 'verified'))));
  renderClock();
}

// ---- session controls: one contextual primary action; Stop, on hold, only while a session can be stopped

const DONE = {
  start: (d) => `Session ${num(d.session_id) ?? ''} started.`, pause: 'Paused. The interrupted test is planned again on resume.',
  resume: 'Resumed.', stop: 'Session stopped. Every core is back at its stock offset.',
  'cancel-poweroff': 'Power off cancelled. The machine stays on.',
};

// The reason the tuner gives for a pause the owner asked for (zencurved's own sentence; the
// API has no field for who paused). Any other reason gets the fix-the-cause hint.
const OWNER_PAUSE = 'Paused by the owner.';

/** `main` is the mint button, an action or a link; `side` an outlined hold under it. */
function controlsModel() {
  const st = daemonState();
  if (powerOffGrace()) return { main: { label: 'Cancel power off', action: 'cancel-poweroff' }, hint: 'Cancel keeps the machine on.' };
  // the tuner answers 409 to start and resume until the CPU question is answered
  const ask = machineUndecided() ? 'Answer “Is this still the same CPU?” first.' : '';
  const start = (label) => ({ label, action: 'start', off: ask });
  switch (st) {
    case 'running':
      return { main: { label: 'Pause', action: 'pause' }, hint: 'Pause cancels the running test; it is planned again on resume.' };
    case 'waiting':
      return { main: { label: 'Pause', action: 'pause' }, hint: 'The tuner waits between two tests.' };
    case 'paused': case 'quarantined':
      return { main: { label: 'Resume', action: 'resume', off: ask },
        hint: st === 'paused' && str(obj(S.status?.daemon).reason) === OWNER_PAUSE
          ? 'Resume continues the session. Stop ends it and puts every core back to its stock offset.'
          : 'Read the reason above and fix its cause before you resume. The session stays paused across a reboot. Stop ends it and puts every core back to its stock offset.' };
    case 'checking': // a test the owner started on "Run a test": it is watched and stopped there, and from here
      return { main: { label: 'Open the test', href: '#/results/test' }, side: { label: 'Hold to stop the test', action: 'stop-check' }, stack: true,
        hint: 'A test of your own runs. When it ends, every core has the value it had before.' };
    case 'idle':
      return { main: start('Start'), hint: 'Start runs a new session with the saved tuner config.' };
    case 'complete': // a new session replaces the sheet of this one: never one tap away, in either outcome
      return { main: { label: 'Open the BIOS entry sheet', href: '#/results' }, side: start('Hold to start a new session'), stack: true,
        hint: valuesFinal() ? 'A new session replaces these values on the BIOS entry sheet; they stay in the history.'
          : 'This session’s values stay provisional. A new session replaces them on the BIOS entry sheet; they stay in the history.' };
    case 'starting': return { main: { label: 'Start', action: 'start', off: 'The tuner is starting.' } };
    case 'fetching_tools': return { main: { label: 'Start', action: 'start', off: waitingForNetwork()
      ? 'Start is available once the tuner PC has a network connection and every stress tool is downloaded.'
      : 'Start is available once every stress tool is downloaded and verified.' } };
    case 'error': return { main: { label: 'Start', action: 'start', off: 'The tuner cannot operate until the reason above is fixed.' } };
    default: return { main: { label: 'Start', action: 'start', off: S.status ? 'The tuner reports a state this page does not know.' : 'Waiting for the tuner…' } };
  }
}

function renderControls() {
  const st = daemonState();
  const m = controlsModel(), gate = generalGate();
  const slot = (btn, link, x) => {
    show(btn, !!x?.action);
    show(link, !!x?.href);
    if (x?.action) {
      setText(btn.querySelector('.btn__label') ?? btn, x.label);
      btn.dataset.action = x.action;
      btn.disabled = !!gate || !!x.off || busy;
    } else if (x?.href) {
      setText(link, x.label);
      setAttr(link, 'href', x.href);
    }
  };
  slot($('#primary'), $('#primary-link'), m.main);
  const side = $('#secondary');
  show(side, !!m.side);
  if (m.side) {
    setText($('.btn__label', side), m.side.label);
    side.dataset.action = m.side.action;
    side.disabled = !!gate || !!m.side.off || busy;
  }
  // Stop exists only while there is a session to stop: no dead button in the other states.
  const canStop = !!session() && !sessionStopped() && ['running', 'waiting', 'paused', 'quarantined'].includes(st) && !powerOffGrace();
  const stop = $('#stop');
  show(stop, canStop);
  stop.disabled = !!gate || busy;
  setAttr($('#hero-buttons'), 'data-stack', m.stack ? 'true' : null);
  setWhy($('#ctl-why'), gate || m.main.off || m.side?.off || m.hint || '');
  renderPowerToggle();
}

async function runAction(action) {
  const m = controlsModel();
  const x = [m.main, m.side].find((c) => c?.action === action);
  if (busy || generalGate() || !x || x.off) return;
  busy = true;
  renderControls();
  if (action === 'cancel-poweroff') await command('POST', '/api/session/options', { poweroff_when_done: false }, DONE[action]);
  else if (action === 'stop-check') await stopCheck();
  else await command('POST', `/api/session/${action}`, {}, DONE[action]);
  busy = false;
  renderControls();
  refreshStatus();
}

async function runStop() {
  if (busy) return;
  busy = true;
  renderControls();
  await command('POST', '/api/session/stop', {}, DONE.stop);
  busy = false;
  renderControls();
  refreshStatus();
}

// ---- power off when finished, reboot, power off

function optionGate() {
  const gate = generalGate();
  if (gate) return gate;
  if (sessionLive() || powerOffGrace()) return '';
  return 'This switch belongs to a session: it can be set while one runs, waits or is paused.';
}

function renderPowerToggle() {
  const on = session()?.poweroff_when_done === true && !sessionStopped();
  const gate = optionGate();
  for (const id of ['#poweroff', '#poweroff2']) {
    const el = $(id);
    if (!toggling) el.checked = on;
    el.disabled = !!gate || toggling;
  }
  setWhy($('#poweroff2-why'), gate);
  setWhy($('#poweroff-why'), generalGate() ? '' : gate); // the line under the buttons already gives the general reason
}

let toggling = false;
async function setPowerOff(value) {
  toggling = true;
  renderPowerToggle();
  await command('POST', '/api/session/options', { poweroff_when_done: value },
    value ? 'The machine powers off when this session completes.' : 'Power off when finished is off.');
  toggling = false;
  await refreshStatus();
  renderPowerToggle();
}

function renderPower() {
  const gate = generalGate();
  const why = gate || (daemonState() === 'starting' ? 'The tuner is still starting.' : '');
  for (const b of $$('[data-power]')) b.disabled = !!why || busy;
  setWhy($('#power-why'), why);
  // restart into BIOS: only where the firmware offers it (EFI OsIndications), else disabled with the reason
  const fw = obj(S.system).firmware_setup === true;
  const fwWhy = !S.system ? '' : fw ? '' : 'This machine’s firmware does not offer a restart straight into its setup: restart and press its setup key (often Del or F2) instead.';
  if (!fw) $('#pw-bios').disabled = true;
  setWhy($('#bios-why'), why ? '' : fwWhy);
  cfg?.gate();
}

async function runPower(action) {
  if (busy) return;
  busy = true;
  renderPower();
  await command('POST', '/api/power', { action }, action === 'reboot'
    ? 'Reboot requested. A running session is paused and stays paused; this page reconnects when the tuner is back.'
    : action === 'firmware' ? 'Restart into BIOS requested. A running session is paused and stays paused until you resume it after the next boot.'
    : 'Power off requested. A running session is paused and stays paused until you resume it after the next boot.');
  busy = false;
  renderPower();
  refreshStatus();
}

// ---- "Validate again": a finished session's values tested again from the hardening tiers with the current list,
// one full pass each, then every validation stage; a new session, the old sheet stays in the history (round L)

let vaBusy = false;
const VA = { show: false, n: 0, notFinal: false }; // from the sheet: whether the row belongs there, how many values it tests

// `validate_again_s` is null wherever the tuner refuses for good; through passing states (a test run, the power-off
// countdown, a power action, the tools still downloading) it keeps its number and the button waits here
function validateAgainGate() {
  const st = daemonState();
  return generalGate() || (st === 'checking' ? 'A test run is under way: stop it first.' : '')
    || (powerOffGrace() ? 'The machine is about to power off.' : '')
    || (st === 'starting' ? 'The tuner is still starting.' : st === 'fetching_tools' ? 'The stress tools are still being downloaded and checked.' : '')
    || (machineUndecided() ? 'Answer “Is this still the same CPU?” on Status first.' : '') || (vaBusy || busy ? true : '');
}

/** The sheet's "Validate again" row: what it does, and how long the tuner expects it to take. */
function renderValidateAgain() {
  // `validate_again_s` is null wherever the tuner would refuse (a session open, stopped mid-search, …): no row then
  const est = num(session()?.validate_again_s), on = VA.show && est != null;
  show($('#vagain-row'), on);
  show($('#results-act'), on && VA.notFinal);
  if (!on) return;
  setText($('#vagain-desc'), `Tests the ${VA.n === 1 ? 'value' : `${VA.n} values`} on this sheet again as a new session with the current list of tests: each core goes through hardening again from its value (Prime95 and y-cruncher until one full pass each), then the whole validation and the tuned benchmark run. A core that fails is backed off, as in any session: a value can only stay or become less aggressive. The values are final only after one clean pass; this sheet stays in the history. About ${fmtDur(est)}.`);
  const gate = validateAgainGate();
  $('#vagain-start').disabled = !!gate;
  setWhy($('#vagain-why'), gate === true ? '' : gate);
}

async function validateAgain() {
  if (validateAgainGate() || !VA.show || num(session()?.validate_again_s) == null) return;
  vaBusy = true;
  renderValidateAgain();
  await command('POST', '/api/session/validate-again', {},
    (d) => `Validation runs again as session ${num(d.session_id) ?? ''}. Its progress is on Status; this sheet stays in the history.`);
  vaBusy = false;
  await refreshStatus();
  queueResults(0);
  renderValidateAgain();
}

// ---- "Check performance again": the tuned benchmark and the clock check on a completed session

let recheckBusy = false;
async function recheckPerformance() {
  if (recheckBusy) return;
  recheckBusy = true;
  renderResults();
  await command('POST', '/api/session/check-performance', {}, 'The performance check runs: the tuned benchmark first. Its progress is on Status.');
  recheckBusy = false;
  await refreshStatus();
  queueResults(0);
}

// ---- the stock check: once per machine, until the owner asks for it again

let stockBusy = false;
function renderStockCheck() {
  const sc = obj(S.status?.machine).stock_check, passed = isObj(sc);
  const c = obj(obj(S.cfg).config);
  const secs = (num(c.preflight_memory_seconds) ?? 0) + (num(c.preflight_cpu_seconds) ?? 0);
  const long = secs >= 90 ? ` (about ${Math.round(secs / 60)} min)` : secs > 0 ? ` (about ${Math.round(secs)} s)` : '';
  setText($('#stock-desc'), !S.status ? '' : passed
    ? `Passed ${fmtDateTime(sc.passed_at)}: this PC is stable at its stock settings. A new session skips the check${long} and the stock benchmark, and starts with the search. A BIOS update or another memory speed makes it run again by itself.`
    : `Not passed on this machine with its present BIOS and memory settings, so the next session starts with it${long}: memory and all-core load at stock, then the stock benchmark.`);
  const gate = generalGate();
  const btn = $('#stock-forget');
  show(btn, passed);
  btn.disabled = !!gate || stockBusy;
  setWhy($('#stock-why'), passed ? gate : '');
}

async function forgetStockCheck() {
  if (stockBusy) return;
  stockBusy = true;
  renderStockCheck();
  await command('DELETE', '/api/machine/stock-check', undefined, 'The stock check runs again when the next session starts.');
  stockBusy = false;
  await refreshStatus();
  renderStockCheck();
}

// ---- telemetry numerals (the traces are scope.js)

function renderTelemetry() {
  const t = obj(S.status?.telemetry);
  const span = scopeWindow();
  const from = S.samples.length ? S.samples[S.samples.length - 1].at - span : 0;
  const win = S.samples.filter((x) => x.at >= from);
  // each band's scale: the highest value of the window above the lowest, beside the trace
  const scale = (el, known, get, digits, getHi = get) => {
    let lo = Infinity, hi = -Infinity;
    for (const x of win) {
      const v = get(x), m = getHi(x);
      if (v != null && v < lo) lo = v;
      if (m != null && m > hi) hi = m;
    }
    const a = el.children[0], b = el.children[1];
    const note = !known && S.status ? 'no sensor' : '';
    setAttr(el, 'data-note', note ? '' : null);
    setText(a, note || (lo === Infinity ? '' : hi.toFixed(digits)));
    setText(b, note || lo === Infinity ? '' : lo.toFixed(digits));
  };
  const tctl = num(t.tctl_c), power = num(t.package_w), last = S.samples[S.samples.length - 1];
  setText($('#t-tctl'), fmtNum(tctl, 1));
  scale($('#t-tctl-range'), tctl != null, (x) => x.tctl, 1, (x) => x.tmax);
  setText($('#t-power'), fmtNum(power, power != null && power >= 100 ? 0 : 1));
  scale($('#t-power-range'), power != null, (x) => x.w, 0);
  setText($('#t-clock'), fmtNum(last?.clk, 0));
  scale($('#t-clock-range'), last?.clk != null, (x) => x.clk, 0);
  const stressed = arr(obj(S.status?.test).stressed);
  // every label fits the column beside the trace (the longest is "Package power")
  const clockEl = $('#t-clock-label');
  setText(clockEl, stressed.length === 1 ? `Core ${str(stressed[0])} clock` : 'Fastest core');
  setAttr(clockEl, 'title', stressed.length > 1 ? 'The fastest of the cores under load' : null);
  setText($('#t-vcore'), fmtNum(t.vcore_v, 3));
  setText($('#tele-age'), S.stale && S.lastData ? `No signal: these are the values of ${fmtDur((Date.now() - S.lastData) / 1000)} ago.` : '');
}

function toolItem(t) {
  const state = str(t.state).replace(/_/g, ' ') || 'unknown', p = num(t.progress);
  const name = str(t.name) || 'tool';
  const tone = state === 'verified' ? 'ok' : state === 'failed' ? 'bad' : state === 'downloading' || state === 'waiting for network' ? 'wait' : null;
  const bar = h('div', { class: 'progress', role: 'progressbar', 'aria-label': `${name} download`, 'aria-valuenow': p == null ? null : Math.round(p * 100) }, h('i'));
  if (p != null) bar.firstElementChild.style.setProperty('--p', p.toFixed(3));
  else bar.dataset.indeterminate = 'true';
  return h('li', { class: 'tool' },
    h('span', { class: 'tool__name' }, name, h('small', {}, str(t.version))),
    h('span', { class: 'status', 'data-tone': tone }, h('i', { class: 'status__dot' }),
      h('span', { class: state === 'downloading' ? 'num' : null }, state === 'downloading' && p != null ? `${Math.round(p * 100)} %` : state)),
    state === 'downloading' ? bar : '',
    t.error ? h('p', { class: 'tool__err' }, str(t.error)) : '');
}

let toolsKey = null;
function renderTools() {
  const tools = arr(S.status?.tools).filter(isObj);
  const key = JSON.stringify(tools.map((t) => [t.name, t.version, t.state, num(t.progress) == null ? null : Math.round(t.progress * 100), t.error]));
  if (key === toolsKey) return;
  toolsKey = key;
  for (const ul of [$('#hero-tools'), $('#system-tools')]) {
    ul.replaceChildren(...(tools.length ? tools.map(toolItem) : [h('li', { class: 'empty' }, 'No tool status reported.')]));
  }
}

function addressLink(a) {
  const host = a.includes(':') ? `[${a}]` : a;
  return /^[0-9a-fA-F.:]+$/.test(a) ? h('a', { href: `http://${host}/` }, a) : a;
}

let systemKey = null;
function renderSystem() {
  const sys = obj(S.system), s = S.status ?? {};
  const cpu = obj(sys.cpu), smu = obj(sys.smu), bios = obj(sys.bios), net = obj(sys.network);
  const d = obj(s.daemon), sup = obj(s.supervisor), wd = obj(s.watchdog), last = obj(sup.last);
  const cores = arr(cpu.cores).filter(isObj);
  const ccds = new Set(cores.map((c) => num(c.ccd)).filter((c) => c != null));
  const x3d = arr(cpu.x3d_ccds);
  const range = arr(smu.co_range);
  let supText = 'unknown';
  if (sup.lost === true) supText = `lost: its port vanished${sup.armed === true ? '; it may still be armed (a disarm is owed)' : ''}`;
  else if (sup.present === false) supText = 'none (optional ESP32 for cold power cycles)';
  else if (sup.present === true) {
    supText = `connected, ${sup.armed === true ? 'armed' : 'not armed'}`;
    if (isObj(sup.last)) supText += `; last action${num(last.at) != null ? ` ${fmtTime(last.at)}` : ''}: ${str(last.cause) || '?'} → ${str(last.outcome) || '?'}`;
  }
  const rows = [
    ['CPU', [str(cpu.model), cpu.generation ? `(${str(cpu.generation)})` : ''].filter(Boolean).join(' ')],
    ['Cores', cores.length ? `${cores.length} on ${ccds.size || '?'} CCD${ccds.size === 1 ? '' : 's'}${x3d.length ? `, X3D CCD ${x3d.join(', ')}` : ''}` : ''],
    ['SMU', str(smu.version)],
    ['CO range', range.length === 2 && num(range[0]) != null ? `${fmtOff(range[0])} … ${fmtOff(range[1])}` : ''],
    ['BIOS', [str(bios.vendor), str(bios.version), bios.date ? `(${str(bios.date)})` : ''].filter(Boolean).join(' ')],
    ['Board', str(bios.board)],
    ['Kernel', str(sys.kernel)],
    ['Boot id', str(sys.boot_id)],
    ['Host', str(net.hostname)],
    ['Addresses', arr(net.addresses).map(str).filter(Boolean)],
    ['Daemon', d.version ? `zencurved ${str(d.version)}${d.simulate === true ? ' (simulation)' : ''}` : ''],
    ['Supervisor', S.status ? supText : ''],
    ['Watchdog', wd.device ? `${str(wd.device)}, ${num(wd.timeout_s) ?? '?'} s timeout` : S.status ? 'none reported' : ''],
  ];
  const key = JSON.stringify(rows);
  if (key === systemKey) return;
  systemKey = key;
  $('#system-kv').replaceChildren(...rows.flatMap(([k, v]) => [h('dt', {}, k),
    h('dd', {}, Array.isArray(v) ? (v.length ? v.flatMap((a, i) => (i ? [', ', addressLink(a)] : [addressLink(a)])) : '—') : v || '—')]));
  setText($('#idx-system'), [str(cpu.model).replace(/^AMD /, ''), str(bios.version) && `BIOS ${str(bios.version)}`].filter(Boolean).join(' · ') || 'CPU, BIOS, stress tools, watchdog');
}

// ---- this device: how the page is shown here. On an iPhone the installed app and the
// Safari tab are laid out differently; these numbers say which one this is and whether the
// page reaches the whole screen.
function renderDevice() {
  const mode = ['fullscreen', 'standalone', 'minimal-ui'].find((m) => matchMedia(`(display-mode: ${m})`).matches);
  const installed = !!mode || navigator.standalone === true;
  const probe = h('div', { class: 'offscreen' });
  probe.style.padding = 'env(safe-area-inset-top, 0px) env(safe-area-inset-right, 0px) env(safe-area-inset-bottom, 0px) env(safe-area-inset-left, 0px)';
  document.body.append(probe);
  const cs = getComputedStyle(probe);
  const inset = ['Top', 'Right', 'Bottom', 'Left'].map((side) => Math.round(parseFloat(cs[`padding${side}`]) || 0));
  probe.remove();
  const page = document.body.getBoundingClientRect();
  const rows = [
    ['Interface', uiBuild ? `build ${uiBuild}${uiNewer ? `; the tuner now serves ${uiNewer}` : ''}` : ''],
    ['Opened as', installed ? `App on the home screen${mode ? ` (${mode})` : ''}` : 'Browser tab'],
    ['Page', `${Math.round(page.width)} × ${Math.round(page.height)}`],
    ['Window', `${window.innerWidth} × ${window.innerHeight}`],
    ['Screen', `${screen.width} × ${screen.height}`],
    ['Safe areas', inset.some(Boolean) ? `top ${inset[0]}, bottom ${inset[2]}${inset[1] || inset[3] ? `, left ${inset[3]}, right ${inset[1]}` : ''}` : 'none'],
  ];
  $('#device-kv').replaceChildren(...rows.filter(([, v]) => v).flatMap(([k, v]) => [h('dt', {}, k), h('dd', {}, v)]));
}

async function loadSystem() {
  try {
    const d = await getJSON('/api/system');
    if (!isObj(d)) return;
    const was = JSON.stringify(obj(S.system).machine);
    S.system = d;
    if (JSON.stringify(obj(d.machine)) !== was) { loadMachines(); renderSessionFilter(); queueSessions(); }
    if (S.view === 'pair') renderPairView(); // its link to the tuner's address comes from here
    scheduleRender();
  } catch { /* retried on reconnect and every 5 min */ }
}

// ------------------------------------------------------------------ results: the BIOS entry sheet

function resultsKey(s) {
  if (!isObj(s.session)) return 'none';
  // (the sheet is fetched again whenever anything it is made of changes)
  return JSON.stringify([s.session.id, s.session.status, obj(s.session.phase).kind, str(obj(s.daemon).state), s.session.bench ?? null,
    arr(s.cores).map((r) => (isObj(r) ? [r.core, r.best, r.phase, r.provisional] : 0))]);
}

function queueResults(delay = 250) {
  clearTimeout(R.timer);
  R.timer = setTimeout(refreshResults, delay);
}

// The last final sheet and the ticks are kept in this browser: the tuner is off while the
// owner types the values into the BIOS, and the open page is all that is left of it then.
function readStored(key) {
  try {
    const v = JSON.parse(store.get(key) || 'null');
    return isObj(v) ? v : null;
  } catch { return null; }
}
function saveTicks() {
  store.set(TICKS_KEY, R.entered.size ? JSON.stringify({ session: R.enteredKey, ticks: Object.fromEntries(R.entered) }) : null);
}

async function refreshResults() {
  const seq = ++R.seq;
  // Until the owner picks a margin, the tuner's own applies: the one its benchmark ran at.
  const margin = R.marginOwn ? `margin=${R.margin}` : '';
  const took = (d) => {
    const m = num(obj(d).margin);
    if (!R.marginOwn && m != null && m !== R.margin) { R.margin = clampMargin(m, R.margin); showMargin(); }
  };
  if (R.session != null) { // history: a past session's sheet, possibly another machine's
    try {
      // its benchmark is in the session's record
      const [d, rec] = await Promise.all([getJSON(`/api/results?${margin}${margin ? '&' : ''}session=${R.session}`), getJSON(`/api/sessions/${R.session}`).catch(() => null)]);
      if (seq !== R.seq) return;
      R.hist = isObj(d) ? d : null;
      R.histBench = obj(rec).bench ?? null;
      R.err = '';
      took(d);
    } catch (e) {
      if (seq !== R.seq) return;
      R.hist = null;
      R.err = e.status === 404 ? `Session ${R.session} has no results on this stick.` : `Could not load the results: ${e.message}`;
    }
    return renderResults();
  }
  const sid = num(session()?.id);
  if (sid == null) {
    S.results = null;
    R.err = '';
    return renderResults();
  }
  try {
    const d = await getJSON(`/api/results${margin ? `?${margin}` : ''}`);
    if (seq !== R.seq) return;
    S.results = isObj(d) ? d : null;
    R.err = '';
    took(d);
  } catch (e) {
    if (seq !== R.seq) return;
    // unreachable: what was received for this session stays on the sheet
    if (e.status != null || num(S.results?.session_id) !== sid) S.results = null;
    R.err = e.status === 404 || S.results ? '' : `Could not load the results: ${e.message}`;
  }
  renderResults();
  scheduleRender(); // "final" is decided by the results
}

/** The CPU and BIOS a sheet belongs to, short: what tells one copied sheet from another. */
function sheetMachine() {
  const sys = obj(S.system);
  return { cpu: str(obj(sys.cpu).model).replace(/^AMD /, '').replace(/ \d+-Cores? Processor$| Processor$/, ''), bios: str(obj(sys.bios).version) };
}

function renderResults() {
  const hist = R.session != null;
  const sess = session();
  let r = hist ? R.hist : S.results, copy = null;
  if (!hist && !r && S.stale && R.saved && (!sess || num(R.saved.results.session_id) === num(sess.id))) {
    copy = R.saved; // nothing in memory and no tuner: the copy this browser kept
    r = copy.results;
  }
  const state = $('#results-state'), body = $('#results-rows');
  const rows = arr(r?.cores).filter(isObj);
  show($('#sheet-head'), rows.length > 0);
  show($('#margin-row'), rows.length > 0);
  show($('#results-back'), hist);
  setText($('#results-title'), hist ? 'BIOS entry sheet: history' : 'BIOS entry sheet');
  setText($('#results-sub'), r ? `Curve Optimizer, per core · Session ${str(r.session_id)}` : hist ? `Curve Optimizer, per core · Session ${R.session}` : 'Curve Optimizer, per core');
  if (!r) {
    setAttr(state, 'data-tone', R.err ? 'bad' : 'quiet');
    setText($('#results-head'), R.err ? 'Results unavailable' : sess || hist ? 'Loading the results…' : 'No session yet');
    setText($('#results-why'), R.err || (sess || hist ? '' : 'The sheet fills in once a session runs. Values become final only after every validation stage passed.'));
    body.replaceChildren();
    R.text = '';
    $('#copy-results').disabled = true;
    for (const id of ['#results-entered', '#results-keep', '#results-text-box', '#results-perf', '#results-act']) show($(id), false);
    renderRecheck({ show: false, co: {} });
    VA.show = VA.notFinal = false;
    renderValidateAgain();
    return;
  }
  // History and the kept copy: `complete` of that sheet decides; another machine's values are never "for this BIOS".
  const mid = num(r.machine);
  const foreign = hist && mid != null && thisMachineId() != null && mid !== thisMachineId();
  const final = hist || copy ? r.complete === true && rows.length > 0 && rows.every((c) => c.provisional === false) : valuesFinal();
  const stopped = !hist && sessionStopped();
  const finished = !hist && str(obj(sess?.phase).kind) === 'complete';
  // A completed session whose values are measured again: every row is validated, but the session runs.
  const rechecking = !hist && !copy && !final && sessionLive() && str(obj(sess?.phase).kind) === 'validating'
    && rows.some((c) => num(c.recommended_bios) != null) && rows.every((c) => str(c.phase) === 'excluded' || c.provisional === false);
  // Values a test run failed since validation (docs/api.md `contradicted`, against the values this sheet shows): not
  // final whatever validation said, and the head never calls the sheet final while one is (round L).
  const contra = foreign ? new Map() : contradicted(rows), contraCores = [...contra.keys()].sort((a, b) => a - b);
  const notFinal = final && contraCores.length > 0;
  const withValues = rows.filter((c) => str(c.phase) !== 'excluded' && num(c.recommended_bios) != null);
  // "Validate again": the current session's sheet once it finished (completed, or stopped with values)
  VA.show = !hist && !copy && withValues.length > 0 && !sessionLive() && (finished || stopped);
  VA.n = withValues.length;
  VA.notFinal = notFinal;
  renderValidateAgain();
  if (foreign) {
    setAttr(state, 'data-tone', 'bad');
    setText($('#results-head'), 'History of another machine: not for this BIOS');
    setText($('#results-why'), `Session ${str(r.session_id)} ran on ${machineName(machineById(mid))}. These offsets belong to that machine’s CPU: do not enter them in this machine’s BIOS. ${final ? 'They were validated there.' : 'They were not validated there either.'}`);
  } else if (hist) {
    setAttr(state, 'data-tone', 'warn');
    setText($('#results-head'), `History: earlier session ${str(r.session_id)} of this machine`);
    setText($('#results-why'), `${final
      ? 'It completed validation then. A BIOS update or any hardware change since makes these values untested again.'
      : 'It did not complete validation: these values are provisional. Do not enter them in the BIOS.'} This is not the current session’s sheet.`);
  } else if (notFinal) {
    // validated, but a later test failed a value: that row is not final, and neither is the sheet
    const one = contraCores.length === 1;
    setAttr(state, 'data-tone', 'warn');
    setText($('#results-head'), `Not final: ${contradictedHead(contraCores)}`);
    setText($('#results-why'), `${copy ? `Stored copy from ${fmtDateTime(copy.at)}. ` : ''}Every validation stage passed, but ${contradictedHead(contraCores)} at ${one ? 'its value' : 'their values'} on this sheet. Validate again before entering ${one ? 'it' : 'them'} in the BIOS. The other values passed every validation stage.`);
  } else if (copy && final) {
    // from this browser's storage, with the tuner away: it says what it is and from when, in the quiet tone
    setAttr(state, 'data-tone', 'quiet');
    setText($('#results-head'), [`Stored copy from ${fmtDateTime(copy.at)}`, str(copy.cpu), `Session ${str(r.session_id)}`].filter(Boolean).join(' · '));
    setText($('#results-why'), 'This browser kept the final sheet of that session: every validation stage had passed in one clean pass. The tuner cannot be asked right now whether it is still the current one. Enter each value in the BIOS Curve Optimizer menu, per core. Tap a row to tick it off.');
  } else if (rechecking) {
    // validated values, measured again: they count as not final until the check has finished (I9)
    setAttr(state, 'data-tone', 'warn');
    setText($('#results-head'), 'Not final yet: the performance check is running');
    setText($('#results-why'), 'These values passed validation and are being measured again. One of them changes if its core turns out faster at a shallower offset. Wait for the check to finish before you enter them in the BIOS.');
  } else {
    setAttr(state, 'data-tone', final ? 'ok' : 'warn');
    setText($('#results-head'), final ? 'Final: validated' : stopped ? 'Provisional: the session was stopped' : finished ? 'Not validated: provisional' : 'Provisional: not final yet');
    setText($('#results-why'), final
      ? 'Every validation stage passed in one clean pass. Enter each value in the BIOS Curve Optimizer menu, per core. Tap a row to tick it off.'
      : stopped
        ? `${typo(sess?.status_reason) || 'It was stopped before validation completed.'} Do not enter these values in the BIOS.`
        : finished
          ? `The session finished without a complete validation. ${typo(sess?.reason)} Do not enter these values in the BIOS as final values.`
          : 'Values can still change until the session completes every validation stage. Do not enter them in the BIOS yet.');
  }
  // What the owner needs before the tuner goes away, and what is on screen once it has.
  const keep = $('#results-keep');
  show(keep, !hist && final);
  if (!hist && final) {
    setText(keep, copy ? 'The tuner is unreachable, as it is while the PC is in its BIOS. The sheet and your ticks are kept in this browser.'
      : S.stale ? 'The tuner is unreachable, as it is while the PC is in its BIOS. This is the sheet as it was received; it and your ticks stay here while this page stays open.'
        : 'Before you reboot into the BIOS: copy this sheet or keep this page open. The tuner is off while you are in the BIOS, and a page that is reloaded then shows nothing. An open page keeps the sheet and your ticks.');
    if (!copy && !S.stale) {
      R.saved = { at: Date.now(), results: r, bench: sess?.bench ?? null, ...sheetMachine() };
      store.set(SHEET_KEY, JSON.stringify(R.saved));
    }
  }
  // Performance: the benchmark of the session this sheet belongs to.
  const bench = hist ? R.histBench : copy ? copy.bench : sess?.bench;
  const sheetMargin = num(r.margin) ?? R.margin;
  // "Check performance again": on the current session's final sheet, when there is a stock run to compare with.
  // How long it takes follows from the benchmark lengths the tuner reports (its saved config).
  let recheck = null;
  if (!hist && !copy && final && isObj(obj(bench).stock)) {
    const c = obj(obj(S.cfg).config), all = num(c.bench_all_core_seconds), one = num(c.bench_single_core_seconds);
    const tuned = rows.filter((x) => num(x.recommended_bios) != null).length;
    recheck = { off: generalGate() || (S.stale ? 'No connection to the tuner right now.' : '')
      || (daemonState() === 'checking' ? 'A test run is under way: stop it first.' : '') || (recheckBusy ? true : ''),
      seconds: all != null && one != null ? all + tuned * one : null, perCore: one != null ? 4 * one : null }; // a clock check: 4 runs of a core alone
  }
  renderPerformance($('#results-perf'), rows.length ? bench : null,
    { sheetMargin, final, running: !hist && !copy && sessionLive() && !finished, rechecking, cores: rows.map((x) => ({ core: x.core, perf: x.perf ?? null })), recheck }, recheckPerformance);
  // "Recheck these values" (check.js): the values this sheet shows, at the margin it shows, under zencurve's own load
  renderRecheck({ show: !hist && !copy && final && rows.length > 0,
    co: Object.fromEntries(rows.filter((x) => str(x.phase) !== 'excluded' && num(x.recommended_bios) != null).map((x) => [String(x.core), x.recommended_bios])) });
  const tunedAt = num(obj(bench).margin); // counts, as the stepper beside it
  // A value a test run capped past 0 (failed at 0 or above) moves on from there, further toward safety: its note says why
  const pastZero = rows.some((x) => {
    const v = num(x.validated), rec = num(x.recommended_bios);
    return /\bCapped:/.test(str(x.note)) && v != null && rec != null && v !== 0 && Math.sign(rec) === Math.sign(v) && Math.abs(rec) > Math.abs(v);
  });
  setText($('#margin-desc'), `Counts each validated offset moves toward safety: toward 0, never past it.${pastZero ? ' A value a test run capped past 0 moves on from there; its note says why.' : ''}${isObj(obj(bench).tuned) && tunedAt != null ? ` The tuned benchmark ran at ${tunedAt}.` : ''}`);
  // The text that is copied says what it is in its first line; the tuner marks each provisional value in its own.
  const sid = str(r.session_id);
  // the current session's sheet names its CPU and BIOS (the stored copy: as they were stored with it)
  const hw = copy ? { cpu: str(copy.cpu), bios: str(copy.bios) } : sheetMachine();
  const on = [hw.cpu, hw.bios && `BIOS ${hw.bios}`].filter(Boolean).join(', ');
  const mine = `zencurve, session ${sid}${on ? `, ${on}` : ''}`;
  const notFinalText = contraCores.map((c) => contradictionText(c, contra.get(c)).replace(/^Not final: a/, 'A')).join(' ');
  const head = foreign ? `zencurve, session ${sid}: HISTORY OF ANOTHER MACHINE (${machineName(machineById(mid))}). Do not enter these values in this machine’s BIOS.`
    : hist ? `zencurve, session ${sid}: HISTORY of this machine, not its current session.${final ? '' : ' Not validated.'}${notFinal ? ` ${notFinalText}` : ''}`
      : notFinal ? `${mine}: Curve Optimizer offsets per core, safety margin ${num(r.margin) ?? R.margin}. NOT FINAL. ${notFinalText}`
      : final ? `${mine}: Curve Optimizer offsets per core, safety margin ${num(r.margin) ?? R.margin}. Validated.`
        : stopped ? `${mine}: PROVISIONAL, the session was stopped before validation completed. Do not enter these values in the BIOS.`
          // a session that finished without validation says why in the tuner's words (e.g. validation switched off)
          : finished ? `${mine}: NOT VALIDATED. ${typo(sess?.reason) || 'The session finished without a complete validation.'} Do not enter these values in the BIOS as final.`
            : `${mine}: PROVISIONAL, validation is not finished. Do not enter these values in the BIOS as final.`;
  const perf = hist && foreign ? '' : benchLine(bench, rows);
  R.text = rows.length ? `${head}\n${str(r.text)}${perf ? `\n${perf}` : ''}` : '';
  setText($('#results-text'), R.text);
  $('#copy-results').disabled = !R.text;
  show($('#results-text-box'), !!R.text);

  // Ticks belong to one session, each to the value it was ticked at: a value that changed since (another margin, a test
  // run that capped it) is to be entered again, so its tick goes and a line says so.
  const shownMargin = num(r.margin) ?? R.margin;
  const valueOf = (core) => num(rows.find((x) => str(x.core) === core)?.recommended_bios);
  if (sid !== R.enteredKey) {
    const stored = readStored(TICKS_KEY);
    R.enteredKey = sid;
    R.tickNote = '';
    R.tickMargin = shownMargin;
    R.entered = new Map();
    if (str(stored?.session) === sid) {
      for (const [core, v] of Object.entries(obj(stored.ticks))) if (num(v) != null) R.entered.set(core, num(v));
    } else if (Array.isArray(stored?.cores) && str(stored.key) === `${sid}|${shownMargin}`) {
      // kept before ticks had their value: at the margin they were ticked at, the values shown now are taken as theirs
      for (const core of stored.cores.map(str)) if (valueOf(core) != null) R.entered.set(core, valueOf(core));
      saveTicks();
    }
  }
  if (!hist) {
    const cleared = [...R.entered].filter(([core, v]) => valueOf(core) != null && valueOf(core) !== v).map(([core]) => core);
    if (cleared.length) {
      for (const core of cleared) R.entered.delete(core);
      R.tickNote = R.tickMargin !== shownMargin ? `The margin changed, so the values changed: ${cleared.length === 1 ? 'one tick was' : `${cleared.length} ticks were`} cleared.`
        : cleared.length === 1 ? `Core ${cleared[0]}’s value changed, so its tick was cleared. Enter its new value in the BIOS.`
          : `The values of cores ${coreRanges(cleared.map(Number))} changed, so their ticks were cleared. Enter the new values in the BIOS.`;
      saveTicks();
    }
    R.tickMargin = shownMargin;
  }
  const ticking = final && !hist;
  const checked = new Map(perfRows(rows).map((p) => [p.core, p]));
  body.replaceChildren(...(rows.length ? rows.map((c) => {
    const phase = str(c.phase), rec = num(c.recommended_bios), validated = num(c.validated);
    // the clock check put this core on a shallower offset than its validated one: the row says why in a few words
    const p = checked.get(num(c.core)), moved = p && p.recommended != null && rec === p.recommended && !foreign;
    const ct = contra.get(num(c.core)); // a later test run failed this value
    const kind = phase === 'excluded' ? 'excluded' : rec == null ? 'none' : foreign ? 'foreign' : final && c.provisional === false
      ? (ct ? 'contra' : hist ? 'past' : 'final') : 'prov';
    const core = str(c.core);
    const value = kind === 'excluded' || kind === 'none' ? '—' : fmtOff(rec);
    const done = ticking && R.entered.has(core);
    // the tuner's sentence on this value (more voltage than stock, or none was enough), under the row
    const note = typo(str(c.note));
    const cells = [
      h('span', { class: 'sr__core' }, 'Core', h('b', {}, core)),
      h('span', { class: 'sr__num' }, value),
      h('span', { class: 'sr__tag' },
        kind === 'prov' || kind === 'contra' ? h('span', { class: 'badge badge--warning' }, kind === 'contra' ? 'not final' : rechecking && c.provisional === false ? 'not final yet' : 'provisional')
          : kind === 'foreign' ? h('span', { class: 'badge badge--danger' }, 'other machine')
            : kind === 'past' ? h('span', { class: 'badge' }, 'validated then')
              : kind === 'final' ? h('span', { class: `badge${done ? '' : ' badge--accent'}` }, done ? 'entered' : 'final')
                : h('span', { class: 'sr__note' }, kind === 'excluded' ? 'excluded: stays at stock' : phase === 'not_started' ? 'not started' : `not finished: ${phaseLabel(phase)}`),
        moved ? h('span', { class: 'sr__note sr__why' }, `faster here than at ${fmtOff(p.offset)}`) : ''),
      h('span', { class: 'sr__side' }, validated == null ? '' : fmtOff(validated)),
      note ? h('span', { class: 'sr__say' }, note) : '',
      // why it is not final, and the tool's own words under it
      ct ? h('span', { class: 'sr__say sr__say--warn' }, contradictionText(core, ct), ct.message ? h('small', {}, typo(str(ct.message))) : '') : '',
    ];
    if (kind !== 'final') return h('li', {}, h('div', { class: 'sr', 'data-kind': kind }, cells));
    return h('li', {}, h('button', {
      type: 'button', class: 'sr', 'data-kind': kind, 'aria-pressed': done ? 'true' : 'false',
      'aria-label': `Core ${core}: ${value}, final.${note ? ` ${note}` : ''} Mark as entered`,
      onclick: () => {
        if (R.entered.has(core)) R.entered.delete(core); else R.entered.set(core, rec);
        R.tickNote = '';
        saveTicks();
        renderResults();
      },
    }, cells));
  }) : [h('li', { class: 'empty' }, 'This session has no cores on its sheet.')]));
  // a contradicted value is not tickable: neither its old tick nor its row counts
  const n = [...R.entered.keys()].filter((c) => !contra.has(Number(c))).length;
  const total = rows.filter((c) => num(c.recommended_bios) != null && !contra.has(num(c.core))).length;
  show($('#results-entered'), ticking && (n > 0 || !!R.tickNote));
  setText($('#results-entered'), R.tickNote || `${n} of ${total} ticked off as entered. The ticks are kept in this browser.`);
}

function clampMargin(v, fallback) {
  const n = Math.round(Number(v));
  return v === '' || v == null || !Number.isFinite(n) ? fallback : Math.min(10, Math.max(0, n));
}

function showMargin() {
  setText($('#margin'), String(R.margin));
  $('#margin-dec').disabled = R.margin <= 0;
  $('#margin-inc').disabled = R.margin >= 10;
}

function setMargin(v) {
  const m = clampMargin(v, R.margin);
  if (m === R.margin) return;
  R.margin = m;
  R.marginOwn = true;
  store.set(MARGIN_KEY, String(m));
  showMargin();
  queueResults(150);
}

// ------------------------------------------------------------------ sessions

let sessionsTimer = 0, sessionsKey = null, allSessions = false, sessionFilter = 'this';
const SESSIONS_SHOWN = 8;

/** Sessions are listed for this machine unless the owner picks another one or all. */
function renderSessionFilter() {
  const sel = $('#sess-machine');
  const others = machines().filter((m) => m.current !== true);
  const key = JSON.stringify(others.map((m) => [m.id, machineName(m)]));
  if (sel.dataset.key === key) return;
  sel.dataset.key = key;
  sel.replaceChildren(h('option', { value: 'this' }, 'This machine'),
    ...others.map((m) => h('option', { value: String(m.id) }, machineName(m))), h('option', { value: 'all' }, 'Every machine'));
  sel.value = [...sel.options].some((o) => o.value === sessionFilter) ? sessionFilter : 'this';
  sessionFilter = sel.value;
  show(sel.parentElement, others.length > 0);
}

function queueSessions() {
  clearTimeout(sessionsTimer);
  sessionsTimer = setTimeout(refreshSessions, 500);
}

async function refreshSessions() {
  const ul = $('#sessions');
  try {
    const mid = sessionFilter === 'this' ? thisMachineId() : sessionFilter === 'all' ? null : Number(sessionFilter);
    const list = arr(obj(await getJSON(mid == null ? '/api/sessions' : `/api/sessions?machine=${mid}`)).sessions).filter(isObj);
    const open = new Set($$('details[open]', ul).map((d) => d.dataset.id));
    const shown = allSessions ? list : list.slice(0, SESSIONS_SHOWN);
    ul.replaceChildren(...(list.length ? shown.map((x) => sessionItem(x, open.has(str(x.id)))) : [h('li', { class: 'empty' }, 'No sessions yet.')]));
    if (shown.length < list.length) {
      ul.append(h('li', { class: 'log-more' }, h('button', { type: 'button', class: 'btn',
        onclick: () => { allSessions = true; refreshSessions(); } }, `Show all ${list.length} sessions`)));
    }
  } catch (e) {
    ul.replaceChildren(h('li', { class: 'empty' }, `Could not load sessions: ${e.message}`));
  }
}

const SESSION_TONE = { running: 'ok', completed: 'ok', paused: 'warn', quarantined: 'bad' };
const SESSION_WORD = { completed: 'complete' }; // the same word the Status screen uses
function sessionItem(x, wasOpen) {
  const status = str(x.status) || 'unknown';
  const done = num(x.cores_done), total = num(x.cores_total);
  const tests = h('div', {});
  const mid = num(x.machine), foreign = mid != null && thisMachineId() != null && mid !== thisMachineId();
  const current = num(x.id) != null && num(x.id) === num(session()?.id);
  const body = h('div', { class: 'sess__body' },
    h('div', { class: 'actions' },
      num(x.id) != null ? h('a', { class: 'btn btn--sm', href: current ? '#/results' : `#/results/${x.id}` }, current ? 'Open the BIOS entry sheet' : 'Open its sheet (history)') : '',
      foreign ? h('span', { class: 'hint' }, `Ran on ${machineName(machineById(mid))}: history only.`) : ''),
    tests);
  const det = h('details', { class: 'sess disc', 'data-id': str(x.id) },
    h('summary', {},
      h('span', { class: 'sess__main' },
        h('span', { class: 'sess__top' },
          h('span', { class: 'sess__id' }, `Session ${str(x.id)}`),
          h('span', { class: 'status', 'data-tone': SESSION_TONE[status] ?? null }, h('i', { class: 'status__dot' }), h('span', {}, SESSION_WORD[status] ?? status)),
          foreign ? h('span', { class: 'badge' }, 'other machine') : '',
          done != null && total != null ? h('span', { class: 'sess__done' }, `${done} of ${total} cores finished`) : ''),
        h('span', { class: 'sess__when' }, `${fmtDateTime(x.created_at)} · ${str(x.cpu_model).replace(/^AMD /, '') || 'CPU unknown'} · BIOS ${str(x.bios_version) || 'unknown'}`),
        x.status_reason ? h('span', { class: 'sess__reason' }, typo(x.status_reason)) : '')),
    body);
  det.addEventListener('toggle', () => {
    if (!det.open || tests.dataset.loaded) return;
    if (num(x.id) != null) loadSession(x.id, tests);
    else tests.replaceChildren(h('p', { class: 'hint' }, 'No session id: details unavailable.'));
  });
  if (wasOpen) det.open = true;
  return h('li', {}, det);
}

async function loadSession(id, body) {
  body.dataset.loaded = '1';
  body.replaceChildren(h('p', { class: 'hint' }, 'Loading…'));
  try {
    const d = obj(await getJSON(`/api/sessions/${encodeURIComponent(str(id))}`));
    const tests = arr(d.tests).filter(isObj);
    body.replaceChildren(tests.length ? h('ol', { class: 'hist' }, tests.map((t) => {
      const v = str(t.verdict) || 'unknown';
      return h('li', {},
        h('time', {}, fmtTime(t.ended_at ?? t.started_at)),
        h('span', { class: 'v', 'data-v': v }, v),
        h('span', { class: 'what' }, typo(t.label) || `Test ${str(t.id)}`, t.message ? h('small', {}, typo(t.message)) : ''));
    })) : h('p', { class: 'hint' }, 'No tests recorded.'));
  } catch (e) {
    body.dataset.loaded = '';
    body.replaceChildren(h('p', { class: 'hint' }, `Could not load session ${str(id)}: ${e.message}`));
  }
}

// ------------------------------------------------------------------ routing

function route() {
  takePairFragment(); // #pair=<code> becomes #/pair, with the code out of the address bar
  const parts = location.hash.replace(/^#\/?/, '').split('/');
  const view = parts[0] === 'pair' || TABS.includes(parts[0]) ? parts[0] : 'status';
  let sub = view === 'settings' && SUBS.includes(parts[1]) ? parts[1] : '';
  if (view === 'settings' && !sub && desktop.matches) sub = 'devices';
  // #/results/test[/<core>]: "Run a test", a second page of Results; a core's detail sends its core along
  const test = view === 'results' && parts[1] === 'test';
  if (test) sub = 'test';
  const core = view === 'cores' && /^\d{1,4}$/.test(parts[1] ?? '') ? Number(parts[1]) : null;
  // #/results/<id>: a past session's sheet as history; the current session has the plain route
  let past = view === 'results' && /^\d{1,15}$/.test(parts[1] ?? '') ? Number(parts[1]) : null;
  if (past != null && past === num(session()?.id)) past = null;
  if (past !== R.session) {
    R.session = past;
    R.hist = null;
    R.err = '';
    renderResults();
    queueResults(0);
  }
  const was = `${S.view}/${S.sub}`;
  S.view = view;
  S.sub = sub;
  document.body.dataset.view = view;
  document.body.dataset.sub = sub;

  const tab = desktop.matches && view === 'cores' ? 'status' : view;
  for (const a of $$('[data-tab]')) setAttr(a, 'aria-current', a.dataset.tab === tab ? 'page' : null);
  for (const a of $$('.set-link')) setAttr(a, 'aria-current', a.dataset.sub === sub ? 'page' : null);
  $('#tabbar').style.setProperty('--tab', String(Math.max(0, TABS.indexOf(view))));
  $('#nav').style.setProperty('--tab', String(Math.max(0, ['status', 'results', 'log', 'settings'].indexOf(tab))));
  setText($('#page-title'), TITLES[view]);
  setText($('#set-title'), { devices: 'Devices', power: 'Session & power', cooling: 'Cooling', machines: 'Machines', config: 'Tuner config', system: 'System', diagnostics: 'Diagnostics' }[sub] ?? 'Settings');

  if (core != null) openCore(core); else closeCore();
  if (was === 'settings/devices' && `${view}/${sub}` !== was) leaveDevices();
  if (view === 'settings' && sub === 'devices') { renderDevices(); loadDevices(); }
  if (view === 'pair') renderPairView();
  if (view === 'settings' && sub === 'cooling') loadFans();
  if (view === 'settings' && sub === 'machines') loadMachines();
  if (view === 'settings' && sub === 'system') renderDevice();
  if (view === 'settings' && sub === 'diagnostics') renderDiagnostics();
  if (test !== !$('#test-page').hidden) $('#v-results').scrollTop = 0; // the two pages share the view's scroll
  show($('#sheet-page'), !test);
  show($('#test-page'), test);
  if (test) openCheck(/^\d{1,4}$/.test(parts[2] ?? '') ? Number(parts[2]) : null); else closeCheck();
  if (view === 'log') {
    L.flag = null;
    renderLogFlag();
    if (restartedAt) { restartedAt = 0; renderNotices(); } // the Log is where that notice points
  }
  if (view === 'status' || view === 'cores') { scopeKick(); renderRecent(); }
  checkUpdate(); // a sheet or panel that closed may have been all that held a reload back
}

// ------------------------------------------------------------------ clock

function tick() {
  const stale = S.lastData ? Date.now() - S.lastData > STALE_MS : performance.now() > STALE_MS;
  if (stale && !pollTimer) startPolling(); // stream silent: poll alongside until it delivers again
  if (stream && Date.now() - stream.at > STREAM_SILENT_MS) stream.ctl.abort(); // half-open: reconnect
  if (stale !== S.stale) {
    S.stale = stale;
    if (stale) {
      S.stalePerf = performance.now();
      announce('Connection to the tuner lost; retrying');
    }
    scheduleRender();
    renderResults(); // the sheet says whether it is live or what was last received
  }
  renderStale();
  try { renderClock(); tickAdd(); tickCooling(); tickDiagnostics(); tickCheck(); } catch (e) { console.warn('zencurve: clock skipped', e); }
  if (stale) try { renderTelemetry(); } catch { /* next tick */ }
}

// ------------------------------------------------------------------ start

function segmented(box, attr, onpick) {
  box.addEventListener('click', (e) => {
    const b = e.target.closest('.segmented__item');
    if (!b) return;
    for (const x of $$('.segmented__item', box)) setAttr(x, 'aria-checked', x === b ? 'true' : 'false');
    onpick(b.dataset[attr]);
  });
}

function init() {
  initHold();
  initLanes();
  initDevices();
  initScope($('#scope-canvas'), { picker: $('#tele-range'), logs: () => L.logs, onChange: scheduleRender });

  $('#primary').addEventListener('click', (e) => runAction(e.currentTarget.dataset.action));
  $('#secondary').addEventListener('hold', (e) => runAction(e.currentTarget.dataset.action));
  $('#stop').addEventListener('hold', runStop);
  for (const id of ['#poweroff', '#poweroff2']) $(id).addEventListener('change', (e) => setPowerOff(e.target.checked));
  for (const b of $$('[data-power]')) b.addEventListener('hold', () => runPower(b.dataset.power));

  R.marginOwn = store.get(MARGIN_KEY) != null;
  R.margin = clampMargin(store.get(MARGIN_KEY), 3);
  const kept = readStored(SHEET_KEY);
  R.saved = isObj(kept?.results) && num(kept.at) != null ? kept : null;
  if (!R.marginOwn && num(R.saved?.results.margin) != null) R.margin = clampMargin(R.saved.results.margin, 3); // the stored copy's
  showMargin();
  $('#margin-dec').addEventListener('click', () => setMargin(R.margin - 1));
  $('#margin-inc').addEventListener('click', () => setMargin(R.margin + 1));
  $('#update-reload').addEventListener('click', reloadApp);
  $('#reload-app').addEventListener('click', reloadApp);
  $('#stock-forget').addEventListener('hold', forgetStockCheck); // a hold: an accidental tap would cost the next start its 20 minutes
  initDiagnostics();
  initCheck();
  window.addEventListener('resize', () => { if (S.view === 'settings' && S.sub === 'system') renderDevice(); });
  $('#vagain-start').addEventListener('hold', validateAgain);
  $('#results-vagain').addEventListener('click', () => { // the notice of a contradicted sheet points to the row
    $('#vagain-row').scrollIntoView({ block: 'center', behavior: 'smooth' });
    $('#vagain-start').focus({ preventScroll: true });
  });
  $('#copy-results').addEventListener('click', () => {
    const text = str(R.text);
    if (!text) return;
    const ok = copyText(text);
    setText($('#copy-msg'), ok ? 'Copied' : 'Copy blocked: select the text below');
    if (!ok) {
      $('#results-text-box').open = true;
      const range = document.createRange();
      range.selectNodeContents($('#results-text'));
      const sel = getSelection();
      sel.removeAllRanges();
      sel.addRange(range);
    }
    setTimeout(() => setText($('#copy-msg'), ''), 5000);
  });

  const logView = $('#v-log');
  logView.addEventListener('scroll', () => {
    if (logView.scrollTop < 8 && L.unseen) { L.unseen = 0; renderNewer(); }
  }, { passive: true });
  $('#log-newer').addEventListener('click', () => { logView.scrollTop = 0; L.unseen = 0; renderNewer(); });
  $('#log-older').addEventListener('click', loadOlder);
  segmented($('#log-level'), 'level', (v) => { L.level = v; L.rows = LOG_PAGE; renderLogFull(); });
  $('#log-core').addEventListener('change', (e) => { L.core = e.target.value; L.rows = LOG_PAGE; renderLogFull(); });
  segmented($('#log-seg'), 'seg', (v) => {
    logSeg = v;
    show($('#log-events'), v === 'events');
    show($('#log-sessions'), v === 'sessions');
    renderLogSub();
    if (v === 'sessions') refreshSessions();
  });
  $('#sess-machine').addEventListener('change', (e) => { sessionFilter = e.target.value; allSessions = false; refreshSessions(); });
  initMachines(() => { renderSessionFilter(); renderResults(); scheduleRender(); });
  setAnswered(async () => { // which machine this is may have changed: everything per machine reloads
    await loadSystem();
    await Promise.all([loadMachines(), refreshStatus(), refreshSessions(), loadFans()]);
    cfg?.reload();
    queueResults(0);
  });

  onAuthChange((dev, why) => {
    renderDevices();
    scheduleRender();
    renderCooling();
    // 'refused': the tuner answered "not paired" to this device's key. Nothing is deleted and
    // nothing navigates: the Status notice and the Devices pane say what the owner can do.
    if (why === 'refused') announce('The tuner did not accept this device');
    if (S.view === 'pair') renderPairView();
    if (why === 'paired' && S.view === 'settings' && S.sub === 'devices') loadDevices();
  });

  cfg = initConfig();
  window.addEventListener('hashchange', route);
  desktop.addEventListener('change', route);
  route();
  renderDevices();
  renderLogFull();
  renderResults();
  renderConn();
  scheduleRender();
  loadSystem();
  loadMachines();
  refreshStatus();
  backfill();
  connect();
  setInterval(tick, 1000);
  setInterval(loadSystem, 5 * 60 * 1000);
  document.addEventListener('visibilitychange', () => { // back from the lock screen: reconnect at once
    if (document.hidden) return;
    if (!stream && !streamBusy) { streamRetryAt = 0; poll(); }
    else refreshStatus(); // a resumed app asks at once, also for a newer UI (`ui_build`)
  });
}

init();
