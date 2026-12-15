// Machine profiles (docs/api.md "Machines"; DESIGN.md I11): the stick remembers every PC
// it ran on and keeps their sessions as history. Nothing crosses machines: another
// machine's results are shown as history only and never as values for this BIOS.
import { $, h, isObj, obj, arr, num, str, setText, show, typo, fmtDateTime, fmtAgo } from './util.js';
import { serverNow, getJSON, command, generalGate, setWhy, machineInfo } from './state.js';
import { cleanName } from './auth.js';

const M = { list: null, error: '', loading: false, renaming: null, saved: null, sessions: new Map(), open: new Set(), busy: false, key: null };

export const machines = () => M.list ?? [];
// Both come with every status (docs/api.md, `machine`), so an open page follows a change.
export const thisMachineId = () => num(machineInfo().id);
export const machineUndecided = () => machineInfo().undecided === true;
export const machineById = (id) => machines().find((m) => m.id === id) ?? null;
export const machineName = (m) => (m ? str(m.name) || str(m.label) || `Machine ${str(m.id)}` : 'an unknown machine');

let onChange = () => {};
/** `changed` runs after the list loaded or an answer changed which machine this is. */
export function initMachines(changed) {
  onChange = changed;
}

export async function loadMachines() {
  if (M.loading) return;
  M.loading = true;
  try {
    M.list = arr(obj(await getJSON('/api/machines')).machines).filter((m) => isObj(m) && num(m.id) != null);
    M.error = '';
  } catch (e) {
    M.error = e.status === 404 ? 'This tuner keeps no machine profiles.' : `Could not load the machines: ${e.message}`;
  } finally {
    M.loading = false;
  }
  renderMachines();
  onChange();
}

// ------------------------------------------------------------------ the undecided question

/**
 * Same board and CPU model, but the CPU's per-core ratings differ: the owner has to say
 * which it is before anything can start or resume. Returned as a notice for the Status
 * screen and the Machines pane.
 */
export function machineQuestion() {
  if (!machineUndecided()) return null;
  const answer = async (cpu) => {
    if (M.busy) return;
    M.busy = true;
    const r = await command('POST', '/api/machine', { cpu }, cpu === 'same'
      ? 'Same CPU: this machine keeps its sessions and results.' : 'New machine profile created. The earlier results are kept as history.');
    M.busy = false;
    if (r?.ok) await onAnswered();
  };
  return {
    tone: 'warn', head: 'Is this still the same CPU?',
    text: 'This board and CPU model were here before, but the CPU’s per-core performance ratings are not the saved ones. Either the CPU was replaced by another of the same model, or a BIOS update changed the ratings. Nothing can start or resume until you answer.',
    choices: [
      { label: 'Same CPU: continue', run: () => answer('same'),
        note: 'A BIOS update changed the ratings. The session, results and settings of this machine stay; the new ratings are recorded.' },
      { label: 'Hold to start fresh with a different CPU', hold: true, run: () => answer('new'),
        note: 'The CPU was replaced. A new machine profile starts from defaults; the old CPU’s sessions are kept as history and are never applied to this one.' },
    ],
  };
}

let onAnswered = async () => {};
export function setAnswered(fn) {
  onAnswered = fn;
}

// ------------------------------------------------------------------ pane

const ID_KIND = {
  ppin: 'The CPU is recognised by its serial number.',
  fingerprint: 'The CPU exposes no serial number: it is recognised by its per-core performance ratings, which a replaced CPU or a BIOS update can change.',
  none: 'The CPU cannot be told apart from another one of the same model.',
};

async function loadMachineSessions(id) {
  try {
    M.sessions.set(id, arr(obj(await getJSON(`/api/sessions?machine=${id}`)).sessions).filter(isObj));
  } catch (e) {
    M.sessions.set(id, `Could not load its sessions: ${e.message}`);
  }
  renderMachines();
}

const hours = (s) => {
  const n = num(s);
  return n == null ? '—' : n >= 36000 ? `${Math.round(n / 3600)} h` : n >= 3600 ? `${(n / 3600).toFixed(1)} h` : `${Math.round(n / 60)} min`;
};

function machineRow(m, gate) {
  const id = m.id, mine = m.current === true, board = obj(m.board), cpu = obj(m.cpu);
  let title;
  if (M.renaming === id) {
    const input = h('input', { class: 'input', value: str(m.name), maxLength: 40, placeholder: str(m.label), 'aria-label': `Name for ${machineName(m)}`, autocomplete: 'off' });
    title = h('form', {
      class: 'machine__rename',
      onsubmit: async (e) => {
        e.preventDefault();
        const name = cleanName(input.value) || null;
        const r = await command('PATCH', `/api/machines/${id}`, { name });
        if (r?.ok) {
          M.renaming = null;
          M.saved = id; // "Saved" beside the name, where the change was made
          setTimeout(() => { if (M.saved === id) { M.saved = null; renderMachines(); } }, 4000);
        }
        loadMachines();
      },
    }, input, h('button', { type: 'submit', class: 'btn btn--sm btn--primary' }, 'Save'),
    h('button', { type: 'button', class: 'btn btn--sm btn--ghost', onclick: () => { M.renaming = null; renderMachines(); } }, 'Cancel'));
    setTimeout(() => input.focus(), 0);
  } else {
    title = h('div', { class: 'machine__title' },
      h('span', { class: 'machine__name' }, h('span', {}, machineName(m)), mine ? h('span', { class: 'badge badge--accent' }, 'This machine') : h('span', { class: 'badge' }, 'History'),
        h('button', { type: 'button', class: 'btn btn--ghost btn--inline', disabled: !!gate, 'aria-label': `Rename ${machineName(m)}`, onclick: () => { M.renaming = id; renderMachines(); } }, 'Rename'),
        M.saved === id ? h('span', { class: 'saved', role: 'status' }, 'Saved') : ''));
  }
  const sess = M.sessions.get(id);
  const det = h('details', { class: 'machine__sessions disc', open: M.open.has(id) },
    h('summary', {}, num(m.sessions) != null ? `Its ${m.sessions} session${m.sessions === 1 ? '' : 's'}` : 'Its sessions'),
    typeof sess === 'string' ? h('p', { class: 'hint' }, sess)
      : !sess ? h('p', { class: 'hint' }, 'Loading…')
        : !sess.length ? h('p', { class: 'hint' }, 'No sessions.')
          : h('ul', { class: 'machine__list' }, sess.map((x) => h('li', {},
            h('span', { class: 'machine__sinfo' }, h('span', {}, `Session ${str(x.id)} · ${str(x.status) === 'completed' ? 'complete' : str(x.status) || 'unknown'} · ${fmtDateTime(x.created_at)}`),
              h('span', { class: 'hint' }, `${num(x.cores_done) != null && num(x.cores_total) != null ? `${x.cores_done} of ${x.cores_total} cores finished · ` : ''}BIOS ${str(x.bios_version) || 'unknown'}${x.status_reason ? ` · ${typo(x.status_reason)}` : ''}`)),
            h('a', { class: 'btn btn--sm', href: `#/results/${encodeURIComponent(str(x.id))}` }, 'Open its sheet')))));
  det.addEventListener('toggle', () => {
    if (det.open) { M.open.add(id); if (!M.sessions.has(id)) loadMachineSessions(id); } else M.open.delete(id);
  });
  const tiles = [['Sessions', str(num(m.sessions) ?? '—')], ['Tested', hours(m.tested_s)], ['Tests', str(num(m.tests) ?? '—')], ['Crashes', str(num(m.crashes) ?? '—')]];
  return h('li', { class: 'machine' },
    title,
    h('p', { class: 'machine__hw' }, [[str(board.vendor), str(board.name)].filter(Boolean).join(' '), str(cpu.model)].filter(Boolean).join(' · ') || 'Board and CPU unknown'),
    h('p', { class: 'hint' }, `${ID_KIND[str(cpu.id_kind)] ?? 'How the CPU is recognised is unknown.'}${str(board.id) === 'weak' ? ' The board reports no usable serial: it is recognised by vendor and model only, so another board of the same model looks the same.' : ''}`),
    h('p', { class: 'hint' }, `First seen ${fmtDateTime(m.first_seen_at)} · ${mine ? 'running now' : `last seen ${fmtAgo(m.last_seen_at, serverNow())}`}`),
    h('dl', { class: 'kv kv--tiles kv--4' }, tiles.map(([k, v]) => h('div', {}, h('dt', {}, k), h('dd', {}, v)))),
    det);
}

export function renderMachines() {
  const list = machines(), gate = generalGate();
  const q = machineQuestion();
  const key = JSON.stringify([list, M.renaming, M.saved, [...M.open], [...M.sessions], M.error, gate, !!q, M.busy]);
  if (key === M.key) return;
  M.key = key;
  const me = list.find((m) => m.current === true);
  setText($('#idx-machines'), list.length ? `${me ? machineName(me) : 'This machine'}${list.length > 1 ? ` · ${list.length - 1} more in history` : ''}` : 'Every PC this stick ran on, with its history');
  setWhy($('#machines-why'), gate && list.length ? gate : ''); // why Rename is off
  const msg = $('#machines-msg');
  msg.dataset.tone = M.error ? 'bad' : '';
  setText(msg, M.error || (M.list ? (list.length ? '' : 'No machine profile yet.') : 'Loading…'));
  const qBox = $('#machines-question');
  show(qBox, !!q);
  qBox.replaceChildren(...(q ? [noticeBody(q, gate)] : []));
  $('#machines').replaceChildren(...[...list].sort((a, b) => (b.current === true) - (a.current === true) || (num(b.last_seen_at) ?? 0) - (num(a.last_seen_at) ?? 0)).map((m) => machineRow(m, gate)));
}

/** The inside of a notice with choices (used by the Status notices too). */
export function noticeBody(n, gate) {
  return h('div', { class: 'notice__stack' },
    h('strong', { class: 'notice__head' }, n.head), h('p', { class: 'notice__text' }, n.text),
    h('div', { class: 'choices' }, arr(n.choices).map((c) => h('div', { class: 'choice' },
      c.hold
        ? h('button', { type: 'button', class: 'btn btn--danger', 'data-hold': '', disabled: !!gate, onhold: c.run }, h('span', { class: 'hold-fill' }), h('span', { class: 'btn__label' }, c.label))
        : h('button', { type: 'button', class: 'btn btn--primary', disabled: !!gate, onclick: c.run }, c.label),
      h('p', { class: 'choice__note' }, c.note)))),
    why(gate));
}

function why(gate) {
  const p = h('p', { class: 'why' });
  setWhy(p, gate);
  return p;
}
