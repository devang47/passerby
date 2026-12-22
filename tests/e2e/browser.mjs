// End-to-end check in real Chrome with a fake camera. No npm packages: Node 22+ and Chrome.
//   cargo build && node tests/e2e/browser.mjs
// Env: URL (test a running server instead of starting one), SHOTS (dir for screenshots),
//      RELAY=1 (only allow video through TURN, to prove the relay works), CHROME (binary path).
import { spawn } from 'node:child_process';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import assert from 'node:assert/strict';

const { SHOTS, RELAY } = process.env;
const URL_ = process.env.URL || 'http://127.0.0.1:3100/';
const CHROME = process.env.CHROME
  || (process.platform === 'darwin' ? '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome' : 'google-chrome');
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const profile = mkdtempSync(join(tmpdir(), 'e2e-'));

let server = null;
const startServer = () => { server = spawn('target/debug/passerby', { env: { ...process.env, ADDR: '127.0.0.1:3100' }, stdio: 'inherit' }); };
const stopServer = () => new Promise((r) => { server.once('exit', r); server.kill('SIGTERM'); });
if (!process.env.URL) startServer();

const chrome = spawn(CHROME, [
  '--headless=new', '--remote-debugging-port=0', `--user-data-dir=${profile}`, '--no-first-run',
  '--use-fake-device-for-media-stream', '--use-fake-ui-for-media-stream', '--ignore-certificate-errors',
  '--disable-background-timer-throttling', '--disable-renderer-backgrounding', '--disable-backgrounding-occluded-windows',
  'about:blank'], { stdio: ['ignore', 'ignore', 'pipe'] });
const wsUrl = await new Promise((resolve) => {
  let err = '';
  chrome.stderr.on('data', (d) => { const m = (err += d).match(/ws:\/\/\S+/); if (m) resolve(m[0]); });
});
const cdp = new WebSocket(wsUrl);
await new Promise((r) => { cdp.onopen = r; });
let seq = 0;
const pending = new Map(), problems = [], pages = [];
cdp.onmessage = ({ data }) => {
  const m = JSON.parse(data);
  if (m.id) { const p = pending.get(m.id); pending.delete(m.id); m.error ? p.reject(new Error(m.error.message)) : p.resolve(m.result); }
  else if (m.method === 'Runtime.exceptionThrown') problems.push(m.params.exceptionDetails.exception?.description);
  else if (m.method === 'Log.entryAdded' && m.params.entry.source === 'security') problems.push(m.params.entry.text);
};
const call = (method, params = {}, sessionId) => new Promise((resolve, reject) => {
  pending.set(++seq, { resolve, reject });
  cdp.send(JSON.stringify({ id: seq, method, params, sessionId }));
});

async function open({ width = 1280, height = 800 } = {}) {
  const { browserContextId } = await call('Target.createBrowserContext');
  const { targetId } = await call('Target.createTarget', { url: 'about:blank', browserContextId });
  const { sessionId } = await call('Target.attachToTarget', { targetId, flatten: true });
  const cmd = (method, params) => call(method, params, sessionId);
  await cmd('Page.enable'); await cmd('Runtime.enable'); await cmd('Log.enable');
  await cmd('Emulation.setDeviceMetricsOverride', { width, height, deviceScaleFactor: 1, mobile: width < 600 });
  if (RELAY) await cmd('Page.addScriptToEvaluateOnNewDocument', { source: `
    const Real = RTCPeerConnection;
    RTCPeerConnection = function (c) { return new Real({ ...c, iceTransportPolicy: 'relay' }); };` });
  await cmd('Page.navigate', { url: URL_ });
  const page = {
    async eval(expression) {
      const r = await cmd('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true, userGesture: true });
      if (r.exceptionDetails) throw new Error(r.exceptionDetails.exception?.description);
      return r.result.value;
    },
    async until(expression, what = expression, ms = 15000) {
      for (const end = Date.now() + ms; Date.now() < end; await sleep(50)) {
        if (await page.eval(`!!(${expression})`).catch(() => false)) return;
      }
      throw new Error(`timed out: ${what}`);
    },
    click: (id) => page.eval(`document.getElementById('${id}').click()`),
    state: (s) => page.until(`document.getElementById('chat').dataset.state === '${s}'`, `state ${s}`),
    say: (text) => page.eval(`document.getElementById('text').value = ${JSON.stringify(text)}; document.getElementById('send').click()`),
    sees: (text) => page.until(`document.getElementById('log').textContent.includes(${JSON.stringify(text)})`, `log shows "${text}"`),
    async shot(name) {
      if (SHOTS) writeFileSync(join(SHOTS, `${name}.png`), Buffer.from((await cmd('Page.captureScreenshot')).data, 'base64'));
    },
    // Remote video is decoding new frames, not frozen on an old one.
    async playing() {
      await page.until(`document.getElementById('remote').videoWidth > 0`, 'remote video arrives');
      const t = await page.eval(`document.getElementById('remote').currentTime`);
      await page.until(`document.getElementById('remote').currentTime > ${t} && 'live' in document.getElementById('chat').dataset`, 'remote video advances');
    },
    close: () => call('Target.closeTarget', { targetId }),
  };
  pages.push(page);
  await page.until(`document.readyState === 'complete' && typeof start === 'function'`, 'page loads');
  return page;
}
const step = async (name, fn) => { const t = Date.now(); await fn(); console.log(`ok  ${name} (${Date.now() - t} ms)`); };

let code = 0;
try {
  for (let i = 0; i < 100 && !(await fetch(URL_).catch(() => null)); i++) await sleep(50);
  const a = await open(), b = await open({ width: 390, height: 844 });
  await a.shot('home-desktop'); await b.shot('home-mobile');

  await step('video connects both ways', async () => {
    await a.click('start-video'); await b.click('start-video');
    await a.state('chatting'); await b.state('chatting');
    await a.playing(); await b.playing();
  });
  await step('text alongside video, stranger HTML stays text', async () => {
    await a.say('<img src=x onerror=alert(1)> hi'); await b.sees('<img src=x onerror=alert(1)> hi');
    await b.say('hello from a phone'); await a.sees('hello from a phone');
    await a.shot('chat-desktop'); await b.shot('chat-mobile');
  });
  await step('20 skips, clean call every time', async () => {
    for (let i = 0; i < 20; i++) {
      const [x, y] = i % 2 ? [a, b] : [b, a];
      await x.click('next'); await x.click('next'); // second press confirms
      await y.state('ended'); await y.click('next');
      await x.state('chatting'); await y.state('chatting');
      await x.playing(); await y.playing();
      await sleep(1500); // stay under the 30-per-minute limit, like a person would
    }
  });
  await step('a half-typed message does not reach the next stranger', async () => {
    await a.eval(`document.getElementById('text').focus(); document.getElementById('text').value = 'my address is'`);
    await b.click('next'); await b.click('next'); await a.state('ended');
    assert.notEqual(await a.eval('document.activeElement.id'), 'next');
    await a.click('next'); await a.state('chatting'); await b.state('chatting');
    assert.equal(await a.eval(`document.getElementById('text').value`), '');
  });
  await step('only two real presses of Esc skip', async () => {
    const esc = (init) => a.eval(`document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', ...${JSON.stringify(init)} }))`);
    await esc({ isComposing: true }); await esc({ isComposing: true });
    await esc({}); await esc({ repeat: true });
    assert.equal(await a.eval('state'), 'chatting');
  });
  await step('report ends the chat', async () => {
    await a.click('report'); await b.sees('Stranger has left'); await a.sees('Reported');
  });
  await step('stop releases the camera', async () => {
    await a.eval('window.held = localStream.getTracks()');
    await a.click('stop'); await b.click('stop');
    assert.equal(await a.eval(`held.length === 2 && held.every((t) => t.readyState === 'ended')`), true);
  });
  await step('three people: the two sharing a tag pair up', async () => {
    const c = await open();
    for (const [p, tag] of [[a, 'chess'], [b, 'rust'], [c, 'rust']]) {
      await p.eval(`tags = ['${tag}']; renderTags()`); await p.click('start-text');
    }
    await b.state('chatting'); await c.state('chatting');
    assert.match(await c.eval(`document.getElementById('status').textContent`), /both like rust/);
    assert.equal(await a.eval(`document.getElementById('chat').dataset.state`), 'searching');
    await c.shot('chat-text');
    await c.close(); await b.sees('Stranger has left');
  });
  if (server) await step('reconnects after a server restart', async () => {
    await stopServer(); await a.until(`document.getElementById('status').textContent.includes('Retrying')`);
    startServer(); await a.until('ws && ws.readyState === 1');
    await sleep(1500);
    assert.equal(await b.eval('state'), 'ended'); // b's chat was over, so b must ask for a new one
    await b.click('next'); await a.state('chatting');
  });
  if (server) await step('a server restart ends a live chat, without a new stranger', async () => {
    await stopServer(); await a.state('ended'); await b.state('ended');
    startServer(); await sleep(1500);
    assert.equal(await a.eval('state'), 'ended');
    await a.click('next'); await b.click('next'); await b.state('chatting');
  });
  await step('flooding is explained', async () => {
    if (await b.eval('state') === 'ended') await b.click('next');
    await a.state('chatting'); await b.state('chatting');
    await b.eval(`for (let i = 0; i < 30; i++) send({ t: 'typing' })`);
    await b.until(`document.getElementById('status').textContent.includes('a bit fast')`);
    await a.sees('Stranger has left');
  });
  assert.deepEqual(problems, [], 'no page errors or CSP violations');
  console.log('all passed');
} catch (e) { 
  console.error('FAILED', e, problems); code = 1;
  for (const p of pages) console.error(await p.eval(`JSON.stringify({ state, status: $('status').textContent,
    log: $('log').textContent, pc: pc && [pc.signalingState, pc.iceGatheringState, pc.iceConnectionState, pc.connectionState],
    candidates: pc && [pc.localDescription, pc.remoteDescription].map((d) => d && d.sdp.split('a=candidate').length - 1) })`).catch(String));
}
chrome.kill(); if (server) server.kill();
await sleep(500); rmSync(profile, { recursive: true, force: true, maxRetries: 5 });
process.exit(code);
