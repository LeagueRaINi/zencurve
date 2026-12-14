// zencurve dashboard. Talks to zencurved per docs/api.md: SSE for live status and log lines,
// /api/status polling as the fallback, token-gated controls. Every value from the daemon
// may be null or unexpected; renderers read through util.js guards and never throw.
import {
  $, h, isObj, obj, arr, num, str, setText, setAttr, show, store,
  fmtOff, fmtNum, fmtDur, fmtClock, fmtTime, fmtDateTime, coreRanges, sparkPath, copyText,
} from './util.js';
import { initConfig } from './config.js';

const TOKEN_KEY = 'zencurve.token';
const MARGIN_KEY = 'zencurve.margin';
const HISTORY_MS = 10 * 60 * 1000; // telemetry kept in memory for the sparklines
const STALE_MS = 6000; // no status for this long = connection lost
const POLL_MS = 2000;
const MAX_LOG = 2000; // log lines kept in memory
const MAX_LOG_ROWS = 600; // log lines rendered
const SVGNS = 'http://www.w3.org/2000/svg';

const S = {
  status: null, statusPerf: 0, lastData: 0, skew: 0, system: null,
  samples: [],
  logs: [], logIds: new Set(), lastLogId: 0, syncedId: 0, unseen: 0, logLevel: 'info', logCore: '',
  conn: 'connecting', stale: false,
  results: null, resultsErr: '', resultsKey: null, margin: 2,
  sessionsKey: null, sessionRecords: new Map(), toolsKey: null, systemKey: null, coKey: null, coreOptsKey: null,
  busy: false,
};

// ------------------------------------------------------------------ vocabulary

const STATES = {
  starting: ['starting', 'idle'], fetching_tools: ['fetching tools', 'info'], idle: ['idle', 'idle'],
  running: ['running', 'run'], waiting: ['cooling down', 'warn'], paused: ['paused', 'warn'],
  quarantined: ['quarantined', 'bad'], complete: ['complete', 'good'], error: ['error', 'bad'],
};
const stateLabel = (st) => STATES[st]?.[0] ?? (str(st).replace(/_/g, ' ') || 'unknown');
const REASON_KIND = { paused: 'Paused:', quarantined: 'Quarantined:', error: 'Cannot operate:' };

const PHASES = {
  not_started: ['idle', 'not started'], coarse_search: ['search', 'coarse search'],
  fine_search: ['search', 'fine search'], settled: ['confirm', 'settled'], confirming: ['confirm', 'confirming'],
  confirmed: ['confirm', 'confirmed'], failed_confirm: ['failed', 'failed confirm'],
  backoff_preconfirm: ['backoff', 'back-off pre-confirm'], backoff_confirming: ['backoff', 'back-off confirm'],
  hardening_t1: ['harden', 'hardening T1'], hardening_t2: ['harden', 'hardening T2'], hardened: ['done', 'hardened'],
};
function phaseInfo(p) {
  const k = str(p);
  if (Object.hasOwn(PHASES, k)) return PHASES[k];
  const m = /^hardening_t(\d+)$/.exec(k);
  if (m) return ['harden', `hardening T${m[1]}`];
  return ['idle', k ? k.replace(/_/g, ' ') : 'unknown'];
}

function sessionPhaseText(p) {
  if (!isObj(p)) return '';
  const kind = str(p.kind);
  if (kind === 'validating') {
    const st = num(p.stage), of = num(p.of);
    if (st == null) return 'validating';
    if (of == null) return `validating stage ${st}`;
    return st <= of ? `validating stage ${st} of ${of}` : `validating stage ${st} (${of} stages enabled)`;
  }
  const known = { preflight: 'preflight: system check at stock', searching: 'searching', hunting: 'crash hunt',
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
  if (!isObj(w)) return '—';
  const k = str(w.kind);
  let t = Object.hasOwn(WORKLOADS, k) ? WORKLOADS[k] : k || 'unknown';
  if (k === 'single' && w.spectrum === true) t += ', spectrum (bursts + idle watch)';
  if (k === 'memory' && num(w.mb_per_core) != null) t += `, ${w.mb_per_core} MB per core`;
  const spec = specText(w.spec);
  return spec ? `${t} · ${spec}` : t;
}

// ------------------------------------------------------------------ HTTP

const serverNow = () => Date.now() + S.skew;

async function request(method, url, body, token) {
  const headers = {};
  if (body !== undefined) headers['Content-Type'] = 'application/json';
  if (token) headers.Authorization = `Bearer ${token}`;
  let r;
  try {
    r = await fetch(url, { method, headers, cache: 'no-store', body: body === undefined ? undefined : JSON.stringify(body) });
  } catch {
    throw new Error('zencurved is unreachable');
  }
  const date = Date.parse(r.headers.get('Date') || '');
  if (Number.isFinite(date)) S.skew = date + 500 - Date.now(); // Date has 1 s resolution
  let data = null;
  try { data = await r.json(); } catch { data = null; }
  return { ok: r.ok, status: r.status, data };
}

async function getJSON(url) {
  const r = await request('GET', url);
  if (!r.ok) throw Object.assign(new Error(str(obj(r.data).error) || `HTTP ${r.status}`), { status: r.status });
  return r.data;
}

function askToken(message) {
  const dlg = $('#token-dialog'), input = $('#token-input'), err = $('#token-error');
  setText(err, message);
  show(err, !!message);
  input.value = '';
  input.type = 'password';
  $('#token-show').checked = false;
  if (typeof dlg.showModal !== 'function') {
    const t = window.prompt(`${message ? `${message}\n\n` : ''}Control token (shown on the machine's console):`);
    return Promise.resolve(t && t.trim() ? t.trim() : null);
  }
  return new Promise((resolve) => {
    dlg.returnValue = '';
    dlg.addEventListener('close', () => resolve(dlg.returnValue === 'ok' && input.value.trim() ? input.value.trim() : null), { once: true });
    dlg.showModal();
    input.focus();
  });
}

/** Control request with the token; asks for it first, again after a 401. */
async function authed(method, url, body) {
  let token = store.get(TOKEN_KEY), message = '';
  for (;;) {
    if (!token) {
      token = await askToken(message);
      if (!token) return { cancelled: true, rejected: !!message };
      store.set(TOKEN_KEY, token);
      renderTokenButton();
    }
    const r = await request(method, url, body, token);
    if (r.status !== 401) return r;
    store.set(TOKEN_KEY, null);
    renderTokenButton();
    token = null;
    message = `The daemon rejected the token (401: ${str(obj(r.data).error) || 'token required'}). Enter the token shown on the machine’s console.`;
  }
}

function renderTokenButton() {
  show($('#forget-token'), !!store.get(TOKEN_KEY));
}

// ------------------------------------------------------------------ live connection

let es = null, pollTimer = 0, polling = false, sseRetryAt = 0, sseDelay = 5000;

function parse(text) {
  try { return JSON.parse(text); } catch { return null; }
}

function connect() {
  if (typeof EventSource !== 'function') return startPolling();
  let me, fails = 0;
  try { me = new EventSource('api/stream'); } catch { return startPolling(); }
  es = me;
  me.addEventListener('open', () => {
    if (me !== es) return;
    fails = 0;
    sseDelay = 5000;
    backfill(); // lines logged before this connection (the server replays only on reconnects)
  });
  me.addEventListener('status', (ev) => {
    if (me !== es) return;
    const s = parse(ev.data);
    if (!isObj(s)) return;
    stopPolling();
    setConn('live');
    onStatus(s);
  });
  me.addEventListener('log', (ev) => {
    const line = parse(ev.data);
    if (isObj(line)) addLogs([line], false);
  });
  me.addEventListener('error', () => {
    if (me !== es) return;
    startPolling(); // bridge the gap; the first SSE status stops it again
    if (S.conn !== 'polling') setConn('reconnecting');
    // The browser retries by itself (with Last-Event-ID). If it gave up or the stream keeps
    // failing, stay on polling and let a successful poll retry SSE with backoff.
    if (me.readyState === 2 || ++fails >= 3) {
      me.close();
      es = null;
      sseRetryAt = Date.now() + sseDelay;
      sseDelay = Math.min(sseDelay * 2, 60000);
    }
  });
}

function startPolling() {
  if (pollTimer) return;
  pollTimer = setInterval(poll, POLL_MS);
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
    const s = await getJSON('api/status');
    if (isObj(s)) {
      if (!es || es.readyState !== 1) setConn('polling');
      onStatus(s);
    }
    await backfill();
    if (!es && Date.now() >= sseRetryAt) connect();
  } catch { /* the banner shows the outage; the next poll retries */ }
  finally { polling = false; }
}

async function refreshStatus() {
  try {
    const s = await getJSON('api/status');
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
  sample(obj(s.telemetry));
  announceChanges(prev, s);
  if (S.stale) {
    S.stale = false;
    show($('#banner'), false);
    renderConn();
    announce('Connection to zencurved restored');
    loadSystem(); // the daemon may have rebooted
  }
  const rk = resultsKey(s);
  if (rk !== S.resultsKey) { S.resultsKey = rk; queueResults(); }
  const d = obj(s.daemon), sess = obj(s.session);
  const sk = `${str(sess.id)}|${str(d.state)}|${str(obj(sess.phase).kind)}`;
  if (sk !== S.sessionsKey) { S.sessionsKey = sk; queueSessions(); }
  scheduleRender();
}

function sample(t) {
  const at = num(t.at);
  if (at == null) return;
  const last = S.samples[S.samples.length - 1];
  if (last && at <= last.at) {
    if (at < last.at - 60000) S.samples = []; // server clock went back (reboot): start over
    else return;
  }
  const mhz = isObj(t.core_mhz) ? t.core_mhz : {};
  let max = null;
  for (const v of Object.values(mhz)) if (num(v) != null && (max == null || v > max)) max = v;
  S.samples.push({ at, tctl: num(t.tctl_c), w: num(t.package_w), v: num(t.vcore_v), mhz, max });
  const cut = at - HISTORY_MS;
  let drop = 0;
  while (drop < S.samples.length && S.samples[drop].at < cut) drop++;
  if (drop) S.samples.splice(0, drop);
}

function announce(text) {
  setText($('#announce'), text);
}

function announceChanges(prev, s) {
  const a = obj(prev?.daemon), b = obj(s.daemon);
  if (!prev || a.state !== b.state || a.reason !== b.reason) {
    announce(`zencurved ${stateLabel(b.state)}${b.reason ? `: ${str(b.reason)}` : ''}`);
    return;
  }
  const pa = sessionPhaseText(obj(prev.session).phase), pb = sessionPhaseText(obj(s.session).phase);
  if (pa !== pb && pb) announce(`Session ${pb}`);
}

// ------------------------------------------------------------------ event log

let bfRun = null, bfAgain = false;

/** Fetch every line after the last contiguous id we hold (pages of 1000). */
function backfill() {
  if (bfRun) { bfAgain = true; return bfRun; }
  bfRun = (async () => {
    do {
      bfAgain = false;
      for (let page = 0; page < 200; page++) {
        const from = S.syncedId;
        const d = await getJSON(`api/events?after=${from}&limit=1000`);
        const events = arr(obj(d).events);
        addLogs(events, true);
        const top = Math.max(from, ...events.map((e) => obj(e).id).filter(Number.isSafeInteger));
        S.syncedId = top;
        if (!events.length || top <= from) break; // a server may cap pages below 1000: stop on empty
      }
    } while (bfAgain);
  })().catch(() => {}).finally(() => { bfRun = null; });
  return bfRun;
}

function addLogs(list, fromPage) {
  const added = [];
  let resort = false;
  for (const line of list) {
    const id = obj(line).id;
    if (!Number.isSafeInteger(id) || S.logIds.has(id)) continue;
    S.logIds.add(id);
    if (id < S.lastLogId) resort = true;
    else S.lastLogId = id;
    S.logs.push(line);
    added.push(line);
  }
  if (!fromPage) while (S.logIds.has(S.syncedId + 1)) S.syncedId++;
  if (!added.length) return;
  if (resort) S.logs.sort((x, y) => x.id - y.id);
  if (S.logs.length > MAX_LOG) for (const old of S.logs.splice(0, S.logs.length - MAX_LOG)) S.logIds.delete(old.id);
  if (resort || added.length > 200) renderLogFull();
  else prependLogs(added);
}

const LEVEL_RANK = { info: 0, warn: 1, error: 2 };
function logPass(line) {
  if ((LEVEL_RANK[line.level] ?? 0) < LEVEL_RANK[S.logLevel]) return false;
  if (S.logCore === 'none') return line.core == null;
  if (S.logCore !== '') return String(line.core) === S.logCore;
  return true;
}

function logRow(line) {
  const level = Object.hasOwn(LEVEL_RANK, line.level) ? line.level : 'info';
  const core = num(line.core);
  return h('li', { class: `lv-${level}` },
    h('time', {}, fmtTime(line.at)),
    h('span', { class: 'lvl' }, level),
    core != null ? h('span', { class: 'lcore' }, `core ${core}`) : '',
    h('span', { class: 'lmsg' }, str(line.message)));
}

function renderLogFull() {
  const log = $('#log');
  const rows = [];
  for (let i = S.logs.length - 1; i >= 0 && rows.length < MAX_LOG_ROWS; i--) {
    if (logPass(S.logs[i])) rows.push(logRow(S.logs[i]));
  }
  log.replaceChildren(...rows);
  if (!rows.length) log.append(h('li', { class: 'empty' }, S.logs.length ? 'No events match the filter.' : 'No events yet.'));
  S.unseen = 0;
  renderNewer();
}

function prependLogs(lines) {
  const log = $('#log');
  const fresh = lines.filter(logPass);
  if (!fresh.length) return;
  const atTop = log.scrollTop < 8;
  const before = log.scrollHeight;
  log.querySelector('li.empty')?.remove();
  const frag = document.createDocumentFragment();
  for (let i = fresh.length - 1; i >= 0; i--) frag.append(logRow(fresh[i]));
  log.prepend(frag);
  if (!atTop) { // the reader scrolled away: keep their place, count what arrived above
    log.scrollTop += log.scrollHeight - before;
    S.unseen += fresh.length;
    renderNewer();
  }
  while (log.childElementCount > MAX_LOG_ROWS) log.lastElementChild.remove();
}

function renderNewer() {
  const b = $('#log-newer');
  setText(b, `Show ${S.unseen} newer`);
  show(b, S.unseen > 0);
}

function renderCoreFilter() {
  const cores = arr(S.status?.cores).map((r) => num(obj(r).core)).filter((c) => c != null);
  const list = cores.length ? cores : arr(obj(S.system?.cpu).cores).map((r) => num(obj(r).core)).filter((c) => c != null);
  const key = list.join(',');
  if (key === S.coreOptsKey) return;
  S.coreOptsKey = key;
  const sel = $('#log-core');
  const keep = sel.value;
  sel.replaceChildren(h('option', { value: '' }, 'all'), h('option', { value: 'none' }, 'daemon only'),
    ...[...new Set(list)].sort((a, b) => a - b).map((c) => h('option', { value: String(c) }, `core ${c}`)));
  sel.value = [...sel.options].some((o) => o.value === keep) ? keep : '';
}

// ------------------------------------------------------------------ rendering

let renderQueued = false;
function scheduleRender() {
  if (renderQueued) return;
  renderQueued = true;
  requestAnimationFrame(() => {
    renderQueued = false;
    for (const fn of [renderHeader, renderControls, renderTest, renderCores, renderTelemetry, renderTools, renderSystem, renderCoreFilter]) {
      try { fn(); } catch (e) { console.warn(`zencurve: ${fn.name} skipped`, e); }
    }
  });
}

function renderHeader() {
  const s = S.status ?? {};
  const d = obj(s.daemon), sess = isObj(s.session) ? s.session : null;
  const st = str(d.state);
  const badge = $('#state-badge');
  const unvalidated = st === 'complete' && !valuesFinal();
  setText(badge, S.status ? (unvalidated ? 'finished, not validated' : stateLabel(st)) : 'connecting');
  badge.className = `badge st-${unvalidated ? 'warn' : STATES[st]?.[1] ?? 'unknown'}`;
  const since = num(d.since_at);
  setAttr(badge, 'title', since != null ? `since ${fmtTime(since)}` : null);
  show($('#sim-badge'), d.simulate === true);

  const reason = str(d.reason);
  show($('#reason'), !!reason);
  $('#reason').className = `reason r-${STATES[st]?.[1] ?? 'warn'}`;
  setText($('#reason-kind'), REASON_KIND[st] ?? 'Note:');
  setText($('#reason-text'), reason);
  // A stopped session stays in `session` for display; its status and reason are in /api/sessions.
  const rec = sessionRecord(sess);
  const stopped = str(rec?.status) === 'stopped';
  const sreason = stopped ? str(rec.status_reason) || 'stopped' : sess ? str(sess.reason) : '';
  show($('#reason2'), !!sreason && sreason !== reason);
  setText($('#reason2-kind'), stopped ? 'Stopped:' : 'Session:');
  setText($('#reason2-text'), sreason);

  let phase = '';
  if (sess) {
    phase = `session ${str(sess.id) || '?'}`;
    const p = stopped ? 'stopped' : sessionPhaseText(sess.phase);
    if (p) phase += ` · ${p}`;
    if (!stopped && sess.validation_dirty === true) phase += ' · re-validation owed';
  } else if (S.status) phase = 'no session';
  setText($('#phase'), phase);

  const sys = obj(S.system);
  setText($('#cpu-model'), str(obj(sys.cpu).model) || 'CPU unknown');
  setText($('#bios'), str(obj(sys.bios).version) || 'unknown');
  document.title = S.status ? `${stateLabel(st)} · zencurve` : 'zencurve';
}

const CONN = { live: ['live', 'ok'], polling: ['polling every 2 s', 'warn'], reconnecting: ['reconnecting…', 'warn'], connecting: ['connecting…', 'warn'] };
function renderConn() {
  const [label, tone] = S.stale ? ['offline', 'bad'] : CONN[S.conn] ?? [S.conn, 'warn'];
  const el = $('#conn');
  setText(el, label);
  el.className = `conn c-${tone}`;
}

const CAN = {
  start: (st) => st === 'idle' || st === 'complete',
  pause: (st) => st === 'running' || st === 'waiting',
  resume: (st) => st === 'paused' || st === 'quarantined',
  stop: (st) => st === 'running' || st === 'waiting' || st === 'paused' || st === 'quarantined',
};
const HINTS = {
  starting: 'The daemon is starting.',
  fetching_tools: 'Start is available once every stress tool is downloaded and verified.',
  idle: 'Start runs a new session with the saved config.',
  running: 'Pause cancels the running test; it is re-planned on resume.',
  waiting: 'Cooling down between tests.',
  paused: 'Resume continues the session; Stop ends it and restores stock offsets.',
  quarantined: 'Read the reason, fix the cause, then resume or stop.',
  complete: 'Start begins a new session.',
  error: 'The daemon cannot operate until the reason above is fixed.',
};

function renderControls() {
  const st = str(obj(S.status?.daemon).state);
  for (const b of document.querySelectorAll('[data-action]')) {
    const can = !S.busy && !!S.status && CAN[b.dataset.action](st);
    if (b.disabled === can) b.disabled = !can;
  }
  setText($('#ctl-hint'), S.status ? HINTS[st] ?? '' : 'Waiting for the daemon…');
}

const NO_TEST = {
  starting: 'The daemon is starting…',
  fetching_tools: 'Downloading and verifying the stress tools. A session can start once all are verified.',
  idle: 'No session. Press Start to tune with the saved config.',
  running: 'Planning the next test…',
  waiting: 'Waiting…',
  paused: 'Paused: no test runs. Resume re-plans the interrupted test.',
  quarantined: 'Quarantined: no test runs until you resume or stop.',
  complete: 'Session complete. The results below are final.',
  unvalidated: 'Session finished, but the values are NOT validated; see Results.',
  error: 'The daemon cannot operate; see the reason above.',
};

function renderTest() {
  const s = S.status ?? {};
  const st = str(obj(s.daemon).state);
  const t = isObj(s.test) ? s.test : null, w = !t && isObj(s.wait) ? s.wait : null;
  show($('#test-box'), !!t);
  show($('#wait-box'), !!w);
  const tools = arr(s.tools).filter(isObj);
  show($('#test-tools'), st === 'fetching_tools' || tools.some((x) => x.state !== 'verified'));
  const rec = sessionRecord(isObj(s.session) ? s.session : null);
  const key = st === 'complete' && !valuesFinal() ? 'unvalidated' : st;
  let none = t || w ? '' : S.status ? NO_TEST[key] ?? 'No test is running.' : 'Waiting for the daemon…';
  if (none && str(rec?.status) === 'stopped') none = `Session ${str(rec.id)} was stopped; every core is back at stock. Start begins a new session.`;
  setText($('#test-none'), none);
  show($('#test-none'), !!none);
  if (t) {
    setText($('#test-label'), str(t.label) || 'unnamed test');
    setText($('#test-workload'), workloadText(t.workload));
    const stressed = arr(t.stressed).map(num).filter((c) => c != null);
    setText($('#test-cores'), stressed.length
      ? `${stressed.length === 1 ? 'core' : 'cores'} ${coreRanges(stressed)}${stressed.length > 1 ? ` (${stressed.length})` : ''}` : '—');
    const cap = num(t.freq_cap_mhz);
    show($('#test-cap-row'), cap != null);
    setText($('#test-cap'), cap == null ? '' : `${Math.round(cap)} MHz (tests a point below the top of the V/f curve)`);
    setText($('#test-id'), `#${str(t.id) || '?'} · started ${fmtTime(t.started_at)}`);
    const key = JSON.stringify([t.co, stressed]);
    if (key !== S.coKey) {
      S.coKey = key;
      const on = new Set(stressed);
      const entries = Object.entries(obj(t.co)).map(([k, v]) => [Number(k), v]).filter(([k]) => Number.isFinite(k)).sort((a, b) => a[0] - b[0]);
      $('#test-co').replaceChildren(...(entries.length ? entries.map(([k, v]) => h('li', { class: on.has(k) ? 'on' : '' },
        h('span', {}, `C${k}`), h('b', { class: 'num' }, fmtOff(v)), on.has(k) ? h('span', { class: 'sr-only' }, ' (stressed)') : ''))
        : [h('li', { class: 'empty' }, 'every core at its baseline')]));
    }
  }
  if (w) setText($('#wait-reason'), str(w.reason) || 'cooldown');
  renderProgress();
}

function renderProgress() {
  const s = S.status ?? {};
  const t = isObj(s.test) ? s.test : null;
  if (t) {
    const dur = num(t.duration_s), base = num(t.elapsed_s);
    const ticking = str(obj(s.daemon).state) === 'running' && !S.stale;
    let el = base == null ? null : base + (ticking ? (performance.now() - S.statusPerf) / 1000 : 0);
    if (el != null && dur != null) el = Math.min(el, dur);
    const bar = $('#test-progress');
    if (el != null && dur != null && dur > 0) bar.value = el / dur;
    else bar.removeAttribute('value');
    setText($('#test-time'), `${fmtClock(el)} / ${fmtClock(dur)}${el != null && dur != null ? ` · ${fmtClock(Math.ceil(dur - el))} left` : ''}`);
  }
  const w = !t && isObj(s.wait) ? s.wait : null;
  if (w) {
    const until = num(w.until_at);
    const left = until == null ? null : (until - serverNow()) / 1000;
    setText($('#wait-left'), left == null ? 'until further notice' : left > 0 ? `${fmtClock(Math.ceil(left))} left` : 'ending now');
  }
}

const cards = new Map();

function makeCard(core) {
  const path = document.createElementNS(SVGNS, 'path');
  const svg = document.createElementNS(SVGNS, 'svg');
  for (const [k, v] of [['class', 'spark'], ['viewBox', '0 0 100 24'], ['preserveAspectRatio', 'none'], ['aria-hidden', 'true']]) svg.setAttribute(k, v);
  svg.append(path);
  const k = {
    name: h('span', { class: 'c-name' }, `Core ${core}`), flag: h('span', { class: 'c-flag' }),
    phase: h('span', { class: 'c-phase' }), cur: h('span', { class: 'c-cur num' }), best: h('span', { class: 'c-best num' }),
    badges: h('span', { class: 'c-badges' }), meta: h('span', { class: 'c-meta' }), mhz: h('span', { class: 'c-mhz num' }),
    path, badgeKey: null,
  };
  k.el = h('li', { class: 'core' },
    h('div', { class: 'c-head' }, k.name, k.flag), k.phase,
    h('div', { class: 'c-off' }, k.cur, k.best), k.badges, k.meta,
    h('div', { class: 'c-clock' }, k.mhz, svg));
  return k;
}

function renderCores() {
  const s = S.status ?? {};
  const grid = $('#cores');
  const seen = new Set();
  const rows = arr(s.cores).filter((r) => isObj(r) && num(r.core) != null)
    .sort((a, b) => a.core - b.core).filter((r) => !seen.has(r.core) && seen.add(r.core));
  const dense = rows.length > 16;
  grid.classList.toggle('dense', dense);
  setText($('#cores-count'), rows.length ? `(${rows.length})` : '');
  const detected = arr(obj(S.system?.cpu).cores).length;
  setText($('#cores-empty'), rows.length ? '' : `${isObj(s.session) ? 'No per-core data yet.' : 'No session yet.'}${detected ? ` ${detected} cores detected.` : ''}`);
  show($('#cores-empty'), !rows.length);
  const [t0, t1] = sampleWindow();
  const step = Math.max(1, Math.ceil(S.samples.length / 150));
  const mhzNow = obj(obj(s.telemetry).core_mhz);
  rows.forEach((r, i) => {
    let k = cards.get(r.core);
    if (!k) { k = makeCard(r.core); cards.set(r.core, k); }
    if (grid.children[i] !== k.el) grid.insertBefore(k.el, grid.children[i] ?? null);
    const [cls, label] = phaseInfo(r.phase);
    const testing = r.in_test === true;
    const className = `core ph-${cls}${testing ? ' testing' : ''}`;
    if (k.el.className !== className) k.el.className = className;
    setText(k.flag, testing ? 'in test' : '');
    setText(k.phase, label);
    setText(k.cur, fmtOff(r.current));
    setText(k.best, `best ${fmtOff(r.best)}`);
    const badges = [];
    if (r.provisional !== false) badges.push(['prov', 'provisional']);
    const crashes = num(r.crash_count), thermal = num(r.thermal_aborts), tier = num(r.hardening_tier);
    if (crashes) badges.push(['crash', `${crashes} crash${crashes === 1 ? '' : 'es'}`]);
    if (thermal) badges.push(['therm', `${thermal} thermal stop${thermal === 1 ? '' : 's'}`]);
    if (tier != null) badges.push(['htier', `tier ${tier + 1}`]);
    const bk = badges.map((b) => b.join(':')).join('|');
    if (bk !== k.badgeKey) {
      k.badgeKey = bk;
      k.badges.replaceChildren(...badges.map(([c, t]) => h('span', { class: `chip ${c}` }, t)));
    }
    const base = num(r.baseline);
    setText(k.meta, `tested ${fmtDur(r.tested_s)}${base ? ` · baseline ${fmtOff(base)}` : ''}`);
    const key = String(r.core), mhz = num(mhzNow[key]);
    setText(k.mhz, mhz == null ? '— MHz' : `${Math.round(mhz)} MHz`);
    if (!dense) {
      const pts = [];
      for (let j = 0; j < S.samples.length; j += step) pts.push([S.samples[j].at, num(S.samples[j].mhz[key])]);
      setAttr(k.path, 'd', sparkPath(pts, t0, t1, 800).d || null);
    }
    setAttr(k.el, 'aria-label', `Core ${r.core}: ${label}, current ${fmtOff(r.current)}, best ${fmtOff(r.best)}${badges.length ? `, ${badges.map((b) => b[1]).join(', ')}` : ''}${testing ? ', in test' : ''}`);
  });
  for (const [c, k] of cards) if (!seen.has(c)) { k.el.remove(); cards.delete(c); }
}

/**
 * Sparkline window on the samples' own clock (telemetry.at), ending at the newest sample:
 * the data we have, at least 1 min, at most HISTORY_MS.
 */
function sampleWindow() {
  const n = S.samples.length;
  const t1 = n ? S.samples[n - 1].at : 0, first = n ? S.samples[0].at : 0;
  return [t1 - Math.min(HISTORY_MS, Math.max(60000, t1 - first)), t1];
}

const METRICS = {
  tctl: { get: (x) => x.tctl, now: (t) => num(t.tctl_c), fmt: (v) => fmtNum(v, 1, ' °C'), span: 10 },
  power: { get: (x) => x.w, now: (t) => num(t.package_w), fmt: (v) => fmtNum(v, 1, ' W'), span: 20 },
  vcore: { get: (x) => x.v, now: (t) => num(t.vcore_v), fmt: (v) => fmtNum(v, 3, ' V'), span: 0.1 },
  mhz: { get: (x) => x.max, now: (t) => { const v = Object.values(obj(t.core_mhz)).map(num).filter((x) => x != null); return v.length ? Math.max(...v) : null; }, fmt: (v) => fmtNum(v, 0, ' MHz'), span: 500 },
};

function renderTelemetry() {
  const t = obj(S.status?.telemetry);
  const [t0, t1] = sampleWindow();
  setText($('#tele-span'), `last ${t1 - t0 >= HISTORY_MS ? '10 min' : fmtDur((t1 - t0) / 1000)}`);
  for (const el of document.querySelectorAll('.metric')) {
    const m = METRICS[el.dataset.m];
    if (!m) continue;
    const v = m.now(t);
    setText(el.querySelector('.m-val'), v == null ? (S.status ? 'no sensor' : '—') : m.fmt(v));
    const { d, lo, hi } = sparkPath(S.samples.map((x) => [x.at, m.get(x)]), t0, t1, m.span);
    setAttr(el.querySelector('path'), 'd', d || null);
    setText(el.querySelector('.m-range'), lo == null ? '' : `${m.fmt(lo)} – ${m.fmt(hi)}`);
  }
  renderBars(t);
}

function renderBars(t) {
  const svg = $('#mhz-bars');
  const mhz = obj(t.core_mhz);
  const sysCores = arr(obj(S.system?.cpu).cores).filter(isObj);
  let cores = arr(S.status?.cores).map((r) => num(obj(r).core)).filter((c) => c != null);
  if (!cores.length) cores = Object.keys(mhz).map(Number).filter(Number.isFinite);
  cores = [...new Set(cores)].sort((a, b) => a - b);
  const stressed = new Set(arr(obj(S.status?.test).stressed));
  const topSys = Math.max(0, ...sysCores.map((c) => num(c.max_mhz) ?? 0));
  const vals = cores.map((c) => num(mhz[String(c)]));
  const top = Math.max(1000, topSys, ...vals.map((v) => v ?? 0));
  if (svg.childElementCount !== cores.length) {
    svg.replaceChildren(...cores.map(() => document.createElementNS(SVGNS, 'rect')));
  }
  const n = cores.length, w = n ? 100 / n : 0, gap = n > 1 ? Math.min(0.6, w * 0.2) : 0;
  cores.forEach((c, i) => {
    const rect = svg.children[i], v = vals[i] ?? 0, hgt = Math.max(0.5, (v / top) * 39);
    setAttr(rect, 'x', (i * w + gap / 2).toFixed(2));
    setAttr(rect, 'width', Math.max(0.1, w - gap).toFixed(2));
    setAttr(rect, 'y', (40 - hgt).toFixed(2));
    setAttr(rect, 'height', hgt.toFixed(2));
    setAttr(rect, 'class', stressed.has(c) ? 'on' : null);
  });
  const known = vals.filter((v) => v != null);
  setAttr(svg, 'aria-label', known.length
    ? (n <= 16 ? `Per-core clocks: ${cores.map((c, i) => `core ${c} ${vals[i] == null ? 'unknown' : `${Math.round(vals[i])} MHz`}`).join(', ')}`
      : `Per-core clocks for ${n} cores: ${Math.round(Math.min(...known))} to ${Math.round(Math.max(...known))} MHz`)
    : 'Per-core clocks: no data');
  setText($('#mhz-axis'), n ? `core ${cores[0]} → core ${cores[n - 1]} · full height ${Math.round(top)} MHz` : 'no clock data');
}

function toolItem(t) {
  const state = str(t.state) || 'unknown', p = num(t.progress);
  const name = str(t.name) || 'tool';
  return h('li', { class: 'tool' },
    h('span', { class: 't-name' }, name, ' ', h('span', { class: 'hint' }, str(t.version))),
    h('span', { class: `chip t-${state}` }, state === 'downloading' && p != null ? `downloading ${Math.round(p * 100)}%` : state),
    state === 'downloading' ? h('progress', { max: 1, value: p, 'aria-label': `${name} download progress` }) : '',
    t.error ? h('p', { class: 'error' }, str(t.error)) : '');
}

function renderTools() {
  const tools = arr(S.status?.tools).filter(isObj);
  const key = JSON.stringify(tools.map((t) => [t.name, t.version, t.state, num(t.progress) == null ? null : Math.round(t.progress * 100), t.error]));
  if (key === S.toolsKey) return;
  S.toolsKey = key;
  for (const ul of document.querySelectorAll('[data-tools]')) {
    ul.replaceChildren(...(tools.length ? tools.map(toolItem) : [h('li', { class: 'empty' }, 'No tool status reported.')]));
  }
}

function addressLink(a) {
  const host = a.includes(':') ? `[${a}]` : a;
  return /^[0-9a-fA-F.:]+$/.test(a) ? h('a', { href: `http://${host}/` }, a) : a;
}

function renderSystem() {
  const sys = obj(S.system), s = S.status ?? {};
  const cpu = obj(sys.cpu), smu = obj(sys.smu), bios = obj(sys.bios), net = obj(sys.network);
  const d = obj(s.daemon), sup = obj(s.supervisor), wd = obj(s.watchdog), last = obj(sup.last);
  const cores = arr(cpu.cores).filter(isObj);
  const ccds = new Set(cores.map((c) => num(c.ccd)).filter((c) => c != null));
  const x3d = arr(cpu.x3d_ccds);
  const range = arr(smu.co_range);
  let supText = 'unknown';
  if (sup.present === false) supText = 'none (optional ESP32 for cold power cycles)';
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
  if (key === S.systemKey) return;
  S.systemKey = key;
  $('#system-kv').replaceChildren(...rows.map(([k, v]) => h('div', {}, h('dt', {}, k),
    h('dd', {}, Array.isArray(v) ? (v.length ? v.flatMap((a, i) => (i ? [', ', addressLink(a)] : [addressLink(a)])) : '—') : v || '—'))));
}

async function loadSystem() {
  try {
    const d = await getJSON('api/system');
    if (isObj(d)) { S.system = d; scheduleRender(); }
  } catch { /* retried on reconnect and every 5 min */ }
}

// ------------------------------------------------------------------ results

let resultsSeq = 0, resultsTimer = 0;

/**
 * Final only when the results say complete AND no core is provisional (I9). Before the
 * results load, the status rows decide.
 */
function valuesFinal() {
  const r = S.results;
  const rows = arr(r ? r.cores : S.status?.cores).filter(isObj);
  const complete = r ? r.complete === true : str(obj(S.status?.daemon).state) === 'complete';
  return complete && rows.length > 0 && rows.every((c) => c.provisional === false);
}

function resultsKey(s) {
  if (!isObj(s.session)) return 'none';
  return JSON.stringify([s.session.id, obj(s.session.phase).kind, str(obj(s.daemon).state),
    arr(s.cores).map((r) => (isObj(r) ? [r.core, r.best, r.phase, r.provisional] : 0))]);
}

function queueResults(delay = 250) {
  clearTimeout(resultsTimer);
  resultsTimer = setTimeout(refreshResults, delay);
}

async function refreshResults() {
  const seq = ++resultsSeq;
  if (num(obj(S.status?.session).id) == null) {
    S.results = null;
    S.resultsErr = '';
    return renderResults();
  }
  try {
    const d = await getJSON(`api/results?margin=${S.margin}`);
    if (seq !== resultsSeq) return;
    S.results = isObj(d) ? d : null;
    S.resultsErr = '';
  } catch (e) {
    if (seq !== resultsSeq) return;
    S.results = null;
    S.resultsErr = e.status === 404 ? 'No session yet: results appear once a session runs.' : `Could not load the results: ${e.message}`;
  }
  renderResults();
}

function renderResults() {
  const r = S.results, state = $('#results-state'), body = $('#results-body');
  const copy = $('#copy-results');
  setText($('#results-text'), str(r?.text));
  copy.disabled = !str(r?.text);
  show($('#results-table'), !!r);
  show($('#results-text-box'), !!str(r?.text));
  if (!r) {
    state.className = 'final none';
    setText(state, S.resultsErr || (isObj(S.status?.session) ? 'Loading the results…' : 'No session yet: results appear once a session runs.'));
    body.replaceChildren();
    return;
  }
  const final = valuesFinal();
  const rec = S.sessionRecords.get(str(r.session_id));
  const stopped = str(rec?.status) === 'stopped';
  const sess = obj(S.status?.session);
  const finished = str(obj(sess.phase).kind) === 'complete' || str(rec?.status) === 'completed';
  const why = (str(sess.reason) || str(rec?.status_reason) || 'not every core passed every validation stage').replace(/[.\s]+$/, '');
  state.className = `final ${final ? 'done' : 'provisional'}`;
  setText(state, final
    ? 'Final: every validation stage passed. Enter the BIOS values per core in the Curve Optimizer menu.'
    : stopped
      ? 'Provisional, not final: this session was stopped before it completed validation. Do not enter these values in the BIOS.'
      : finished
        ? `Session finished, but these values are NOT validated: ${why}. Do not enter them in the BIOS as final values.`
        : 'Provisional, not final: values can still change until the session completes every validation stage. Do not enter them in the BIOS yet.');
  const rows = arr(r.cores).filter(isObj);
  body.replaceChildren(...(rows.length ? rows.map((c) => {
    const prov = c.provisional !== false;
    const [cls, label] = phaseInfo(c.phase);
    const rec = num(c.recommended_bios);
    return h('tr', { class: prov ? 'prov' : '' },
      h('th', { scope: 'row' }, `Core ${str(c.core)}`),
      h('td', {}, h('span', { class: `ph-chip ph-${cls}` }, label)),
      h('td', { class: 'num' }, fmtOff(c.validated)),
      h('td', { class: 'num bios' }, rec == null ? h('span', { class: 'hint' }, 'not finished') : fmtOff(rec),
        rec != null && prov ? h('span', { class: 'chip prov' }, 'provisional') : ''));
  }) : [h('tr', {}, h('td', { colSpan: 4, class: 'empty' }, 'No cores in this session.'))]));
}

function clampMargin(v, fallback) {
  const n = Math.round(Number(v));
  return v === '' || v == null || !Number.isFinite(n) ? fallback : Math.min(10, Math.max(0, n));
}

function setMargin(v) {
  const m = clampMargin(v, S.margin);
  $('#margin').value = String(m);
  if (m === S.margin) return;
  S.margin = m;
  store.set(MARGIN_KEY, String(m));
  queueResults(150);
}

// ------------------------------------------------------------------ sessions

let sessionsTimer = 0, allSessions = false;
const SESSIONS_SHOWN = 6;

/** The /api/sessions row of the status session (status, status_reason), if known. */
function sessionRecord(sess) {
  return sess ? S.sessionRecords.get(str(sess.id)) ?? null : null;
}
function queueSessions() {
  clearTimeout(sessionsTimer);
  sessionsTimer = setTimeout(refreshSessions, 500);
}

async function refreshSessions() {
  const ul = $('#sessions');
  try {
    const list = arr(obj(await getJSON('api/sessions')).sessions).filter(isObj);
    S.sessionRecords = new Map(list.map((x) => [str(x.id), x]));
    scheduleRender();
    renderResults(); // its wording depends on the session's status
    const open = new Set([...ul.querySelectorAll('details[open]')].map((d) => d.dataset.id));
    const shown = allSessions ? list : list.slice(0, SESSIONS_SHOWN);
    ul.replaceChildren(...(list.length ? shown.map((x) => sessionItem(x, open.has(str(x.id)))) : [h('li', { class: 'empty' }, 'No sessions yet.')]));
    if (shown.length < list.length) {
      ul.append(h('li', {}, h('button', { type: 'button', class: 'btn small',
        onclick: () => { allSessions = true; refreshSessions(); } }, `Show all ${list.length} sessions`)));
    }
  } catch (e) {
    ul.replaceChildren(h('li', { class: 'error' }, `Could not load sessions: ${e.message}`));
  }
}

function sessionItem(x, wasOpen) {
  const status = str(x.status) || 'unknown';
  const body = h('div', { class: 's-body' });
  const det = h('details', { 'data-id': str(x.id) },
    h('summary', {},
      h('span', { class: 's-id' }, `#${str(x.id)}`),
      h('span', { class: `chip s-${status}` }, status),
      h('span', { class: 's-when' }, fmtDateTime(x.created_at)),
      h('span', { class: 's-done num' }, `${num(x.cores_done) ?? '?'} / ${num(x.cores_total) ?? '?'} cores`)),
    x.status_reason ? h('p', { class: 'reason-small' }, `Reason: ${str(x.status_reason)}`) : '',
    h('p', { class: 'hint' }, `${str(x.cpu_model) || 'CPU unknown'} · BIOS ${str(x.bios_version) || '?'} · updated ${fmtDateTime(x.updated_at)}`),
    body);
  det.addEventListener('toggle', () => {
    if (!det.open || body.dataset.loaded) return;
    if (num(x.id) != null) loadSession(x.id, body);
    else body.replaceChildren(h('p', { class: 'hint' }, 'No session id: details unavailable.'));
  });
  if (wasOpen) det.open = true;
  return h('li', {}, det);
}

const VERDICTS = { pass: 'done', fail: 'failed', thermal: 'backoff', startup: 'idle', apparatus: 'idle', cancelled: 'idle' };
async function loadSession(id, body) {
  body.dataset.loaded = '1';
  body.replaceChildren(h('p', { class: 'hint' }, 'Loading…'));
  try {
    const d = obj(await getJSON(`api/sessions/${encodeURIComponent(str(id))}`));
    const tests = arr(d.tests).filter(isObj);
    body.replaceChildren(tests.length ? h('div', { class: 'table-wrap' }, h('table', { class: 'tests' },
      h('thead', {}, h('tr', {}, ['Test', 'Verdict', 'Cores', 'Ended'].map((c) => h('th', { scope: 'col' }, c)))),
      h('tbody', {}, tests.map((t) => {
        const v = str(t.verdict) || 'unknown';
        return h('tr', {},
          h('td', {}, h('span', { class: 'hint' }, `#${str(t.id)} `), str(t.label), t.message ? h('div', { class: 'hint' }, str(t.message)) : ''),
          h('td', {}, h('span', { class: `ph-chip ph-${VERDICTS[v] ?? 'idle'}` }, v)),
          h('td', { class: 'num' }, coreRanges(t.cores) || '—'),
          h('td', { class: 'num' }, fmtTime(t.ended_at)));
      })))) : h('p', { class: 'hint' }, 'No tests recorded.'));
  } catch (e) {
    body.dataset.loaded = '';
    body.replaceChildren(h('p', { class: 'error' }, `Could not load session ${str(id)}: ${e.message}`));
  }
}

// ------------------------------------------------------------------ controls

const VERB = { start: 'Starting', pause: 'Pausing', resume: 'Resuming', stop: 'Stopping' };
const WHY = { 400: 'Rejected (400)', 404: 'Not found (404)', 409: 'Not possible in this state (409)',
  412: 'Precondition failed (412)', 500: 'Daemon error (500)' };
let msgTimer = 0;

function ctlMsg(kind, text) {
  const el = $('#ctl-msg');
  el.className = `msg ${kind}`;
  setText(el, text);
  clearTimeout(msgTimer);
  if (kind === 'ok') msgTimer = setTimeout(() => setText(el, ''), 15000);
}

function confirmStop() {
  const dlg = $('#confirm-dialog');
  setText($('#confirm-text'), 'The running test is cancelled, every core goes back to its stock offset and the session ends as “stopped”. Its history stays in the sessions list.');
  if (typeof dlg.showModal !== 'function') return Promise.resolve(window.confirm('Stop the session? Every core goes back to stock.'));
  return new Promise((resolve) => {
    dlg.returnValue = '';
    dlg.addEventListener('close', () => resolve(dlg.returnValue === 'ok'), { once: true });
    dlg.showModal();
  });
}

async function control(action) {
  if (S.busy) return;
  if (action === 'stop' && !(await confirmStop())) return;
  S.busy = true;
  renderControls();
  ctlMsg('', `${VERB[action]}…`);
  try {
    const r = await authed('POST', `api/session/${action}`, {});
    if (r.cancelled) {
      ctlMsg('error', r.rejected ? 'Not sent: the daemon rejected the token (401).' : 'Not sent: controls need the token from the machine’s console.');
    } else if (r.ok) {
      const sid = num(obj(r.data).session_id);
      ctlMsg('ok', { start: `Session ${sid ?? ''} started.`, pause: 'Paused. The interrupted test is re-planned on resume.',
        resume: 'Resumed.', stop: 'Session stopped; every core is back at stock.' }[action]);
      refreshStatus();
    } else {
      ctlMsg('error', `${WHY[r.status] ?? `Failed (${r.status})`}: ${str(obj(r.data).error) || 'no details from the daemon'}`);
    }
  } catch (e) {
    ctlMsg('error', `${VERB[action]} failed: ${e.message}.`);
  } finally {
    S.busy = false;
    renderControls();
  }
}

// ------------------------------------------------------------------ clock

function tick() {
  const stale = S.lastData ? Date.now() - S.lastData > STALE_MS : performance.now() > STALE_MS;
  if (stale && !pollTimer) startPolling(); // SSE silent: poll alongside until it delivers again
  if (stale !== S.stale && stale) announce('Connection to zencurved lost; retrying');
  S.stale = stale;
  const banner = $('#banner');
  show(banner, stale);
  if (stale) {
    setText(banner, S.lastData
      ? `Connection to zencurved lost. Retrying… Last update ${fmtDur((Date.now() - S.lastData) / 1000)} ago. The tuner keeps running on the machine; this page catches up when it reconnects.`
      : 'Cannot reach zencurved. Retrying…');
  }
  renderConn();
  try { renderProgress(); } catch (e) { console.warn('zencurve: progress skipped', e); }
}

// ------------------------------------------------------------------ start

function init() {
  for (const b of document.querySelectorAll('[data-action]')) b.addEventListener('click', () => control(b.dataset.action));
  $('#forget-token').addEventListener('click', () => {
    store.set(TOKEN_KEY, null);
    renderTokenButton();
    ctlMsg('ok', 'Saved token removed from this browser.');
  });
  $('#token-show').addEventListener('change', (e) => { $('#token-input').type = e.target.checked ? 'text' : 'password'; });
  renderTokenButton();

  S.margin = clampMargin(store.get(MARGIN_KEY), 2);
  $('#margin').value = String(S.margin);
  $('#margin').addEventListener('change', (e) => setMargin(e.target.value));
  $('#margin-dec').addEventListener('click', () => setMargin(S.margin - 1));
  $('#margin-inc').addEventListener('click', () => setMargin(S.margin + 1));
  $('#copy-results').addEventListener('click', async () => {
    const text = str(S.results?.text);
    if (!text) return;
    const ok = await copyText(text);
    setText($('#copy-msg'), ok ? 'Copied.' : 'The browser blocked copying: select the text below.');
    if (!ok) {
      $('#results-text-box').open = true;
      const range = document.createRange();
      range.selectNodeContents($('#results-text'));
      const sel = getSelection();
      sel.removeAllRanges();
      sel.addRange(range);
    }
    setTimeout(() => setText($('#copy-msg'), ''), 6000);
  });

  const log = $('#log');
  log.addEventListener('scroll', () => {
    if (log.scrollTop < 8 && S.unseen) { S.unseen = 0; renderNewer(); }
  }, { passive: true });
  $('#log-newer').addEventListener('click', () => { log.scrollTop = 0; S.unseen = 0; renderNewer(); });
  $('#log-level').addEventListener('change', (e) => { S.logLevel = e.target.value; renderLogFull(); });
  $('#log-core').addEventListener('change', (e) => { S.logCore = e.target.value; renderLogFull(); });

  renderLogFull();
  renderResults();
  scheduleRender();
  initConfig({ getJSON, authed });
  loadSystem();
  refreshStatus();
  backfill();
  connect();
  setInterval(tick, 1000);
  setInterval(loadSystem, 5 * 60 * 1000);
}

init();
