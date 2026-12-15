// Dev mock only: what the tuner's own screen shows for pairing (the console code as text
// and as a QR), fed by the mock's GET /dev/console. Not part of the embedded UI.
import { drawQr } from '/qr.js';

const $ = (id) => document.getElementById(id);
let shown = '';

async function refresh() {
  try {
    const d = await (await fetch('/dev/console', { cache: 'no-store' })).json();
    const url = `${location.origin}/#pair=${d.code}`; // the address this page was opened by, so a phone can reach it
    if (url !== shown) {
      shown = url;
      drawQr($('qr'), url, 264);
      $('code').textContent = d.code.replace(/(.{4})(?=.)/g, '$1-');
      $('url').textContent = `${location.origin}/`;
      $('link').href = url;
    }
    $('foot').textContent = `current code · checked ${new Date().toLocaleTimeString()}`;
  } catch {
    $('foot').textContent = 'the mock does not answer (rebooting?)';
  }
}

refresh();
setInterval(refresh, 2000);
