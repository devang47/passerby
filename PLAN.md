# Plan

Random 1:1 video and text chat. Rust server, plain-JS browser client.
A portfolio project: the goal is a working public demo plus measured performance numbers, not a moderated consumer product.

"Passerby" is a placeholder name used in the frontend. Rename freely.

## Decisions already made

| Topic | Decision |
|---|---|
| Purpose | Portfolio / learning |
| Platforms | Web only (desktop and mobile browsers) |
| Identity | Fully anonymous, no accounts, no database |
| Matching | Random, with interest tags, language and region as soft preferences |
| Modes | Video (with text alongside) and text-only |
| Media path | Peer-to-peer WebRTC. The server never carries video |
| Server | One Rust binary: `axum` for HTTP and handshakes, `mio` event loops for open WebSockets |
| Frontend | Static HTML/CSS/JS in `web/`, no build step |

## Status

- [x] Frontend (`web/`), including a demo mode that runs without a server
- [x] M1 Server skeleton and text chat
- [x] M2 Video (tested in Chrome; two real devices still to try)
- [x] M3 Matching preferences
- [x] M4 Hardening
- [x] M5 Load test
- [ ] M6 Deploy (stack built and tested locally; needs a server and domain)
- [x] M7 Scale write-up (README)

## Repo layout (target)

```
Cargo.toml
src/
  main.rs          router: GET /ws handshake, static files from web/
  eventloop.rs     one thread per core that carries the open WebSockets
  ws.rs            WebSocket framing
  session.rs       input checks and rate limits
  matchmaker.rs    pure matching logic
  net.rs           per-IP caps, origin check, TURN credentials
examples/loadtest.rs  fake clients for M5
tests/e2e/browser.mjs  real-Chrome test
deploy/            compose stack, load test script
web/
  index.html  style.css  app.js
```

Dependencies: `axum` (feature `ws`), `tokio`, `tower-http` (feature `fs`), `serde`, `serde_json`; `hyper`, `hyper-util`, `mio` and `slab` for handing sockets to the event loops; `hmac`, `sha1` and `base64` for TURN logins and the handshake.
Tests and load test only: `tokio-tungstenite`, `futures-util`. Nothing else until a milestone needs it.

## Wire protocol

One WebSocket at `/ws`. Every frame is a JSON text message with a `t` field.
The frontend already speaks exactly this; the server must match it.

Client to server:

| `t` | Fields | Meaning |
|---|---|---|
| `find` | `mode`: `"video"` or `"text"`; `interests`: string[]; `lang`: 2-letter code or `""`; `region`: IANA timezone or `""` | Enter the queue. If currently paired, the server treats it as `leave` first |
| `leave` | none | End the current chat. Not while waiting for a match: `matched` may already be on its way, and would be about a chat that is over. To stop searching, close the socket |
| `report` | none | End the current chat and count a report |
| `msg` | `text` | Chat message to the partner |
| `typing` | none | Typing hint to the partner |
| `signal` | `data`: `{sdp}` or `{ice}` | Opaque WebRTC handshake payload, relayed as is |

Server to client:

| `t` | Fields | Meaning |
|---|---|---|
| `online` | `n` | Connected user count. Sent on connect and with each match. `GET /online` returns it too, as `{"n"}`; the page asks every 30 s |
| `matched` | `initiator`: bool; `common`: string[] | Paired. Exactly one side gets `initiator: true` and creates the WebRTC offer |
| `msg`, `typing`, `signal` | as above | Relayed from the partner |
| `left` | none | Partner left or disconnected |

Frames that are invalid, oversized, or sent in the wrong state are dropped silently. The server never echoes a client's own message back.

## Server design

**Sessions.** After the handshake a socket leaves `tokio` and joins one of the event loops, one thread per core. A connection is a struct with a numeric id, its rate limits and its partner's id. Input is parsed with `serde` and validated. `msg`, `typing` and `signal` go straight to the partner's connection; if that lives on another loop, through that loop's inbox. A connection accepts frames only from the partner it currently has, so frames from an old partner never reach a new one.

**Matchmaker.** A plain struct behind a mutex, locked only for connect, find, leave, report and disconnect. It returns notes (`online`, `matched`, `left`) that are put in the loops' inboxes while the lock is held, so every client sees them in the order they were decided. State:

- `partner: HashMap<Id, Id>`
- `last: HashMap<Id, Id>`, the partner of the most recent chat, and `reported: HashMap<Id, Vec<Id>>`. Both go when the person disconnects
- `waiting: [Queue; 2]`, one per mode: a `BTreeMap` of waiters by arrival number, and an index from interest to arrival numbers. `Waiter` holds id, interests, lang, region, and the time it joined.
- `place: HashMap<Id, (Mode, arrival number)>`, to find someone who leaves

**Matching rule.** When a user calls `find`, scan that mode's queue from the oldest and take the first acceptable waiter. "Acceptable" loosens with how long the *waiter* has been queued:

| Waited | Accept a partner who |
|---|---|
| 0–3 s | shares an interest and the language (skip the interest test if either side has none), and isn't who one of them just talked to |
| 3–6 s | shares the language, and isn't who one of them just talked to |
| over 6 s | is anyone |

Two people are never paired again after one of them reported the other. This is by connection, so reloading the page gets around it.

A language of `""` matches every language. Among acceptable waiters, prefer one in the same region (the part of the timezone before `/`, e.g. `Asia`). If nobody is acceptable, the user is appended to the queue. A 1-second tick compares everyone with those who have waited over 3 s, so two waiting users pair up once their constraints loosen. Younger pairs were already compared under the same rule.

The index only makes this faster; a test checks that it pairs the same people as a plain scan. Known ceiling: `find` without any interests still scans the queue.

**Leaving.** `leave` and disconnect remove the pair and send `left` to the other side.

## Milestones

Each milestone ends with something you can show. Do them in order.

### M1 Server skeleton and text chat

- [x] `cargo init`; add dependencies; serve `web/` at `/` with `tower-http::services::ServeDir`
- [x] `GET /ws` upgrade; session task with split read/write halves
- [x] `ClientMsg` / `ServerMsg` enums with `#[serde(tag = "t", rename_all = "lowercase")]`
- [x] Matchmaker task: `find`, `leave`, disconnect, relay of `msg` and `typing`, random pairing only
- [x] `online` count on connect and on match
- [x] Unit tests on the pure matching function: two finders pair; a leaver's partner gets `left`; nobody is ever paired with themselves or with two people
- [x] One integration test: start the server on port 0, connect two WebSocket clients, both `find`, assert both get `matched` with opposite `initiator` values, and a `msg` from one arrives at the other

Done when: two browser tabs at `localhost:3000` pair up in text mode and chat; "Next" and closing a tab both show "Stranger has left" on the other side.

### M2 Video

- [x] Relay `signal` frames; raise the frame size limit for them (SDP is several KB)
- [x] Confirm exactly one side receives `initiator: true`
- [ ] Test on two devices on different networks (phone on mobile data + laptop on Wi-Fi)
- [x] Test "Next" 20 times in a row: no frozen frames, no leaked camera light after "Stop"

Done when: two devices on different networks see and hear each other, and skipping lands on a clean new call every time.

Note: browsers only allow camera access on `https://` or `localhost`. Testing from a phone before M6 needs a tunnel (for example `cloudflared tunnel --url http://localhost:3000`).

### M3 Matching preferences

- [x] Implement the matching rule table above, with the two queues
- [x] Fill `common` in `matched` with the shared interests
- [x] 1-second tick that re-checks waiting users
- [x] Unit tests: shared interest beats arrival order inside the first 3 s; different languages do not match before 6 s and do match after; video and text users never match each other

Done when: with three tabs open, the two that share a tag pair with each other, and the third pairs with the next arrival.

### M4 Hardening

The server faces the open internet, so every limit here is enforced server-side. The frontend's limits are only a convenience.

- [x] Frame size cap: 64 KB for `signal`, 8 KB for everything else
- [x] Field limits: `text` at most 2000 chars; at most 8 interests of 24 chars, lowercased and trimmed; `lang` exactly 2 ASCII letters or empty
- [x] Per-connection rate limits, as token buckets: messages 20 at once then 4/s; `find` 15 at once then 30/min (10/min would have cut off someone skipping quickly); `signal` 300 at once then 60/s. Exceeding one closes the socket with code 4008
- [x] What one client may push to its partner: 192 KB at once, then 32 KB/s, counted without a partner too. Less than the partner's outbox holds, so nobody can get someone else cut off as "too slow"
- [x] Plain HTTP: 60 s per connection, and ten times the per-IP cap when no proxy is in front
- [x] Per-IP connection cap (start at 10), and new connections at most 20 at once then 10/min, so that reconnecting doesn't reset the limits above. Over either, the socket is closed with code 4029
- [x] Handshakes that a browser makes for another website are refused (`Origin` differs from `Host`)
- [x] Ping every 30 s; drop connections that miss two pongs
- [x] Bounded outbound channels; a client that cannot keep up is disconnected, never buffered without limit
- [x] Graceful shutdown on SIGTERM
- [x] Frontend: replace the fixed 2 s reconnect with backoff and jitter

Done when: a script sending garbage, oversized frames and message floods cannot crash the server, grow its memory, or reach another user.

### M5 Load test

This is the portfolio centrepiece: real numbers instead of claims.

- [x] `examples/loadtest.rs`: N fake clients that connect, `find` in text mode, exchange one message, `leave`, repeat
- [x] Record match latency (from `find` to `matched`) and message relay latency; print p50 / p99 / max
- [x] Record server memory per connection and CPU at steady state
- [x] Raise file-descriptor limits; run client and server on separate CPU cores so the client is not the bottleneck. (A second machine would be better still.)
- [x] Steps: 10k, 50k, 100k, then until something breaks. Write down what broke and why
- [x] Put the table and the machine spec in `README.md`

Done when: the README states "N concurrent users on a machine of size X, p99 match time Y ms, Z KB per connection", with the command to reproduce it.

### M6 Deploy

- [ ] One small VPS running `deploy/compose.yaml` (replaces the earlier systemd idea: one command brings up app, Caddy and coturn)
- [x] Caddy in front for automatic HTTPS and WebSocket proxying
- [x] TURN so video works on strict networks: self-hosted coturn on the same server, no extra account needed. Add `GET /ice` that returns short-lived TURN credentials, and have `web/app.js` fetch it instead of the hard-coded STUN list
- [x] A "Report" button that ends the chat and logs the event. No moderation queue: there is no one to review it
- [x] Short privacy note on the home page: what is logged (nothing but counts) and that calls are peer-to-peer, which exposes each user's IP address to the other

Done when: a public URL works on a phone over mobile data.

### M7 Scale write-up

A README section, not code. Explain how this design goes from one box to global:

- Signaling nodes in several regions behind geo-DNS; users connect to the nearest
- TURN relays per region, since relay distance is what users feel as lag
- Cross-node matching over NATS, with the matchmaker sharded by mode and language
- Same-region matching first, both for latency and to keep most pairs on one node
- What stays unsolved at that size: abuse, age verification, legal exposure. These ended the original Omegle, and no amount of Rust fixes them

## Frontend reference

Already built in `web/`.

| File | Contents |
|---|---|
| `index.html` | Two screens: home (interests, language, start buttons) and chat (video stage, message log, composer) |
| `style.css` | Dark and light themes from the system setting; stacks vertically under 800 px |
| `app.js` | State machine (`idle`, `searching`, `chatting`, `ended`), WebSocket client, WebRTC, demo mode |

Behaviour worth knowing when building the server:

- The client sends `find` as soon as the socket opens, and again for every "Next"
- `find` during a live chat also ends it, so skipping is one frame. `leave` is only sent by "Stop"
- After a chat has ended, a lost connection stays lost until the user asks for a new chat. Nobody is put on camera again without asking
- "Next" during a live chat needs two presses (or Esc twice) within 8 s
- The camera stream is kept across matches and released on "Stop"
- Stranger text is always rendered with `textContent`, never as HTML

Run the real server (needs Rust):

```
cargo run          # http://localhost:3000, open it in two tabs
cargo test         # matching, limits, abuse, shutdown
```

Settings, browser test, load test and deploy are in `README.md`.

Run the demo without a server:

```
python3 -m http.server 8000 -d web
# then open http://localhost:8000/?demo
```

In demo mode the "stranger" is a bot that echoes you, its video is your own camera, and typing `bye` makes it leave.

## Out of scope

Accounts, a database, mobile apps, group calls, recording, a moderation team, multi-region infrastructure. Each is a deliberate cut for a portfolio project; M7 documents how the last one would be added.
