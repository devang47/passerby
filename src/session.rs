//! What a client may send: input checks and rate limits.

use std::time::Instant;

use crate::matchmaker::ClientMsg;

const MAX_SMALL_FRAME: usize = 8 * 1024; // everything that isn't `signal`; that gets ws::MAX_FRAME
/// Less than a connection's outbox holds, or one client could get another cut off for being slow.
/// Room for a dozen video handshakes at about 12 KB.
const RELAY_BURST: f64 = 192.0 * 1024.0;
const MAX_TEXT: usize = 2000;
const MAX_TAGS: usize = 8;
const MAX_TAG_LEN: usize = 24;
const MAX_REGION: usize = 64;

/// Token bucket: `burst` at once, refilled at `per_sec`.
pub struct Bucket {
    tokens: f64,
    burst: f64,
    per_sec: f64,
    last: Instant,
}

impl Bucket {
    pub fn new(burst: f64, per_sec: f64, now: Instant) -> Self {
        Bucket {
            tokens: burst,
            burst,
            per_sec,
            last: now,
        }
    }

    fn level(&self, now: Instant) -> f64 {
        let refill = now.saturating_duration_since(self.last).as_secs_f64() * self.per_sec;
        (self.tokens + refill).min(self.burst)
    }

    /// As good as a new one, so nothing is lost by forgetting it.
    pub fn is_full(&self, now: Instant) -> bool {
        self.level(now) >= self.burst
    }

    pub fn take(&mut self, n: f64, now: Instant) -> bool {
        self.tokens = self.level(now);
        self.last = now;
        let ok = self.tokens >= n;
        if ok {
            self.tokens -= n;
        }
        ok
    }
}

pub struct Limits {
    frames: Bucket,
    finds: Bucket,
    signals: Bucket, // separate: a video handshake sends up to dozens, and people skip quickly
    relayed: Bucket, // bytes to the partner
}

impl Limits {
    pub fn new(now: Instant) -> Self {
        Limits {
            frames: Bucket::new(20.0, 4.0, now),
            finds: Bucket::new(15.0, 0.5, now),
            signals: Bucket::new(300.0, 60.0, now),
            relayed: Bucket::new(RELAY_BURST, 32.0 * 1024.0, now),
        }
    }

    /// For a frame of `bytes` on its way to the partner.
    pub fn allow_relay(&mut self, bytes: usize, now: Instant) -> bool {
        self.relayed.take(bytes as f64, now)
    }

    /// `None` is a frame that didn't parse; it still costs a token.
    pub fn allow(&mut self, msg: Option<&ClientMsg>, now: Instant) -> bool {
        match msg {
            Some(ClientMsg::Signal { .. }) => self.signals.take(1.0, now),
            Some(ClientMsg::Find { .. }) => self.finds.take(1.0, now) && self.frames.take(1.0, now),
            _ => self.frames.take(1.0, now),
        }
    }
}

/// Untrusted input. Anything malformed, oversized or out of range is dropped.
pub fn parse(raw: &str) -> Option<ClientMsg> {
    let msg: ClientMsg = serde_json::from_str(raw).ok()?;
    if raw.len() > MAX_SMALL_FRAME && !matches!(msg, ClientMsg::Signal { .. }) {
        return None;
    }
    Some(match msg {
        ClientMsg::Find {
            mode,
            interests,
            lang,
            region,
        } => ClientMsg::Find {
            mode,
            interests: clean_tags(interests),
            lang: if lang.len() == 2 && lang.bytes().all(|b| b.is_ascii_alphabetic()) {
                lang.to_ascii_lowercase()
            } else {
                String::new()
            },
            region: if region.len() <= MAX_REGION {
                region
            } else {
                String::new()
            },
        },
        ClientMsg::Msg { text } => {
            let text = text.trim();
            if text.is_empty() || text.chars().count() > MAX_TEXT {
                return None;
            }
            ClientMsg::Msg {
                text: text.to_owned(),
            }
        }
        ClientMsg::Signal { data } if !data.is_object() => return None,
        other => other,
    })
}

/// Lowercased, whitespace collapsed, at most 8 unique tags of 24 chars.
fn clean_tags(raw: Vec<String>) -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    for tag in raw {
        let tag = tag
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        let tag = tag
            .chars()
            .take(MAX_TAG_LEN)
            .collect::<String>()
            .trim_end()
            .to_owned();
        if !tag.is_empty() && !tags.contains(&tag) {
            tags.push(tag);
        }
        if tags.len() == MAX_TAGS {
            break;
        }
    }
    tags
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn rate_limits() {
        let now = Instant::now();
        let find = parse(r#"{"t":"find","mode":"text"}"#);
        let signal = parse(r#"{"t":"signal","data":{}}"#);

        let mut l = Limits::new(now);
        assert!((0..20).all(|_| l.allow(None, now)));
        assert!(!l.allow(None, now));
        assert!(l.allow(signal.as_ref(), now)); // handshake has its own budget
        let later = now + Duration::from_secs(1);
        assert!((0..4).all(|_| l.allow(None, later)));
        assert!(!l.allow(None, later));

        let mut l = Limits::new(now);
        assert!((0..15).all(|_| l.allow(find.as_ref(), now)));
        assert!(!l.allow(find.as_ref(), now));
    }

    #[test]
    fn rejects_bad_frames() {
        for raw in [
            "not json",
            r#"{"t":"nope"}"#,
            r#"{"t":"find","mode":"audio"}"#,
            r#"{"t":"msg","text":"   "}"#,
            r#"{"t":"signal","data":"str"}"#,
        ] {
            assert!(parse(raw).is_none(), "{raw}");
        }
        let long = format!(r#"{{"t":"msg","text":"{}"}}"#, "a".repeat(MAX_TEXT + 1));
        assert!(parse(&long).is_none());
        let fits = format!(r#"{{"t":"msg","text":"{}"}}"#, "é".repeat(MAX_TEXT));
        assert!(parse(&fits).is_some());
    }

    #[test]
    fn cleans_find() {
        let raw = r#"{"t":"find","mode":"video","interests":["  Rock  Music ","rock music","",
            "a","b","c","d","e","f","g","h"],"lang":"EN","region":"Europe/Paris"}"#;
        let Some(ClientMsg::Find {
            interests,
            lang,
            region,
            ..
        }) = parse(raw)
        else {
            panic!()
        };
        assert_eq!(interests, ["rock music", "a", "b", "c", "d", "e", "f", "g"]);
        assert_eq!(lang, "en");
        assert_eq!(region, "Europe/Paris");

        let Some(ClientMsg::Find { lang, .. }) =
            parse(r#"{"t":"find","mode":"text","lang":"eng"}"#)
        else {
            panic!()
        };
        assert_eq!(lang, "");
    }
}
