//! Wire types and the matchmaker: plain data in, notes to clients out. It does no I/O; the event
//! loops share it behind a mutex and deliver the notes.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

pub type Id = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Video,
    Text,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
pub enum ClientMsg {
    Find {
        mode: Mode,
        #[serde(default)]
        interests: Vec<String>,
        #[serde(default)]
        lang: String,
        #[serde(default)]
        region: String,
    },
    Leave,
    Report,
    Msg {
        text: String,
    },
    Typing,
    Signal {
        data: serde_json::Value,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "t", rename_all = "lowercase")]
pub enum ServerMsg {
    Online {
        n: usize,
    },
    Matched {
        initiator: bool,
        common: Vec<String>,
    },
    Msg {
        text: String,
    },
    Typing,
    Signal {
        data: serde_json::Value,
    },
    Left,
}

/// Something to tell a client. `partner` is who it has now, if `msg` is `Matched`.
pub struct Note {
    pub to: Id,
    pub partner: Option<Id>,
    pub msg: ServerMsg,
}

struct Waiter {
    id: Id,
    interests: Vec<String>,
    lang: String,
    region: String,
    since: Instant,
}

// ponytail: one lock for all matching; shard by mode/language if it saturates a core.
#[derive(Default)]
pub struct Hub {
    pub notes: Vec<Note>, // in the order to deliver them
    online: usize,
    partner: HashMap<Id, Id>,
    waiting: [VecDeque<Waiter>; 2], // indexed by Mode
    reports: u64,
}

impl Hub {
    pub fn join(&mut self, id: Id) {
        self.online += 1;
        self.tell(id, ServerMsg::Online { n: self.online });
    }

    pub fn gone(&mut self, id: Id) {
        self.leave(id);
        self.online = self.online.saturating_sub(1); // a shutdown may have reset it to 0 already
    }

    /// Re-run matching for everyone waiting, so constraints loosen as people wait.
    // ponytail: O(queue²) per tick. Fine while queues stay short (after 6 s anyone matches); index by interest if not.
    pub fn tick(&mut self, now: Instant) {
        for mode in [Mode::Video, Mode::Text] {
            for w in std::mem::take(&mut self.waiting[mode as usize]) {
                self.enqueue(w, mode, now);
            }
        }
    }

    pub fn client(&mut self, id: Id, msg: ClientMsg, now: Instant) {
        match msg {
            ClientMsg::Find {
                mode,
                interests,
                lang,
                region,
            } => {
                self.leave(id);
                self.enqueue(
                    Waiter {
                        id,
                        interests,
                        lang,
                        region,
                        since: now,
                    },
                    mode,
                    now,
                );
            }
            ClientMsg::Leave => self.leave(id),
            ClientMsg::Report => {
                if self.partner.contains_key(&id) {
                    self.reports += 1;
                    println!("report total={} online={}", self.reports, self.online);
                    self.leave(id);
                }
            }
            // Partners exchange these without the matchmaker.
            ClientMsg::Msg { .. } | ClientMsg::Typing | ClientMsg::Signal { .. } => {}
        }
    }

    fn enqueue(&mut self, me: Waiter, mode: Mode, now: Instant) {
        let queue = &mut self.waiting[mode as usize];
        match pick(queue, &me, now) {
            Some(i) => {
                let other = queue.remove(i).expect("pick returns a valid index");
                self.pair(me, other);
            }
            None => queue.push_back(me),
        }
    }

    fn pair(&mut self, a: Waiter, b: Waiter) {
        let common: Vec<String> = a
            .interests
            .iter()
            .filter(|t| b.interests.contains(t))
            .cloned()
            .collect();
        for (me, other, initiator) in [(a.id, b.id, true), (b.id, a.id, false)] {
            self.partner.insert(me, other);
            self.tell(me, ServerMsg::Online { n: self.online });
            self.notes.push(Note {
                to: me,
                partner: Some(other),
                msg: ServerMsg::Matched {
                    initiator,
                    common: common.clone(),
                },
            });
        }
    }

    fn leave(&mut self, id: Id) {
        if let Some(other) = self.partner.remove(&id) {
            self.partner.remove(&other);
            self.tell(other, ServerMsg::Left);
            return; // paired clients are never also queued
        }
        for queue in &mut self.waiting {
            queue.retain(|w| w.id != id);
        }
    }

    fn tell(&mut self, to: Id, msg: ServerMsg) {
        self.notes.push(Note {
            to,
            partner: None,
            msg,
        });
    }
}

/// Oldest acceptable waiter, preferring one in the same region.
fn pick(queue: &VecDeque<Waiter>, me: &Waiter, now: Instant) -> Option<usize> {
    let mut first = None;
    for (i, w) in queue.iter().enumerate() {
        if acceptable(w, me, now.saturating_duration_since(w.since)) {
            if same_region(w, me) {
                return Some(i);
            }
            first.get_or_insert(i);
        }
    }
    first
}

/// Constraints loosen with how long the waiter has been queued. See PLAN.md, "Matching rule".
fn acceptable(a: &Waiter, b: &Waiter, waited: Duration) -> bool {
    let lang = a.lang.is_empty() || b.lang.is_empty() || a.lang == b.lang;
    let interest = a.interests.is_empty()
        || b.interests.is_empty()
        || a.interests.iter().any(|t| b.interests.contains(t));
    match waited.as_secs() {
        0..3 => lang && interest,
        3..6 => lang,
        _ => true,
    }
}

/// "Europe/Paris" and "Europe/Rome" count as the same region.
fn same_region(a: &Waiter, b: &Waiter) -> bool {
    let continent = |r: &str| r.split('/').next().unwrap_or("").to_owned();
    !a.region.is_empty() && continent(&a.region) == continent(&b.region)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(hub: &mut Hub, id: Id, mode: Mode, tags: &[&str], lang: &str, now: Instant) {
        let interests = tags.iter().map(|t| t.to_string()).collect();
        let msg = ClientMsg::Find {
            mode,
            interests,
            lang: lang.into(),
            region: String::new(),
        };
        hub.client(id, msg, now);
    }

    /// Everything for this client since the last call, `online` counts left out.
    fn inbox(hub: &mut Hub, id: Id) -> Vec<ServerMsg> {
        hub.notes
            .extract_if(.., |note| note.to == id)
            .map(|note| note.msg)
            .filter(|m| !matches!(m, ServerMsg::Online { .. }))
            .collect()
    }

    fn matched(initiator: bool, common: &[&str]) -> ServerMsg {
        ServerMsg::Matched {
            initiator,
            common: common.iter().map(|t| t.to_string()).collect(),
        }
    }

    #[test]
    fn two_finders_pair() {
        let (mut hub, now) = (Hub::default(), Instant::now());
        find(&mut hub, 1, Mode::Text, &[], "", now);
        find(&mut hub, 2, Mode::Text, &[], "", now);
        let partner_of = |id| {
            let mut notes = hub.notes.iter().filter(|n| n.to == id);
            notes.find_map(|n| n.partner)
        };
        assert_eq!((partner_of(1), partner_of(2)), (Some(2), Some(1)));
        assert_eq!(inbox(&mut hub, 1), [matched(false, &[])]);
        assert_eq!(inbox(&mut hub, 2), [matched(true, &[])]);
    }

    #[test]
    fn leaving_notifies_partner_only() {
        let (mut hub, now) = (Hub::default(), Instant::now());
        find(&mut hub, 1, Mode::Text, &[], "", now);
        find(&mut hub, 2, Mode::Text, &[], "", now);
        inbox(&mut hub, 1);
        inbox(&mut hub, 2);

        hub.client(1, ClientMsg::Leave, now);
        assert_eq!(inbox(&mut hub, 2), [ServerMsg::Left]);
        assert_eq!(inbox(&mut hub, 1), []);

        // Disconnecting mid-chat does the same.
        find(&mut hub, 1, Mode::Text, &[], "", now);
        find(&mut hub, 2, Mode::Text, &[], "", now);
        inbox(&mut hub, 1);
        hub.gone(2);
        assert_eq!(inbox(&mut hub, 1), [ServerMsg::Left]);
    }

    #[test]
    fn report_ends_a_live_chat_only() {
        let (mut hub, now) = (Hub::default(), Instant::now());
        hub.client(1, ClientMsg::Report, now);
        assert_eq!(hub.reports, 0);
        find(&mut hub, 1, Mode::Text, &[], "", now);
        find(&mut hub, 2, Mode::Text, &[], "", now);
        inbox(&mut hub, 2);
        hub.client(1, ClientMsg::Report, now);
        assert_eq!(hub.reports, 1);
        assert_eq!(inbox(&mut hub, 2), [ServerMsg::Left]);
    }

    #[test]
    fn never_self_paired_or_paired_twice() {
        let (mut hub, now) = (Hub::default(), Instant::now());
        find(&mut hub, 1, Mode::Text, &[], "", now);
        find(&mut hub, 1, Mode::Text, &[], "", now);
        assert_eq!(inbox(&mut hub, 1), []);

        find(&mut hub, 2, Mode::Text, &[], "", now);
        find(&mut hub, 3, Mode::Text, &[], "", now);
        assert_eq!(inbox(&mut hub, 1).len(), 1);
        assert_eq!(inbox(&mut hub, 2).len(), 1);
        assert_eq!(inbox(&mut hub, 3), []); // waits; 1 and 2 are taken
    }

    #[test]
    fn video_and_text_never_mix() {
        let (mut hub, now) = (Hub::default(), Instant::now());
        find(&mut hub, 1, Mode::Video, &[], "", now);
        find(&mut hub, 2, Mode::Text, &[], "", now);
        hub.tick(now + Duration::from_secs(60));
        assert_eq!(inbox(&mut hub, 1), []);
    }

    #[test]
    fn shared_interest_beats_arrival_order() {
        let (mut hub, now) = (Hub::default(), Instant::now());
        find(&mut hub, 1, Mode::Text, &["chess"], "", now);
        find(&mut hub, 2, Mode::Text, &["rust", "music"], "", now);
        find(
            &mut hub,
            3,
            Mode::Text,
            &["music"],
            "",
            now + Duration::from_secs(1),
        );
        assert_eq!(inbox(&mut hub, 1), []);
        assert_eq!(inbox(&mut hub, 2), [matched(false, &["music"])]);
        assert_eq!(inbox(&mut hub, 3), [matched(true, &["music"])]);
    }

    #[test]
    fn constraints_loosen_with_waiting() {
        let (mut hub, now) = (Hub::default(), Instant::now());
        find(&mut hub, 1, Mode::Text, &["chess"], "en", now);
        find(&mut hub, 2, Mode::Text, &["music"], "en", now);
        assert_eq!(inbox(&mut hub, 1), []); // no shared interest yet

        hub.tick(now + Duration::from_secs(3)); // same language is enough now
        assert_eq!(inbox(&mut hub, 1), [matched(false, &[])]);
        assert_eq!(inbox(&mut hub, 2), [matched(true, &[])]);

        find(&mut hub, 3, Mode::Text, &[], "en", now);
        find(&mut hub, 4, Mode::Text, &[], "es", now);
        hub.tick(now + Duration::from_secs(5));
        assert_eq!(inbox(&mut hub, 3), []); // different languages hold until 6 s
        hub.tick(now + Duration::from_secs(6));
        assert_eq!(inbox(&mut hub, 3).len(), 1);
        assert_eq!(inbox(&mut hub, 4).len(), 1);
    }

    #[test]
    fn same_region_preferred() {
        let (mut hub, now) = (Hub::default(), Instant::now());
        // 1 and 2 can't pair (different languages), so both are waiting when 3 arrives.
        for (id, lang, region) in [
            (1, "en", "America/Chicago"),
            (2, "es", "Asia/Kolkata"),
            (3, "", "Asia/Tokyo"),
        ] {
            let msg = ClientMsg::Find {
                mode: Mode::Text,
                interests: vec![],
                lang: lang.into(),
                region: region.into(),
            };
            hub.client(id, msg, now);
        }
        assert_eq!(inbox(&mut hub, 2), [matched(false, &[])]); // 3 skipped 1 for 2
    }
}
