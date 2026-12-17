// Pairing (this browser) and the paired-device list with "Add device" (docs/api.md, Auth
// and Devices). The pairing code only ever arrives optically or typed: it is read from the
// URL fragment, which browsers do not send, and removed from the address bar at once.
import { $, $$, h, isObj, obj, arr, num, str, setText, setAttr, show, flash, fmtAgo, fmtClock, fmtTime } from './util.js';
import { S, serverNow, command, toast, failText } from './state.js';
import { pair, signed, device, isPaired, isRefused, canStore, forget, suggestName, cleanName, setLocalName } from './auth.js';
import { normalizeCode, formatCode, randomCode, wrapCode, pairingId, CODE_ALPHABET, CODE_LENGTH } from './crypto.js';
import { drawQr } from './qr.js';
import { scanPhoto } from './scan.js';

// ------------------------------------------------------------------ the tuner's address

// A name (zencurve.local, answered over mDNS) can be answered by any host on the LAN, as the
// console says: a pairing code only ever goes into a link to an address, and this browser
// stores a key under a name only when the owner says so.
const IPV4 = /^\d{1,3}(\.\d{1,3}){3}$/;
/** This page was opened by an IP address (v4, or a bracketed v6), not by a name. */
const byAddress = () => IPV4.test(location.hostname) || /^\[[0-9a-f:.]+\]$/i.test(location.hostname);
/** The tuner by address: this page's origin, else the first usable IPv4 of /api/system with this page's port; null when none is known. */
function addressOrigin() {
  if (byAddress()) return location.origin;
  const v4 = arr(obj(obj(S.system).network).addresses).map(str).find((a) => IPV4.test(a) && !/^(127|169\.254|0)\./.test(a));
  return v4 ? `${location.protocol}//${v4}${location.port ? `:${location.port}` : ''}` : null;
}

// ------------------------------------------------------------------ pairing view

let pairBusy = false, viaLink = false;
const DEVICE_ID = /^[0-9a-f]{16}$/; // nothing else goes into the target of a signed request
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
    viaLink = true;
    sayPair('', '');
    setTimeout(() => $('#pair-go').focus(), 50);
  } else {
    fillCode(sanitize(rawCode).slice(0, CODE_LENGTH));
    sayPair('bad', `The link’s code is incomplete. Type the ${CODE_LENGTH} characters from the tuner’s screen.`);
  }
  return true;
}

export function renderPairView() {
  const dev = device();
  const refused = isRefused();
  show($('#pair-notice'), refused);
  setText($('#pair-notice-text'), refused ? 'The tuner did not accept this device’s key. Pairing again gives it a new one.' : '');
  setText($('#pair-title'), dev ? 'Pair again' : 'Pair this device');
  const filled = viaLink && typedCode().length === CODE_LENGTH;
  setText($('#pair-lede'), dev
    ? `This device is paired as “${dev.name}”. Pairing again gives it a fresh key and replaces that entry.`
    : filled ? 'The code from the link is filled in. Give this device a name and press Pair.'
      : `The pairing code is on the tuner’s own screen: the monitor of the PC being tuned shows a QR code with ${CODE_LENGTH} characters under it. Scan the QR with a phone’s camera, or type the characters here. The code changes every 5 minutes.`);
  show($('#pair-storage'), !canStore());
  // A home-screen app on iOS has its own storage: a pairing made in Safari is not in here,
  // and the camera opens QR links in Safari, not in this app.
  show($('#pair-standalone'), !dev && navigator.standalone === true);
  // opened by a name: the way to the address first, and no key under the name unless the owner says so
  const named = !byAddress();
  show($('#pair-byname'), named);
  if (named) {
    const origin = addressOrigin(), key = `${origin}|${location.hostname}`, text = $('#pair-byname-text');
    if (text.dataset.key !== key) {
      text.dataset.key = key;
      text.replaceChildren(...(origin ? ['Open zencurve by its address to pair: ', h('a', { href: `${origin}${location.pathname}#/pair` }, `${origin}/`), '.']
        : ['Open zencurve by the address on its own screen to pair.']),
      ` This page was opened as ${location.hostname}, a name any device on the network can answer.`);
    }
  }
  const name = $('#pair-name');
  if (!name.value) name.value = dev?.name || suggestName();
  setText($('#pair-skip'), dev ? 'Cancel' : 'Not now');
}

/** "Scan QR code": one photo from the camera (or a picture file), read here; a code that is found pairs at once. */
async function scanPicked(input) {
  const file = input.files?.[0];
  input.value = ''; // the same photo can be picked again
  if (!file || pairBusy) return;
  const scan = $('#pair-scan');
  // its own line, under the button that was pressed: the form's message is further down
  const say = (tone, text) => { const el = $('#pair-scan-msg'); el.dataset.tone = tone; setText(el, text); };
  scan.disabled = true;
  sayPair('', '');
  say('', 'Reading the photo…');
  try {
    const { code, other } = await scanPhoto(file);
    if (!code) {
      say('bad', other
        ? 'The QR code in the photo is not a pairing code of the tuner. Scan the one on the tuner’s own screen.'
        : 'No pairing code found in the photo. Hold the phone so the code fills most of the picture.');
      return;
    }
    fillCode(code);
    if (!$('#pair-name').value.trim()) { // pairing needs a name: the code waits in the form for it
      say('', 'Code read. Give this device a name and press Pair.');
      $('#pair-name').focus();
      return;
    }
    say('', 'Code read.');
    await submitPair({ preventDefault() {} }); // as the Pair button
    say('', '');
  } catch (e) {
    say('bad', `The photo could not be read: ${e.message}`);
  } finally {
    scan.disabled = false;
  }
}

/** iPhone and iPad (an iPad calls itself a Mac). Their home-screen apps keep storage apart from Safari. */
const isIos = () => /iPad|iPhone|iPod/.test(navigator.userAgent) || (navigator.platform === 'MacIntel' && navigator.maxTouchPoints > 1);
const isInstalled = () => navigator.standalone === true || ['standalone', 'fullscreen'].some((m) => matchMedia(`(display-mode: ${m})`).matches);

async function submitPair(e) {
  e.preventDefault();
  if (pairBusy) return;
  if (!byAddress() && !$('#pair-byname-ok').checked) {
    sayPair('bad', 'Open zencurve by its address to pair, or switch on “Pair under this name anyway”.');
    $('#pair-byname').scrollIntoView({ block: 'nearest' });
    return;
  }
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
    if (old && old.id !== dev.id && DEVICE_ID.test(old.id)) await signed('DELETE', `/api/devices/${old.id}`).catch(() => {}); // the replaced entry
    sayPair('ok', `Paired as “${dev.name}”.`);
    box.classList.add('is-ok');
    toast('ok', `Paired as “${dev.name}”. Controls are unlocked on this device.`);
    // Paired in Safari on an iPhone: an app added to the home screen afterwards will not have this pairing.
    if (isIos() && !isInstalled()) { S.homeScreenHint = true; }
    setTimeout(() => {
      box.classList.remove('is-ok');
      fillCode('');
      viaLink = false;
      sayPair('', '');
      if (S.view === 'pair') location.hash = '#/status';
    }, 700);
  } catch (err) {
    sayPair('bad', err.message);
    $('#pair-msg').scrollIntoView({ block: 'nearest' }); // on a short screen it sits below the fold
    flash(box, 'is-bad');
    // the typed code stays, selected: one wrong character is corrected, not all twenty retyped
    if (err.code === 'bad_pairing') { const first = groups()[0]; first.focus(); first.select(); }
  } finally {
    pairBusy = false;
    $('#pair-go').disabled = false;
  }
}

function initPairForm() {
  const file = $('#pair-scan-file');
  $('#pair-scan').addEventListener('click', () => file.click());
  file.addEventListener('change', () => scanPicked(file));
  const inputs = groups();
  inputs.forEach((input, i) => {
    input.addEventListener('input', () => {
      const clean = sanitize(input.value);
      // a character that cannot be part of a code (8, 9, punctuation) is refused visibly, not dropped silently
      if (clean.length < input.value.replace(/[\s-]/g, '').length) {
        flash(input, 'is-bad');
        sayPair('bad', 'Codes use the letters A–Z and the digits 2–7 only.');
      } else if ($('#pair-msg').dataset.tone === 'bad') sayPair('', ''); // a new attempt: the old complaint goes
      viaLink = false;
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

/** "Try again" in the not-accepted notice: the answer is written there, also when it is still no. */
async function tryAgain() {
  D.checked = 'Asking the tuner…';
  renderDevices();
  await loadDevices();
  if (!isRefused()) return;
  D.checked = D.error ? `No answer from the tuner, checked ${fmtTime(Date.now())}.` : `Still not accepted, checked ${fmtTime(Date.now())}.`;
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
        if (!next || !DEVICE_ID.test(id)) return input.focus();
        const r = await command('PATCH', `/api/devices/${id}`, { name: next });
        if (r?.ok) {
          D.renaming = null;
          D.saved = id; // "Saved" beside the name, where the change was made
          setTimeout(() => { if (D.saved === id) { D.saved = null; renderDevices(); } }, 4000);
          if (mine) setLocalName(next);
        }
        loadDevices();
      },
    }, input, h('button', { type: 'submit', class: 'btn btn--sm btn--primary' }, 'Save'),
    h('button', { type: 'button', class: 'btn btn--sm btn--ghost', onclick: () => { D.renaming = null; renderDevices(); } }, 'Cancel'));
    setTimeout(() => { input.focus(); input.select(); }, 0);
    return h('li', { class: 'device' }, form);
  }
  return h('li', { class: 'device' },
    h('div', { class: 'device__text' },
      h('span', { class: 'device__name' }, h('span', {}, name), mine ? h('span', { class: 'badge badge--accent' }, 'This device') : '',
        h('button', { type: 'button', class: 'btn btn--ghost btn--inline', 'aria-label': `Rename ${name}`, onclick: () => { D.renaming = id; renderDevices(); } }, 'Rename'),
        D.saved === id ? h('span', { class: 'saved', role: 'status' }, 'Saved') : ''),
      h('span', { class: 'device__meta' }, `${d.last_seen_at == null ? 'Never used' : `Last seen ${fmtAgo(d.last_seen_at, serverNow())}`} · paired ${fmtAgo(d.created_at, serverNow())}`)),
    mine ? '' : h('div', { class: 'device__ctl' },
      h('button', {
        type: 'button', class: 'btn btn--sm btn--danger', 'data-hold': '', 'aria-label': `Hold to revoke ${name}`,
        onhold: async () => {
          if (!DEVICE_ID.test(id)) return;
          await command('DELETE', `/api/devices/${id}`, undefined, `Revoked “${name}”. It can no longer control the tuner.`);
          loadDevices();
        },
      }, h('span', { class: 'hold-fill' }), h('span', { class: 'btn__label' }, 'Hold to revoke'))));
}

export function renderDevices() {
  const paired = isPaired(), dev = device(), refused = isRefused();
  show($('#dev-unpaired'), !paired);
  show($('#dev-paired'), paired);
  setText($('#idx-devices'), refused ? 'Not accepted by the tuner' : paired ? `Paired as “${dev.name}”` : 'Read-only: this device is not paired');
  const side = $('#side-pair');
  setText(side, refused ? 'Not accepted · see Devices' : paired ? `Paired as ${dev.name}` : 'Read-only · pair this device');
  setAttr(side, 'data-paired', refused ? 'refused' : paired ? 'true' : 'false');
  setAttr(side, 'href', paired ? '#/settings/devices' : '#/pair');
  if (!paired) { D.list = null; closeAdd(); return; }
  renderRefused();
  // Not accepted: this device can neither list nor add nor unpair, so none of that is offered.
  show($('#dev-list-card'), !refused);
  show($('#dev-unpair-card'), !refused);
  if (refused) { closeAdd(); return; }
  const list = D.list ?? [];
  setText($('#dev-count'), D.list ? `${list.length} / ${D.max}` : '');
  sayDev(D.error ? 'bad' : '', D.error || (D.list ? '' : 'Loading…'));
  $('#devices').replaceChildren(...[...list].sort((a, b) => (b.current === true) - (a.current === true) || (num(b.created_at) ?? 0) - (num(a.created_at) ?? 0)).map(deviceRow));
  $('#dev-add').disabled = !!D.add || (D.list != null && list.length >= D.max);
  setAttr($('#dev-add'), 'title', D.list && list.length >= D.max ? `The tuner pairs at most ${D.max} devices: revoke one first.` : null);
}

/**
 * The tuner answered "not paired" to this device's key. An answer deletes nothing (it is
 * not authenticated): the owner decides here. Trying again costs nothing, and one accepted
 * request clears the mark.
 */
function renderRefused() {
  const box = $('#dev-refused'), on = isRefused();
  show(box, on);
  if (!on) D.checked = '';
  if (box.dataset.on === String(on)) return setText($('#dev-refused-msg'), D.checked ?? '');
  box.dataset.on = String(on);
  if (!on) return box.replaceChildren();
  box.replaceChildren(
    h('strong', { class: 'notice__head' }, 'The tuner did not accept this device'),
    h('p', { class: 'notice__text' }, 'A control from this device was answered with “not paired”. That happens when this device was revoked from another one, when its pairing was unused for 30 days, or when something other than your tuner answered at this address (another stick, or the PC while it is not running zencurve).'),
    h('p', { class: 'notice__text' }, 'Its key is kept, and the controls are off here until the tuner accepts it again. If the tuner was just restarted or swapped back, try again. If this device really was revoked, pair it again with the code on the tuner’s screen.'),
    h('p', { class: 'notice__text notice__answer', id: 'dev-refused-msg', role: 'status' }, D.checked ?? ''),
    h('div', { class: 'actions' },
      h('button', { type: 'button', class: 'btn', onclick: tryAgain }, 'Try again'),
      h('a', { class: 'btn', href: '#/pair' }, 'Pair again'),
      h('button', { type: 'button', class: 'btn btn--danger', 'data-hold': '', onhold: () => { forget('unpaired'); toast('ok', 'This browser forgot its pairing. It can still watch.'); } },
        h('span', { class: 'hold-fill' }), h('span', { class: 'btn__label' }, 'Hold to forget this pairing'))));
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
  // the link opens the tuner by its address, never by a name; without a known address the code is text only
  const origin = addressOrigin(), url = origin ? `${origin}${location.pathname}#pair=${code}` : null;
  D.add = { code, url, expires: num(obj(r.data).expires_at) ?? serverNow() + 300000, known: new Set((D.list ?? []).map((d) => str(d.id))), done: '' };
  show($('#add-device'), true);
  setText($('#add-how'), !url ? 'Open the tuner on the new device by the address on its own screen, and type this code there. There is no QR code: this page was opened by a name, any device on the network can answer a name, and no address of the tuner is known here.'
    : byAddress() ? 'Scan this with the new device’s camera, or open this page there and type the code.'
      : `Scan this with the new device’s camera: it opens the tuner by its address, ${origin.replace(/^[a-z]+:\/\//, '')}. Or open that address there and type the code.`);
  // the QR library loads on the first code: the code as text is there at once, its picture follows
  show($('#add-qr-box'), false);
  if (url) drawQr($('#add-qr'), url).then((fits) => { if (D.add?.code === code) show($('#add-qr-box'), fits); });
  setText($('#add-code'), formatCode(code));
  renderDevices();
  tickAdd();
  clearInterval(D.timer);
  D.timer = setInterval(() => { tickAdd(); if (D.add && !D.add.done) loadDevices(); }, 3000);
  // the panel is the top of the pane: bring it into view and put the focus on its heading
  $('#add-device').scrollIntoView({ block: 'start' });
  $('#add-title').focus({ preventScroll: true });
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
  $('#add-close').addEventListener('click', () => { closeAdd(); renderDevices(); $('#dev-add').focus({ preventScroll: true }); });
  $('#dev-unpair').addEventListener('hold', async () => {
    const dev = device();
    if (!dev || !DEVICE_ID.test(dev.id)) return;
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
