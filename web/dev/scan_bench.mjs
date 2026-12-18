#!/usr/bin/env node
// Dev only: how long web/scan.js takes to read the pairing code from phone photos, stage by
// stage, in Playwright WebKit (the engine of iOS Safari) and Chromium, with the CPU throttled
// to approximate a phone.
//
//   python web/dev/scan_bench_photos.py                 # the photos, into target/scan-bench
//   node web/dev/scan_bench.mjs [options]
//
//   --browsers webkit,chromium  engines (Chromium: --channel, default the installed msedge)
//   --throttle 4                CPU slowdown. Chromium: CDP Emulation.setCPUThrottlingRate.
//                               WebKit (Windows only): its processes go into a job object
//                               held to one core at 1/N of that core (needs Python).
//                               On Windows both run at high priority, so that other load
//                               on the machine does not land in the numbers.
//   --impl scan.js              module(s) under web/ to measure, comma separated;
//                               scan_before.js is web/scan.js at --before (git), unchanged
//   --before HEAD               git revision for scan_before.js
//   --no-wasm                   serve the CSP without 'wasm-unsafe-eval' (Safari before 26)
//   --runs 1                    scans per photo (the median is shown)
//   --only name                 photos whose name contains this
//   --photos target/scan-bench  directory with manifest.json
//   --pw target/pw              directory whose node_modules has playwright
//   --verbose                   every timed call
//   --json file                 all results as JSON
//
// The page (scan_bench.html) is served at the root, as index.html is, with the daemon's
// Content-Security-Policy read from crates/zencurved/src/http.rs, so a decoder that the
// policy would block fails here too.
import { createServer } from 'node:http';
import { readFileSync, writeFileSync, existsSync } from 'node:fs';
import { execFileSync } from 'node:child_process';
import { createRequire } from 'node:module';
import { join, normalize, extname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { cpus } from 'node:os';

const ROOT = resolve(fileURLToPath(new URL('../..', import.meta.url)));
const WEB = join(ROOT, 'web');
const args = process.argv.slice(2);
const opt = (name, def) => { const i = args.indexOf(`--${name}`); return i >= 0 ? args[i + 1] : def; };
const flag = (name) => args.includes(`--${name}`);
const browsers = opt('browsers', 'webkit,chromium').split(',');
const throttle = Number(opt('throttle', '4'));
const impls = opt('impl', 'scan.js').split(',');
const before = opt('before', 'HEAD');
const runs = Number(opt('runs', '1'));
const only = opt('only', '');
const photosDir = resolve(ROOT, opt('photos', 'target/scan-bench'));
const pwDir = resolve(ROOT, opt('pw', 'target/pw'));
const verbose = flag('verbose');

const require = createRequire(join(existsSync(join(pwDir, 'node_modules')) ? pwDir : process.cwd(), 'x.js'));
const { webkit, chromium } = require('playwright');

const DAEMON_CSP = /const CSP: &str = "([^"]+)"/.exec(readFileSync(join(ROOT, 'crates/zencurved/src/http.rs'), 'utf8'))[1];
const CSP = flag('no-wasm') ? DAEMON_CSP.replace(" 'wasm-unsafe-eval'", '') : DAEMON_CSP;
const TYPES = { '.html': 'text/html; charset=utf-8', '.js': 'text/javascript; charset=utf-8', '.css': 'text/css', '.wasm': 'application/wasm',
  '.png': 'image/png', '.jpg': 'image/jpeg', '.svg': 'image/svg+xml', '.woff2': 'font/woff2', '.json': 'application/json', '.txt': 'text/plain' };
const manifest = JSON.parse(readFileSync(join(photosDir, 'manifest.json'), 'utf8')).filter((p) => p.name.includes(only));
const shots = join(ROOT, 'image/out/boot-test');

const server = createServer((req, res) => {
  const path = decodeURIComponent(new URL(req.url, 'http://x').pathname);
  let file, body;
  if (path === '/scan_before.js') body = execFileSync('git', ['show', `${before}:web/scan.js`], { cwd: ROOT });
  else if (path === '/scan_bench.html') file = join(WEB, 'dev/scan_bench.html');
  else if (path.startsWith('/__photos/')) file = join(photosDir, normalize(path.slice(10)));
  else if (path.startsWith('/__shots/')) file = join(shots, normalize(path.slice(9)));
  else file = join(WEB, normalize(path));
  if (file && !existsSync(file)) { res.writeHead(404); res.end(); return; }
  res.writeHead(200, { 'Content-Type': TYPES[extname(file ?? path)] ?? 'application/octet-stream', 'Content-Security-Policy': CSP, 'Cache-Control': 'no-cache' });
  res.end(body ?? readFileSync(file));
});
await new Promise((r) => server.listen(0, '127.0.0.1', r));
const base = `http://127.0.0.1:${server.address().port}`;

/**
 * Windows: every process of `engine` this node started goes into a job object at high
 * priority; with a rate, held to one core at 1/rate of it as well.
 */
function hold(engine, rate) {
  const all = JSON.parse(execFileSync('powershell', ['-NoProfile', '-Command',
    'Get-CimInstance Win32_Process | Select-Object ProcessId,ParentProcessId,Name | ConvertTo-Json -Compress'], { maxBuffer: 1 << 26 }).toString());
  const mine = new Set([process.pid]);
  for (let grew = true; grew;) {
    grew = false;
    for (const p of all) if (mine.has(p.ParentProcessId) && !mine.has(p.ProcessId)) { mine.add(p.ProcessId); grew = true; }
  }
  const pids = all.filter((p) => mine.has(p.ProcessId) && (engine === 'webkit' ? /^(WebKit|Playwright)/i : /^(msedge|chrome)/i).test(p.Name)).map((p) => p.ProcessId);
  const py = String.raw`
import ctypes, os, sys
from ctypes import wintypes as w
k = ctypes.WinDLL('kernel32', use_last_error=True)
k.CreateJobObjectW.restype = w.HANDLE
k.OpenProcess.restype = w.HANDLE
k.SetInformationJobObject.argtypes = [w.HANDLE, ctypes.c_int, ctypes.c_void_p, w.DWORD]
k.AssignProcessToJobObject.argtypes = [w.HANDLE, w.HANDLE]
k.SetPriorityClass.argtypes = [w.HANDLE, w.DWORD]
class Basic(ctypes.Structure):
    _fields_ = [('u', ctypes.c_int64), ('j', ctypes.c_int64), ('flags', w.DWORD), ('wmin', ctypes.c_size_t), ('wmax', ctypes.c_size_t),
                ('active', w.DWORD), ('affinity', ctypes.c_size_t), ('prio', w.DWORD), ('sched', w.DWORD)]
class Rate(ctypes.Structure):
    _fields_ = [('flags', w.DWORD), ('rate', w.DWORD)]
rate, pids = float(sys.argv[1]), [int(p) for p in sys.argv[2:]]
job = k.CreateJobObjectW(None, None)
if rate > 1:
    b = Basic(flags=0x10, affinity=1 << (os.cpu_count() - 1))  # one core
    assert k.SetInformationJobObject(job, 2, ctypes.byref(b), ctypes.sizeof(b)), ctypes.get_last_error()
    r = Rate(flags=0x5, rate=max(1, round(10000 / rate / os.cpu_count())))  # hard cap, share of all cores
    assert k.SetInformationJobObject(job, 15, ctypes.byref(r), ctypes.sizeof(r)), ctypes.get_last_error()
for pid in pids:
    h = k.OpenProcess(0x0301, False, pid)
    assert h and k.SetPriorityClass(h, 0x80), (pid, ctypes.get_last_error())  # high priority
    assert rate <= 1 or k.AssignProcessToJobObject(job, h), (pid, ctypes.get_last_error())
`;
  execFileSync(process.platform === 'win32' ? 'py' : 'python3', ['-c', py, String(rate), ...pids.map(String)]);
  return pids.length;
}

const median = (xs) => { const s = [...xs].sort((a, b) => a - b); return s[Math.floor((s.length - 1) / 2)]; };
const fmt = (ms) => (ms >= 1000 ? `${(ms / 1000).toFixed(2)} s` : `${Math.round(ms)} ms`);
const report = [];

for (const name of browsers) {
  const engine = name === 'webkit' ? webkit : chromium;
  const browser = await engine.launch(name === 'chromium' ? { channel: opt('channel', 'msedge') } : {});
  for (const impl of impls) {
    const page = await browser.newPage();
    page.on('pageerror', (e) => console.error(`[${name}] page error: ${e}`));
    await page.goto(`${base}/scan_bench.html?impl=${impl}`);
    await page.waitForFunction(() => window.benchReady === true);
    if (process.platform === 'win32') hold(name, 1);
    const fast = (await page.evaluate(() => window.calibrate())).ms;
    let how = 'not throttled';
    if (throttle > 1) {
      if (name === 'chromium') {
        await (await page.context().newCDPSession(page)).send('Emulation.setCPUThrottlingRate', { rate: throttle });
        how = `CDP rate ${throttle}`;
      } else if (process.platform === 'win32') {
        how = `job object, 1 core at 1/${throttle} (${hold(name, throttle)} processes)`;
      }
    }
    const slow = (await page.evaluate(() => window.calibrate())).ms;
    console.log(`\n## ${name} ${browser.version()}, ${impl}: ${how}, measured slowdown ${(slow / fast).toFixed(1)}x (${cpus()[0].model.trim()})${flag('no-wasm') ? ', CSP without wasm' : ''}\n`);
    await page.setInputFiles('#photo', join(photosDir, manifest[0].name));
    const cold = await page.evaluate(() => window.scanOnce());
    console.log(`First scan of the page (${manifest[0].name}, decoder loaded and compiled): ${fmt(cold.ms)}, of which ${cold.stages.filter((s) => s.stage === 'wasm compile').map((s) => `wasm compile ${fmt(s.ms)}`).join(', ') || 'no wasm'}\n`);
    console.log('| photo | code / width | result | total | decode | canvas (scale + read) | reader passes | other |');
    console.log('|---|---|---|---|---|---|---|---|');
    for (const p of manifest) {
      const want = await page.evaluate((u) => window.expected(u), `/__shots/${p.source}`);
      await page.setInputFiles('#photo', join(photosDir, p.name));
      const all = [];
      for (let i = 0; i < runs; i++) all.push(await page.evaluate(() => window.scanOnce()));
      const run = all.find((r) => r.ms === median(all.map((x) => x.ms)));
      const sum = (re) => run.stages.filter((s) => re.test(s.stage)).reduce((a, s) => a + s.ms, 0);
      const decode = sum(/^(createImageBitmap|img\.decode)$/), canvas = sum(/^(drawImage|getImageData)$/);
      const passes = run.stages.filter((s) => /jsQR|after getImageData/.test(s.stage));
      const pass = passes.reduce((a, s) => a + s.ms, 0);
      const ok = run.result.code === want ? 'read' : run.result.code ? `WRONG ${run.result.code}` : 'none';
      console.log(`| ${p.name} | ${(p.code_width * 100).toFixed(1)} % | ${ok} | **${fmt(run.ms)}** | ${fmt(decode)} | ${fmt(canvas)} | ${passes.length}: ${fmt(pass)} | ${fmt(run.ms - decode - canvas - pass)} |`);
      if (verbose) for (const s of run.stages) console.log(`|  | ${s.stage} | ${s.detail} | ${fmt(s.ms)} | | | | |`);
      report.push({ browser: name, version: browser.version(), impl, throttle: how, slowdown: slow / fast, photo: p.name, want, result: run.result, ms: all.map((r) => r.ms), stages: run.stages });
    }
    await page.close();
  }
  await browser.close();
}
server.close();
if (opt('json')) writeFileSync(opt('json'), JSON.stringify(report, null, 1));
