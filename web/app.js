'use strict';

// Wire protocol: see PLAN.md, "Wire protocol". Every frame is JSON with a `t` field.

const $ = (id) => document.getElementById(id);

// Demo mode: no server needed. On when opened as a file or with ?demo in the URL.
const DEMO = location.protocol === 'file:' || new URLSearchParams(location.search).has('demo');
const MAX_TAGS = 8, MAX_MSG = 2000;

// Categories, and what to suggest once one is picked. Both are sent as interests, so people who only
// share a category still find each other. No name may appear twice, or be over 24 characters.
const INTERESTS = {
  music: ['pop', 'hip hop', 'rock', 'jazz', 'k-pop', 'electronic'],
  movies: ['comedy', 'horror', 'sci-fi', 'anime', 'documentaries', 'series'],
  gaming: ['minecraft', 'shooters', 'rpgs', 'strategy', 'mobile games', 'chess'],
  sports: ['football', 'cricket', 'basketball', 'tennis', 'gym', 'running'],
  tech: ['programming', 'rust', 'ai', 'startups', 'gadgets', 'web design'],
  art: ['drawing', 'photography', 'fashion', 'dance', 'writing', 'tattoos'],
  books: ['fantasy', 'poetry', 'manga', 'history', 'philosophy', 'self-help'],
  food: ['cooking', 'baking', 'coffee', 'street food', 'vegan', 'spicy food'],
  travel: ['backpacking', 'hiking', 'languages', 'road trips', 'beaches', 'city trips'],
  life: ['just chatting', 'pets', 'studying', 'work', 'relationships', 'astrology'],
};

// Why the server hung up, by close code.
const REFUSALS = {
  4008: 'That was a bit fast, so the server hung up. Wait a few seconds, then start a new chat.',
  4029: 'Too many people are connected from your network right now. Try again later.',
};

let ws = null, pc = null, signals = Promise.resolve(), localStream = null;
let mode = 'video', state = 'idle', tags = [];
let retryTimer, armTimer, typingTimer, videoTimer, lastTypingSent = 0, retries = 0;
let rtcConfig = { iceServers: [{ urls: 'stun:stun.l.google.com:19302' }] }, rtcConfigAt = 0;

// ---------- interests ----------

function addPills(box, names) {
  for (const name of names) {
    const label = document.createElement('label'), input = document.createElement('input');
    label.className = 'pill';
    input.type = 'checkbox';
    input.value = name;
    input.onchange = () => {
      const dropped = [name, ...(INTERESTS[name] || [])]; // a category takes its tags with it
      tags = input.checked ? [...tags, name] : tags.filter((t) => !dropped.includes(t));
      try { localStorage.setItem('tags', JSON.stringify(tags)); } catch { /* private mode: fine */ }
      renderTags();
    };
    label.append(input, name);
    box.append(label);
  }
}

addPills($('interests'), Object.keys(INTERESTS));
for (const [category, names] of Object.entries(INTERESTS)) {
  const group = document.createElement('fieldset'), title = document.createElement('legend');
  group.className = 'pills';
  group.dataset.of = title.textContent = category;
  group.append(title);
  addPills(group, names);
  $('suggestions').append(group);
}

function renderTags() {
  for (const input of document.querySelectorAll('.pill input')) {
    input.checked = tags.includes(input.value);
    input.disabled = !input.checked && tags.length >= MAX_TAGS;
  }
  for (const group of $('suggestions').children) group.hidden = !tags.includes(group.dataset.of);
  $('tag-count').textContent = tags.length ? `${tags.length} of ${MAX_TAGS}` : `optional, up to ${MAX_TAGS}`;
}

// ---------- chat log ----------

function addLine(cls, text) {
  const el = document.createElement('div');
  el.className = cls;
  el.textContent = text; // textContent, never innerHTML: the stranger's text is untrusted
  $('log').append(el);
  $('log').scrollTop = $('log').scrollHeight;
}

function setState(next, status) {
  state = next;
  $('chat').dataset.state = next;
  $('status').textContent = $('stage-status').textContent = status;
  const chatting = next === 'chatting';
  $('text').disabled = $('send').disabled = !chatting;
  $('report').disabled = !chatting;
  $('next').disabled = next === 'searching';
  disarm();
}

// ---------- online count ----------

function showOnline(n) {
  document.querySelectorAll('.online').forEach((el) => { el.textContent = `${Number(n).toLocaleString()} online`; });
}

// The socket says it too, but only on connecting and with each match, and the home page has no socket.
async function pollOnline() {
  if (DEMO) return showOnline(1284);
  if (document.hidden) return;
  try {
    const res = await fetch('/online', { signal: AbortSignal.timeout(3000) });
    if (res.ok) showOnline((await res.json()).n);
  } catch { /* keeps the last count */ }
}

// ---------- socket ----------

function send(msg) {
  if (ws && ws.readyState === 1) ws.send(JSON.stringify(msg));
}

function connect() {
  const sock = DEMO
    ? new FakeSocket()
    : new WebSocket(`${location.protocol === 'https:' ? 'wss' : 'ws'}://${location.host}/ws`);
  ws = sock;
  sock.onopen = find;
  sock.onmessage = (e) => handle(JSON.parse(e.data));
  sock.onclose = (e) => {
    if (ws !== sock) return; // we closed it ourselves
    ws = null;
    if (state === 'ended') return; // never puts anyone back in the queue who didn't ask
    closePeer();
    $('typing').hidden = true;
    const refused = REFUSALS[e.code];
    if (refused || state === 'chatting') {
      setState('ended', refused || 'Connection lost. The chat is over.');
      return;
    }
    setState('searching', "Can't reach the server. Retrying…");
    // Backoff with jitter, so a server restart doesn't bring everyone back in the same instant.
    const wait = Math.min(30000, 1000 * 2 ** retries++) * (0.5 + Math.random() / 2);
    retryTimer = setTimeout(connect, wait);
  };
}

function find() {
  closePeer();
  if (mode === 'video') loadIce(); // refreshes in the background when the relay login is old
  $('log').replaceChildren();
  $('text').value = ''; // a message meant for the last stranger must not reach the next one
  $('typing').hidden = true;
  setState('searching', 'Looking for someone…');
  send({
    t: 'find',
    mode,
    interests: tags,
    lang: $('lang').value,
    region: Intl.DateTimeFormat().resolvedOptions().timeZone || '',
  });
}

function handle(m) {
  // Frames the last partner sent just before we skipped them can still arrive. Drop them.
  if (['msg', 'typing', 'signal'].includes(m.t) && state !== 'chatting') return;
  switch (m.t) {
    case 'matched': {
      const common = Array.isArray(m.common) ? m.common : [];
      setState('chatting', common.length
        ? `You're talking to a stranger. You both like ${common.join(', ')}.`
        : "You're talking to a stranger. Say hi.");
      if (mode === 'video') {
        $('stage-status').textContent = 'Connecting video…';
        if (DEMO) $('remote').srcObject = new MediaStream(localStream.getVideoTracks()); // no echo of your own voice
        else try { startPeer(!!m.initiator); } catch (e) { console.warn(e); noVideo(); }
      }
      $('text').focus();
      break;
    }
    case 'signal':
      // One at a time, in order: an ICE candidate must not overtake the offer it belongs to.
      signals = signals.then(((peer) => () => onSignal(peer, m.data || {}))(pc)).catch(console.warn);
      break;
    case 'msg':
      $('typing').hidden = true;
      addLine('msg them', String(m.text).slice(0, MAX_MSG));
      break;
    case 'typing':
      $('typing').hidden = false;
      clearTimeout(typingTimer);
      typingTimer = setTimeout(() => { $('typing').hidden = true; }, 3000);
      break;
    case 'left':
      if (state !== 'chatting') break;
      closePeer();
      $('typing').hidden = true;
      addLine('sys', 'Stranger has left.');
      // The focus stays off "New chat": someone still typing would start one with the space bar.
      setState('ended', 'Chat ended.');
      break;
    case 'online':
      retries = 0;
      showOnline(m.n);
      break;
  }
}

// ---------- WebRTC ----------

const LOST = 'The video connection was lost.';

// Relay (TURN) logins expire after 6 h, so refetch hourly. On failure keep what we have: STUN still works.
async function loadIce() {
  if (DEMO || Date.now() - rtcConfigAt < 3600e3) return;
  try {
    const res = await fetch('/ice', { signal: AbortSignal.timeout(3000) });
    if (res.ok) { rtcConfig = await res.json(); rtcConfigAt = Date.now(); }
  } catch (e) { console.warn(e); }
}

function noVideo(why = "Video couldn't connect on this network.") {
  clearTimeout(videoTimer);
  delete $('chat').dataset.live;
  if ($('stage-status').textContent === 'No video') return; // said so already
  $('stage-status').textContent = 'No video';
  addLine('sys', `${why} You can still chat by text.`);
}

function startPeer(initiator) {
  const peer = pc = new RTCPeerConnection(rtcConfig);
  localStream.getTracks().forEach((track) => peer.addTrack(track, localStream));
  peer.ontrack = (e) => { $('remote').srcObject = e.streams[0]; };
  peer.onicecandidate = (e) => { if (e.candidate && pc === peer) send({ t: 'signal', data: { ice: e.candidate } }); };
  let up = false, dropped = false;
  peer.onconnectionstatechange = () => {
    if (pc !== peer) return;
    if (peer.connectionState === 'connected') {
      clearTimeout(videoTimer);
      if (dropped) $('chat').dataset.live = ''; // the first time, wait for a picture
      up = true;
    } else if (peer.connectionState === 'failed') {
      if (!up) return noVideo(dropped ? LOST : undefined);
      // It worked before, so look for a new path, once. The initiator's offer restarts both sides.
      up = false;
      dropped = true;
      delete $('chat').dataset.live;
      $('stage-status').textContent = 'Reconnecting video…';
      videoTimer = setTimeout(noVideo, 20000, LOST);
      if (initiator) peer.restartIce();
    }
  };
  // Without any usable network path the browser may never report a failure.
  videoTimer = setTimeout(noVideo, 20000);
  // Fires for the tracks added above, and again after `restartIce`.
  if (initiator) peer.onnegotiationneeded = () => peer.setLocalDescription()
    .then(() => { if (pc === peer) send({ t: 'signal', data: { sdp: peer.localDescription } }); })
    .catch(console.warn);
}

// `peer` is the call the signal arrived for. Skipping mid-handshake replaces `pc`, so check it still is.
async function onSignal(peer, { sdp, ice }) {
  if (!peer || pc !== peer) return;
  if (sdp) {
    await peer.setRemoteDescription(sdp);
    if (sdp.type === 'offer') {
      await peer.setLocalDescription(await peer.createAnswer());
      if (pc === peer) send({ t: 'signal', data: { sdp: peer.localDescription } });
    }
  } else if (ice) {
    await peer.addIceCandidate(ice);
  }
}

function closePeer() {
  clearTimeout(videoTimer);
  if (pc) pc.close();
  pc = null;
  signals = Promise.resolve();
  $('remote').srcObject = null;
  delete $('chat').dataset.live;
}

// ---------- actions ----------

async function start(chosen) {
  $('start-video').disabled = $('start-text').disabled = true; // a double click would open the camera twice
  try { await begin(chosen); } finally { $('start-video').disabled = $('start-text').disabled = false; }
}

async function begin(chosen) {
  mode = chosen;
  $('home-error').textContent = '';
  if (mode === 'video') {
    try {
      localStream = await navigator.mediaDevices.getUserMedia({ video: true, audio: true });
    } catch {
      $('home-error').textContent =
        'Video chat needs your camera and microphone. Allow access and try again, or use text chat.';
      return;
    }
    $('local').srcObject = localStream;
    $('mic').textContent = 'Mute';
    $('cam').textContent = 'Camera off';
    await loadIce();
  }
  $('chat').dataset.mode = mode;
  $('demo').hidden = !DEMO;
  $('home').hidden = true;
  $('chat').hidden = false;
  setState('searching', 'Connecting…');
  connect();
}

function disarm() {
  clearTimeout(armTimer);
  armTimer = null;
  $('next').textContent = state === 'ended' ? 'New chat' : 'Next';
}

// Skipping a live chat takes two presses, so a stray Esc doesn't end a conversation.
function next() {
  if (state === 'searching') return;
  if (state === 'chatting' && !armTimer) {
    $('next').textContent = 'Sure?';
    armTimer = setTimeout(disarm, 8000); // long enough for switch controls and screen readers
    return;
  }
  if (ws) return find(); // also ends the current chat
  setState('searching', 'Connecting…');
  connect();
}

function report() {
  if (state !== 'chatting') return;
  send({ t: 'report' });
  closePeer();
  $('typing').hidden = true;
  addLine('sys', 'Reported, and the chat is over. This demo counts reports but nobody reviews them.');
  setState('ended', 'Chat ended.');
  $('next').focus();
}

function stop() {
  if (state === 'chatting') send({ t: 'leave' });
  state = 'idle';
  retries = 0;
  clearTimeout(retryTimer);
  const sock = ws;
  ws = null;
  if (sock) sock.close();
  closePeer();
  if (localStream) localStream.getTracks().forEach((track) => track.stop());
  localStream = null;
  $('local').srcObject = null;
  $('chat').hidden = true;
  $('home').hidden = false;
}

function toggleTrack(kind, button, onLabel, offLabel) {
  const track = localStream && localStream.getTracks().find((t) => t.kind === kind);
  if (!track) return;
  track.enabled = !track.enabled;
  button.textContent = track.enabled ? onLabel : offLabel;
}

$('start-video').onclick = () => start('video');
$('start-text').onclick = () => start('text');
$('next').onclick = next;
$('stop').onclick = stop;
$('report').onclick = report;
$('setup').onsubmit = (e) => e.preventDefault();
$('remote').onplaying = () => { if (pc || DEMO) $('chat').dataset.live = ''; };
$('mic').onclick = () => toggleTrack('audio', $('mic'), 'Mute', 'Unmute');
$('cam').onclick = () => toggleTrack('video', $('cam'), 'Camera off', 'Camera on');

$('composer').addEventListener('submit', (e) => {
  e.preventDefault();
  const text = $('text').value.trim().slice(0, MAX_MSG);
  if (!text || state !== 'chatting') return;
  send({ t: 'msg', text });
  addLine('msg me', text);
  $('text').value = '';
});

$('text').addEventListener('input', () => {
  if (state === 'chatting' && Date.now() - lastTypingSent > 2000) {
    lastTypingSent = Date.now();
    send({ t: 'typing' });
  }
});

document.addEventListener('keydown', (e) => {
  // Not while held down, and not when it cancels a word in a Japanese or Chinese keyboard.
  if (e.key === 'Escape' && !e.repeat && !e.isComposing && e.keyCode !== 229 && !$('chat').hidden) next();
});

// ---------- demo stand-in for the server ----------

class FakeSocket {
  constructor() {
    this.readyState = 1;
    setTimeout(() => this.onopen(), 300);
  }
  emit(msg) { if (this.readyState === 1) this.onmessage({ data: JSON.stringify(msg) }); }
  send(raw) {
    const m = JSON.parse(raw);
    if (m.t === 'find' || m.t === 'leave') clearTimeout(this.timer);
    if (m.t === 'find') {
      this.timer = setTimeout(() => this.emit({ t: 'matched', initiator: false, common: m.interests.slice(0, 1) }), 1500);
    } else if (m.t === 'msg') {
      setTimeout(() => this.emit({ t: 'typing' }), 400);
      this.timer = setTimeout(() => this.emit(
        m.text.toLowerCase() === 'bye' ? { t: 'left' } : { t: 'msg', text: `You said: ${m.text}` }), 1400);
    }
  }
  close() { this.readyState = 3; clearTimeout(this.timer); }
}

// ---------- boot ----------

try {
  const saved = JSON.parse(localStorage.getItem('tags')) || [];
  // Only what the page can show, or people would be matched on something they can't see or remove.
  tags = Object.keys(INTERESTS).filter((c) => saved.includes(c))
    .flatMap((c) => [c, ...INTERESTS[c].filter((t) => saved.includes(t))]).slice(0, MAX_TAGS);
} catch { tags = []; }
renderTags();
pollOnline();
setInterval(pollOnline, 30000);

const browserLang = (navigator.language || '').slice(0, 2).toLowerCase();
if ([...$('lang').options].some((o) => o.value === browserLang)) $('lang').value = browserLang;
