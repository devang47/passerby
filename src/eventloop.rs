//! Carries every open WebSocket. One thread per core, each with its own `mio` poll and its own
//! connections, which are plain structs rather than tasks: an idle one costs a few hundred bytes.
//!
//! Partners on the same loop talk directly; otherwise a frame goes through the other loop's inbox.
//! The matchmaker sits behind a mutex that only find, leave, connect and disconnect touch.
//!
//! Frames from an old partner never reach a new one: each connection remembers who its partner is
//! and refuses frames from anyone else. That holds across threads because everything meant for a
//! connection arrives through one inbox, in the order the matchmaker decided it.

use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::Shutdown;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use mio::net::TcpStream;
use mio::{Events, Interest, Poll, Token, Waker};
use slab::Slab;

use crate::matchmaker::{ClientMsg, Hub, Id, Note, ServerMsg};
use crate::net::Slot;
use crate::session::{Limits, parse};
use crate::ws::{self, Decoder, Frame};

const MAX_OUTBOX: usize = 256 * 1024; // more than a partner may send at once, see session.rs
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
const TIMER_SLACK: Duration = Duration::from_millis(50); // lets timers fire in batches
const ROUND: usize = 256; // events handled before looking at timers and the inbox
const WAKE: Token = Token(usize::MAX);

/// Loop, place in that loop, and a serial number so that a reused place is a different id.
fn make_id(this_loop: usize, slot: usize, serial: u32) -> Id {
    (this_loop as u64) << 56 | (slot as u64) << 32 | serial as u64
}
fn loop_of(id: Id) -> usize {
    (id >> 56) as usize
}
fn slot_of(id: Id) -> usize {
    (id >> 32) as usize & 0xff_ffff
}

enum Item {
    New(TcpStream, Bytes, Slot),
    Early(Id, Bytes),
    Note(Note),
    Relay { from: Id, to: Id, frame: Vec<u8> },
    Shutdown,
}

struct Inbox {
    items: Mutex<Vec<Item>>, // unbounded, but rate limits bound what each client can add
    waker: Waker,
}

impl Inbox {
    /// Only the first item wakes the loop: it takes everything there is once it runs.
    fn push(&self, item: Item) {
        let mut items = self.items.lock().unwrap();
        items.push(item);
        let first = items.len() == 1;
        drop(items);
        if first {
            self.waker.wake().expect("can wake an event loop");
        }
    }
}

/// Handle to all the loops.
pub struct Loops {
    hub: Mutex<Hub>,
    inboxes: Vec<Inbox>,
    next: AtomicUsize,
}

impl Loops {
    pub fn spawn(threads: usize, ping_every: Duration) -> std::io::Result<Arc<Self>> {
        let polls = (0..threads.clamp(1, 256)) // a loop's number has to fit in 8 bits of the id
            .map(|_| Poll::new())
            .collect::<Result<Vec<_>, _>>()?;
        let inboxes = polls
            .iter()
            .map(|poll| {
                Ok(Inbox {
                    items: Mutex::default(),
                    waker: Waker::new(poll.registry(), WAKE)?,
                })
            })
            .collect::<std::io::Result<_>>()?;
        let loops = Arc::new(Loops {
            hub: Mutex::default(),
            inboxes,
            next: AtomicUsize::new(0),
        });
        for (me, poll) in polls.into_iter().enumerate() {
            let now = Instant::now();
            let this = Loop {
                me,
                loops: loops.clone(),
                poll,
                ping_every,
                now,
                conns: Slab::new(),
                serial: 0,
                checks: VecDeque::new(),
                stalled: VecDeque::new(),
                unread: Vec::new(),
                next_tick: now,
            };
            std::thread::Builder::new()
                .name(format!("loop-{me}"))
                .spawn(move || this.run())?;
        }
        Ok(loops)
    }

    /// Takes over a socket whose WebSocket handshake is done. `early` is what came in right behind it.
    pub fn add(&self, tcp: std::net::TcpStream, early: Bytes, slot: Slot) {
        let i = self.next.fetch_add(1, Relaxed) % self.inboxes.len();
        self.inboxes[i].push(Item::New(TcpStream::from_std(tcp), early, slot));
    }

    /// How many people are connected.
    pub fn online(&self) -> usize {
        self.hub.lock().unwrap().online
    }

    /// Closes every connection.
    pub fn shutdown(&self) {
        *self.hub.lock().unwrap() = Hub::default();
        for inbox in &self.inboxes {
            inbox.push(Item::Shutdown);
        }
    }

    /// Runs `f` on the matchmaker and posts what it has to say, waking every loop but `me`.
    /// Holding all the locks makes both halves of a match appear at once. Otherwise one side could
    /// see its match and send a message before the other side knows it has a partner.
    fn hub(&self, me: usize, f: impl FnOnce(&mut Hub)) {
        let mut hub = self.hub.lock().unwrap();
        f(&mut hub);
        if hub.notes.is_empty() {
            return;
        }
        let mut open: Vec<_> = self
            .inboxes
            .iter()
            .map(|inbox| {
                let items = inbox.items.lock().unwrap();
                (items.is_empty(), items)
            })
            .collect();
        for note in hub.notes.drain(..) {
            open[loop_of(note.to)].1.push(Item::Note(note));
        }
        let wake: Vec<bool> = open
            .iter()
            .map(|(was_empty, items)| *was_empty && !items.is_empty())
            .collect();
        drop((open, hub));
        for (i, inbox) in self.inboxes.iter().enumerate() {
            if wake[i] && i != me {
                inbox.waker.wake().expect("can wake an event loop");
            }
        }
    }
}

struct Conn {
    id: Id,
    tcp: TcpStream,
    partner: Option<Id>,
    decoder: Decoder,
    outbox: Vec<u8>, // only what the socket had no room for
    outbox_since: Instant,
    limits: Limits,
    seen: Instant,
    ping_next: bool,
    closing: bool, // see `hang_up`
    _slot: Slot,
}

struct Loop {
    me: usize,
    loops: Arc<Loops>,
    poll: Poll,
    ping_every: Duration,
    now: Instant, // read once per round, which is precise enough for everything here
    conns: Slab<Conn>,
    serial: u32,
    // Every timer of a kind has the same length, so a queue is already in order of expiry.
    checks: VecDeque<(Instant, Id)>, // twice per ping interval, for each connection
    stalled: VecDeque<(Instant, Id)>, // connections whose outbox started to fill
    unread: Vec<Id>,                 // had more to read than one turn allows
    next_tick: Instant,              // matchmaker's, run by the first loop
}

impl Loop {
    fn run(mut self) {
        let mut events = Events::with_capacity(ROUND);
        let mut buf = vec![0; 64 * 1024];
        loop {
            match self.poll.poll(&mut events, self.timeout()) {
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                polled => polled.expect("can poll"),
            }
            self.now = Instant::now();
            for id in std::mem::take(&mut self.unread) {
                if self.conn(id).is_some() {
                    self.read(slot_of(id), &mut buf, true);
                }
            }
            for event in &events {
                let slot = event.token().0;
                if event.token() == WAKE || !self.conns.contains(slot) {
                    continue;
                }
                if event.is_writable() && !self.flush(slot) {
                    self.close(slot);
                } else if event.is_readable() || event.is_read_closed() || event.is_error() {
                    self.read(slot, &mut buf, event.is_read_closed() || event.is_error());
                }
            }
            self.timers();
            while self.take_inbox() {} // handling an item can post more to ourselves
        }
    }

    fn timeout(&self) -> Option<Duration> {
        if !self.unread.is_empty() {
            return Some(Duration::ZERO);
        }
        let timers = [self.checks.front(), self.stalled.front()];
        let mut next = timers.iter().flatten().map(|t| t.0 + TIMER_SLACK).min();
        if self.me == 0 {
            next = Some(next.map_or(self.next_tick, |n| n.min(self.next_tick)));
        }
        next.map(|n| n.saturating_duration_since(Instant::now()))
    }

    fn conn(&mut self, id: Id) -> Option<&mut Conn> {
        self.conns.get_mut(slot_of(id)).filter(|c| c.id == id)
    }

    fn open(&mut self, mut tcp: TcpStream, early: Bytes, slot: Slot) {
        let entry = self.conns.vacant_entry();
        let (token, id) = (
            Token(entry.key()),
            make_id(self.me, entry.key(), self.serial),
        );
        self.serial = self.serial.wrapping_add(1);
        // Edge-triggered, so asking for writability up front costs nothing until a socket fills up.
        let interest = Interest::READABLE | Interest::WRITABLE;
        if self
            .poll
            .registry()
            .register(&mut tcp, token, interest)
            .is_err()
        {
            return;
        }
        entry.insert(Conn {
            id,
            tcp,
            partner: None,
            decoder: Decoder::default(),
            outbox: Vec::new(),
            outbox_since: self.now,
            limits: Limits::new(self.now),
            seen: self.now,
            ping_next: false,
            closing: false,
            _slot: slot,
        });
        self.checks.push_back((self.now + self.ping_every / 2, id));
        self.loops.hub(self.me, |hub| hub.join(id));
        if !early.is_empty() {
            self.loops.inboxes[self.me].push(Item::Early(id, early)); // after `online`, just posted
        }
    }

    fn close(&mut self, slot: usize) {
        let conn = self.conns.remove(slot);
        if !conn.closing {
            self.loops.hub(self.me, |hub| hub.gone(conn.id));
        }
    }

    /// Ends our side and ignores what still comes in, until the client closes or time runs out.
    /// Closing a socket that has unread data resets it, and the client may then never see why.
    /// False means it's already gone.
    fn hang_up(&mut self, slot: usize) -> bool {
        let conn = &mut self.conns[slot];
        if !conn.outbox.is_empty() || conn.tcp.shutdown(Shutdown::Write).is_err() {
            self.close(slot);
            return false;
        }
        conn.closing = true;
        conn.partner = None;
        let id = conn.id;
        self.stalled.push_back((self.now + SEND_TIMEOUT, id));
        self.loops.hub(self.me, |hub| hub.gone(id));
        true
    }

    /// `drain` keeps going until the socket is empty or closed. Otherwise a read that doesn't fill the
    /// buffer is taken to be the last, which saves a system call; new data raises a new event.
    fn read(&mut self, slot: usize, buf: &mut [u8], drain: bool) {
        loop {
            match self.conns[slot].tcp.read(buf) {
                Ok(n) if n > 0 => {
                    if !self.feed(slot, &mut buf[..n]) && !self.hang_up(slot) {
                        return;
                    }
                    if n == buf.len() {
                        return self.unread.push(self.conns[slot].id); // let others have a turn
                    }
                    if !drain {
                        return;
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => return,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                _ => return self.close(slot),
            }
        }
    }

    /// False means hang up.
    fn feed(&mut self, slot: usize, data: &mut [u8]) -> bool {
        if self.conns[slot].closing {
            return true;
        }
        let mut decoder = std::mem::take(&mut self.conns[slot].decoder);
        let ok = decoder.feed(data, |frame| self.frame(slot, frame));
        self.conns[slot].decoder = decoder;
        ok
    }

    fn frame(&mut self, slot: usize, frame: Frame) -> bool {
        let (now, me) = (self.now, self.me);
        let conn = &mut self.conns[slot];
        conn.seen = now; // any frame counts as life, including the pong a browser sends for each ping
        let msg = match frame {
            Frame::Text(raw) => parse(raw),
            _ => None,
        };
        if !conn.limits.allow(msg.as_ref(), now) {
            self.send(slot, ws::TOO_FAST);
            return false;
        }
        let id = conn.id;
        let relayed = match (frame, msg) {
            (Frame::Ping(payload), _) => return self.send(slot, &ws::pong(payload)),
            (Frame::Close(payload), _) => {
                self.send(slot, &ws::close_reply(payload));
                return false;
            }
            (_, None) => return true,
            (_, Some(ClientMsg::Msg { text })) => ServerMsg::Msg { text },
            (_, Some(ClientMsg::Typing)) => ServerMsg::Typing,
            (_, Some(ClientMsg::Signal { data })) => ServerMsg::Signal { data },
            (_, Some(msg)) => {
                conn.partner = None;
                self.loops.hub(me, |hub| hub.client(id, msg, now));
                return true;
            }
        };
        let mut frame = Vec::with_capacity(128);
        ws::put_json(&mut frame, &relayed);
        // Counted after encoding, which can make a frame several times longer. Without a partner it
        // counts too, or someone alone could keep us busy with frames that go nowhere.
        if !conn.limits.allow_relay(frame.len(), now) {
            self.send(slot, ws::TOO_FAST);
            return false;
        }
        if let Some(to) = conn.partner {
            if loop_of(to) != me {
                self.loops.inboxes[loop_of(to)].push(Item::Relay {
                    from: id,
                    to,
                    frame,
                });
            } else if self.conn(to).is_some_and(|c| c.partner == Some(id))
                && !self.send(slot_of(to), &frame)
            {
                self.close(slot_of(to));
            }
        }
        true
    }

    /// Never blocks: what doesn't fit in the socket waits in a bounded outbox, and a client that
    /// can't keep up is disconnected. False means hang up.
    fn send(&mut self, slot: usize, mut bytes: &[u8]) -> bool {
        let conn = &mut self.conns[slot];
        if conn.closing {
            return true;
        }
        if conn.outbox.is_empty() {
            match write(&mut conn.tcp, bytes) {
                Some(n) if n == bytes.len() => return true,
                Some(n) => bytes = &bytes[n..],
                None => return false,
            }
            conn.outbox_since = self.now;
            self.stalled.push_back((self.now + SEND_TIMEOUT, conn.id));
        }
        conn.outbox.extend_from_slice(bytes);
        conn.outbox.len() <= MAX_OUTBOX
    }

    fn flush(&mut self, slot: usize) -> bool {
        let conn = &mut self.conns[slot];
        if conn.outbox.is_empty() {
            return true;
        }
        let Some(n) = write(&mut conn.tcp, &conn.outbox) else {
            return false;
        };
        if n == conn.outbox.len() {
            conn.outbox = Vec::new(); // gives the memory back
        } else {
            conn.outbox.drain(..n);
        }
        true
    }

    /// Handles what other loops and the matchmaker have for us. False if there was nothing.
    fn take_inbox(&mut self) -> bool {
        let items = std::mem::take(&mut *self.loops.inboxes[self.me].items.lock().unwrap());
        if items.is_empty() {
            return false;
        }
        let mut frames = Vec::new();
        let mut items = items.into_iter().peekable();
        while let Some(item) = items.next() {
            let to = match item {
                Item::New(tcp, early, slot) => {
                    self.open(tcp, early, slot);
                    continue;
                }
                Item::Early(id, bytes) => {
                    if self.conn(id).is_some() && !self.feed(slot_of(id), &mut bytes.to_vec()) {
                        self.hang_up(slot_of(id));
                    }
                    continue;
                }
                Item::Shutdown => {
                    for mut conn in self.conns.drain() {
                        write(&mut conn.tcp, ws::EMPTY_CLOSE);
                    }
                    continue;
                }
                Item::Note(note) => {
                    if let Some(conn) = self.conn(note.to) {
                        match note.msg {
                            ServerMsg::Matched { .. } => conn.partner = note.partner,
                            ServerMsg::Left => conn.partner = None,
                            _ => {}
                        }
                        ws::put_json(&mut frames, &note.msg);
                    }
                    note.to
                }
                Item::Relay { from, to, frame } => {
                    if self.conn(to).is_some_and(|c| c.partner == Some(from)) {
                        frames.extend(frame);
                    }
                    to
                }
            };
            // Consecutive frames for one client, like `online` and `matched`, go out in one write.
            if matches!(items.peek(), Some(Item::Note(Note { to: next, .. }) | Item::Relay { to: next, .. }) if *next == to)
            {
                continue;
            }
            if !frames.is_empty() && !self.send(slot_of(to), &frames) {
                self.close(slot_of(to));
            }
            frames.clear();
        }
        true
    }

    fn timers(&mut self) {
        while let Some(&(due, id)) = self.checks.front()
            && due <= self.now
        {
            self.checks.pop_front();
            let (now, ping_every) = (self.now, self.ping_every);
            let Some(conn) = self.conn(id) else { continue };
            // Dropped once two pings have gone unanswered. This runs every half interval, so that
            // is 2.5 intervals after the last pong.
            let alive = now - conn.seen < ping_every * 9 / 4;
            let ping = conn.ping_next;
            conn.ping_next = !ping;
            if !alive || ping && !self.send(slot_of(id), ws::EMPTY_PING) {
                self.close(slot_of(id));
            } else {
                self.checks.push_back((now + ping_every / 2, id));
            }
        }
        while let Some(&(due, id)) = self.stalled.front()
            && due <= self.now
        {
            self.stalled.pop_front();
            let now = self.now;
            if self.conn(id).is_some_and(|c| {
                c.closing || !c.outbox.is_empty() && c.outbox_since + SEND_TIMEOUT <= now
            }) {
                self.close(slot_of(id));
            }
        }
        if self.me == 0 && self.next_tick <= self.now {
            self.next_tick = self.now + Duration::from_secs(1);
            self.loops.hub(self.me, |hub| hub.tick(self.now));
        }
    }
}

/// Writes until done or the socket is full. Returns how much went out, or `None` if it's broken.
fn write(tcp: &mut TcpStream, bytes: &[u8]) -> Option<usize> {
    let mut done = 0;
    while done < bytes.len() {
        match tcp.write(&bytes[done..]) {
            Ok(n) if n > 0 => done += n,
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            _ => return None,
        }
    }
    Some(done)
}
