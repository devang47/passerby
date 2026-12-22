//! Wire types and the matchmaker: plain data in, notes to clients out. It does no I/O; the event
//! loops share it behind a mutex and deliver the notes.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

pub type Id = u64;

const LOOSEN: Duration = Duration::from_secs(3); // when the interest test is dropped
const MAX_REPORTED: usize = 100; // remembered per person; older ones are forgotten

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
    interests: Vec<String>, // never contains ""
    lang: String,
    region: String,
    since: Instant,
    last: Option<Id>,  // partner of the chat before
    reported: Vec<Id>, // by this person, ever
}

/// Everyone waiting in one mode, by arrival number.
#[derive(Default)]
struct Queue {
    waiters: BTreeMap<u64, Waiter>,
    /// Arrival numbers per interest, in order; "" lists those without any. Always short: people who
    /// share an interest and are still waiting speak different languages, or just met.
    by_tag: HashMap<String, Vec<u64>>,
}

// ponytail: one lock for all matching; shard by mode/language if it saturates a core.
#[derive(Default)]
pub struct Hub {
    pub notes: Vec<Note>, // in the order to deliver them
    pub online: usize,
    partner: HashMap<Id, Id>,
    last: HashMap<Id, Id>, // like `partner`, but stays when the chat ends
    // ponytail: ids last as long as a connection, so reloading the page gets around a report.
    // Remembering longer takes an identity, which this app doesn't have.
    reported: HashMap<Id, Vec<Id>>,
    waiting: [Queue; 2],             // indexed by Mode
    place: HashMap<Id, (Mode, u64)>, // in `waiting`
    arrivals: u64,
    reports: u64,
}

impl Hub {
    pub fn join(&mut self, id: Id) {
        self.online += 1;
        self.tell(id, ServerMsg::Online { n: self.online });
    }

    pub fn gone(&mut self, id: Id) {
        self.leave(id);
        self.last.remove(&id);
        self.reported.remove(&id);
        self.online = self.online.saturating_sub(1); // a shutdown may have reset it to 0 already
    }

    /// Re-run matching for everyone waiting, so constraints loosen as people wait.
    /// Whoever has waited under 3 s was already compared, under the same rule, with everyone behind
    /// them when those arrived. So only people past 3 s can have become a match.
    pub fn tick(&mut self, now: Instant) {
        for mode in [Mode::Video, Mode::Text] {
            let queue = &self.waiting[mode as usize];
            if queue.loosened(u64::MAX, now).next().is_none() {
                continue;
            }
            for n in queue.waiters.keys().copied().collect::<Vec<_>>() {
                let queue = &self.waiting[mode as usize];
                let Some(me) = queue.waiters.get(&n) else {
                    continue; // matched by now
                };
                if let Some(other) = queue.best([queue.loosened(n, now)], me, now) {
                    let me = self.remove(mode, n);
                    let other = self.remove(mode, other);
                    self.pair(me, other);
                }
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
                        last: self.last.get(&id).copied(),
                        reported: self.reported.get(&id).cloned().unwrap_or_default(),
                    },
                    mode,
                    now,
                );
            }
            ClientMsg::Leave => self.leave(id),
            ClientMsg::Report => {
                if let Some(&other) = self.partner.get(&id) {
                    let reported = self.reported.entry(id).or_default();
                    if reported.len() == MAX_REPORTED {
                        reported.remove(0);
                    }
                    reported.push(other);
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
        if let Some(n) = queue.pick(&me, now) {
            let other = self.remove(mode, n);
            return self.pair(me, other);
        }
        self.arrivals += 1;
        self.place.insert(me.id, (mode, self.arrivals));
        for tag in tags(&me) {
            let list = queue.by_tag.entry(tag.to_owned()).or_default();
            list.push(self.arrivals);
        }
        queue.waiters.insert(self.arrivals, me);
    }

    fn remove(&mut self, mode: Mode, n: u64) -> Waiter {
        let queue = &mut self.waiting[mode as usize];
        let w = queue.waiters.remove(&n).expect("is waiting");
        for tag in tags(&w) {
            if let Some(list) = queue.by_tag.get_mut(tag) {
                list.retain(|m| *m != n);
                if list.is_empty() {
                    queue.by_tag.remove(tag);
                }
            }
        }
        self.place.remove(&w.id);
        w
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
            self.last.insert(me, other);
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
        if let Some(&(mode, n)) = self.place.get(&id) {
            self.remove(mode, n);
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

/// What a waiter is indexed under.
fn tags(w: &Waiter) -> impl Iterator<Item = &str> {
    let none = w.interests.is_empty().then_some("");
    w.interests.iter().map(String::as_str).chain(none)
}

impl Queue {
    /// Oldest acceptable waiter, preferring one in the same region.
    fn pick(&self, me: &Waiter, now: Instant) -> Option<u64> {
        if me.interests.is_empty() {
            // ponytail: scans the whole queue; index by language and region if this shows up.
            return self.best([self.waiters.iter().map(|(n, w)| (*n, w))], me, now);
        }
        let list = |tag: &str| {
            self.by_tag
                .get(tag)
                .into_iter()
                .flatten()
                .map(|n| (*n, &self.waiters[n]))
        };
        let lists = tags(me).chain([""]).map(list);
        let strict = self.best(lists, me, now);
        let loose = self.best([self.loosened(u64::MAX, now)], me, now);
        let finalists = [strict, loose].into_iter().flatten();
        self.best(
            finalists.map(|n| [(n, &self.waiters[&n])].into_iter()),
            me,
            now,
        )
    }

    /// Those past 3 s, who no longer insist on a shared interest, and arrived before number `end`.
    fn loosened(&self, end: u64, now: Instant) -> impl Iterator<Item = (u64, &Waiter)> {
        self.waiters
            .range(..end)
            .take_while(move |(_, w)| now.saturating_duration_since(w.since) >= LOOSEN)
            .map(|(n, w)| (*n, w))
    }

    /// Oldest acceptable waiter from lists that are each in order, preferring one in the same region.
    fn best<'a, L: Iterator<Item = (u64, &'a Waiter)>>(
        &self,
        lists: impl IntoIterator<Item = L>,
        me: &Waiter,
        now: Instant,
    ) -> Option<u64> {
        let mut best = None;
        for list in lists {
            for (n, w) in list {
                if acceptable(w, me, now.saturating_duration_since(w.since)) {
                    let near = same_region(w, me);
                    let found = Some((!near, n)); // orders near before far, then by arrival
                    if best.is_none() || found < best {
                        best = found;
                    }
                    if near {
                        break;
                    }
                }
            }
        }
        best.map(|(_, n)| n)
    }
}

/// Constraints loosen with how long the waiter has been queued. See PLAN.md, "Matching rule".
fn acceptable(a: &Waiter, b: &Waiter, waited: Duration) -> bool {
    let lang = a.lang.is_empty() || b.lang.is_empty() || a.lang == b.lang;
    let interest = || {
        a.interests.is_empty()
            || b.interests.is_empty()
            || a.interests.iter().any(|t| b.interests.contains(t))
    };
    let just_met = a.last == Some(b.id) || b.last == Some(a.id);
    let reported = a.reported.contains(&b.id) || b.reported.contains(&a.id);
    !reported
        && match waited.as_secs() {
            0..3 => !just_met && lang && interest(),
            3..6 => !just_met && lang,
            _ => true,
        }
}

/// "Europe/Paris" and "Europe/Rome" count as the same region.
fn same_region(a: &Waiter, b: &Waiter) -> bool {
    !a.region.is_empty() && a.region.split('/').next() == b.region.split('/').next()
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
        find(&mut hub, 3, Mode::Text, &[], "", now);
        inbox(&mut hub, 1);
        hub.gone(3);
        assert_eq!(inbox(&mut hub, 1), [ServerMsg::Left]);
    }

    #[test]
    fn who_you_just_met_comes_last_and_who_you_reported_never() {
        let (mut hub, now) = (Hub::default(), Instant::now());
        let at = |secs| now + Duration::from_secs(secs);
        // Whether these two get paired, when everyone searches at `now` and it is `secs` later.
        let meet = |hub: &mut Hub, ids: &[Id], secs| {
            for id in ids {
                find(hub, *id, Mode::Text, &[], "", now);
            }
            hub.tick(at(secs));
            hub.partner.get(&1) == Some(&2)
        };
        assert!(meet(&mut hub, &[1, 2], 0));
        assert!(!meet(&mut hub, &[1, 2], 5)); // they were just together
        assert!(meet(&mut hub, &[1, 2], 6)); // but nobody else is around

        assert!(!meet(&mut hub, &[1, 2, 3], 0));
        assert_eq!(hub.partner.get(&1), Some(&3)); // a new face right away
        assert!(meet(&mut hub, &[3, 1, 2], 0)); // 1 has just met 3 now, so 2 is fine again

        // After a report they don't meet, whoever searches first.
        hub.client(1, ClientMsg::Report, now);
        assert!(!meet(&mut hub, &[1, 2], 60));
        assert!(!meet(&mut hub, &[2, 1], 60));

        hub.gone(1);
        assert!(!hub.reported.contains_key(&1) && !hub.last.contains_key(&1));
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

    /// The matching rule without any index: compare with everyone, oldest first, every time.
    #[derive(Default)]
    struct Simple(Vec<Waiter>, Vec<(Id, Id)>);

    impl Simple {
        fn enqueue(&mut self, me: Waiter, now: Instant) {
            let fits = |w: &&Waiter| acceptable(w, &me, now.saturating_duration_since(w.since));
            let mut near = self.0.iter().filter(fits).filter(|w| same_region(w, &me));
            match near.next().or(self.0.iter().find(fits)).map(|w| w.id) {
                Some(other) => {
                    self.0.retain(|w| w.id != other);
                    self.1.push((me.id, other));
                }
                None => self.0.push(me),
            }
        }
    }

    #[test]
    fn index_changes_nothing() {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut rand = move |below: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % below as u64) as usize
        };
        let (mut hub, mut simple, mut now) = (Hub::default(), Simple::default(), Instant::now());
        let (mut pairs, mut longest) = (0, 0);
        for step in 0..20_000 {
            now += Duration::from_millis(rand(40) as u64);
            match rand(50) {
                0 => {
                    hub.tick(now);
                    for w in std::mem::take(&mut simple.0) {
                        simple.enqueue(w, now);
                    }
                }
                1..5 if !simple.0.is_empty() => {
                    let id = simple.0.remove(rand(simple.0.len())).id;
                    hub.gone(id);
                }
                _ => {
                    // Some have met or reported someone who is waiting now.
                    let mut known = |of: usize| match simple.0.len() {
                        n if n > 0 && rand(of) == 0 => Some(simple.0[rand(n)].id),
                        _ => None,
                    };
                    let (last, reported) = (known(3), Vec::from_iter(known(5)));
                    hub.last.extend(last.map(|other| (step, other)));
                    hub.reported.insert(step, reported.clone());
                    let waiter = |tags: Vec<usize>, lang: usize, region: usize| Waiter {
                        last,
                        reported: reported.clone(),
                        id: step,
                        interests: tags.iter().map(|t| t.to_string()).collect(),
                        lang: ["", "en", "es", "hi", "pt", "fr", "de", "ru"][lang].into(),
                        region: ["", "Asia/Tokyo", "Asia/Dubai", "Europe/Rome"][region].into(),
                        since: now,
                    };
                    let mut tags: Vec<_> = (0..rand(12).min(3)).map(|_| rand(3000)).collect();
                    tags.dedup();
                    let (lang, region) = (rand(8).max(rand(2)), rand(4));
                    let w = waiter(tags.clone(), lang, region);
                    let msg = ClientMsg::Find {
                        mode: Mode::Text,
                        interests: w.interests.clone(),
                        lang: w.lang.clone(),
                        region: w.region.clone(),
                    };
                    simple.enqueue(w, now);
                    hub.client(step, msg, now);
                }
            }
            let got: Vec<_> = hub
                .notes
                .drain(..)
                .filter(|n| {
                    matches!(
                        n.msg,
                        ServerMsg::Matched {
                            initiator: true,
                            ..
                        }
                    )
                })
                .map(|n| (n.to, n.partner.unwrap()))
                .collect();
            assert_eq!(got, std::mem::take(&mut simple.1), "step {step}");
            let queue = &hub.waiting[Mode::Text as usize];
            assert!(
                queue
                    .waiters
                    .values()
                    .map(|w| w.id)
                    .eq(simple.0.iter().map(|w| w.id))
            );
            assert_eq!(hub.place.len(), simple.0.len());
            pairs += got.len();
            longest = longest.max(simple.0.len());
        }
        assert!(
            pairs > 3_000 && longest > 30,
            "{pairs} pairs, {longest} waiting"
        );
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
