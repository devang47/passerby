//! Fake text-chat users. Each connects, finds a partner, trades a message every 5 s, moves on after
//! 20-40 s, and repeats. See README.md, "Load test", for how the published numbers were made.
//!
//!   cargo run --release --example loadtest -- 127.0.0.1:3000 1000 60 [prefs]
//!                                             server         users seconds
//!
//! `prefs` gives users two interests each (of 20,000, some far more popular than others), a language
//! and a region, so waits include the deliberate 3-6 s holdout. RATE is new connections per second,
//! 5000 unless set; RATE=100000 is everyone coming back at once after a restart.
//! The server needs MAX_PER_IP raised, since every user comes from this machine.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpSocket;
use tokio::time::{interval, sleep, sleep_until};
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};

const USERS_PER_SOURCE_IP: usize = 5_000; // of ~28k ports; fuller, and finding a free one eats the CPU

struct Stats {
    start: Instant,
    online: AtomicUsize,
    failed: AtomicUsize,
    dropped: AtomicUsize,
    matches: Histogram,
    relays: Histogram,
    waiting: AtomicUsize,
}

/// Counts per 100 µs up to 10 s; anything longer lands in the last bucket.
struct Histogram(Vec<AtomicU64>);

impl Histogram {
    fn new() -> Self {
        Histogram((0..100_000).map(|_| AtomicU64::new(0)).collect())
    }
    fn add(&self, d: Duration) {
        let i = (d.as_micros() / 100) as usize;
        self.0[i.min(self.0.len() - 1)].fetch_add(1, Relaxed);
    }
    fn reset(&self) {
        self.0.iter().for_each(|b| b.store(0, Relaxed));
    }
    fn report(&self, name: &str) {
        let counts: Vec<u64> = self.0.iter().map(|b| b.load(Relaxed)).collect();
        let total: u64 = counts.iter().sum();
        let at = |q: f64| {
            let mut left = (total as f64 * q).ceil() as u64;
            for (i, n) in counts.iter().enumerate() {
                left = left.saturating_sub(*n);
                if left == 0 {
                    return (i + 1) as f64 / 10.0;
                }
            }
            0.0
        };
        println!(
            "{name:<8} n={total:<9} p50={:.1}ms p99={:.1}ms p99.9={:.1}ms max={:.1}ms",
            at(0.5),
            at(0.99),
            at(0.999),
            at(1.0)
        );
    }
}

/// CPU seconds this process has used, to spot when the tester is the bottleneck. Linux only.
fn cpu_seconds() -> f64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let ticks = stat
        .split(' ')
        .skip(13)
        .take(2)
        .filter_map(|t| t.parse::<f64>().ok());
    ticks.sum::<f64>() / 100.0
}

/// Cheap per-user randomness; quality doesn't matter here.
fn rand(seed: &mut u64, below: u64) -> u64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed % below
}

async fn user(i: usize, server: SocketAddr, prefs: bool, stats: Arc<Stats>) {
    let mut seed = (i as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let connect = async {
        let socket = TcpSocket::new_v4().ok()?;
        if server.ip().is_loopback() && cfg!(target_os = "linux") {
            // Linux answers on all of 127/8, which gets around the per-address port limit.
            let ip = [127, 0, 1, 1 + (i / USERS_PER_SOURCE_IP) as u8];
            socket.bind(SocketAddr::from((ip, 0))).ok()?;
        }
        let tcp = socket.connect(server).await.ok()?;
        tcp.set_nodelay(true).ok()?;
        let config = WebSocketConfig::default().read_buffer_size(2048);
        let url = format!("ws://{server}/ws");
        tokio_tungstenite::client_async_with_config(url, tcp, Some(config))
            .await
            .ok()
    };
    let Some((mut ws, _)) = connect.await else {
        stats.failed.fetch_add(1, Relaxed);
        return;
    };
    stats.online.fetch_add(1, Relaxed);

    let find = if prefs {
        let tag =
            |seed: &mut _| 20_000f64.powf(rand(seed, 1 << 30) as f64 / (1u64 << 30) as f64) as u64;
        let tags = [tag(&mut seed), tag(&mut seed)].map(|t| format!("tag{t}"));
        let lang = ["en", "en", "en", "es", "es", "hi", "pt", "fr", "de", "ru"]
            [rand(&mut seed, 10) as usize];
        let region = ["Europe/Paris", "America/Lima", "Asia/Kolkata"][rand(&mut seed, 3) as usize];
        json!({"t": "find", "mode": "text", "interests": tags, "lang": lang, "region": region})
    } else {
        json!({"t": "find", "mode": "text"})
    }
    .to_string();

    'chat: loop {
        let asked = Instant::now();
        if ws.send(Message::Text(find.clone().into())).await.is_err() {
            break;
        }
        stats.waiting.fetch_add(1, Relaxed);
        let mut until = None;
        let mut talk = interval(Duration::from_secs(5));
        loop {
            tokio::select! {
                frame = ws.next() => match frame {
                    Some(Ok(Message::Text(raw))) => {
                        let v: Value = serde_json::from_str(&raw).expect("server sends JSON");
                        match v["t"].as_str() {
                            Some("matched") => {
                                stats.matches.add(asked.elapsed());
                                stats.waiting.fetch_sub(1, Relaxed);
                                // Only one side ends the chat; the other gets `left`.
                                let secs = if v["initiator"] == true { 20 + rand(&mut seed, 20) } else { 3600 };
                                until = Some(tokio::time::Instant::now() + Duration::from_secs(secs));
                                talk.reset_after(Duration::from_millis(rand(&mut seed, 5000)));
                            }
                            Some("msg") => {
                                let sent: u64 = v["text"].as_str().unwrap().parse().unwrap();
                                let now = stats.start.elapsed().as_nanos() as u64;
                                stats.relays.add(Duration::from_nanos(now - sent));
                            }
                            Some("left") => break,
                            _ => {}
                        }
                    }
                    Some(Ok(_)) => {}
                    _ => break 'chat,
                },
                _ = talk.tick(), if until.is_some() => {
                    let text = stats.start.elapsed().as_nanos().to_string();
                    if ws.send(Message::Text(json!({"t": "msg", "text": text}).to_string().into())).await.is_err() {
                        break 'chat;
                    }
                }
                _ = sleep_until(until.unwrap_or_else(tokio::time::Instant::now)), if until.is_some() => {
                    if ws.send(Message::Text(r#"{"t":"leave"}"#.into())).await.is_err() {
                        break 'chat;
                    }
                    break;
                }
            }
        }
    }
    stats.online.fetch_sub(1, Relaxed);
    stats.dropped.fetch_add(1, Relaxed);
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [server, users, secs, rest @ ..] = &args[..] else {
        eprintln!("usage: loadtest <ip:port> <users> <seconds> [prefs]");
        std::process::exit(2);
    };
    let server: SocketAddr = server.parse().expect("server must be ip:port");
    let (users, secs): (usize, u64) = (users.parse().unwrap(), secs.parse().unwrap());
    let prefs = rest.iter().any(|a| a == "prefs");
    let stats = Arc::new(Stats {
        start: Instant::now(),
        online: AtomicUsize::new(0),
        failed: AtomicUsize::new(0),
        dropped: AtomicUsize::new(0),
        matches: Histogram::new(),
        relays: Histogram::new(),
        waiting: AtomicUsize::new(0),
    });

    let rate: usize = std::env::var("RATE").map_or(5000, |r| r.parse().unwrap());
    let mut ramp = interval(Duration::from_millis(10));
    for i in 0..users {
        if i % (rate / 100).max(1) == 0 {
            ramp.tick().await;
        }
        tokio::spawn(user(i, server, prefs, stats.clone()));
    }
    // Measure steady state only: everyone connected, and the ramp's own matches forgotten.
    while stats.online.load(Relaxed) + stats.failed.load(Relaxed) + stats.dropped.load(Relaxed)
        < users
    {
        sleep(Duration::from_millis(50)).await;
    }
    sleep(Duration::from_secs(3)).await;
    // What the reset would otherwise hide.
    stats.matches.report("arriving");
    stats.matches.reset();
    stats.relays.reset();
    println!("steady at {:.1}s", stats.start.elapsed().as_secs_f64());
    let cpu = cpu_seconds();
    sleep(Duration::from_secs(secs)).await;
    let cpu = (cpu_seconds() - cpu) / secs as f64;
    println!(
        "users={} failed={} dropped={} still_waiting={} seconds={secs} prefs={prefs} tester_cpu={cpu:.1}cores",
        stats.online.load(Relaxed),
        stats.failed.load(Relaxed),
        stats.dropped.load(Relaxed),
        stats.waiting.load(Relaxed),
    );
    stats.matches.report("match");
    stats.relays.report("message");
}
