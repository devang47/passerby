//! Who is connecting (per-IP cap) and how their video gets through (STUN/TURN).

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use axum::http::{HeaderMap, header};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};

use crate::session::Bucket;

/// The address to count connections against.
pub fn client_ip(peer: IpAddr, headers: &HeaderMap, trust_proxy: bool) -> IpAddr {
    let forwarded = trust_proxy
        .then(|| {
            headers
                .get_all("x-forwarded-for")
                .iter()
                .next_back()? // some proxies add a line instead of extending the client's
                .to_str()
                .ok()?
                .rsplit(',')
                .next()
        })
        .flatten()
        .and_then(|ip| ip.trim().parse().ok()); // last entry: the one our own proxy added
    match forwarded.unwrap_or(peer).to_canonical() {
        // One IPv6 customer owns a whole /64, so count that as a single address.
        IpAddr::V6(v6) => Ipv6Addr::from_bits(v6.to_bits() >> 64 << 64).into(),
        v4 => v4,
    }
}

/// Whether a handshake comes from our own page. Any website can make its visitors' browsers connect
/// here, but browsers always say which one it is. Other programs don't, and are let through: they
/// could claim anything.
pub fn same_origin(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let site = origin.to_str().ok().and_then(|o| o.split_once("://"));
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    matches!((site, host), (Some((_, site)), Some(host)) if site.eq_ignore_ascii_case(host))
}

/// The handshake answer that proves we speak WebSocket (RFC 6455, 1.3).
pub fn accept_key(key: &[u8]) -> String {
    let hash = Sha1::new()
        .chain_update(key)
        .chain_update("258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    BASE64_STANDARD.encode(hash.finalize())
}

/// Caps connections per IP: `max` at once, and `2 * max` new ones in a burst, then `max` a minute.
/// Without the second cap, reconnecting would get around every limit that belongs to a connection.
/// Dropping the returned slot frees it.
#[derive(Clone)]
pub struct IpSlots {
    ips: Arc<Mutex<HashMap<IpAddr, Visitor>>>,
    pub max: usize,
}

struct Visitor {
    open: usize,
    new: Bucket,
}

pub struct Slot(IpSlots, IpAddr);

impl IpSlots {
    pub fn new(max: usize) -> Self {
        IpSlots {
            ips: Arc::default(),
            max,
        }
    }

    pub fn take(&self, ip: IpAddr, now: Instant) -> Option<Slot> {
        let mut ips = self.ips.lock().unwrap();
        if ips.len() == ips.capacity() {
            // About to grow. Forget whoever left over two minutes ago first, and make enough room
            // that this doesn't run again soon.
            ips.retain(|_, v| v.open > 0 || !v.new.is_full(now));
            let len = ips.len();
            ips.reserve(len + 1);
        }
        let max = self.max as f64;
        let visitor = ips.entry(ip).or_insert_with(|| Visitor {
            open: 0,
            new: Bucket::new(2.0 * max, max / 60.0, now),
        });
        if visitor.open >= self.max || !visitor.new.take(1.0, now) {
            return None;
        }
        visitor.open += 1;
        Some(Slot(self.clone(), ip))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(visitor) = self.0.ips.lock().unwrap().get_mut(&self.1) {
            visitor.open -= 1; // the entry stays, or reconnecting would start with a fresh allowance
        }
    }
}

#[derive(Clone)]
pub struct Turn {
    pub urls: Vec<String>,
    pub secret: String,
}

const TURN_TTL_SECS: u64 = 6 * 60 * 60;

impl Turn {
    /// coturn's `use-auth-secret` scheme: the username is an expiry time, the password its HMAC.
    fn credential(&self, username: &str) -> String {
        let mut mac =
            Hmac::<Sha1>::new_from_slice(self.secret.as_bytes()).expect("any key length works");
        mac.update(username.as_bytes());
        BASE64_STANDARD.encode(mac.finalize().into_bytes())
    }
}

/// Body of `GET /ice`, passed straight to `RTCPeerConnection`.
pub fn ice_servers(turn: Option<&Turn>, visitor: IpAddr) -> Value {
    let mut servers = vec![json!({"urls": "stun:stun.l.google.com:19302"})];
    if let Some(turn) = turn {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        // coturn's quota counts what follows the colon, so asking for more logins doesn't get anyone
        // more relays. Hashed, to keep addresses out of its log.
        let who = turn.credential(&format!("visitor {visitor}"));
        let username = format!("{}:{who}", now + TURN_TTL_SECS);
        let credential = turn.credential(&username);
        servers.push(json!({"urls": turn.urls, "username": username, "credential": credential}));
    }
    json!({ "iceServers": servers })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn client_ip_rules() {
        let peer: IpAddr = "127.0.0.1".parse().unwrap();
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-for", "6.6.6.6, 203.0.113.9".parse().unwrap());
        assert_eq!(client_ip(peer, &h, false), peer); // spoofed header ignored without a proxy
        assert_eq!(client_ip(peer, &h, true).to_string(), "203.0.113.9");
        h.insert("x-forwarded-for", "2001:db8:1:2:3:4:5:6".parse().unwrap());
        assert_eq!(client_ip(peer, &h, true).to_string(), "2001:db8:1:2::");
        h.append("x-forwarded-for", "203.0.113.9".parse().unwrap());
        assert_eq!(client_ip(peer, &h, true).to_string(), "203.0.113.9");
        h.insert("x-forwarded-for", "junk".parse().unwrap());
        assert_eq!(client_ip(peer, &h, true), peer);
    }

    #[test]
    fn slots_cap_and_free() {
        let (slots, ip) = (IpSlots::new(2), "10.0.0.1".parse().unwrap());
        let now = Instant::now();
        let a = slots.take(ip, now).unwrap();
        let _b = slots.take(ip, now).unwrap();
        assert!(slots.take(ip, now).is_none());
        assert!(slots.take("10.0.0.2".parse().unwrap(), now).is_some());
        drop(a);
        assert!(slots.take(ip, now).is_some());
    }

    #[test]
    fn reconnecting_is_limited_and_forgotten() {
        let (slots, now) = (IpSlots::new(10), Instant::now());
        let ip = |n: u32| IpAddr::from(n.to_be_bytes());
        // Each slot is dropped right away, so only the rate can refuse.
        assert!((0..20).all(|_| slots.take(ip(1), now).is_some()));
        assert!(slots.take(ip(1), now).is_none());
        let later = now + Duration::from_secs(61);
        assert_eq!((0..99).filter_map(|_| slots.take(ip(1), later)).count(), 10);

        // Addresses that stopped coming don't pile up.
        for n in 0..100_000 {
            slots.take(ip(n), now + Duration::from_millis(n as u64 * 100));
        }
        assert!(slots.ips.lock().unwrap().len() < 5_000);
    }

    #[test]
    fn turn_quota_is_per_address() {
        let turn = Turn {
            urls: vec!["turn:x".into()],
            secret: "s3cret".into(),
        };
        let who = |ip: &str| {
            let ice = ice_servers(Some(&turn), ip.parse().unwrap());
            let name = ice["iceServers"][1]["username"].as_str().unwrap();
            let (expiry, who) = name.split_once(':').unwrap();
            assert!(expiry.parse::<u64>().unwrap() > TURN_TTL_SECS);
            who.to_owned()
        };
        assert_eq!(who("10.0.0.1"), who("10.0.0.1"));
        assert_ne!(who("10.0.0.1"), who("10.0.0.2"));
    }

    #[test]
    fn turn_credential_matches_openssl() {
        // printf '1700000000:1' | openssl dgst -sha1 -hmac s3cret -binary | base64
        let turn = Turn {
            urls: vec![],
            secret: "s3cret".into(),
        };
        assert_eq!(
            turn.credential("1700000000:1"),
            "Jl1l/IEndGfWSXgtaa/+Pznd3PI="
        );
    }
}
