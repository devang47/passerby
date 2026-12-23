<img src="assets/icon.svg" width="64" height="64" alt="">

# Passerby

Random one-to-one video and text chat. One click, one stranger, no account.

The server is a single Rust binary with no database: `axum` serves pages and handshakes, a small `mio` event loop carries the chats. Video goes directly between the two browsers over WebRTC, so the server only introduces people and passes text along. The frontend is plain HTML, CSS and JavaScript with no build step.

- **Matching** looks for a shared interest and language first, then language only after 3 seconds, then anyone after 6. It prefers someone on the same continent. Someone you just left comes last, and someone you reported doesn't come back while you both stay connected.
- **Video or text-only**, skip to the next person at any time.
- **Built for abuse**: per-connection rate limits, per-IP caps on open and new connections, strict input checks, and slow or dead clients are cut off.

[![20-second tour of Passerby: the app, its benchmarks and its architecture](demo/passerby-short.gif)](demo/passerby-short.mp4)

Click it for the [20-second video with sound](demo/passerby-short.mp4). The numbers are explained in the load-test table below.

## Run it

Needs Rust 1.88 or newer.

```
git clone https://github.com/devang47/passerby && cd passerby
cargo run        # http://localhost:3000, open it in two tabs
```

| Variable | Default | Meaning |
|---|---|---|
| `ADDR` | `127.0.0.1:3000` | Listen address, as `ip:port` |
| `WEB_DIR` | `web` | Frontend files |
| `MAX_PER_IP` | `10` | Simultaneous connections from one address. New ones are limited to twice this in a burst, then this many a minute |
| `TRUST_PROXY` | off | `1` to read the visitor's address from `X-Forwarded-For`. Only behind a proxy that sets it |
| `TURN_URLS`, `TURN_SECRET` | none | Video relay for strict networks: comma-separated `turn:` URLs and the coturn shared secret |

## Test it

```
cargo test                                        # matching, limits, abuse, shutdown
cargo build && node tests/e2e/browser.mjs         # real Chrome with a fake camera; Node 22+, CHROME=path if it isn't found
```

The browser test makes real video calls, has four people skip through 20 calls checking for a fresh moving picture each time, checks that Stop releases the camera, and restarts the server mid-session. With `URL=https://your-server RELAY=1` it runs against a deployed copy and allows video only through the relay.

## Load test

**300,000 people chatting at once on two CPU cores, with nobody dropped. A typical match takes under 1 ms, and the server process uses about 0.4 KB of memory per person.**

| Users online | Match time, median / p99 | Message delivery, median / p99 | Server memory | CPU (of 2 cores) |
|---:|---:|---:|---:|---:|
| 10,000 | 0.2 / 0.8 ms | 0.1 / 0.3 ms | 9 MB | 0.03 |
| 50,000 | 0.2 / 2.4 ms | 0.2 / 1.9 ms | 26 MB | 0.14 |
| 100,000 (8 runs) | 0.3-0.7 / 2-3 ms | 0.4-0.7 / 2-3 ms | 44 MB | 0.31-0.53 |
| 200,000 (3 runs) | 0.4-1.0 / 3-419 ms | 0.5-1.0 / 4-414 ms | 84 MB | 0.48-0.95 |
| 300,000 (3 runs) | 0.6-0.9 / 11-26 ms | 0.7-1.0 / 12-27 ms | 130 MB | 0.71-0.94 |

Match time is from asking for a partner to getting one. Each fake user sends a message every 5 seconds and changes partner every 20-40 seconds, in text mode with no preferences. That is the easy case for the matchmaker, because almost nobody has to wait. The hard case is people with varied interests, who hold out up to 6 seconds for a better match while the queue grows:

| 100,000 users, two interests each out of 20,000 | Message delivery, median / p99 | CPU (of 2 cores) |
|---|---:|---:|
| Arriving at 5,000 per second | 0.4 / 2.7 ms | 0.29 |
| All reconnecting within a second, as after a restart | 0.5-0.6 / 2.0-2.5 ms | 0.36-0.45 |
| The same, before the matchmaker had an index | 0.5 / 4,869 ms | 0.46 |

**How to read these.**

- They are server speed, not internet speed. Real users add their own network delay.
- Server and fake users ran on one machine (Apple M4 laptop, Linux VM), on separate cores, for 15-20 seconds after everyone had connected, at up to 5,000 new connections per second. A cheap VPS core is slower than an M4 core.
- The slowest 1% varies a lot between runs. One more run at 100,000 is not in the table: its p99 was 3.5 s. The fake users' own CPU use rose fourfold in the same run, which points at the laptop rather than the server, but the cause isn't proven. Two reruns gave 2 ms.
- The ranges cover two days. The laptop was about a third slower on the second, for old and new code alike when run back to back.
- At 10,000 the match time is from people arriving, since few changed partner while measuring.
- Memory is the server process only, after a gradual arrival. When everyone arrived at once it was between 68 and 435 MB. The Linux kernel keeps its own memory for every open connection on top of that, which this test doesn't measure.
- 300,000 is where testing stopped, not a measured limit.
- The fake users connect straight to the app, without HTTPS. In the Docker Compose setup Caddy sits in between, and Linux gives it only about 28,000 connections to a single address and port by default. Past that you need a wider `net.ipv4.ip_local_port_range`, and Caddy uses CPU and memory of its own.

### From tokio tasks to event loops

The first version ran each connection as a `tokio` task and passed every message through the matchmaker. Measured back to back on the same machine:

| | Tasks | Event loops |
|---|---:|---:|
| CPU at 100,000 users, of 2 cores | 0.53 | 0.31 |
| Server memory at 100,000 | 918 MB | 40 MB |
| Median match at 200,000 | 2,500 ms, overloaded | 0.5 ms |

What changed: partners talk directly without the matchmaker, idle connections hold no buffers, and shared timer queues replace per-connection timers. Most of the remaining CPU is the kernel's own network code. The price is about 660 more lines and our own WebSocket framing, which is fuzz-tested against `tungstenite`: `FUZZ_ROUNDS=3000000 cargo test --release damaged`.

Load tests also found a 40 ms stall on every match, fixed with `TCP_NODELAY`.

To reproduce, with Docker:

```
docker build -t passerby .
docker build -t passerby-load -f deploy/loadtest.Dockerfile .
deploy/loadtest.sh 100000
RATE=100000 deploy/loadtest.sh 100000 20 prefs    # everyone at once, with interests
```

## Deploy

You need a Linux server with Docker and a domain pointing at it.

```
cd deploy
cp .env.example .env      # domain, public IP, a random secret
docker compose up -d --build
```

This starts the app, Caddy (automatic HTTPS) and coturn (the video relay). Open these ports: TCP 80 and 443, UDP 443, TCP and UDP 3478, and UDP 49152-65535.

**Before you share the link widely:** nobody moderates this. The Report button ends the chat and adds one to a counter in the log. The original Omegle shut down over abuse, not load. A public launch needs real moderation, age checks and legal advice. To show it to a few people only, uncomment the invite link in `deploy/Caddyfile`.

To try it on a phone without a server, run `cloudflared tunnel --url http://localhost:3000` next to `cargo run`. The link it prints is public while it runs. Everyone who comes through the tunnel counts as one address for `MAX_PER_IP`.

## How it works

```mermaid
flowchart TB
    A["Browser A"]
    B["Browser B"]
    A <== "video and audio, direct (WebRTC)" ==> B
    A & B <-. "only if direct fails" .-> T
    A & B <-- "HTTPS, WebSocket" --> C
    subgraph server["One Linux server, Docker Compose"]
        T["coturn<br/>video relay (TURN)"]
        C["Caddy<br/>HTTPS, visitor's real IP"]
        subgraph app["passerby, one Rust process"]
            direction TB
            X["axum<br/>pages, relay logins, handshake"]
            L["Event loops, one thread per core<br/>pass messages straight to the partner<br/>limits, pings, slow-client cutoff"]
            M["Matchmaker<br/>queues and pairs, in memory"]
            X -- "hands over the socket" --> L
            L <-- "find, leave, match" --> M
        end
        C <-- "HTTP" --> X
        C <-- "WebSocket" --> L
    end
```

There is no database.

- `src/main.rs`: `axum` serves the pages, `/ice` and the WebSocket handshake, then hands the bare socket to an event loop.
- `src/eventloop.rs`: one thread per core. Connections are plain structs that hold no buffers while idle. Partners on the same loop talk directly; otherwise frames go through the other loop's inbox. Sends pings and cuts off slow or silent clients.
- `src/ws.rs`: WebSocket framing.
- `src/session.rs`: input checks and rate limits.
- `src/matchmaker.rs`: the queues and pairs, with no I/O. Loops lock it only to find or leave a partner, never to pass a message.
- `src/net.rs`: per-IP caps, the check that a handshake comes from our own page, and relay credentials.
- `PLAN.md` has the wire protocol and the design decisions.

## How it would scale to the whole world

Not built, because one small server already holds far more people than this demo will see. If it had to grow:

1. **Media already scales.** Most calls never touch a server. What costs money is the share that needs a relay, often put at 10-20% of calls. At 1 Mbit/s each way, 10,000 relayed calls is 20 Gbit/s in and the same out. That bill dwarfs the chat servers'.
2. **Relays near users.** Latency in a call is distance. Two people in Mumbai relayed through Virginia feel it, however fast the code is. Run relays in every region and have `/ice` return the nearest.
3. **Chat servers per region**, behind geo-DNS or anycast. Sessions hold no state worth keeping: if a server dies, its users reconnect elsewhere and search again.
4. **Match inside a region first.** Both people are then on the same server or a neighbour, and their video path is short. Only people nobody local suits go to a wider pool.
5. **Split the matchmaker** by region, mode and language when its lock becomes the bottleneck. Servers hand unmatched people to the shard that owns their pool and relay between servers over something like NATS. A shard is a queue in memory, so losing one costs a few seconds of searching.
6. **What the rules cost.** Waiting people are indexed by interest. Someone with no interests still scans the queue, about half a millisecond with 50,000 waiting. With much larger pools, index by language and region too.

At a cautious 100,000 users per server, with HTTPS handled in front of it, a million people online at once is about ten servers plus spares. Billions of *registered* users is a different number from people online at the same moment, and only the second one sizes this system. What code doesn't solve at that size is abuse, age verification and legal exposure, and those are the real reason to think twice.

## License

[MIT](LICENSE)
