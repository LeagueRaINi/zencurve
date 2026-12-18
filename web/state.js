// State shared by the UI modules, plus the few helpers every module needs: server time,
// GET, signed commands with their error wording, toasts.
import { $, h, isObj, obj, arr, num, str, setText, sentence, fmtOff, fmtDateTime, unitName, coreRanges } from './util.js';
import { signed, isPaired, isRefused } from './auth.js';

export const S = {
  status: null, // last /api/status (kept when the connection drops)
  statusPerf: 0, // performance.now() when it arrived
  lastData: 0, // Date.now() when it arrived
  skew: 0, // server clock minus this device's clock, from status.at
  stale: false,
  stalePerf: 0, // performance.now() when the signal was declared lost
  conn: 'connecting',
  system: null,
  cfg: null, // GET /api/config: { config, defaults }
  homeScreenHint: false, // just paired in Safari on an iPhone: the home-screen app will ask again
  samples: [], // telemetry history for the scope
  hist: null, // { sid, byCore: Map(core -> [{ off, v }]) } from the session's tests
  results: null,
  view: 'status',
  sub: '',
  core: null, // core whose detail is open
};

/** The daemon's clock: countdowns and the scope run against it, not the phone's. */
export const serverNow = () => Date.now() + S.skew;

export async function getJSON(url) {
  let r;
  try {
    r = await fetch(url, { cache: 'no-store' });
  } catch {
    throw new Error('The tuner is unreachable');
  }
  const text = await r.text().catch(() => '');
  let data = null;
  try { data = JSON.parse(text); } catch { data = null; }
  // 421 (a Host the daemon does not accept) answers in plain text: pass it on as the message
  if (!r.ok) {
    throw Object.assign(new Error(str(obj(data).error) || text.trim().slice(0, 300) || `HTTP ${r.status}`),
      { status: r.status, retryAfter: num(Number(r.headers.get('Retry-After') ?? NaN)) });
  }
  return data;
}

// ------------------------------------------------------------------ status readers

export const daemonState = () => str(obj(S.status?.daemon).state);
export const session = () => (isObj(S.status?.session) ? S.status.session : null);
export const sessionStopped = () => str(session()?.status) === 'stopped';
export const coreRows = () => arr(S.status?.cores).filter((r) => isObj(r) && num(r.core) != null);

/** The 60 s grace before a completed session powers the machine off. */
export function powerOffGrace() {
  const s = S.status, sess = session();
  return !!sess && isObj(s?.wait) && str(obj(sess.phase).kind) === 'complete' && !sessionStopped();
}

/** Core actions and session options need a running, waiting or paused session. */
export function sessionLive() {
  const st = daemonState();
  return !!session() && !sessionStopped() && (st === 'running' || st === 'waiting' || st === 'paused');
}

/**
 * Final only when the results say complete AND no core is provisional (I9). Before the
 * results load, the status rows decide.
 */
export function valuesFinal() {
  const r = S.results;
  const rows = arr(r ? r.cores : S.status?.cores).filter(isObj);
  const complete = r ? r.complete === true : daemonState() === 'complete' && str(obj(session()?.phase).kind) === 'complete';
  return complete && !sessionStopped() && rows.length > 0 && rows.every((c) => c.provisional === false);
}

/**
 * Sheet values a later test run failed (docs/api.md `contradicted`): core -> { run_id, at, offset, workload_label,
 * message, unit }. `rows`: a sheet's rows (/api/results, against the values it shows), else the status rows (the sheet
 * at its default margin). Such a value is not final whatever its validation said: final = complete and none of these.
 */
export function contradicted(rows = S.status?.cores) {
  const m = new Map();
  for (const r of arr(rows)) if (isObj(r) && num(r.core) != null && isObj(r.contradicted)) m.set(r.core, r.contradicted);
  return m;
}

/**
 * One contradicted value in plain words: "Not final: a later test failed core 7 at −30 (Prime95 AVX2 large, 18 Dec
 * 2026 07:45, wrong result at FFT 5600K). Validate again before entering it in the BIOS." A crash has no unit; the
 * tool's own words (`message`) go under it, where the caller shows them.
 */
export function contradictionText(core, c) {
  const at = num(c.at), unit = str(c.unit);
  const what = [str(c.workload_label), at != null ? fmtDateTime(at) : '', unit ? `wrong result at ${unitName(unit)}` : ''].filter(Boolean);
  return `Not final: a later test failed core ${core} at ${fmtOff(c.offset)}${what.length ? ` (${what.join(', ')})` : ''}. Validate again before entering it in the BIOS.`;
}

/** The head for one or more contradicted cores: "a later test failed core 7", "later tests failed cores 3, 6, 7". */
export const contradictedHead = (cores) => (cores.length === 1 ? `a later test failed core ${cores[0]}` : `later tests failed cores ${coreRanges(cores)}`);

/**
 * The far end of the offset track: the session's own search limit (status carries it).
 * Without a session the saved config stands in, then the CPU's range; callers widen the
 * range by every offset they actually see.
 */
export function trackEnd() {
  const own = num(session()?.max_offset);
  if (own != null) return own;
  const c = obj(S.cfg?.config);
  const max = num(c.max_offset);
  if (max != null) return max;
  const range = arr(obj(obj(S.system).smu).co_range).map(num);
  if (range.length === 2 && range[0] != null && range[1] != null) return num(c.direction) === 1 ? range[1] : range[0];
  return -50;
}

/** `machine: { id, undecided }`: in every status, so an open page follows it; /api/system before the first one. */
export const machineInfo = () => (isObj(S.status?.machine) ? S.status.machine : obj(obj(S.system).machine));

// ------------------------------------------------------------------ toasts, announcements

export function toast(tone, text, ms) {
  const leave = () => {
    el.classList.add('is-leaving');
    setTimeout(() => el.remove(), 220);
  };
  const el = h('div', { class: 'toast', 'data-tone': tone, title: 'Dismiss', onclick: leave }, h('span', {}, text));
  const box = $('#toasts');
  box.append(el);
  while (box.childElementCount > 2) box.firstElementChild.remove();
  setTimeout(leave, ms ?? (tone === 'bad' ? 9000 : 4000));
}

export function announce(text) {
  setText($('#announce'), text);
}

// ------------------------------------------------------------------ signed commands

// What a refusal means when the tuner sent no sentence of its own.
const WHY = {
  400: 'The tuner rejected that request.', 401: 'This device is not authorized for that.', 403: 'The tuner refused that.',
  404: 'The tuner does not know that.', 408: 'The request did not arrive in time.', 409: 'That is not possible right now.',
  412: 'The tuner is not ready for that.', 413: 'The request was too large.', 415: 'The tuner rejected that request.',
  421: 'The tuner refused this address.', 500: 'The tuner hit an internal error.', 503: 'The tuner is busy.',
};

/** Why a signed request failed, in the tuner's own words; no status codes. */
export function failText(r) {
  if (r.code === 'unpaired') return 'The tuner did not accept this device, so nothing was changed. Settings, Devices says what you can do.';
  if (r.code === 'too_many_codes') return 'Four add-device codes are waiting already. Use one of them or wait until one expires (5 minutes at most).';
  if (r.code === 'stale_time') return 'The tuner’s clock and this device disagree even after a retry. Reload the page and try again.';
  const more = r.code === 'bad_signature' ? ' The signature did not verify; unpair and pair this device again if it keeps happening.' : '';
  const errors = arr(obj(r.data).errors).map((e) => sentence(isObj(e) ? e.message : e)).filter(Boolean);
  return `${sentence(obj(r.data).error) || WHY[r.status] || 'The request failed.'}${errors.length ? ` ${errors.join(' ')}` : ''}${more}`;
}

/**
 * Sends a signed request and tells the user what happened. Returns the response
 * ({ ok, status, data, code }) or null when nothing reached the daemon.
 */
export async function command(method, target, body, okText) {
  if (!isPaired()) {
    toast('warn', 'This device is read-only. Pair it to use the controls.');
    return null;
  }
  try {
    const r = await signed(method, target, body);
    if (r.ok) {
      if (okText) toast('ok', typeof okText === 'function' ? okText(obj(r.data)) : okText);
    } else {
      toast('bad', failText(r));
    }
    return r;
  } catch (e) {
    toast('bad', `${e.message}. Nothing was sent.`);
    return null;
  }
}

/** Why a control is unavailable regardless of the daemon's state, or ''. */
export function generalGate() {
  if (!isPaired()) return 'unpaired';
  if (isRefused()) return 'refused';
  if (!S.status) return 'Waiting for the tuner…';
  if (S.stale) return 'No connection to the tuner right now.';
  return '';
}

/** A gate as plain words, where no link can be shown. */
export const gateText = (gate) => (gate === 'unpaired' ? 'Read-only: pair this device to use the controls.'
  : gate === 'refused' ? 'The tuner did not accept this device; see Settings, Devices.' : gate || '');

/** Fills a .why line; the two device cases link to where they are solved. */
export function setWhy(el, reason) {
  if (!el) return;
  const key = reason || '';
  if (el.dataset.key === key) return;
  el.dataset.key = key;
  if (reason === 'unpaired') el.replaceChildren('Read-only: ', h('a', { href: '#/pair' }, 'pair this device'), ' to use the controls.');
  else if (reason === 'refused') el.replaceChildren('The tuner did not accept this device: ', h('a', { href: '#/settings/devices' }, 'see Devices'), '.');
  else el.replaceChildren(reason || '');
}
