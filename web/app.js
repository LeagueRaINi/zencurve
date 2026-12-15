// zencurve UI. Talks to zencurved per docs/api.md: the event stream for live status and log
// lines, /api/status polling as the fallback, signed requests from a paired device for every
// control. Every value from the daemon may be null or unexpected; renderers read through
// util.js guards and never throw, and when the connection drops the last data stays on
// screen, marked stale.
import {
  $, $$, h, isObj, obj, arr, num, str, setText, setAttr, setClass, show, store, initHold,
  fmtOff, fmtNum, fmtDur, fmtClock, fmtTime, fmtDateTime, coreRanges, copyText,
} from './util.js';
import {
  S, serverNow, getJSON, command, toast, announce, daemonState, session, sessionStopped, sessionLive,
  powerOffGrace, valuesFinal, generalGate, setWhy,
} from './state.js';
import { isPaired, onAuthChange, setClock } from './auth.js';
import { initScope, scopeKick, scopeWindow } from './scope.js';
import { initLanes, renderLanes, watchHistory, openCore, closeCore, phaseLabel } from './lanes.js';
import { initConfig } from './config.js';
import { initDevices, renderDevices, renderPairView, setPairNotice, takePairFragment, loadDevices, leaveDevices, tickAdd } from './devices.js';
import { loadFans, watchFans, renderCooling, renderFanReadouts, tickCooling, fanAlerts } from './cooling.js';
import {
  initMachines, setAnswered, loadMachines, renderMachines, machines, machineById, machineName, thisMachineId,
  machineUndecided, machineQuestion, noticeBody,
} from './machines.js';

const MARGIN_KEY = 'zencurve.margin';
const SAMPLES_KEY = 'zencurve.samples'; // sessionStorage: the scope survives a reload
const HISTORY_MS = 10 * 60 * 1000; // telemetry kept in memory
const STALE_MS = 6000; // no status for this long = connection lost
const POLL_MS = 2000;
const POLL_BUSY_MS = 5000; // while the daemon refuses the event stream: do not hammer it
const STREAM_SILENT_MS = 15000; // an open stream without a byte for this long is dead
const MAX_LOG = 5000; // log lines kept in memory
const LOG_PAGE = 400; // log lines rendered per "page"
const TABS = ['status', 'cores', 'results', 'log', 'settings'];
const SUBS = ['devices', 'power', 'cooling', 'machines', 'config', 'system'];
const TITLES = { status: 'Status', cores: 'Status', results: 'Results', log: 'Log', settings: 'Settings', pair: 'Pair this device' };
const desktop = matchMedia('(min-width: 1024px)');

const L = { // event log
  logs: [], ids: new Set(), lastId: 0, syncedId: 0, tail: null, unseen: 0, level: 'info', core: '',
  rows: LOG_PAGE, noOlder: false, coreOptsKey: null, flag: null,
};
const R = {
  err: '', key: null, margin: 2, seq: 0, timer: 0, entered: new Set(), enteredKey: '',
  session: null, hist: null, record: null, // history: the results of a past session, by route
};
let busy = false, cfg = null;

// ------------------------------------------------------------------ vocabulary

const STATES = {
  starting: ['Starting', 'wait'], fetching_tools: ['Fetching tools', 'wait'], idle: ['Idle', ''],
  running: ['Running', 'ok'], waiting: ['Cooling down', 'warn'], paused: ['Paused', 'warn'],
  quarantined: ['Quarantined', 'bad'], complete: ['Complete', 'ok'], error: ['Cannot operate', 'bad'],
};

/** [label, tone] of the daemon as a whole, with the cases the bare state does not tell apart. */
function stateInfo() {
  if (!S.status) return ['Connecting', 'wait'];
  const st = daemonState();
  if (powerOffGrace()) return ['Powering off', 'warn'];
  if (st === 'complete' && !valuesFinal()) return ['Finished, not validated', 'warn'];
  return STATES[st] ?? [st.replace(/_/g, ' ') || 'Unknown', ''];
}

function sessionPhaseText(p) {
  if (!isObj(p)) return '';
  const kind = str(p.kind);
  if (kind === 'validating') {
    const st = num(p.stage), of = num(p.of), index = num(p.index);
    if (st == null) return 'validating';
    if (index != null && of != null) return `validating, stage ${st} (${index} of ${of})`;
    if (of == null) return `validating, stage ${st}`;
    return st <= of ? `validating, stage ${st} of ${of}` : `validating, stage ${st} (${of} stages enabled)`;
  }
  const known = { preflight: 'preflight at stock', searching: 'searching', hunting: 'crash hunt',
    paused: 'paused', quarantined: 'quarantined', complete: 'complete' };
  return Object.hasOwn(known, kind) ? known[kind] : kind.replace(/_/g, ' ');
}

const BACKENDS = { mprime: 'mprime', y_cruncher: 'y-cruncher', stressapptest: 'stressapptest' };
function specText(sp) {
  if (!isObj(sp)) return '';
  const b = str(sp.backend);
  return [Object.hasOwn(BACKENDS, b) ? BACKENDS[b] : b, str(sp.mode).toUpperCase(),
    sp.fft ? `${str(sp.fft).replace(/_/g, ' ')} FFT` : ''].filter(Boolean).join(' ');
}
const WORKLOADS = { single: 'single core', parallel: 'parallel, one process per core', transitions: 'load/idle transitions',
  memory: 'memory stress', soak: 'soak: kernel error watch, no load' };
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

function onStatus(s) {
  const prev = S.status;
  S.status = s;
  S.statusPerf = performance.now();
  S.lastData = Date.now();
  const at = num(s.at);
  if (at != null) S.skew = at - Date.now();
  setClock(s.clock); // signed requests name the daemon's clock
  sample(s);
  announceChanges(prev, s);
  if (S.stale) {
    S.stale = false;
    renderStale();
    announce('Connection to zencurved restored');
    loadSystem(); // the daemon may have rebooted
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

function sample(s) {
  const t = obj(s.telemetry);
  const at = num(t.at);
  if (at == null) return;
  if (!S.samples.length && !samplesRestored) { // a reload: take the traces up where they were
    samplesRestored = true;
    try {
      const kept = arr(JSON.parse(sessionStorage.getItem(SAMPLES_KEY) || '[]')).filter((x) => isObj(x) && num(x.at) != null && x.at < at && x.at > at - 130000);
      S.samples = kept.map((x) => ({ at: x.at, tctl: num(x.tctl), w: num(x.w), v: num(x.v), clk: num(x.clk) }));
    } catch { /* no stored samples */ }
  }
  const last = S.samples[S.samples.length - 1];
  if (last && at <= last.at) {
    if (at < last.at - 60000) S.samples = []; // server clock went back (reboot): start over
    else return;
  }
  const mhz = isObj(t.core_mhz) ? t.core_mhz : {};
  const stressed = arr(obj(s.test).stressed);
  let clk = null;
  for (const c of stressed.length ? stressed : Object.keys(mhz)) {
    const v = num(mhz[String(c)]);
    if (v != null && (clk == null || v > clk)) clk = v;
  }
  S.samples.push({ at, tctl: num(t.tctl_c), w: num(t.package_w), v: num(t.vcore_v), clk });
  const cut = at - HISTORY_MS;
  let drop = 0;
  while (drop < S.samples.length && S.samples[drop].at < cut) drop++;
  if (drop) S.samples.splice(0, drop);
}

let samplesRestored = false;
window.addEventListener('pagehide', () => {
  try { sessionStorage.setItem(SAMPLES_KEY, JSON.stringify(S.samples.slice(-130))); } catch { /* storage unavailable */ }
});

function announceChanges(prev, s) {
  const a = obj(prev?.daemon), b = obj(s.daemon);
  if (!prev || a.state !== b.state || a.reason !== b.reason) {
    announce(`zencurved ${stateInfo()[0]}${b.reason ? `: ${str(b.reason)}` : ''}`);
    return;
  }
  const pa = sessionPhaseText(obj(prev.session).phase), pb = sessionPhaseText(obj(s.session).phase);
  if (pa !== pb && pb) announce(`Session ${pb}`);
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
    h('span', { class: 'lcore' }, core != null ? `C${core}` : ''),
    h('span', { class: 'lmsg' }, level === 'info' ? '' : h('span', { class: 'sr-only' }, `${level}: `), str(line.message)));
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
  setText($('#log-sub'), L.logs.length ? `${L.logs.length} events loaded, newest first` : 'What the tuner did and why');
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
  sel.replaceChildren(h('option', { value: '' }, 'Every core'), h('option', { value: 'none' }, 'Daemon only'),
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
    for (const fn of [renderTop, renderNotices, renderHero, renderControls, renderLanes, renderTelemetry, renderFanReadouts, renderTools, renderSystem, renderCoreFilter, renderPower, renderCooling, renderMachines]) {
      try { fn(); } catch (e) { console.warn(`zencurve: ${fn.name} skipped`, e); }
    }
  });
}

/** Seconds left of the running test or the wait, against the daemon's clock; null if neither. */
function remaining() {
  const s = S.status ?? {};
  const t = isObj(s.test) ? s.test : null;
  if (t) {
    const dur = num(t.duration_s), base = num(t.elapsed_s);
    if (dur == null || base == null) return null;
    const ticking = daemonState() === 'running' && !S.stale;
    const el = Math.min(dur, base + (ticking ? (performance.now() - S.statusPerf) / 1000 : 0));
    return { left: dur - el, el, dur };
  }
  if (isObj(s.wait)) {
    const until = num(s.wait.until_at);
    if (until == null) return { left: null };
    const now = S.stale ? S.lastData + S.skew : serverNow();
    return { left: Math.max(0, (until - now) / 1000) };
  }
  return null;
}

function renderTop() {
  const [label, tone] = stateInfo();
  const d = obj(S.status?.daemon);
  const top = $('#top-state');
  setText($('#top-state-text'), label);
  setAttr(top, 'data-tone', tone || null);
  setAttr(top, 'data-live', daemonState() === 'running' && !S.stale ? 'true' : null);
  const since = num(d.since_at);
  setAttr(top, 'title', since != null ? `since ${fmtTime(since)}` : null);
  show($('#top-sim'), d.simulate === true);
  renderClock();

  const sys = obj(S.system);
  const model = str(obj(sys.cpu).model).replace(/^AMD /, '').replace(/ \d+-Cores? Processor$| Processor$/, '');
  const bios = str(obj(sys.bios).version);
  setText($('#side-machine'), [model, bios && `BIOS ${bios}`].filter(Boolean).join(' · '));
  setText($('#side-version'), d.version ? `zencurved ${str(d.version)}` : '');
}

/** The countdowns: top bar, hero, document title. Runs every second and on every status. */
function renderClock() {
  const r = remaining();
  const left = r && r.left != null ? fmtClock(Math.ceil(r.left)) : '';
  setText($('#top-state-time'), left);
  document.title = S.status ? `${stateInfo()[0]}${left ? ` ${left}` : ''} · zencurve` : 'zencurve';
  const s = S.status ?? {};
  const t = isObj(s.test) ? s.test : null, w = !t && isObj(s.wait) ? s.wait : null;
  if (!t && !w) return;
  const numEl = $('#stat-b-num');
  setText(numEl, r?.left == null ? (w ? '∞' : '—') : left);
  setAttr(numEl, 'data-long', left.length > 5 ? 'true' : null);
  if (t) {
    setText($('#stat-b-sub'), r ? `${fmtClock(r.el)} of ${fmtClock(r.dur)}` : `of ${fmtClock(num(t.duration_s))}`);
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
    setText($('#stat-b-sub'), r?.left == null ? 'until further notice' : powerOffGrace() ? 'until power off' : 'until the next test');
  }
}

function renderConn() {
  const map = { live: ['Live', 'ok'], polling: [streamBusy ? 'Polling: stream busy' : 'Polling', 'warn'], reconnecting: ['Reconnecting', 'wait'], connecting: ['Connecting', 'wait'] };
  const [label, tone] = S.stale ? ['Offline', 'bad'] : map[S.conn] ?? [S.conn, 'warn'];
  setText($('#conn-text'), label);
  setAttr($('#conn'), 'data-tone', tone);
  setAttr($('#conn'), 'title', S.conn === 'polling' && !S.stale ? `No live stream: status is fetched every ${pollEvery / 1000} s` : null);
  document.body.dataset.conn = S.stale ? 'offline' : S.conn;
}

function renderStale() {
  setAttr(document.body, 'data-stale', S.stale ? 'true' : null);
  show($('#stale'), S.stale);
  if (S.stale) {
    setText($('#stale-text'), wrongHost ? `The tuner refused this address: ${wrongHost}`
      : S.lastData
        ? `No signal for ${fmtDur((Date.now() - S.lastData) / 1000)}. This is the last data received; the tuner keeps running on its own. Retrying…`
        : 'Cannot reach zencurved. Retrying…');
  }
  renderConn();
  scopeKick();
}

// ---- notices: every stop keeps its reason on screen (I8)

function renderNotices() {
  const s = S.status ?? {}, sess = session(), st = daemonState();
  const items = [];
  const question = machineQuestion(); // blocks start and resume until the owner answers
  if (question) items.push(question);
  if (!isPaired()) items.push({ tone: 'quiet', head: 'Read-only', text: 'This device can watch. Controls need a paired device.', link: ['#/pair', 'Pair'] });
  items.push(...fanAlerts()); // a stopped pump is the reason the session paused; a blind curve runs at 100 % (I8)
  if (streamBusy && !S.stale) {
    items.push({ tone: 'quiet', head: 'Live stream busy', text: `The tuner already serves its maximum of live viewers. This page fetches the status every ${POLL_BUSY_MS / 1000} s instead and keeps retrying the stream.` });
  }
  if (sess && sessionStopped()) {
    items.push({ tone: 'warn', head: `Session ${str(sess.id)} was stopped`,
      text: `${str(sess.status_reason) || 'No reason was recorded'}. ${arr(s.cores).length ? 'Every core is back at its stock offset; its values are not final.' : ''}` });
  }
  const dreason = str(obj(s.daemon).reason);
  for (const [kind, text] of [['Session', str(sess?.reason)], [str(sess?.status) || 'Session', sessionStopped() ? '' : str(sess?.status_reason)]]) {
    // the hero already shows daemon.reason and, for a finished session, session.reason
    if (text && text !== dreason && !(st === 'complete' && text === str(sess?.reason)) && !items.some((i) => i.text === text)) {
      items.push({ tone: 'warn', head: `${kind[0].toUpperCase()}${kind.slice(1)}: reason`, text });
    }
  }
  if (sess && sess.validation_dirty === true && !sessionStopped() && st !== 'complete') {
    items.push({ tone: 'quiet', head: 'Re-validation owed', text: 'An offset changed after validation began: a full clean validation pass is still to run before any value is final.' });
  }
  const failed = arr(s.tools).filter((t) => isObj(t) && t.state === 'failed');
  if (failed.length && st !== 'fetching_tools') {
    items.push({ tone: 'warn', head: 'A stress tool failed to install', text: failed.map((t) => `${str(t.name)}: ${str(t.error) || 'no details'}`).join(' · ') });
  }
  const sup = obj(s.supervisor);
  if (sup.lost === true) {
    items.push({ tone: 'warn', head: 'Supervisor lost', text: `Its port vanished: no cold power cycle can rescue a hang until it is back.${sup.armed === true ? ' It may still be armed and power the PC on by itself.' : ''}` });
  }
  const box = $('#notices');
  const gate = generalGate();
  const key = JSON.stringify([items, gate]);
  if (box.dataset.key === key) return;
  box.dataset.key = key;
  box.replaceChildren(...items.map((n) => h('div', { class: 'notice', 'data-tone': n.tone },
    n.choices ? noticeBody(n, gate) : h('div', { class: 'notice__row' },
      h('div', {}, h('strong', { class: 'notice__head' }, n.head), h('p', { class: 'notice__text' }, n.text)),
      n.link ? h('a', { class: 'btn btn--sm', href: n.link[0] }, n.link[1]) : ''))));
}

// ---- hero: the current test, or what the tuner is doing instead

const IDLE_TEXT = {
  starting: ['Starting', 'The daemon is starting…'],
  fetching_tools: ['Fetching stress tools', 'A session can start once every tool is downloaded and verified.'],
  idle: ['Idle', 'No session. Start tunes every core with the saved config.'],
  running: ['Planning the next test…', ''],
  waiting: ['Waiting', ''],
  paused: ['Paused', 'No test runs. Resume re-plans the interrupted test.'],
  quarantined: ['Quarantined', 'No test runs until you resume or stop.'],
  complete: ['Complete: validated', 'Every validation stage passed in one clean pass. The values on the Results sheet are final.'],
  error: ['Cannot operate', 'The daemon gave no reason.'],
};

function renderHero() {
  const s = S.status ?? {}, st = daemonState(), sess = session();
  const hero = $('#hero');
  const t = isObj(s.test) ? s.test : null, w = !t && isObj(s.wait) ? s.wait : null;
  const [, tone] = stateInfo();
  const reason = str(obj(s.daemon).reason);
  let kicker = 'Tuner', title, sub = '', big = false, heroTone = '';

  if (!S.status) {
    title = 'Waiting for the daemon…';
  } else if (t) {
    kicker = 'Current test';
    title = str(t.label) || 'Unnamed test';
    sub = workloadText(t.workload);
  } else if (w && powerOffGrace()) {
    kicker = 'Power off when finished';
    title = 'Powering off when the countdown ends';
    sub = `${valuesFinal() ? 'The session is complete and validated; the results stay saved.' : 'The session finished.'} Cancel keeps the machine on.`;
    heroTone = 'warn';
  } else if (w) {
    kicker = 'Waiting';
    title = st === 'waiting' ? 'Cooling down' : 'Waiting';
    sub = str(w.reason);
  } else {
    big = true;
    [title, sub] = IDLE_TEXT[st] ?? [stateInfo()[0], ''];
    heroTone = tone === 'wait' ? '' : tone;
    if (st === 'complete' && !valuesFinal()) {
      title = 'Finished, not validated';
      sub = `${(str(sess?.reason) || 'Not every core passed every validation stage').replace(/[.\s]+$/, '')}. The values stay provisional: do not enter them in the BIOS as final.`;
      heroTone = 'warn';
    } else if (st === 'idle' && sess && sessionStopped()) {
      sub = 'The last session was stopped. Start begins a new one with the saved config.';
    } else if ((st === 'paused' || st === 'quarantined' || st === 'error') && reason) {
      sub = reason; // the reason is the headline's body, never a footnote (I8)
    }
  }
  setText($('#hero-kicker'), kicker);
  setText($('#hero-title'), title);
  setText($('#hero-sub'), sub);
  setAttr(hero, 'data-big', big ? 'true' : null);
  setAttr(hero, 'data-tone', heroTone || null);

  const phase = $('#hero-phase');
  const ptext = sess ? `Session ${str(sess.id) || '?'}${sessionStopped() ? ' · stopped' : sessionPhaseText(sess.phase) ? ` · ${sessionPhaseText(sess.phase)}` : ''}` : S.status ? 'No session' : '';
  setText($('#hero-phase-text'), ptext);
  setAttr(phase, 'data-tone', sess && !sessionStopped() ? tone || null : null);
  setAttr(phase, 'data-live', st === 'running' && !S.stale ? 'true' : null);
  show(phase, !!ptext);

  show($('#hero-stats'), !!(t || w));
  show($('#test-progress'), !!t);
  show($('#stat-a'), !!t);
  const cap = t ? num(t.freq_cap_mhz) : null;
  show($('#test-cap'), cap != null);
  if (cap != null) {
    const capEl = $('#test-cap');
    if (capEl.dataset.v !== String(cap)) {
      capEl.dataset.v = String(cap);
      capEl.replaceChildren('Frequency capped at ', h('b', { class: 'num' }, `${Math.round(cap)} MHz`), ': this test probes a point below the top of the voltage/frequency curve.');
    }
  }
  const coBox = $('#test-co');
  if (t) {
    const stressed = arr(t.stressed).map(num).filter((c) => c != null);
    const co = obj(t.co);
    const single = stressed.length === 1;
    setText($('#stat-a-label'), single ? 'Offset under test' : 'Cores under load');
    setText($('#stat-a-num'), single ? fmtOff(co[String(stressed[0])]) : String(stressed.length || '—'));
    setText($('#stat-a-sub'), single ? `core ${stressed[0]}` : stressed.length ? `cores ${coreRanges(stressed)}` : '');
    setText($('#stat-b-label'), 'Remaining');
    // the offsets applied during this test, for multi-core tests (the lanes show them too)
    const entries = Object.entries(co).map(([k, v]) => [Number(k), v]).filter(([k]) => Number.isFinite(k)).sort((a, b) => a[0] - b[0]);
    const showMap = !single && entries.length > 0 && entries.length <= 32;
    show(coBox, showMap);
    const key = showMap ? JSON.stringify([entries, stressed]) : '';
    if (coBox.dataset.key !== key) {
      coBox.dataset.key = key;
      const on = new Set(stressed);
      coBox.replaceChildren(...(showMap ? entries.map(([k, v]) => h('li', { class: on.has(k) ? 'on' : '' }, `C${k}`, h('b', {}, fmtOff(v)))) : []));
    }
  } else {
    show(coBox, false);
    if (w) setText($('#stat-b-label'), powerOffGrace() ? 'Power off in' : 'Next test in');
  }
  const tools = arr(s.tools).filter(isObj);
  show($('#hero-tools'), !t && !w && (st === 'fetching_tools' || (st === 'starting' && tools.some((x) => x.state !== 'verified'))));
  renderClock();
}

// ---- session controls: one contextual primary action, Stop on hold

const DONE = {
  start: (d) => `Session ${num(d.session_id) ?? ''} started.`, pause: 'Paused. The interrupted test is re-planned on resume.',
  resume: 'Resumed.', stop: 'Session stopped. Every core is back at its stock offset.',
};

function primaryModel() {
  const st = daemonState();
  if (powerOffGrace()) return { label: 'Cancel power off', action: 'cancel-poweroff', hint: 'The machine powers off when the countdown ends.' };
  // the daemon answers 409 to start and resume until the CPU question is answered
  const ask = machineUndecided() ? 'Answer “Is this still the same CPU?” first.' : undefined;
  switch (st) {
    case 'running': case 'waiting':
      return { label: 'Pause', action: 'pause', hint: st === 'waiting' ? 'Cooling down between tests.' : 'Pause cancels the running test; it is re-planned on resume.' };
    case 'paused':
      return { label: 'Resume', action: 'resume', off: ask, hint: 'Resume continues the session. Stop ends it and restores the stock offsets.' };
    case 'quarantined':
      return { label: 'Resume', action: 'resume', off: ask, hint: 'Read the reason and fix the cause before you resume.' };
    case 'idle':
      return { label: 'Start', action: 'start', off: ask, hint: 'Start runs a new session with the saved config.' };
    case 'complete':
      return { label: 'Hold to start a new session', action: 'start', off: ask, hold: true, hint: 'A new session replaces these results on the Results sheet; they stay in the history.' };
    case 'starting': return { label: 'Start', action: 'start', off: 'The daemon is starting.' };
    case 'fetching_tools': return { label: 'Start', action: 'start', off: 'Start is available once every stress tool is downloaded and verified.' };
    case 'error': return { label: 'Start', action: 'start', off: 'The daemon cannot operate until the reason above is fixed.' };
    default: return { label: 'Start', action: 'start', off: S.status ? 'The daemon reports a state this page does not know.' : 'Waiting for the daemon…' };
  }
}

function renderControls() {
  const st = daemonState();
  const p = primaryModel(), gate = generalGate();
  const primary = $('#primary'), stop = $('#stop');
  setText($('#primary-label'), p.label);
  setAttr(primary, 'data-hold', p.hold && !gate && !p.off ? '' : null);
  primary.disabled = !!gate || !!p.off || busy;
  const canStop = !!session() && !sessionStopped() && ['running', 'waiting', 'paused', 'quarantined'].includes(st);
  stop.disabled = !!gate || !canStop || busy;
  setAttr(stop, 'title', canStop ? null : 'There is no active session to stop.');
  setWhy($('#ctl-why'), gate === 'unpaired' ? 'unpaired' : gate || p.off || `${p.hint}${canStop ? '' : ' Stop needs an active session.'}`);
  renderPowerToggle();
}

async function runPrimary() {
  const p = primaryModel();
  if (busy || generalGate() || p.off) return;
  busy = true;
  renderControls();
  if (p.action === 'cancel-poweroff') await command('POST', '/api/session/options', { poweroff_when_done: false }, 'Power off cancelled. The machine stays on.');
  else await command('POST', `/api/session/${p.action}`, {}, DONE[p.action]);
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
  return 'Needs a running, waiting or paused session.';
}

function renderPowerToggle() {
  const on = session()?.poweroff_when_done === true && !sessionStopped();
  const gate = optionGate();
  for (const id of ['#poweroff', '#poweroff2']) {
    const el = $(id);
    if (!toggling) el.checked = on;
    el.disabled = !!gate || toggling;
  }
  setWhy($('#poweroff2-why'), gate === 'unpaired' ? 'unpaired' : gate);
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
  const why = gate || (daemonState() === 'starting' ? 'The daemon is still starting.' : '');
  for (const b of $$('[data-power]')) b.disabled = !!why || busy;
  setWhy($('#power-why'), why === 'unpaired' ? 'unpaired' : why);
  cfg?.gate();
}

async function runPower(action) {
  if (busy) return;
  busy = true;
  renderPower();
  await command('POST', '/api/power', { action }, action === 'reboot'
    ? 'Reboot requested. A running session is paused and stays paused; this page reconnects when the tuner is back.'
    : 'Power off requested. A running session is paused and stays paused until you resume it after the next boot.');
  busy = false;
  renderPower();
  refreshStatus();
}

// ---- telemetry numerals (the traces are scope.js)

function renderTelemetry() {
  const t = obj(S.status?.telemetry);
  const span = scopeWindow();
  const from = S.samples.length ? S.samples[S.samples.length - 1].at - span : 0;
  const win = S.samples.filter((x) => x.at >= from);
  // each band's scale: the highest value of the window above the lowest, beside the trace
  const scale = (el, known, get, digits) => {
    let lo = Infinity, hi = -Infinity;
    for (const x of win) { const v = get(x); if (v != null) { if (v < lo) lo = v; if (v > hi) hi = v; } }
    const a = el.children[0], b = el.children[1];
    const note = !known && S.status ? 'no sensor' : '';
    setAttr(el, 'data-note', note ? '' : null);
    setText(a, note || (lo === Infinity ? '' : hi.toFixed(digits)));
    setText(b, note || lo === Infinity ? '' : lo.toFixed(digits));
  };
  const tctl = num(t.tctl_c), power = num(t.package_w), last = S.samples[S.samples.length - 1];
  setText($('#t-tctl'), fmtNum(tctl, 1));
  scale($('#t-tctl-range'), tctl != null, (x) => x.tctl, 1);
  setText($('#t-power'), fmtNum(power, power != null && power >= 100 ? 0 : 1));
  scale($('#t-power-range'), power != null, (x) => x.w, 0);
  setText($('#t-clock'), fmtNum(last?.clk, 0));
  scale($('#t-clock-range'), last?.clk != null, (x) => x.clk, 0);
  const stressed = arr(obj(S.status?.test).stressed);
  setText($('#t-clock-label'), stressed.length === 1 ? `Core ${str(stressed[0])} clock` : stressed.length ? 'Fastest loaded core' : 'Fastest core');
  setText($('#t-vcore'), fmtNum(t.vcore_v, 3));
  setText($('#tele-note'), S.stale ? 'no signal' : `last ${span >= 119000 ? '2 min' : fmtDur(span / 1000)}`);
  setText($('#tele-age'), S.stale && S.lastData ? `No signal: these are the values of ${fmtDur((Date.now() - S.lastData) / 1000)} ago.` : '');
}

function toolItem(t) {
  const state = str(t.state) || 'unknown', p = num(t.progress);
  const name = str(t.name) || 'tool';
  const tone = state === 'verified' ? 'ok' : state === 'failed' ? 'bad' : state === 'downloading' ? 'wait' : null;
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

async function loadSystem() {
  try {
    const d = await getJSON('/api/system');
    if (!isObj(d)) return;
    const was = JSON.stringify(obj(S.system).machine);
    S.system = d;
    if (JSON.stringify(obj(d.machine)) !== was) { loadMachines(); renderSessionFilter(); queueSessions(); }
    scheduleRender();
  } catch { /* retried on reconnect and every 5 min */ }
}

// ------------------------------------------------------------------ results: the BIOS entry sheet

function resultsKey(s) {
  if (!isObj(s.session)) return 'none';
  return JSON.stringify([s.session.id, s.session.status, obj(s.session.phase).kind, str(obj(s.daemon).state),
    arr(s.cores).map((r) => (isObj(r) ? [r.core, r.best, r.phase, r.provisional] : 0))]);
}

function queueResults(delay = 250) {
  clearTimeout(R.timer);
  R.timer = setTimeout(refreshResults, delay);
}

async function refreshResults() {
  const seq = ++R.seq;
  if (R.session != null) { // history: a past session's sheet, possibly another machine's
    try {
      const [d, rec] = await Promise.all([
        getJSON(`/api/results?margin=${R.margin}&session=${R.session}`),
        num(R.record?.id) === R.session ? R.record : getJSON(`/api/sessions/${R.session}`).catch(() => null),
      ]);
      if (seq !== R.seq) return;
      R.hist = isObj(d) ? d : null;
      R.record = isObj(rec) ? rec : null;
      R.err = '';
    } catch (e) {
      if (seq !== R.seq) return;
      R.hist = null;
      R.err = e.status === 404 ? `Session ${R.session} has no results on this stick.` : `Could not load the results: ${e.message}`;
    }
    return renderResults();
  }
  if (num(session()?.id) == null) {
    S.results = null;
    R.err = '';
    return renderResults();
  }
  try {
    const d = await getJSON(`/api/results?margin=${R.margin}`);
    if (seq !== R.seq) return;
    S.results = isObj(d) ? d : null;
    R.err = '';
  } catch (e) {
    if (seq !== R.seq) return;
    S.results = null;
    R.err = e.status === 404 ? '' : `Could not load the results: ${e.message}`;
  }
  renderResults();
  scheduleRender(); // "final" is decided by the results
}

function renderResults() {
  const hist = R.session != null;
  const r = hist ? R.hist : S.results, sess = session();
  const state = $('#results-state'), body = $('#results-rows');
  const text = str(r?.text);
  setText($('#results-text'), text);
  $('#copy-results').disabled = !text;
  show($('#results-text-box'), !!text);
  show($('#sheet-head'), !!r);
  show($('#margin-row'), !!r);
  show($('#results-back'), hist);
  setText($('#results-title'), hist ? 'BIOS entry sheet: history' : 'BIOS entry sheet');
  setText($('#results-sub'), r ? `Curve Optimizer, per core · session ${str(r.session_id)}` : hist ? `Curve Optimizer, per core · session ${R.session}` : 'Curve Optimizer, per core');
  if (!r) {
    setAttr(state, 'data-tone', R.err ? 'bad' : 'quiet');
    setText($('#results-head'), R.err ? 'Results unavailable' : sess || hist ? 'Loading the results…' : 'No session yet');
    setText($('#results-why'), R.err || (sess || hist ? '' : 'The sheet fills in once a session runs. Values become final only after every validation stage passed.'));
    body.replaceChildren();
    show($('#results-entered'), false);
    return;
  }
  const rows = arr(r.cores).filter(isObj);
  // History: `complete` of that session decides; another machine's values are never "for this BIOS".
  const rec0 = hist ? R.record : null;
  const mid = num(rec0?.machine);
  const foreign = hist && mid != null && thisMachineId() != null && mid !== thisMachineId();
  const final = hist ? r.complete === true && rows.length > 0 && rows.every((c) => c.provisional === false) : valuesFinal();
  const stopped = hist ? str(rec0?.status) === 'stopped' : sessionStopped();
  const finished = hist ? str(rec0?.status) === 'completed' : str(obj(sess?.phase).kind) === 'complete';
  const why = (str(sess?.reason) || 'not every core passed every validation stage').replace(/[.\s]+$/, '');
  if (foreign) {
    const m = machineById(mid);
    setAttr(state, 'data-tone', 'bad');
    setText($('#results-head'), 'History of another machine: not for this BIOS');
    setText($('#results-why'), `Session ${str(r.session_id)} ran on ${machineName(m)}${str(rec0?.cpu_model) ? ` (${str(rec0.cpu_model).replace(/^AMD /, '')})` : ''}, ${fmtDateTime(rec0?.created_at)}. These offsets belong to that CPU: do not enter them in this machine’s BIOS. ${final ? 'They were validated there.' : 'They were not validated there either.'}`);
  } else if (hist) {
    setAttr(state, 'data-tone', 'warn');
    setText($('#results-head'), `History: earlier session ${str(r.session_id)} of this machine`);
    setText($('#results-why'), `${fmtDateTime(rec0?.created_at)}, BIOS ${str(rec0?.bios_version) || '?'}. ${final
      ? 'It completed validation then. A BIOS update or any hardware change since makes these values untested again.'
      : `It ${stopped ? `was stopped${str(rec0?.status_reason) ? ` (${str(rec0.status_reason)})` : ''}` : 'did not complete validation'}: these values are provisional. Do not enter them in the BIOS.`} This is not the current session’s sheet.`);
  } else {
    setAttr(state, 'data-tone', final ? 'ok' : 'warn');
    setText($('#results-head'), final ? 'Final: validated' : stopped ? 'Provisional: the session was stopped' : finished ? 'Not validated: provisional' : 'Provisional: not final yet');
    setText($('#results-why'), final
      ? 'Every validation stage passed in one clean pass. Enter each value in the BIOS Curve Optimizer menu, per core. Tap a row to tick it off.'
      : stopped
        ? `${str(sess?.status_reason) || 'It was stopped before validation completed'}. Do not enter these values in the BIOS.`
        : finished
          ? `The session finished, but ${why}. Do not enter these values in the BIOS as final values.`
          : 'Values can still change until the session completes every validation stage. Do not enter them in the BIOS yet.');
  }
  const ek = `${str(r.session_id)}|${R.margin}`;
  if (ek !== R.enteredKey || !final || hist) { R.enteredKey = ek; R.entered = new Set(); }
  body.replaceChildren(...(rows.length ? rows.map((c) => {
    const phase = str(c.phase), rec = num(c.recommended_bios), validated = num(c.validated);
    const kind = phase === 'excluded' ? 'excluded' : rec == null ? 'none' : foreign ? 'foreign' : final && c.provisional === false ? (hist ? 'past' : 'final') : 'prov';
    const core = str(c.core);
    const value = kind === 'excluded' || kind === 'none' ? '—' : fmtOff(rec);
    const cells = [
      h('span', { class: 'sr__core' }, 'Core', h('b', {}, core)),
      h('span', { class: 'sr__num' }, value),
      h('span', { class: 'sr__tag' },
        kind === 'prov' ? h('span', { class: 'badge badge--warning' }, 'provisional')
          : kind === 'foreign' ? h('span', { class: 'badge badge--danger' }, 'other machine')
            : kind === 'past' ? h('span', { class: 'badge' }, 'validated then')
              : kind === 'final' ? h('span', { class: `badge${R.entered.has(core) ? '' : ' badge--accent'}` }, R.entered.has(core) ? 'entered' : 'final')
                : h('span', { class: 'sr__note' }, kind === 'excluded' ? 'excluded: stays at stock' : phase === 'not_started' ? 'not started' : `not finished: ${phaseLabel(phase)}`)),
      h('span', { class: 'sr__side' }, validated == null ? '' : fmtOff(validated)),
    ];
    if (kind !== 'final') return h('li', {}, h('div', { class: 'sr', 'data-kind': kind }, cells));
    return h('li', {}, h('button', {
      type: 'button', class: 'sr', 'data-kind': kind, 'aria-pressed': R.entered.has(core) ? 'true' : 'false',
      'aria-label': `Core ${core}: ${value}, final. Mark as entered`,
      onclick: () => { if (R.entered.has(core)) R.entered.delete(core); else R.entered.add(core); renderResults(); },
    }, cells));
  }) : [h('li', { class: 'empty' }, 'No cores in this session.')]));
  const n = R.entered.size, total = rows.filter((c) => num(c.recommended_bios) != null).length;
  show($('#results-entered'), final && !hist && n > 0);
  setText($('#results-entered'), `${n} of ${total} ticked off as entered. The ticks live on this page only.`);
}

function clampMargin(v, fallback) {
  const n = Math.round(Number(v));
  return v === '' || v == null || !Number.isFinite(n) ? fallback : Math.min(10, Math.max(0, n));
}

function setMargin(v) {
  const m = clampMargin(v, R.margin);
  setText($('#margin'), String(m));
  $('#margin-dec').disabled = m <= 0;
  $('#margin-inc').disabled = m >= 10;
  if (m === R.margin) return;
  R.margin = m;
  store.set(MARGIN_KEY, String(m));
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
function sessionItem(x, wasOpen) {
  const status = str(x.status) || 'unknown';
  const tests = h('div', {});
  const mid = num(x.machine), foreign = mid != null && thisMachineId() != null && mid !== thisMachineId();
  const current = num(x.id) != null && num(x.id) === num(session()?.id);
  const body = h('div', { class: 'sess__body' },
    h('div', { class: 'actions' },
      num(x.id) != null ? h('a', { class: 'btn btn--sm', href: current ? '#/results' : `#/results/${x.id}` }, current ? 'Results sheet' : 'Results sheet (history)') : '',
      foreign ? h('span', { class: 'hint' }, `Ran on ${machineName(machineById(mid))}: history only.`) : ''),
    tests);
  const det = h('details', { class: 'sess', 'data-id': str(x.id) },
    h('summary', {},
      h('span', { class: 'sess__id' }, `#${str(x.id)}`),
      h('span', { class: 'sess__main' },
        h('span', { class: 'status', 'data-tone': SESSION_TONE[status] ?? null }, h('i', { class: 'status__dot' }), h('span', {}, status),
          foreign ? h('span', { class: 'badge' }, 'other machine') : ''),
        h('span', { class: 'sess__when' }, `${fmtDateTime(x.created_at)} · ${str(x.cpu_model).replace(/^AMD /, '') || 'CPU unknown'} · BIOS ${str(x.bios_version) || '?'}`)),
      h('span', { class: 'sess__done' }, `${num(x.cores_done) ?? '?'} / ${num(x.cores_total) ?? '?'} cores`),
      x.status_reason ? h('span', { class: 'sess__reason' }, `Reason: ${str(x.status_reason)}`) : ''),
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
        h('span', { class: 'what' }, str(t.label) || `test ${str(t.id)}`, t.message ? h('small', {}, str(t.message)) : ''));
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
  setText($('#set-title'), { devices: 'Devices', power: 'Session & power', cooling: 'Cooling', machines: 'Machines', config: 'Tuner config', system: 'System' }[sub] ?? 'Settings');

  if (core != null) openCore(core); else closeCore();
  if (was === 'settings/devices' && `${view}/${sub}` !== was) leaveDevices();
  if (view === 'settings' && sub === 'devices') { renderDevices(); loadDevices(); }
  if (view === 'pair') renderPairView();
  if (view === 'settings' && sub === 'cooling') loadFans();
  if (view === 'settings' && sub === 'machines') loadMachines();
  if (view === 'log') { L.flag = null; renderLogFlag(); }
  if (view === 'status' || view === 'cores') { scopeKick(); renderRecent(); }
}

// ------------------------------------------------------------------ clock

function tick() {
  const stale = S.lastData ? Date.now() - S.lastData > STALE_MS : performance.now() > STALE_MS;
  if (stale && !pollTimer) startPolling(); // stream silent: poll alongside until it delivers again
  if (stream && Date.now() - stream.at > STREAM_SILENT_MS) stream.ctl.abort(); // half-open: reconnect
  if (stale !== S.stale) {
    S.stale = stale;
    if (stale) announce('Connection to zencurved lost; retrying');
    scheduleRender();
  }
  renderStale();
  try { renderClock(); tickAdd(); tickCooling(); } catch (e) { console.warn('zencurve: clock skipped', e); }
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
  initScope($('#scope-canvas'));

  $('#primary').addEventListener('click', () => { if (!$('#primary').hasAttribute('data-hold')) runPrimary(); });
  $('#primary').addEventListener('hold', runPrimary);
  $('#stop').addEventListener('hold', runStop);
  for (const id of ['#poweroff', '#poweroff2']) $(id).addEventListener('change', (e) => setPowerOff(e.target.checked));
  for (const b of $$('[data-power]')) b.addEventListener('hold', () => runPower(b.dataset.power));

  R.margin = clampMargin(store.get(MARGIN_KEY), 2);
  setText($('#margin'), String(R.margin));
  $('#margin-dec').addEventListener('click', () => setMargin(R.margin - 1));
  $('#margin-inc').addEventListener('click', () => setMargin(R.margin + 1));
  $('#margin-dec').disabled = R.margin <= 0;
  $('#margin-inc').disabled = R.margin >= 10;
  $('#copy-results').addEventListener('click', () => {
    const text = str(S.results?.text);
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
    show($('#log-events'), v === 'events');
    show($('#log-sessions'), v === 'sessions');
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
    if (why === 'revoked') { // revoked from another device, or its key expired after 30 idle days
      setPairNotice('This device was unpaired or its pairing expired. It can still watch; pair it again to use the controls.');
      location.hash = '#/pair';
    }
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
    if (!document.hidden && !stream && !streamBusy) { streamRetryAt = 0; poll(); }
  });
}

init();
