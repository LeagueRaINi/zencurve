// Pairing (this browser) and the paired-device list with "Add device" (docs/api.md, Auth
// and Devices). The pairing code only ever arrives optically or typed: it is read from the
// URL fragment, which browsers do not send, and removed from the address bar at once.
import { $, $$, h, isObj, obj, arr, num, str, setText, setAttr, show, flash, fmtAgo, fmtClock, copyText } from './util.js';
import { S, serverNow, command, toast, failText } from './state.js';
import { pair, signed, device, isPaired, forget, suggestName, cleanName, setLocalName } from './auth.js';
import { normalizeCode, formatCode, randomCode, wrapCode, pairingId, CODE_ALPHABET, CODE_LENGTH } from './crypto.js';
import { drawQr } from './qr.js';

// ------------------------------------------------------------------ pairing view

let pairBusy = false;
const groups = () => $$('.codegroups__in');
const typedCode = () => groups().map((i) => i.value).join('');

/** Keeps what can be a code character; 0 and 1 are not in the alphabet and mean O and I. */
function sanitize(text) {
  return [...text.toUpperCase().replace(/0/g, 'O').replace(/1/g, 'I')].filter((c) => CODE_ALPHABET.includes(c)).join('');
}

function fillCode(code) {
  groups().forEach((input, i) => { input.value = code.slice(i * 4, i * 4 + 4); });
}

function sayPair(tone, text) {
  const el = $('#pair-msg');
  el.dataset.tone = tone;
  setText(el, text);
}

/**
 * Takes `#pair=<code>` out of the address bar (history.replaceState) and into the form.
 * Returns true when the fragment was a pairing link.
 */
export function takePairFragment() {
  const m = /^#pair=(.*)$/.exec(location.hash);
  if (!m) return false;
  let rawCode = m[1];
  try { rawCode = decodeURIComponent(rawCode); } catch { /* keep as typed */ }
  history.replaceState(null, '', `${location.pathname}${location.search}#/pair`);
  const code = normalizeCode(rawCode);
  if (code) {
    fillCode(code);
    sayPair('', '');
    setTimeout(() => $('#pair-go').focus(), 50);
  } else {
    fillCode(sanitize(rawCode).slice(0, CODE_LENGTH));
    sayPair('bad', `The link’s code is incomplete. Type the ${CODE_LENGTH} characters from the tuner’s screen.`);
  }
  return true;
}

/** Why this device has to pair again (revoked, expired): stays until it paired. */
let pairNotice = '';
export function setPairNotice(text) {
  pairNotice = text;
}

export function renderPairView() {
  const dev = device();
  if (dev) pairNotice = '';
  show($('#pair-notice'), !!pairNotice);
  setText($('#pair-notice-text'), pairNotice);
  setText($('#pair-title'), dev ? 'Pair again' : 'Pair this device');
  setText($('#pair-lede'), dev
    ? `This device is paired as “${dev.name}”. Pairing again gives it a fresh key and replaces that entry.`
    : `The pairing code is on the tuner’s own screen: the monitor of the PC being tuned shows a QR code with ${CODE_LENGTH} characters under it. Scan the QR with this phone’s camera, or type the characters here. The code changes every 5 minutes.`);
  // A home-screen app on iOS has its own storage: a pairing made in Safari is not in here,
  // and the camera opens QR links in Safari, not in this app.
  show($('#pair-standalone'), !dev && navigator.standalone === true);
  const name = $('#pair-name');
  if (!name.value) name.value = dev?.name || suggestName();
  setText($('#pair-skip'), dev ? 'Cancel' : 'Not now');
}

async function submitPair(e) {
  e.preventDefault();
  if (pairBusy) return;
  const box = $('#pair-code');
  const code = normalizeCode(typedCode());
  if (!code) {
    sayPair('bad', `The code has ${CODE_LENGTH} characters: letters A–Z and digits 2–7.`);
    flash(box, 'is-bad');
    (groups().find((i) => i.value.length < 4) ?? groups()[0]).focus();
    return;
  }
  pairBusy = true;
  $('#pair-go').disabled = true;
  sayPair('', 'Pairing…');
  const old = device();
  try {
    const dev = await pair(code, $('#pair-name').value);
    if (old && old.id !== dev.id) await signed('DELETE', `/api/devices/${old.id}`).catch(() => {}); // the replaced entry
    sayPair('ok', `Paired as “${dev.name}”.`);
    box.classList.add('is-ok');
    toast('ok', `Paired as “${dev.name}”. Controls are unlocked on this device.`);
    setTimeout(() => {
      box.classList.remove('is-ok');
      fillCode('');
      sayPair('', '');
      if (S.view === 'pair') location.hash = '#/status';
    }, 700);
  } catch (err) {
    sayPair('bad', err.message);
    flash(box, 'is-bad');
    if (err.code === 'bad_pairing') { fillCode(''); groups()[0].focus(); }
  } finally {
    pairBusy = false;
    $('#pair-go').disabled = false;
  }
}

function initPairForm() {
  const inputs = groups();
  inputs.forEach((input, i) => {
    input.addEventListener('input', () => {
      const clean = sanitize(input.value);
      if (clean.length > 4) { // typed or autofilled past the group: spill into the next ones
        const rest = clean + inputs.slice(i + 1).map((x) => x.value).join('');
        inputs.slice(i).forEach((x, j) => { x.value = rest.slice(j * 4, j * 4 + 4); });
      } else input.value = clean;
      if (input.value.length === 4 && document.activeElement === input) (inputs[i + 1] ?? $('#pair-name')).focus();
    });
    input.addEventListener('keydown', (e) => {
      if (e.key === 'Backspace' && !input.value && i > 0) {
        inputs[i - 1].focus();
        inputs[i - 1].value = inputs[i - 1].value.slice(0, -1);
        e.preventDefault();
      }
    });
    input.addEventListener('paste', (e) => {
      const text = e.clipboardData?.getData('text') ?? '';
      const link = /#pair=([^\s&]+)/.exec(text);
      const clean = sanitize(link ? link[1] : text);
      if (!clean) return;
      e.preventDefault();
      const all = (inputs.slice(0, i).map((x) => x.value).join('') + clean).slice(0, CODE_LENGTH);
      fillCode(all);
      inputs[Math.min(inputs.length - 1, Math.floor(all.length / 4))].focus();
    });
  });
  $('#pair-form').addEventListener('submit', submitPair);
}

// ------------------------------------------------------------------ devices pane

const D = { list: null, max: 16, error: '', loading: false, renaming: null, add: null, timer: 0 };

function sayDev(tone, text) {
  const el = $('#dev-msg');
  el.dataset.tone = tone;
  setText(el, text);
}

export async function loadDevices() {
  if (!isPaired() || D.loading) return;
  D.loading = true;
  try {
    const r = await signed('GET', '/api/devices');
    if (r.ok) {
      D.list = arr(obj(r.data).devices).filter(isObj);
      D.max = num(obj(r.data).max) ?? 16;
      D.error = '';
      const me = D.list.find((d) => d.current === true);
      if (me && str(me.name) && str(me.name) !== device()?.name) setLocalName(str(me.name));
      watchAdd();
    } else if (r.code !== 'unpaired') D.error = `Could not load the devices. ${failText(r)}`;
  } catch (e) {
    D.error = `Could not load the devices: ${e.message}`;
  } finally {
    D.loading = false;
  }
  renderDevices();
}

function deviceRow(d) {
  const id = str(d.id), mine = d.current === true, name = str(d.name) || 'unnamed device';
  if (D.renaming === id) {
    const input = h('input', { class: 'input', value: name, maxLength: 40, 'aria-label': `New name for ${name}`, autocomplete: 'off' });
    const form = h('form', {
      onsubmit: async (e) => {
        e.preventDefault();
        const next = cleanName(input.value);
        if (!next) return input.focus();
        const r = await command('PATCH', `/api/devices/${id}`, { name: next }, `Renamed to “${next}”.`);
        if (r?.ok) { D.renaming = null; if (mine) setLocalName(next); }
        loadDevices();
      },
    }, input, h('button', { type: 'submit', class: 'btn btn--sm btn--primary' }, 'Save'),
    h('button', { type: 'button', class: 'btn btn--sm btn--ghost', onclick: () => { D.renaming = null; renderDevices(); } }, 'Cancel'));
    setTimeout(() => { input.focus(); input.select(); }, 0);
    return h('li', { class: 'device' }, form);
  }
  return h('li', { class: 'device' },
    h('div', { class: 'device__text' },
      h('span', { class: 'device__name' }, h('span', {}, name), mine ? h('span', { class: 'badge badge--accent' }, 'This device') : ''),
      h('span', { class: 'device__meta' }, `${d.last_seen_at == null ? 'Never used' : `Last seen ${fmtAgo(d.last_seen_at, serverNow())}`} · paired ${fmtAgo(d.created_at, serverNow())}`)),
    h('div', { class: 'device__ctl' },
      h('button', { type: 'button', class: 'btn btn--sm btn--ghost', onclick: () => { D.renaming = id; renderDevices(); } }, 'Rename'),
      mine ? '' : h('button', {
        type: 'button', class: 'btn btn--sm btn--danger', 'data-hold': '', 'aria-label': `Hold to revoke ${name}`,
        onhold: async () => {
          await command('DELETE', `/api/devices/${id}`, undefined, `Revoked “${name}”. It can no longer control the tuner.`);
          loadDevices();
        },
      }, h('span', { class: 'hold-fill' }), h('span', { class: 'btn__label' }, 'Hold to revoke'))));
}

export function renderDevices() {
  const paired = isPaired(), dev = device();
  show($('#dev-unpaired'), !paired);
  show($('#dev-paired'), paired);
  setText($('#idx-devices'), paired ? `Paired as “${dev.name}”` : 'Read-only: this device is not paired');
  const side = $('#side-pair');
  setText(side, paired ? `Paired as ${dev.name}` : 'Read-only · pair this device');
  setAttr(side, 'data-paired', paired ? 'true' : 'false');
  setAttr(side, 'href', paired ? '#/settings/devices' : '#/pair');
  if (!paired) { D.list = null; closeAdd(); return; }
  const list = D.list ?? [];
  setText($('#dev-count'), D.list ? `${list.length} / ${D.max}` : '');
  sayDev(D.error ? 'bad' : '', D.error || (D.list ? '' : 'Loading…'));
  $('#devices').replaceChildren(...[...list].sort((a, b) => (b.current === true) - (a.current === true) || (num(b.created_at) ?? 0) - (num(a.created_at) ?? 0)).map(deviceRow));
  $('#dev-add').disabled = !!D.add || (D.list != null && list.length >= D.max);
  setAttr($('#dev-add'), 'title', D.list && list.length >= D.max ? `The tuner pairs at most ${D.max} devices: revoke one first.` : null);
}

// ------------------------------------------------------------------ add device

async function startAdd() {
  if (D.adding) return;
  D.adding = true;
  const code = randomCode();
  // The body depends on the request's counter: signed() calls this again for a retry.
  const r = await command('POST', '/api/devices/pairing', (counter, key) => ({ wrapped: wrapCode(key, counter, code) }));
  D.adding = false;
  if (!r?.ok) return;
  if (str(obj(r.data).pairing_id) !== pairingId(code)) {
    toast('bad', 'The tuner registered a different code than this device sent. Nothing is shown; try again.');
    return;
  }
  const url = `${location.origin}${location.pathname}#pair=${code}`;
  D.add = { code, url, expires: num(obj(r.data).expires_at) ?? serverNow() + 300000, known: new Set((D.list ?? []).map((d) => str(d.id))), done: '' };
  show($('#add-device'), true);
  const fits = drawQr($('#add-qr'), url);
  show($('#add-qr-box'), fits);
  setText($('#add-code'), formatCode(code));
  renderDevices();
  tickAdd();
  clearInterval(D.timer);
  D.timer = setInterval(() => { tickAdd(); if (D.add && !D.add.done) loadDevices(); }, 3000);
  $('#add-device').scrollIntoView({ block: 'nearest', behavior: 'smooth' });
}

/** A device that was not in the list when the code was made has used it. */
function watchAdd() {
  const a = D.add;
  if (!a || a.done) return;
  const fresh = (D.list ?? []).find((d) => !a.known.has(str(d.id)));
  if (fresh) {
    a.done = str(fresh.name) || 'a new device';
    toast('ok', `“${a.done}” is paired.`);
    tickAdd();
  }
}

export function tickAdd() {
  const a = D.add;
  if (!a) return;
  const left = (a.expires - serverNow()) / 1000;
  const st = $('#add-status');
  const off = !!a.done || left <= 0;
  setAttr($('#add-qr-box'), 'data-off', off ? 'true' : null);
  setAttr(st, 'data-tone', a.done ? 'ok' : left <= 0 ? 'bad' : left < 60 ? 'warn' : null);
  setText($('#add-status-text'), a.done ? `Used: “${a.done}” is paired. The code is spent.`
    : left <= 0 ? 'Expired. Make a new code.' : `Valid for ${fmtClock(Math.ceil(left))}, for one device`);
  $('#add-copy').disabled = off;
}

function closeAdd() {
  D.add = null;
  clearInterval(D.timer);
  show($('#add-device'), false);
  const c = $('#add-qr');
  c.width = c.height = 0; // the code leaves the page with the panel
  setText($('#add-code'), '');
}

export function initDevices() {
  initPairForm();
  $('#dev-add').addEventListener('click', startAdd);
  $('#add-new').addEventListener('click', () => { closeAdd(); startAdd(); });
  $('#add-close').addEventListener('click', () => { closeAdd(); renderDevices(); });
  $('#add-copy').addEventListener('click', () => {
    if (!D.add) return;
    const ok = copyText(D.add.url);
    toast(ok ? 'ok' : 'bad', ok ? 'Pairing link copied. Anyone who gets it within 5 minutes can pair.' : 'The browser blocked copying.');
  });
  $('#dev-unpair').addEventListener('hold', async () => {
    const dev = device();
    if (!dev) return;
    const r = await command('DELETE', `/api/devices/${dev.id}`);
    if (r?.ok) {
      forget('unpaired');
      toast('ok', 'This device is unpaired. It can still watch.');
    }
  });
}

/** Leaving the Devices pane ends "Add device": the code is not left on screen. */
export function leaveDevices() {
  if (D.add) closeAdd();
  D.renaming = null;
}
