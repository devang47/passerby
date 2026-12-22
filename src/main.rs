mod eventloop;
mod matchmaker;
mod net;
mod session;
mod ws;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{ConnectInfo, FromRequestParts, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use hyper::server::conn::http1;
use hyper::upgrade::OnUpgrade;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::time::sleep;
use tower_http::services::ServeDir;

use eventloop::Loops;

/// To send a request's headers, or to come back with another request on the same connection.
const HEADER_TIMEOUT: Duration = Duration::from_secs(30);
/// For everything on one plain HTTP connection. Browsers and proxies open a new one without notice.
const HTTP_TIMEOUT: Duration = Duration::from_secs(60);
/// For requests still in progress once a connection is told to end.
const HTTP_GRACE: Duration = Duration::from_secs(5);
/// Plain HTTP connections allowed per address, as a multiple of `MAX_PER_IP`.
const HTTP_PER_WS: usize = 10;
const PING_EVERY: Duration = Duration::from_secs(30);

#[derive(Clone)]
struct App {
    loops: Arc<Loops>,
    slots: net::IpSlots,
    turn: Option<net::Turn>,
    trust_proxy: bool,
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

impl App {
    fn from_env() -> std::io::Result<Self> {
        let max_per_ip =
            env("MAX_PER_IP").map_or(10, |v| v.parse().expect("MAX_PER_IP must be a number"));
        Ok(App {
            loops: Loops::spawn(std::thread::available_parallelism()?.get(), PING_EVERY)?,
            slots: net::IpSlots::new(max_per_ip),
            turn: env("TURN_SECRET").map(|secret| net::Turn {
                urls: env("TURN_URLS")
                    .expect("TURN_SECRET needs TURN_URLS")
                    .split(',')
                    .map(|u| u.trim().to_owned())
                    .collect(),
                secret,
            }),
            // Only behind a proxy that sets X-Forwarded-For, otherwise clients can fake their address.
            trust_proxy: env("TRUST_PROXY").is_some_and(|v| v == "1"),
        })
    }
}

fn router(app: App) -> Router {
    Router::new()
        .route("/ws", get(ws))
        .route("/ice", get(ice))
        .route("/online", get(online))
        .with_state(app)
        .fallback_service(ServeDir::new(
            env("WEB_DIR").unwrap_or_else(|| "web".into()),
        ))
        .layer(axum::middleware::map_response(security_headers))
}

/// Answers the WebSocket handshake, then takes the bare socket away from tokio and hands it to the
/// event loops, which carry it from there.
async fn ws(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    State(app): State<App>,
    req: Request,
) -> Response {
    let (mut parts, _) = req.into_parts();
    let upgrade = parts.extensions.get::<OnUpgrade>().cloned();
    // Only for its checks; its own way of continuing would keep the socket on tokio.
    if let Err(refused) = WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        return refused.into_response();
    }
    let (Some(upgrade), Some(key)) = (upgrade, parts.headers.get(header::SEC_WEBSOCKET_KEY)) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if !net::same_origin(&parts.headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let ip = net::client_ip(peer.ip(), &parts.headers, app.trust_proxy);
    let slot = app.slots.take(ip, Instant::now());
    tokio::spawn(async move {
        let Ok(upgraded) = upgrade.await else { return };
        let parts = upgraded
            .downcast::<TokioIo<TcpStream>>()
            .expect("serve() uses this type");
        let mut tcp = parts.io.into_inner();
        let Some(slot) = slot else {
            let _ = tcp.write_all(ws::TOO_MANY).await;
            return;
        };
        if let Ok(tcp) = tcp.into_std() {
            app.loops.add(tcp, parts.read_buf, slot);
        }
    });
    (
        StatusCode::SWITCHING_PROTOCOLS,
        [
            (header::CONNECTION, "upgrade".to_owned()),
            (header::UPGRADE, "websocket".to_owned()),
            (
                header::SEC_WEBSOCKET_ACCEPT,
                net::accept_key(key.as_bytes()),
            ),
        ],
    )
        .into_response()
}

async fn ice(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    State(app): State<App>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let ip = net::client_ip(peer.ip(), &headers, app.trust_proxy);
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(net::ice_servers(app.turn.as_ref(), ip)),
    )
}

async fn online(State(app): State<App>) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "n": app.loops.online() }))
}

async fn security_headers(mut res: Response) -> Response {
    // Ask every time whether a file changed, or people keep running an old app.js after a deploy.
    res.headers_mut()
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-cache"));
    for (name, value) in [
        (
            "content-security-policy",
            "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
             img-src 'self' data:; media-src 'self' blob:; base-uri 'none'; form-action 'none'; \
             frame-ancestors 'none'",
        ),
        ("permissions-policy", "camera=(self), microphone=(self)"),
        ("referrer-policy", "no-referrer"),
        ("x-content-type-options", "nosniff"),
    ] {
        res.headers_mut().insert(
            HeaderName::from_static(name),
            HeaderValue::from_static(value),
        );
    }
    res
}

/// Accepts connections until `stop`, then lets requests in progress finish.
/// `axum::serve` would do, but it lets a client take forever to send its headers or read its reply.
async fn serve(listener: TcpListener, app: App, stop: impl Future<Output = ()>) {
    let mut http = http1::Builder::new();
    http.timer(TokioTimer::new())
        .header_read_timeout(HEADER_TIMEOUT);
    // Behind a proxy every connection comes from the proxy, which does its own limiting.
    let slots = (!app.trust_proxy).then(|| net::IpSlots::new(app.slots.max * HTTP_PER_WS));
    let service = TowerToHyperService::new(router(app));
    let (stop_all, stopping) = watch::channel(());
    let mut stop = std::pin::pin!(stop);
    loop {
        let (tcp, peer) = tokio::select! {
            _ = &mut stop => break,
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(_) => { // out of file descriptors, most likely; or the client is gone already
                    sleep(Duration::from_millis(10)).await;
                    continue;
                }
            },
        };
        let slot = match &slots {
            Some(slots) => {
                let ip = net::client_ip(peer.ip(), &HeaderMap::new(), false);
                match slots.take(ip, Instant::now()) {
                    None => continue, // hangs up
                    slot => slot,
                }
            }
            None => None,
        };
        // Without this, two small frames in a row (`online`, `matched`) stall 40 ms on a delayed ACK.
        let _ = tcp.set_nodelay(true);
        let service = service.clone();
        let service = hyper::service::service_fn(move |mut req: hyper::Request<_>| {
            req.extensions_mut().insert(ConnectInfo(peer));
            hyper::service::Service::call(&service, req)
        });
        let conn = http
            .serve_connection(TokioIo::new(tcp), service)
            .with_upgrades();
        let mut stopping = stopping.clone();
        tokio::spawn(async move {
            let _slot = slot;
            let mut conn = std::pin::pin!(conn);
            tokio::select! {
                _ = conn.as_mut() => return, // over, or upgraded to a WebSocket
                _ = stopping.changed() => {}
                _ = sleep(HTTP_TIMEOUT) => {}
            }
            conn.as_mut().graceful_shutdown();
            let _ = tokio::time::timeout(HTTP_GRACE, conn).await;
        });
    }
    drop((listener, stopping));
    let _ = stop_all.send(());
    let _ = tokio::time::timeout(HTTP_GRACE, stop_all.closed()).await;
}

async fn shutdown_signal(loops: Arc<Loops>) {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).expect("can listen for SIGTERM");
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    println!("shutting down");
    loops.shutdown();
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let addr = env("ADDR").unwrap_or_else(|| "127.0.0.1:3000".into());
    let addr: SocketAddr = addr.parse().expect("ADDR must be ip:port");
    let socket = if addr.is_ipv4() {
        tokio::net::TcpSocket::new_v4()?
    } else {
        tokio::net::TcpSocket::new_v6()?
    };
    socket.set_reuseaddr(true)?;
    socket.bind(addr)?;
    // A long accept queue (the OS caps it at somaxconn): after a restart everyone reconnects at once.
    let listener = socket.listen(65535)?;
    println!("listening on http://{}", listener.local_addr()?);
    let app = App::from_env()?;
    let stop = shutdown_signal(app.loops.clone());
    serve(listener, app, stop).await;
    sleep(Duration::from_millis(500)).await; // give the close frames a moment to go out
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    use futures_util::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use tokio::io::AsyncReadExt;
    use tokio_tungstenite::tungstenite::Message;

    type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

    /// Starts a server with three loops, so partners end up both on the same one and on different ones.
    async fn start(max_per_ip: usize, ping_every: Duration) -> (String, Arc<Loops>) {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_send_buffer_size(16 * 1024).unwrap(); // so that slow clients show soon
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(1024).unwrap();
        let url = format!("ws://{}/ws", listener.local_addr().unwrap());
        let loops = Loops::spawn(3, ping_every).unwrap();
        let app = App {
            loops: loops.clone(),
            slots: net::IpSlots::new(max_per_ip),
            turn: None,
            trust_proxy: false,
        };
        tokio::spawn(serve(listener, app, std::future::pending()));
        (url, loops)
    }

    async fn connect(url: &str) -> Ws {
        tokio_tungstenite::connect_async(url).await.unwrap().0
    }

    /// Reads until the server ends the connection.
    async fn closed(ws: &mut Ws) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(Ok(_)) = ws.next().await {}
        })
        .await
        .expect("server should have closed the socket");
    }

    async fn close_code(ws: &mut Ws) -> u16 {
        loop {
            if let Message::Close(Some(frame)) = ws.next().await.unwrap().unwrap() {
                return frame.code.into();
            }
        }
    }

    async fn send(ws: &mut Ws, v: Value) {
        ws.send(Message::Text(v.to_string().into())).await.unwrap();
    }

    /// Next frame whose `t` is `kind`, skipping others.
    async fn next(ws: &mut Ws, kind: &str) -> Value {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Message::Text(raw) = ws.next().await.unwrap().unwrap() {
                    let v: Value = serde_json::from_str(raw.as_str()).unwrap();
                    if v["t"] == kind {
                        return v;
                    }
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no {kind} frame"))
    }

    #[tokio::test]
    async fn two_clients_pair_chat_and_leave() {
        let (url, _loops) = start(10, Duration::from_secs(30)).await;
        let (mut a, mut b) = (connect(&url).await, connect(&url).await);
        let find =
            json!({"t": "find", "mode": "text", "interests": ["rust"], "lang": "en", "region": ""});
        send(&mut a, find.clone()).await;
        send(&mut b, find).await;

        let (ma, mb) = (next(&mut a, "matched").await, next(&mut b, "matched").await);
        assert_ne!(ma["initiator"], mb["initiator"]);
        assert_eq!(ma["common"], json!(["rust"]));

        send(&mut a, json!({"t": "msg", "text": "hello"})).await;
        assert_eq!(next(&mut b, "msg").await["text"], "hello");

        send(
            &mut b,
            json!({"t": "signal", "data": {"sdp": {"type": "offer", "sdp": "v=0"}}}),
        )
        .await;
        assert_eq!(next(&mut a, "signal").await["data"]["sdp"]["type"], "offer");

        drop(b); // closing the tab
        next(&mut a, "left").await;
    }
    #[tokio::test]
    async fn abuse_is_cut_off_without_reaching_others() {
        let (url, _loops) = start(3, Duration::from_secs(30)).await;
        let (mut a, mut b) = (connect(&url).await, connect(&url).await);
        let find = json!({"t": "find", "mode": "text"});
        send(&mut a, find.clone()).await;
        send(&mut b, find).await;
        next(&mut a, "matched").await;
        next(&mut b, "matched").await;

        // Garbage, then an over-limit flood, then an oversized frame.
        let mut c = connect(&url).await;
        assert_eq!(close_code(&mut connect(&url).await).await, 4029); // 4th from this IP
        for _ in 0..50 {
            let _ = c.send(Message::Text("{]".into())).await;
        }
        closed(&mut c).await;

        tokio::time::sleep(Duration::from_millis(100)).await; // c's slot is free again
        let mut d = connect(&url).await;
        let _ = d.send(Message::Text("x".repeat(70_000).into())).await;
        closed(&mut d).await;

        // The pair never saw any of it: the next frame b gets is a's message.
        send(&mut a, json!({"t": "msg", "text": "still here"})).await;
        let Message::Text(raw) = b.next().await.unwrap().unwrap() else {
            panic!()
        };
        assert!(raw.contains("still here"));
    }

    #[tokio::test]
    async fn sending_too_fast_is_explained() {
        let (url, _loops) = start(10, Duration::from_secs(30)).await;
        let mut ws = connect(&url).await;
        for _ in 0..21 {
            send(&mut ws, json!({"t": "typing"})).await;
        }
        assert_eq!(close_code(&mut ws).await, 4008);
    }

    /// Closing a socket that is still being sent to resets it, which can lose the explanation.
    #[tokio::test]
    async fn a_flood_in_progress_does_not_lose_the_explanation() {
        let (url, _loops) = start(10, Duration::from_secs(30)).await;
        let pings = b"\x89\x80\0\0\0\0".repeat(30);
        let mut tcp = raw(&url, &[HANDSHAKE.as_bytes(), &pings].concat()).await;
        for _ in 0..10 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            tcp.write_all(&pings).await.unwrap();
        }
        let mut got = Vec::new();
        tcp.read_to_end(&mut got).await.unwrap();
        assert!(got.ends_with(ws::TOO_FAST));
    }

    #[tokio::test]
    async fn silent_clients_are_dropped_and_live_ones_kept() {
        let (url, _loops) = start(10, Duration::from_millis(200)).await;
        let (mut live, mut dead) = (connect(&url).await, connect(&url).await);
        let find = json!({"t": "find", "mode": "text"});
        send(&mut live, find.clone()).await;
        send(&mut dead, find).await;
        // `dead` is never read again, so it never answers pings. `live` is, and outlasts it.
        next(&mut live, "left").await;
        drop(dead);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), closed(&mut live))
                .await
                .is_err(),
            "live client was dropped"
        );
    }

    #[tokio::test]
    async fn shutdown_closes_sockets() {
        let (url, loops) = start(10, Duration::from_secs(30)).await;
        let mut a = connect(&url).await;
        next(&mut a, "online").await;
        loops.shutdown();
        closed(&mut a).await;
    }

    /// People skip as fast as they can on several loops. Within one chat, everything a client hears
    /// must come from one person in one chat of theirs, and their first message must arrive.
    #[tokio::test(flavor = "multi_thread")]
    async fn frames_never_cross_into_another_chat() {
        let (url, _loops) = start(1000, Duration::from_secs(30)).await;
        let (mut tasks, heard) = (tokio::task::JoinSet::new(), Arc::new(AtomicUsize::new(0)));
        for me in 0..60 {
            let (url, heard) = (url.clone(), heard.clone());
            tasks.spawn(async move {
                let mut ws = connect(&url).await;
                for round in 0..6 {
                    send(&mut ws, json!({"t": "find", "mode": "text"})).await;
                    let matched = async { next(&mut ws, "matched").await };
                    if tokio::time::timeout(Duration::from_secs(2), matched)
                        .await
                        .is_err()
                    {
                        return; // everyone else is done
                    }
                    let tag = format!("{me}:{round}");
                    send(&mut ws, json!({"t": "msg", "text": tag})).await;
                    let mut from = None;
                    // Half of them skip after one message, the rest answer and stay for another.
                    while let Some(Ok(Message::Text(raw))) = ws.next().await {
                        let v: Value = serde_json::from_str(&raw).unwrap();
                        match v["t"].as_str().unwrap() {
                            "msg" => {
                                let text = v["text"].as_str().unwrap().to_owned();
                                assert!(!text.starts_with(&format!("{me}:")), "echo");
                                heard.fetch_add(1, Relaxed);
                                let second = from.is_some();
                                assert_eq!(*from.get_or_insert(text.clone()), text);
                                if second || (me + round) % 2 == 0 {
                                    break;
                                }
                                send(&mut ws, json!({"t": "msg", "text": tag})).await;
                            }
                            "left" => {
                                assert!(from.is_some(), "first message lost");
                                break;
                            }
                            other => panic!("{other} during a chat"),
                        }
                    }
                }
            });
        }
        while let Some(done) = tasks.join_next().await {
            done.unwrap();
        }
        assert!(heard.load(Relaxed) > 200, "{heard:?}");
    }

    #[tokio::test]
    async fn a_client_that_stops_reading_is_cut_off() {
        let (url, _loops) = start(10, Duration::from_secs(30)).await;
        let addr: SocketAddr = url[5..url.len() - 3].parse().unwrap();
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(4096).unwrap();
        let tcp = socket.connect(addr).await.unwrap();
        let (mut slow, _) = tokio_tungstenite::client_async(&url, tcp).await.unwrap();
        let find = json!({"t": "find", "mode": "text"});
        // No single partner may send enough to get it cut off, so it takes several.
        for _ in 0..12 {
            let mut fast = connect(&url).await;
            slow.send(Message::Text(find.to_string().into()))
                .await
                .unwrap();
            send(&mut fast, find.clone()).await;
            next(&mut fast, "matched").await;
            for _ in 0..3 {
                send(&mut fast, big_signal()).await;
            }
            let left = async { next(&mut fast, "left").await };
            if tokio::time::timeout(Duration::from_millis(300), left)
                .await
                .is_ok()
            {
                return;
            }
        }
        panic!("still connected");
    }

    fn big_signal() -> Value {
        json!({"t": "signal", "data": {"x": "x".repeat(60_000)}})
    }

    #[tokio::test]
    async fn a_flood_costs_the_sender_not_the_partner() {
        let (url, _loops) = start(10, Duration::from_secs(30)).await;
        let (mut a, mut b) = (connect(&url).await, connect(&url).await);
        let find = json!({"t": "find", "mode": "text"});
        send(&mut a, find.clone()).await;
        send(&mut b, find).await;
        next(&mut a, "matched").await;
        next(&mut b, "matched").await;
        for _ in 0..20 {
            let frame = Message::Text(big_signal().to_string().into());
            let _ = a.send(frame).await; // fails once the server has hung up
        }
        closed(&mut a).await;
        next(&mut b, "left").await; // b, which read nothing until now, is still connected
    }

    #[tokio::test]
    async fn a_flood_without_a_partner_is_cut_off_too() {
        let (url, _loops) = start(10, Duration::from_secs(30)).await;
        let mut ws = connect(&url).await;
        for _ in 0..4 {
            send(&mut ws, big_signal()).await;
        }
        assert_eq!(close_code(&mut ws).await, 4008);
    }

    async fn raw(url: &str, request: &[u8]) -> TcpStream {
        let mut tcp = TcpStream::connect(&url[5..url.len() - 3]).await.unwrap();
        tcp.write_all(request).await.unwrap();
        tcp
    }

    const HANDSHAKE: &str = "GET /ws HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
        Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";

    #[tokio::test]
    async fn handshake_ping_close_byte_for_byte() {
        let (url, _loops) = start(10, Duration::from_secs(30)).await;
        // Frames sent right behind the handshake, without waiting for the answer, aren't lost.
        let frames = b"\x89\x82\0\0\0\0hi\x88\x82\0\0\0\0\x03\xe8";
        let mut tcp = raw(&url, &[HANDSHAKE.as_bytes(), frames].concat()).await;
        let mut got = Vec::new();
        tcp.read_to_end(&mut got).await.unwrap(); // the server hangs up after its close frame
        let split = got.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let (head, body) = got.split_at(split);
        let head = std::str::from_utf8(head).unwrap().to_lowercase();
        assert!(head.starts_with("http/1.1 101 "), "{head}");
        assert!(
            head.contains("sec-websocket-accept: s3pplmbitxaq9kygzzhzrbk+xoo="),
            "{head}"
        ); // RFC 6455, 1.3
        assert_eq!(
            body,
            b"\x81\x14{\"t\":\"online\",\"n\":1}\x8a\x02hi\x88\x02\x03\xe8"
        );
    }

    #[tokio::test]
    async fn plain_http_still_works_and_bad_handshakes_do_not() {
        let (url, _loops) = start(10, Duration::from_secs(30)).await;
        // Same connection for all three: a proxy reuses them, also for the handshake.
        let mut tcp = raw(&url, b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").await;
        let mut got = String::new();
        let mut read_until = async |tcp: &mut TcpStream, end: &str| {
            let mut buf = [0; 4096];
            while !got.ends_with(end) {
                let n = tcp.read(&mut buf).await.unwrap();
                assert!(n > 0, "{got}");
                got += &String::from_utf8_lossy(&buf[..n]);
            }
            std::mem::take(&mut got).to_lowercase()
        };
        let page = read_until(&mut tcp, "</html>\n").await;
        assert!(page.starts_with("http/1.1 200 ") && page.contains("content-security-policy: "));
        assert!(page.contains("cache-control: no-cache"));
        tcp.write_all(b"GET /ice HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        assert!(
            read_until(&mut tcp, "}]}")
                .await
                .contains("cache-control: no-store")
        );
        tcp.write_all(HANDSHAKE.as_bytes()).await.unwrap();
        read_until(&mut tcp, r#"{"t":"online","n":1}"#).await;
        let mut other = raw(&url, b"GET /online HTTP/1.1\r\nHost: x\r\n\r\n").await;
        read_until(&mut other, r#"{"n":1}"#).await;

        for (change, status) in [
            (("Version: 13", "Version: 8"), "400"),
            (("GET", "POST"), "405"),
            (
                ("Host: x", "Host: x\r\nOrigin: https://evil.example"),
                "403",
            ),
            (("Host: x", "Host: x\r\nOrigin: https://x"), "101"),
        ] {
            let mut tcp = raw(&url, HANDSHAKE.replace(change.0, change.1).as_bytes()).await;
            let mut buf = [0; 12];
            tcp.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf[9..], status.as_bytes());
        }
    }

    #[tokio::test]
    async fn http_connections_per_address_are_capped() {
        let (url, _loops) = start(1, Duration::from_secs(30)).await;
        let mut open = Vec::new();
        for _ in 0..HTTP_PER_WS {
            open.push(raw(&url, b"").await);
        }
        let refused = async |url: &str| {
            let mut tcp = raw(url, b"").await;
            let _ = tcp.write_all(b"GET /ice HTTP/1.1\r\nHost: x\r\n\r\n").await;
            !matches!(tcp.read(&mut [0; 64]).await, Ok(n) if n > 0)
        };
        assert!(refused(&url).await);
        open.clear();
        sleep(Duration::from_millis(100)).await;
        assert!(!refused(&url).await);
    }

    #[tokio::test(start_paused = true)] // skips the wait
    async fn http_clients_that_never_read_are_cut_off() {
        let (url, _loops) = start(10, Duration::from_secs(30)).await;
        let mut tcp = raw(&url, b"").await;
        // Asks for far more than the socket buffers hold, and doesn't read any of it.
        let asks = b"GET /ice HTTP/1.1\r\nHost: x\r\n\r\n".repeat(1000);
        while tcp.write_all(&asks).await.is_ok() {}
    }

    #[tokio::test(start_paused = true)] // skips the wait
    async fn slow_and_oversized_handshakes_are_cut_off() {
        let (url, _loops) = start(10, Duration::from_secs(30)).await;
        let mut slow = raw(&url, b"GET /ws HTTP/1.1\r\nHost:").await;
        let _ = slow.read_to_end(&mut Vec::new()).await;

        let mut huge = TcpStream::connect(&url[5..url.len() - 3]).await.unwrap();
        let _ = huge.write_all(b"GET /ws HTTP/1.1\r\nX: ").await;
        while huge.write_all(&[b'x'; 65536]).await.is_ok() {}
    }
}
