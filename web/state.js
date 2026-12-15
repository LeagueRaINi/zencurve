// State shared by the UI modules, plus the few helpers every module needs: server time,
// GET, signed commands with their error wording, toasts.
import { $, h, isObj, obj, arr, num, str, setText } from './util.js';
import { signed, isPaired } from './auth.js';

export const S = {
  status: null, // last /api/status (kept when the connection drops)
  statusPerf: 0, // performance.now() when it arrived
  lastData: 0, // Date.now() when it arrived
  skew: 0, // server clock minus this device's clock, from status.at
  stale: false,
  conn: 'connecting',
  system: null,
  cfg: null, // GET /api/config: { config, defaults }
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
    throw new Error('zencurved is unreachable');
  }
  const text = await r.text().catch(() => '');
  let data = null;
  try { data = JSON.parse(text); } catch { data = null; }
  // 421 (a Host the daemon does not accept) answers in plain text: pass it on as the message
  if (!r.ok) throw Object.assign(new Error(str(obj(data).error) || text.trim().slice(0, 300) || `HTTP ${r.status}`), { status: r.status });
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
 * The far end of the offset track. docs/api.md does not expose the running session's
 * max_offset, so the saved config stands in (it is the session's unless it was edited
 * after the start); callers widen the range by every offset they actually see.
 */
export function configMaxOffset() {
  const c = obj(S.cfg?.config);
  const max = num(c.max_offset);
  if (max != null) return max;
  const range = arr(obj(obj(S.system).smu).co_range).map(num);
  if (range.length === 2 && range[0] != null && range[1] != null) return num(c.direction) === 1 ? range[1] : range[0];
  return -50;
}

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

const WHY = {
  400: 'Rejected', 401: 'Not authorized', 403: 'Refused', 404: 'Not found', 408: 'Timed out', 409: 'Not possible right now',
  412: 'Not ready', 413: 'Too large', 415: 'Rejected', 421: 'Wrong address', 500: 'Daemon error',
  503: 'Daemon busy',
};

export function failText(r) {
  if (r.code === 'too_many_codes') return 'Four add-device codes are waiting already. Use one of them or wait until one expires (5 minutes at most).';
  if (r.code === 'stale_time') return 'The tuner’s clock and this device disagree even after a retry. Reload the page and try again.';
  const more = r.code === 'bad_signature' ? ' The signature did not verify; unpair and pair this device again if it keeps happening.' : '';
  const errors = arr(obj(r.data).errors).map(str).filter(Boolean);
  return `${WHY[r.status] ?? 'Failed'} (${r.status}): ${(str(obj(r.data).error) || 'no details from the daemon').replace(/[.\s]+$/, '')}${errors.length ? `: ${errors.join('; ')}` : ''}.${more}`;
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
    } else if (r.code !== 'unpaired') { // unpaired: the auth listener explains and opens pairing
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
  if (!S.status) return 'Waiting for the daemon…';
  if (S.stale) return 'No connection to the tuner right now.';
  return '';
}

/** Fills a .why line; the unpaired case links to pairing. */
export function setWhy(el, reason) {
  if (!el) return;
  const key = reason || '';
  if (el.dataset.key === key) return;
  el.dataset.key = key;
  if (reason === 'unpaired') el.replaceChildren('Read-only: ', h('a', { href: '#/pair' }, 'pair this device'), ' to use the controls.');
  else el.replaceChildren(reason || '');
}
