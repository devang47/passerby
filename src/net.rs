//! Who is connecting (per-IP cap) and how their video gets through (STUN/TURN).

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::HeaderMap;
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};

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

/// The handshake answer that proves we speak WebSocket (RFC 6455, 1.3).
pub fn accept_key(key: &[u8]) -> String {
    let hash = Sha1::new()
        .chain_update(key)
        .chain_update("258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    BASE64_STANDARD.encode(hash.finalize())
}

/// Caps simultaneous connections per IP. Dropping the returned slot frees it.
#[derive(Clone)]
pub struct IpSlots {
    counts: Arc<Mutex<HashMap<IpAddr, usize>>>,
    pub max: usize,
}

pub struct Slot(IpSlots, IpAddr);

impl IpSlots {
    pub fn new(max: usize) -> Self {
        IpSlots {
            counts: Arc::default(),
            max,
        }
    }

    pub fn take(&self, ip: IpAddr) -> Option<Slot> {
        let mut counts = self.counts.lock().unwrap();
        let n = counts.entry(ip).or_default();
        if *n >= self.max {
            return None;
        }
        *n += 1;
        Some(Slot(self.clone(), ip))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut counts = self.0.counts.lock().unwrap();
        if let Some(n) = counts.get_mut(&self.1) {
            *n -= 1;
            if *n == 0 {
                counts.remove(&self.1);
            }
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
        let a = slots.take(ip).unwrap();
        let _b = slots.take(ip).unwrap();
        assert!(slots.take(ip).is_none());
        assert!(slots.take("10.0.0.2".parse().unwrap()).is_some());
        drop(a);
        assert!(slots.take(ip).is_some());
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
