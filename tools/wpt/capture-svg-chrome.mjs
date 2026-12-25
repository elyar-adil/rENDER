/* Generic SVG reference only: exact emulated CSS viewport, native Chrome pixels. */
import { spawn } from 'node:child_process';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';

const [chrome, fixture, output, dprText] = process.argv.slice(2);
const dpr = Number(dprText);
if (!chrome || !fixture?.startsWith('file:') || !output || ![1, 2].includes(dpr) ||
    typeof WebSocket !== 'function') throw Error('fixed local fixture, DPR 1/2 and Node WebSocket required');
const profile = await mkdtemp(join(tmpdir(), 'svg-chrome-'));
let child, socket;
const deadline = Date.now() + 20000;
const remaining = () => {
    const ms = deadline - Date.now();
    if (ms <= 0) throw Error('Chrome CDP deadline');
    return ms;
};
try {
    child = spawn(chrome, [
        '--headless', '--disable-gpu', '--disable-background-networking',
        '--no-first-run', '--disable-sync', '--remote-debugging-port=0',
        '--remote-debugging-address=127.0.0.1', '--window-size=800,600',
        '--user-data-dir=' + profile, 'about:blank',
    ], { stdio: ['ignore', 'ignore', 'inherit'] });
    let spawnError;
    child.on('error', err => { spawnError = err; });
    let port;
    while (!port) {
        remaining();
        if (spawnError) throw spawnError;
        if (child.exitCode !== null) throw Error('Chrome exited before CDP');
        try {
            const lines = (await readFile(join(profile, 'DevToolsActivePort'), 'utf8')).split('\n');
            if (/^[0-9]{1,5}$/.test(lines[0]) && +lines[0] > 0 && +lines[0] <= 65535) port = +lines[0];
        } catch (err) { if (err.code !== 'ENOENT') throw err; }
        if (!port) await delay(50);
    }
    const origin = 'http://127.0.0.1:' + port;
    const pages = await (await fetch(origin + '/json/list', {
        signal: AbortSignal.timeout(remaining()), redirect: 'error'
    })).json();
    const target = pages.find(p => p.type === 'page' && p.url === 'about:blank');
    if (!target || !target.webSocketDebuggerUrl?.startsWith('ws://127.0.0.1:' + port + '/devtools/page/'))
        throw Error('missing local Chrome page target');
    socket = new WebSocket(target.webSocketDebuggerUrl);
    await new Promise((resolve, reject) => {
        const timer = setTimeout(() => reject(Error('Chrome CDP connect timeout')), remaining());
        socket.addEventListener('open', () => { clearTimeout(timer); resolve(); }, { once: true });
        socket.addEventListener('error', () => { clearTimeout(timer); reject(Error('Chrome CDP connect failed')); }, { once: true });
    });
    let id = 0;
    const call = (method, params = {}) => new Promise((resolve, reject) => {
        const token = ++id;
        const stop = () => {
            clearTimeout(timer);
            socket.removeEventListener('message', onMessage);
            socket.removeEventListener('close', onClose);
        };
        const onClose = () => { stop(); reject(Error('Chrome CDP disconnected')); };
        const onMessage = event => {
            let msg;
            try { msg = JSON.parse(event.data); } catch { return; }
            if (msg.id !== token) return;
            stop();
            if (msg.error) reject(Error(method + ': ' + JSON.stringify(msg.error)));
            else resolve(msg.result);
        };
        const timer = setTimeout(() => { stop(); reject(Error(method + ' timeout')); }, remaining());
        socket.addEventListener('message', onMessage);
        socket.addEventListener('close', onClose);
        try { socket.send(JSON.stringify({ id: token, method, params })); }
        catch (err) { stop(); reject(err); }
    });
    await call('Emulation.setDeviceMetricsOverride', {
        width: 800, height: 600, deviceScaleFactor: dpr, mobile: false,
    });
    await call('Page.enable');
    const nav = await call('Page.navigate', { url: fixture });
    if (nav.errorText) throw Error(nav.errorText);
    let observed;
    while (!observed) {
        const result = await call('Runtime.evaluate', {
            expression: 'document.readyState === "complete" && document.documentElement.getAttribute("data-svg-controls")',
            returnByValue: true,
        });
        if (result.exceptionDetails) throw Error('Chrome fixture evaluation threw');
        if (typeof result.result?.value === 'string') observed = JSON.parse(result.result.value);
        else await delay(50);
    }
    if (observed.width !== 800 || observed.height !== 600 || observed.dpr !== dpr)
        throw Error('Chrome actual viewport/DPR differs: ' + JSON.stringify([observed.width, observed.height, observed.dpr]));
    const metrics = await call('Page.getLayoutMetrics');
    if (metrics.cssVisualViewport?.clientWidth !== 800 || metrics.cssVisualViewport?.clientHeight !== 600)
        throw Error('Chrome CDP CSS viewport differs');
    const shot = await call('Page.captureScreenshot', { format: 'png', fromSurface: true, captureBeyondViewport: false });
    const bytes = Buffer.from(shot.data, 'base64');
    if (bytes.length < 24 || bytes.length > 32 * 1024 * 1024 ||
        bytes.readUInt32BE(16) !== 800 * dpr || bytes.readUInt32BE(20) !== 600 * dpr)
        throw Error('Chrome CDP screenshot dimensions differ');
    const result = await call('Runtime.evaluate', { expression: 'document.documentElement.outerHTML', returnByValue: true });
    if (typeof result.result?.value !== 'string') throw Error('Chrome DOM unavailable');
    await writeFile(output + '.png', bytes);
    await writeFile(output + '.dom.html', result.result.value, 'utf8');
    console.log(JSON.stringify({ viewport: [observed.width, observed.height, observed.dpr], surface: [800*dpr,600*dpr], geometry: observed.geometry }));
} finally {
    socket?.close();
    if (child && child.exitCode === null && child.pid) {
        child.kill('SIGTERM');
        for (let i = 0; i < 20 && child.exitCode === null; i++) await delay(50);
        if (child.exitCode === null) child.kill('SIGKILL');
    }
    await rm(profile, { recursive: true, force: true, maxRetries: 4, retryDelay: 50 });
}
