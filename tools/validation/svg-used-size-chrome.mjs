// Generic validation fixture only. No external navigation or network content.
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { pathToFileURL } from 'node:url';
import { spawn } from 'node:child_process';

const [fixture, directory, rawDpr] = process.argv.slice(2);
const dpr = Number(rawDpr);
if (![1, 2].includes(dpr)) throw Error('expected DPR 1 or 2');
await fs.mkdir(directory, { recursive: true });
const profile = await fs.mkdtemp(path.join(os.tmpdir(), 'svg-validation-'));
const chrome = spawn('google-chrome', [
  '--headless=new', '--remote-debugging-port=0', `--user-data-dir=${profile}`,
  '--disable-background-networking', '--disable-component-update',
  '--disable-sync', '--no-first-run', '--no-default-browser-check',
  '--disable-default-apps', 'about:blank',
], { stdio: ['ignore', 'ignore', 'inherit'] });
let ws;
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
try {
  const active = path.join(profile, 'DevToolsActivePort');
  let endpoint;
  for (let i = 0; i < 100; i++) {
    if (chrome.exitCode !== null) throw Error(`Chrome exited ${chrome.exitCode}`);
    try {
      const [port, browser] = (await fs.readFile(active, 'utf8')).trim().split('\n');
      endpoint = `ws://127.0.0.1:${port}${browser}`;
      break;
    } catch { await sleep(100); }
  }
  if (!endpoint) throw Error('Chrome CDP endpoint unavailable');
  ws = new WebSocket(endpoint);
  await new Promise((resolve, reject) => {
    ws.addEventListener('open', resolve, { once: true });
    ws.addEventListener('error', reject, { once: true });
  });
  let id = 0;
  const pending = new Map();
  const loadedIds = new Set();
  ws.addEventListener('message', event => {
    const response = JSON.parse(event.data);
    if (response.method === 'Page.lifecycleEvent' && response.params.name === 'load')
      loadedIds.add(response.params.loaderId);
    const entry = pending.get(response.id);
    if (!entry) return;
    pending.delete(response.id);
    clearTimeout(entry.timer);
    if (response.error) entry.reject(Error(JSON.stringify(response.error)));
    else entry.resolve(response.result);
  });
  function call(method, params = {}, sessionId) {
    const requestId = ++id;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        pending.delete(requestId);
        reject(Error(`CDP timeout: ${method}`));
      }, 15000);
      pending.set(requestId, { resolve, reject, timer });
      ws.send(JSON.stringify({ id: requestId, method, params, ...(sessionId ? { sessionId } : {}) }));
    });
  }
  const { targetId } = await call('Target.createTarget', { url: 'about:blank' });
  const { sessionId } = await call('Target.attachToTarget', { targetId, flatten: true });
  const cdp = (method, params = {}) => call(method, params, sessionId);
  await cdp('Page.enable');
  await cdp('Page.setLifecycleEventsEnabled', { enabled: true });
  await cdp('Runtime.enable');
  await cdp('Network.enable');
  await cdp('Network.setBlockedURLs', { urls: ['http://*', 'https://*', 'ws://*', 'wss://*'] });
  await cdp('Emulation.setDeviceMetricsOverride', { width: 160, height: 160, deviceScaleFactor: dpr, mobile: false });
  const url = pathToFileURL(path.resolve(fixture)).href;
  const rows = [];
  for (let pass = 0; pass < 2; pass++) {
    const started = performance.now();
    const nav = await cdp('Page.navigate', { url });
    if (!nav.loaderId || nav.errorText) throw Error(`Chrome fresh document navigation failed: ${JSON.stringify(nav)}`);
    let result;
    for (let i = 0; i < 100; i++) {
      const reply = await cdp('Runtime.evaluate', {
        expression: `({ready:document.readyState,url:location.href,width:innerWidth,height:innerHeight,dpr:devicePixelRatio,rects:[...document.querySelectorAll('svg')].map(e=>{const r=e.getBoundingClientRect();return [e.id,r.x,r.y,r.width,r.height]})})`,
        returnByValue: true,
      });
      result = reply.result.value;
      if (loadedIds.has(nav.loaderId) && result?.ready === 'complete' && result.url === url && result.rects.length === 25) break;
      await sleep(50);
    }
    if (!loadedIds.has(nav.loaderId) || result?.ready !== 'complete' || result.url !== url || result.width !== 160 || result.height !== 160 || result.dpr !== dpr || result.rects.length !== 25)
      throw Error('Chrome viewport/geometry not established');
    const loaded = performance.now();
    const screenshot = await cdp('Page.captureScreenshot', { format: 'png', fromSurface: true, captureBeyondViewport: false });
    const elapsed = performance.now() - started;
    await fs.writeFile(path.join(directory, `pass-${pass}.png`), Buffer.from(screenshot.data, 'base64'));
    const sorted = result.rects.map(r => r.join(',')).sort();
    await fs.writeFile(path.join(directory, `pass-${pass}.csv`), sorted.join('\n'));
    rows.push({pass, navigationReadyMs: loaded - started, screenshotMs: elapsed, view: [result.width, result.height, result.dpr], rectangles: result.rects.length});
  }
  await fs.writeFile(path.join(directory, 'timing.json'), JSON.stringify(rows, null, 2));
  console.log(JSON.stringify(rows));
  await call('Browser.close').catch(() => {});
} finally {
  ws?.close();
  if (chrome.exitCode === null) chrome.kill('SIGTERM');
  await new Promise(resolve => {
    if (chrome.exitCode !== null) resolve();
    else { chrome.once('exit', resolve); setTimeout(() => { chrome.kill('SIGKILL'); resolve(); }, 3000).unref(); }
  });
  await fs.rm(profile, { recursive: true, force: true });
}
