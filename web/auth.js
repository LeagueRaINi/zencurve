// Device pairing and signed requests (docs/api.md, "Auth"). The device id and key live in
// localStorage and nowhere else; nothing secret is ever sent: the pairing code arrives
// optically (QR or typed) and every state-changing request carries an HMAC over method,
// target, a counter, the daemon's clock and the body hash.
import {
  utf8, hex, unhex, normalizeCode, pairingId, pairMac, deviceKey, pairConfirm, requestSignature,
  authorization, randomHex, sameHex,
} from './crypto.js';
import { store, isObj, obj, num, str } from './util.js';

const DEVICE_KEY = 'zencurve.device';
const listeners = new Set();

function load() {
  try {
    const d = JSON.parse(store.get(DEVICE_KEY) || 'null');
    if (isObj(d) && /^[0-9a-f]{16}$/.test(str(d.id)) && /^[0-9a-f]{64}$/.test(str(d.key))) {
      return { id: d.id, key: d.key, name: str(d.name), counter: num(d.counter) ?? 0 };
    }
  } catch { /* corrupt entry: unpaired */ }
  return null;
}

let dev = load();
// The tuner answered `unpaired` to this device's own key. Answers are not authenticated
// (anything on the LAN can send one, and so can whatever serves the address while the tuner
// is off), so an answer never deletes the key: the device is only marked, in this page, and
// the next accepted request clears the mark.
let refused = false;

function save(next, why) {
  if ((next && next.id) !== (dev && dev.id)) refused = false;
  dev = next;
  store.set(DEVICE_KEY, next ? JSON.stringify(next) : null);
  for (const fn of listeners) fn(dev, why);
}

/** { id, name } of this browser's pairing, or null. */
export const device = () => dev;
export const isPaired = () => dev !== null;
/** True while the tuner does not accept the stored key (see `refused`). */
export const isRefused = () => refused && dev !== null;
/** False where this browser cannot keep a pairing beyond the open page. */
export const canStore = () => store.works();
/** fn(device|null, why) runs on pair, unpair, rename, and with 'refused' / 'accepted' when the mark changes. */
export const onAuthChange = (fn) => { listeners.add(fn); };
/** Only ever called by the owner's own action (unpair, "Forget this pairing"). */
export const forget = (why = 'unpaired') => save(null, why);
export function setLocalName(name) {
  if (dev) save({ ...dev, name }, 'renamed');
}

// Another tab paired or unpaired: follow it.
window.addEventListener('storage', (e) => {
  if (e.key !== DEVICE_KEY) return;
  const next = load();
  const changed = (next && next.id) !== (dev && dev.id);
  if (changed) refused = false;
  dev = next;
  if (changed) for (const fn of listeners) fn(dev, next ? 'paired' : 'unpaired');
});

/** A device name guessed from the user agent, for the pairing form (editable there). */
export function suggestName() {
  const ua = navigator.userAgent || '';
  const model = /Android [\d.]+; ([^;)]+?)(?: Build\/[^;)]*)?[;)]/.exec(ua);
  if (model && !/^(K|Mobile|Tablet|wv|Android)$/i.test(model[1].trim())) return model[1].trim().slice(0, 40);
  const touchMac = /Macintosh/.test(ua) && navigator.maxTouchPoints > 1;
  const base = /iPhone/.test(ua) ? 'iPhone'
    : /iPad/.test(ua) || touchMac ? 'iPad'
      : /Android/.test(ua) ? (/Mobile/.test(ua) ? 'Android phone' : 'Android tablet')
        : /CrOS/.test(ua) ? 'Chromebook'
          : /Windows/.test(ua) ? 'Windows PC'
            : /Macintosh/.test(ua) ? 'Mac'
              : /Linux/.test(ua) ? 'Linux PC' : 'Browser';
  const browser = /Edg(e|A|iOS)?\//.test(ua) ? 'Edge'
    : /OPR\//.test(ua) ? 'Opera'
      : /SamsungBrowser\//.test(ua) ? 'Samsung Internet'
        : /Firefox\/|FxiOS\//.test(ua) ? 'Firefox'
          : /Chrome\/|CriOS\//.test(ua) ? 'Chrome'
            : /Safari\//.test(ua) ? 'Safari' : '';
  return browser ? `${base} · ${browser}` : base;
}

/**
 * The server's rule for names: no control, format (bidi, zero-width), line or paragraph
 * separator, private-use, surrogate or unassigned characters; trimmed; at most 40.
 */
export const cleanName = (name) => [...String(name ?? '').replace(/[\p{Cc}\p{Zl}\p{Zp}]/gu, ' ').replace(/[\p{Cf}\p{Co}\p{Cs}\p{Cn}]/gu, '').trim()].slice(0, 40).join('').trim();

// ------------------------------------------------------------------ the daemon's clock

let clock = null; // { epoch, ms, at: performance.now() when it was received }

/** Every status carries `clock`; a signed request names its epoch and the estimated ms. */
export function setClock(c) {
  if (isObj(c) && /^[0-9a-f]{8}$/.test(str(c.epoch)) && num(c.ms) != null) clock = { epoch: c.epoch, ms: c.ms, at: performance.now() };
}

async function fetchJson(target, init) {
  let r;
  try {
    r = await fetch(target, { cache: 'no-store', ...init });
  } catch {
    throw new Error('The tuner is unreachable');
  }
  let data = null;
  const text = await r.text().catch(() => '');
  try { data = JSON.parse(text); } catch { data = text.trim() ? { error: text.trim().slice(0, 300) } : null; } // 421 answers in plain text
  // `text`: the answer as sent, for the one endpoint that answers in plain text (diagnostics)
  return { ok: r.ok, status: r.status, data, code: str(obj(data).code), headers: r.headers, text };
}

function fail(code, message) {
  return Object.assign(new Error(message), { code });
}

/**
 * Pairs this browser with a console or add-device code. Verifies the daemon's `confirm`
 * before anything is stored. Throws an Error with `.code` and a message for the user.
 */
export async function pair(codeInput, nameInput) {
  const code = normalizeCode(codeInput);
  if (!code) throw fail('bad_code', 'The code has 20 characters: letters A–Z and digits 2–7.');
  const name = cleanName(nameInput);
  if (!name) throw fail('bad_name', 'Give this device a name, so you can tell it apart later.');
  const pid = pairingId(code), nonce = randomHex(16);
  const r = await fetchJson('/api/pair', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ pairing_id: pid, client_nonce: nonce, name, mac: pairMac(code, pid, nonce, name) }),
  });
  if (!r.ok) {
    if (r.code === 'bad_pairing') throw fail(r.code, 'That code is not valid: mistyped, already used or expired. The tuner’s screen always shows the current one.');
    if (r.code === 'device_limit') throw fail(r.code, 'The tuner already has its maximum of paired devices. Revoke one from a paired device first.');
    if (r.status === 421) throw fail('wrong_host', str(obj(r.data).error) || 'Open the tuner by the address shown on its screen.');
    throw fail('rejected', `Pairing failed. ${str(obj(r.data).error) || 'The tuner gave no reason.'}`);
  }
  const d = obj(r.data);
  const id = str(d.device_id), serverNonce = str(d.server_nonce);
  if (!/^[0-9a-f]{16}$/.test(id) || !/^[0-9a-f]{32}$/.test(serverNonce)) throw fail('bad_reply', 'The tuner sent a pairing answer this page cannot use.');
  const key = deviceKey(code, nonce, serverNonce);
  if (!sameHex(pairConfirm(key, id), str(d.confirm))) {
    throw fail('bad_confirm', 'The answer did not prove knowledge of the code, so nothing was stored. Is something between this device and the tuner?');
  }
  save({ id, key: hex(key), name, counter: 0 }, 'paired');
  return dev;
}

let queue = Promise.resolve();
const COUNTER_AHEAD_MS = 366 * 86400 * 1000; // how far past this device's own counter an answered `last_counter` is followed

async function send(method, target, body, forcedCounter) {
  // Re-read: another tab may have moved the counter. Without storage the key lives in this page only.
  const d = load() ?? (dev && !store.works() ? dev : null);
  if (!d) return { ok: false, status: 0, code: 'no_key', data: { error: 'This device is not paired' }, local: true };
  if (!clock) { // no status seen yet: a signed request needs the daemon's clock first
    const s = await fetchJson('/api/status', {});
    setClock(obj(s.data).clock);
    if (!clock) return { ok: false, status: s.ok ? 500 : s.status, code: '', data: { error: s.ok ? 'The tuner reports no clock to sign against' : str(obj(s.data).error) || 'the daemon did not answer with its status' } };
  }
  // docs/api.md: max(last sent + 1, Date.now())
  const counter = forcedCounter ?? Math.max(d.counter + 1, Date.now());
  d.counter = counter;
  dev = d;
  store.set(DEVICE_KEY, JSON.stringify(d));
  const key = unhex(d.key);
  const t = Math.max(1, Math.round(clock.ms + performance.now() - clock.at));
  const payload = typeof body === 'function' ? body(counter, key) : body;
  const text = payload === undefined ? '' : JSON.stringify(payload);
  const sig = requestSignature(key, method, target, counter, clock.epoch, t, utf8(text));
  const headers = { Authorization: authorization(d.id, counter, clock.epoch, t, sig) };
  if (payload !== undefined) headers['Content-Type'] = 'application/json';
  const r = await fetchJson(target, { method, headers, body: payload === undefined ? undefined : text });
  r.sentAs = d.id;
  r.counter = counter;
  return r;
}

/**
 * A signed request. `target` is the absolute path plus query exactly as sent. `body` is a
 * JSON value, undefined for none, or a function (counter, keyBytes) => value for bodies
 * that depend on the counter (the wrapped add-device code). One request may meet
 * `stale_counter` and then `stale_time`, or the other way round: each gets one retry on
 * that request, never a second, so at most three sends. An `unpaired` answer deletes
 * nothing: it marks this device as not accepted, and only if it was about the key that is
 * stored now (a request still in flight under an older key says nothing about a newer
 * pairing). Returns { ok, status, data, code, text }; throws when unreachable.
 *
 * `slow`: the tuner takes long to answer this one (diagnostics: up to 90 s). It is
 * sent in its turn, but the requests after it do not wait for its answer: Stop must not
 * queue behind a report.
 */
export function signed(method, target, body, { slow = false } = {}) {
  const run = async () => {
    let r = await send(method, target, body), forced;
    const retried = new Set();
    while (r.status === 401 && (r.code === 'stale_counter' || r.code === 'stale_time') && !retried.has(r.code)) {
      retried.add(r.code);
      if (r.code === 'stale_counter') {
        // An answer is not authenticated: a forged huge value must not burn the counter.
        const last = num(obj(r.data).last_counter);
        const ceiling = Math.max(Date.now(), num(r.counter) ?? 0) + COUNTER_AHEAD_MS;
        if (last == null || !Number.isSafeInteger(last) || last < 0 || last + 1 > ceiling) break;
        forced = last + 1;
      } else { // the daemon restarted or this device slept: take the clock it answered with
        const before = clock;
        setClock(obj(r.data).clock);
        if (clock === before) break;
        forced = undefined;
      }
      r = await send(method, target, body, forced);
    }
    const current = dev && dev.id;
    if (current && r.sentAs === current) {
      if (r.status === 401 && r.code === 'unpaired') {
        if (!refused) { refused = true; for (const fn of listeners) fn(dev, 'refused'); }
      } else if (r.ok && refused) {
        refused = false;
        for (const fn of listeners) fn(dev, 'accepted');
      }
    }
    return r;
  };
  const p = queue.then(run, run); // one at a time: counters reach the daemon in order
  const sent = () => new Promise((done) => { setTimeout(done, 250); }); // on its way; a later one that overtakes it costs it one retry
  queue = slow ? queue.then(sent, sent) : p.catch(() => {});
  return p;
}
