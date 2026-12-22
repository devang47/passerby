// Renders demo/video.html to demo/passerby-demo.mp4. Needs Node 22+, Chrome, ffmpeg, python3 and uv.
//   node demo/render.mjs             whole video
//   node demo/render.mjs short       the 20 s square cut, demo/short.html
//   node demo/render.mjs [short] 3 12.5 40   single frames, as PNGs in $OUT (default: a temp folder)
import { spawn, execFileSync } from 'node:child_process';
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const args = process.argv.slice(2), short = args[0] === 'short' && !!args.shift();
const [W, H, SECONDS] = short ? [1080, 1080, 20] : [1920, 1080, 84];
const FPS = 60, WORKERS = 6, PORT = 8123;
const root = new URL('..', import.meta.url).pathname;
const CHROME = process.env.CHROME
  || (process.platform === 'darwin' ? '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome' : 'google-chrome');
const tmp = mkdtempSync(join(tmpdir(), 'video-')), out = process.env.OUT || join(tmp, 'frames');
mkdirSync(out, { recursive: true });
const web = spawn('python3', ['-m', 'http.server', PORT, '--bind', '127.0.0.1', '-d', root], { stdio: 'ignore' });
const chrome = spawn(CHROME, ['--headless=new', '--remote-debugging-port=0', `--user-data-dir=${join(tmp, 'profile')}`,
  '--no-first-run', '--hide-scrollbars', '--force-color-profile=srgb', 'about:blank'], { stdio: ['ignore', 'ignore', 'pipe'] });
const url = await new Promise((r) => { let s = ''; chrome.stderr.on('data', (d) => { const m = (s += d).match(/ws:\/\/\S+/); if (m) r(m[0]); }); });
const cdp = new WebSocket(url), pending = new Map(); let seq = 0;
await new Promise((r) => { cdp.onopen = r; });
cdp.onmessage = ({ data }) => {
  const m = JSON.parse(data), p = pending.get(m.id);
  if (p) { pending.delete(m.id); m.error ? p[1](new Error(m.error.message)) : p[0](m.result); }
  else if (m.method === 'Runtime.exceptionThrown') { console.error(m.params.exceptionDetails.exception?.description); process.exitCode = 1; }
};
const call = (method, params = {}, sessionId) => new Promise((a, b) => { pending.set(++seq, [a, b]); cdp.send(JSON.stringify({ id: seq, method, params, sessionId })); });

async function open() {
  const { targetId } = await call('Target.createTarget', { url: 'about:blank', newWindow: true });
  const { sessionId } = await call('Target.attachToTarget', { targetId, flatten: true });
  const cmd = (m, p) => call(m, p, sessionId);
  await cmd('Runtime.enable'); await cmd('Page.enable');
  await cmd('Emulation.setDeviceMetricsOverride', { width: W, height: H, deviceScaleFactor: 1, mobile: false });
  await cmd('Emulation.setEmulatedMedia', { features: [{ name: 'prefers-color-scheme', value: 'dark' }] });
  await cmd('Page.navigate', { url: `http://127.0.0.1:${PORT}/demo/${short ? 'short' : 'video'}.html` });
  const evaluate = async (expression) => (await cmd('Runtime.evaluate', { expression, returnByValue: true })).result.value;
  while (!(await evaluate('window.ready === true'))) await new Promise((r) => setTimeout(r, 100));
  return async (t, format) => {
    const r = await cmd('Runtime.evaluate', { expression: `seek(${t})` });
    if (r.exceptionDetails) throw new Error(`t=${t}: ${r.exceptionDetails.exception.description}`);
    return Buffer.from((await cmd('Page.captureScreenshot', { format, quality: format === 'jpeg' ? 96 : undefined })).data, 'base64');
  };
}

try {
  await new Promise((r) => setTimeout(r, 500));
  const stills = args.map(Number);
  if (stills.length) {
    const shot = await open();
    for (const t of stills) writeFileSync(join(out, `t${String(t).padStart(5, '0')}.png`), await shot(t, 'png'));
    console.log(out);
  } else {
    const total = FPS * SECONDS; let next = 0;
    await Promise.all(Array.from({ length: WORKERS }, async () => {
      const shot = await open();
      while (next < total) { const i = next++; writeFileSync(join(out, `${String(i).padStart(5, '0')}.jpg`), await shot(i / FPS, 'jpeg')); if (i % 600 === 0) console.log(`${i}/${total}`); }
    }));
    execFileSync('uv', ['run', join(root, 'demo/music.py'), join(tmp, 'music.wav'), SECONDS], { stdio: 'inherit' });
    execFileSync('ffmpeg', ['-v', 'error', '-y', '-framerate', FPS, '-i', join(out, '%05d.jpg'), '-i', join(tmp, 'music.wav'),
      '-c:v', 'libx264', '-crf', '17', '-preset', 'slow', '-vf', 'scale=in_color_matrix=bt601:in_range=pc:out_color_matrix=bt709:out_range=tv,format=yuv420p', '-colorspace', 'bt709', '-color_primaries', 'bt709', '-color_trc', 'bt709',
      '-c:a', 'aac', '-b:a', '192k', '-af', `afade=out:st=${SECONDS - 1.5}:d=1.5,loudnorm=I=-16:TP=-1.5`, '-ar', '48000', '-movflags', '+faststart', '-shortest', join(root, short ? 'demo/passerby-short.mp4' : 'demo/passerby-demo.mp4')], { stdio: 'inherit' });
  }
} finally {
  chrome.kill(); web.kill(); await new Promise((r) => setTimeout(r, 500));
  if (!args.length) rmSync(tmp, { recursive: true, force: true, maxRetries: 5 });
}
process.exit();
