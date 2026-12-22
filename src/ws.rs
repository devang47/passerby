//! WebSocket framing (RFC 6455), server side: no extensions, whole messages only.
//! The handshake is not here; axum does that before the socket reaches the event loop.

use serde::Serialize;

pub const MAX_FRAME: usize = 64 * 1024; // WebRTC offers with many candidates run several KB

/// What `Decoder::feed` hands out: whole messages and control frames.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Frame<'a> {
    Text(&'a str),
    Binary,
    Ping(&'a [u8]),
    Pong,
    Close(&'a [u8]),
}

const CONTINUATION: u8 = 0;
const TEXT: u8 = 1;
const BINARY: u8 = 2;
const CLOSE: u8 = 8;
const PING: u8 = 9;
const PONG: u8 = 10;

/// Leftovers between reads. Empty, and without heap memory, for an idle connection.
/// Never holds more than one frame and one unfinished message, `MAX_FRAME` each.
#[derive(Default)]
pub struct Decoder {
    partial: Vec<u8>,
    message: Option<(u8, Vec<u8>)>, // opcode and payload so far of a fragmented message
}

struct Header {
    fin: bool,
    opcode: u8,
    mask: [u8; 4],
    size: usize,
    len: usize,
}

/// `Ok(None)` means more bytes are needed. A frame that breaks the rules fails as early as possible,
/// so nobody can make us wait for, or store, a payload we would refuse anyway.
fn header(b: &[u8]) -> Result<Option<Header>, ()> {
    let [first, second, rest @ ..] = b else {
        return Ok(None);
    };
    let (fin, opcode, short) = (first & 0x80 != 0, first & 0x0f, second & 0x7f);
    let control = opcode >= CLOSE;
    if first & 0x70 != 0 // reserved bits: we negotiate no extensions
        || !matches!(opcode, CONTINUATION | TEXT | BINARY | CLOSE | PING | PONG)
        || second & 0x80 == 0 // clients must mask
        || control && (!fin || short > 125)
    {
        return Err(());
    }
    let (len, extra) = match (short, rest) {
        (126, [a, b, ..]) => (u16::from_be_bytes([*a, *b]) as u64, 2),
        (127, [a, b, c, d, e, f, g, h, ..]) => {
            (u64::from_be_bytes([*a, *b, *c, *d, *e, *f, *g, *h]), 8)
        }
        (126 | 127, _) => return Ok(None),
        _ => (short as u64, 0),
    };
    if len > MAX_FRAME as u64 {
        return Err(());
    }
    let Some(mask) = rest[extra..].first_chunk() else {
        return Ok(None);
    };
    Ok(Some(Header {
        fin,
        opcode,
        mask: *mask,
        size: 2 + extra + 4,
        len: len as usize,
    }))
}

fn unmask(data: &mut [u8], mask: [u8; 4]) {
    let (words, rest) = data.as_chunks_mut::<4>();
    for w in words {
        *w = (u32::from_ne_bytes(*w) ^ u32::from_ne_bytes(mask)).to_ne_bytes();
    }
    for (b, m) in rest.iter_mut().zip(mask) {
        *b ^= m;
    }
}

impl Decoder {
    /// Decodes `data` in place and calls `on` for each message. False means hang up: the client broke
    /// the protocol, or `on` said so.
    pub fn feed(&mut self, data: &mut [u8], mut on: impl FnMut(Frame) -> bool) -> bool {
        if self.partial.is_empty() {
            let Ok(used) = self.frames(data, &mut on) else {
                return false;
            };
            self.partial.extend_from_slice(&data[used..]);
        } else {
            let mut all = std::mem::take(&mut self.partial);
            all.extend_from_slice(data);
            let Ok(used) = self.frames(&mut all, &mut on) else {
                return false;
            };
            if used < all.len() {
                all.drain(..used);
                self.partial = all;
            }
        }
        true
    }

    /// Handles every complete frame in `data`. Returns how many bytes that used up.
    fn frames(&mut self, data: &mut [u8], on: &mut impl FnMut(Frame) -> bool) -> Result<usize, ()> {
        let mut at = 0;
        while let Some(h) = header(&data[at..])? {
            let start = at + h.size;
            let Some(payload) = data.get_mut(start..start + h.len) else {
                break;
            };
            unmask(payload, h.mask);
            at = start + h.len;
            if !self.frame(&h, payload, on)? {
                return Err(());
            }
        }
        Ok(at)
    }

    fn frame(
        &mut self,
        h: &Header,
        payload: &[u8],
        on: &mut impl FnMut(Frame) -> bool,
    ) -> Result<bool, ()> {
        match h.opcode {
            CLOSE => return Ok(on(Frame::Close(payload))),
            PING => return Ok(on(Frame::Ping(payload))),
            PONG => return Ok(on(Frame::Pong)),
            _ => {}
        }
        // Exactly the continuation frames, and no others, must have a message to continue.
        if (h.opcode == CONTINUATION) != self.message.is_some() {
            return Err(());
        }
        // An empty piece in the middle does nothing but dodge the rate limit, which counts messages.
        if h.opcode == CONTINUATION && !h.fin && payload.is_empty() {
            return Err(());
        }
        if self.message.is_none() && h.fin {
            return Ok(on(whole(h.opcode, payload)?));
        }
        let (_, so_far) = self.message.get_or_insert((h.opcode, Vec::new()));
        if so_far.len() + payload.len() > MAX_FRAME {
            return Err(());
        }
        so_far.extend_from_slice(payload);
        if !h.fin {
            return Ok(true);
        }
        let (opcode, message) = self.message.take().expect("set above");
        Ok(on(whole(opcode, &message)?))
    }
}

fn whole(opcode: u8, payload: &[u8]) -> Result<Frame<'_>, ()> {
    if opcode == TEXT {
        Ok(Frame::Text(std::str::from_utf8(payload).map_err(|_| ())?))
    } else {
        Ok(Frame::Binary)
    }
}

/// Appends `msg` to `out` as one text frame of JSON.
pub fn put_json(out: &mut Vec<u8>, msg: &impl Serialize) {
    let at = out.len();
    serde_json::to_writer(&mut *out, msg).expect("ServerMsg always serializes");
    let len = out.len() - at;
    let mut head = vec![0x80 | TEXT];
    match len {
        0..126 => head.push(len as u8),
        126..0x1_0000 => {
            head.push(126);
            head.extend((len as u16).to_be_bytes());
        }
        _ => {
            head.push(127);
            head.extend((len as u64).to_be_bytes());
        }
    }
    out.splice(at..at, head);
}

pub const EMPTY_PING: &[u8] = &[0x80 | PING, 0];
pub const EMPTY_CLOSE: &[u8] = &[0x80 | CLOSE, 0];
// Refusals the page explains to its user. It can't see the status of a refused handshake, so even
// the per-IP cap answers with a close frame.
pub const TOO_FAST: &[u8] = &[0x80 | CLOSE, 2, 0x0f, 0xa8]; // 4008
pub const TOO_MANY: &[u8] = &[0x80 | CLOSE, 2, 0x0f, 0xbd]; // 4029

/// `payload` comes from a control frame, so it is at most 125 bytes.
fn control(opcode: u8, payload: &[u8]) -> Vec<u8> {
    [&[0x80 | opcode, payload.len() as u8], payload].concat()
}

pub fn pong(ping: &[u8]) -> Vec<u8> {
    control(PONG, ping)
}

/// Answers a close frame: echo it, or "protocol error" if it isn't a valid one.
pub fn close_reply(payload: &[u8]) -> Vec<u8> {
    let valid = match payload {
        [] => true,
        [a, b, reason @ ..] => {
            matches!(u16::from_be_bytes([*a, *b]), 1000..=1003 | 1007..=1014 | 3000..=4999)
                && std::str::from_utf8(reason).is_ok()
        }
        _ => false,
    };
    control(CLOSE, if valid { payload } else { &[0x03, 0xea] }) // 1002
}

#[cfg(test)]
mod tests {
    use super::*;

    const MASK: [u8; 4] = [0x12, 0x34, 0x56, 0x78];

    /// A client frame. `first` is the FIN bit, reserved bits and opcode.
    fn client(first: u8, payload: &[u8]) -> Vec<u8> {
        let mut b = vec![first];
        match payload.len() {
            n @ 0..126 => b.push(0x80 | n as u8),
            n @ 126..0x1_0000 => {
                b.push(0x80 | 126);
                b.extend((n as u16).to_be_bytes());
            }
            n => {
                b.push(0x80 | 127);
                b.extend((n as u64).to_be_bytes());
            }
        }
        b.extend(MASK);
        let at = b.len();
        b.extend(payload);
        unmask(&mut b[at..], MASK);
        b
    }

    /// Feeds `bytes` in pieces of `step`. Returns what came out, and whether the connection survived.
    fn run(bytes: &[u8], step: usize) -> (Vec<String>, bool) {
        let (mut decoder, mut got) = (Decoder::default(), Vec::new());
        for piece in bytes.to_vec().chunks_mut(step) {
            let ok = decoder.feed(piece, |f| {
                got.push(match f {
                    Frame::Text(t) => t.to_owned(),
                    other => format!("{other:?}"),
                });
                true
            });
            assert!(decoder.partial.len() <= MAX_FRAME + 14);
            if !ok {
                return (got, false);
            }
        }
        (got, true)
    }

    #[test]
    fn any_split_gives_the_same_messages() {
        let long = "é".repeat(200); // 16-bit length
        let huge = "x".repeat(MAX_FRAME); // 64-bit length, and exactly the limit
        let stream = [
            client(0x81, b"hello"),
            client(0x01, b"caf"),
            client(0x89, b"now"),  // control frame between fragments
            client(0x00, b"\xc3"), // cut inside a character
            client(0x80, b"\xa9"),
            client(0x81, long.as_bytes()),
            client(0x82, b"\xff\x00"),
            client(0x8a, b""),
            client(0x81, b""),
            client(0x81, huge.as_bytes()),
            client(0x88, &[0x03, 0xe8]),
        ]
        .concat();
        let want = [
            "hello",
            "Ping([110, 111, 119])",
            "café",
            &long,
            "Binary",
            "Pong",
            "",
            &huge,
            "Close([3, 232])",
        ];
        for step in [1, 2, 3, 7, 64, 4096, stream.len()] {
            let (got, ok) = run(&stream, step);
            assert!(ok && got == want, "split into {step}");
        }
    }

    /// What tungstenite, a widely used WebSocket library, makes of the same bytes.
    fn reference(bytes: &[u8]) -> (Vec<String>, bool) {
        use tokio_tungstenite::tungstenite::{
            Error, Message, WebSocket,
            error::ProtocolError,
            protocol::{Role, WebSocketConfig},
        };
        struct Pipe<'a>(&'a [u8]);
        impl std::io::Read for Pipe<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.0.read(buf)
            }
        }
        impl std::io::Write for Pipe<'_> {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_FRAME))
            .max_frame_size(Some(MAX_FRAME));
        let mut socket = WebSocket::from_raw_socket(Pipe(bytes), Role::Server, Some(config));
        let mut got = Vec::new();
        loop {
            got.push(match socket.read() {
                Ok(Message::Text(t)) => t.to_string(),
                Ok(Message::Binary(_)) => "Binary".into(),
                Ok(Message::Ping(p)) => format!("Ping({p:?})", p = &p[..]),
                Ok(Message::Pong(_)) => "Pong".into(),
                Ok(_) => return (got, true), // a close ends the comparison
                Err(Error::Protocol(ProtocolError::ResetWithoutClosingHandshake)) => {
                    return (got, true); // ran out of bytes
                }
                Err(_) => return (got, false),
            });
        }
    }

    /// Whether the first bad header is a ping, pong or close using the 16 or 64-bit length form. The
    /// standard forbids that, but the reference allows it if the length itself is small enough.
    fn wide_control_frame(mut stream: &[u8]) -> bool {
        while let Ok(Some(h)) = header(stream) {
            let Some(rest) = stream.get(h.size + h.len..) else {
                return false;
            };
            stream = rest;
        }
        header(stream).is_err()
            && matches!(stream[0], 0x88..=0x8a)
            && stream[1] & 0x80 != 0
            && stream[1] & 0x7f > 125
    }

    /// Streams of mostly valid frames with random damage. Set FUZZ_ROUNDS for a longer run.
    #[test]
    fn damaged_streams_match_the_reference() {
        let rounds = std::env::var("FUZZ_ROUNDS").map_or(20_000, |n| n.parse().unwrap());
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut rand = move |below: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % below as u64) as usize
        };
        let (mut survived, mut refused, mut early) = (0, 0, 0);
        for round in 0..rounds {
            let mut stream = Vec::new();
            for _ in 0..1 + rand(6) {
                let first = [0x81, 0x81, 0x01, 0x00, 0x80, 0x82, 0x89, 0x8a][rand(8)];
                let len = [0, 1, 5, 125, 126, 300][rand(6)].max((first == 0x00) as usize);
                let text = ["a", "é", "日"][rand(3)].repeat(len);
                let mut cut = rand(len + 1); // may fall inside a character
                if first == 0x00 {
                    cut = cut.max(1); // empty, we refuse it and the reference doesn't
                }
                stream.extend(client(first, &text.as_bytes()[..cut]));
            }
            for _ in 0..rand(3) {
                let at = rand(stream.len());
                stream[at] = rand(256) as u8;
            }
            stream.truncate(stream.len() - rand(stream.len()) / 4);

            let (mut got, ok) = run(&stream, stream.len().max(1));
            let step = 1 + rand(40);
            assert_eq!(
                run(&stream, step),
                (got.clone(), ok),
                "round {round}, step {step}"
            );
            let (want, want_ok) = reference(&stream);
            if let Some(close) = got.iter().position(|m| m.starts_with("Close(")) {
                got.truncate(close);
                assert!(want.starts_with(&got), "round {round}: {got:?} vs {want:?}");
                continue;
            }
            // Both must accept or refuse the same streams, but may notice at different points. We refuse a
            // bad header before its payload; the reference refuses bad text before the message is
            // complete. So pings in the middle of a bad message are the only extra thing we may see.
            if !ok && wide_control_frame(&stream) {
                assert!(
                    want.starts_with(&got) || got.starts_with(&want),
                    "round {round}"
                );
                continue;
            }
            assert!(got.starts_with(&want), "round {round}: {got:?} vs {want:?}");
            let extra_ok = |m: &String| !want_ok && (m.starts_with("Ping(") || m == "Pong");
            assert!(
                got[want.len()..].iter().all(extra_ok),
                "round {round}: {got:?} vs {want:?}"
            );
            if ok && !want_ok {
                let mut decoder = Decoder::default();
                decoder.feed(&mut stream, |_| true);
                let (opcode, text) = decoder.message.expect("in the middle of a message");
                let bad = std::str::from_utf8(&text).is_err_and(|e| e.error_len().is_some());
                assert!(opcode == TEXT && bad, "round {round}");
            }
            early += (!ok && want_ok) as usize;
            *(if ok { &mut survived } else { &mut refused }) += 1;
        }
        assert!(survived > rounds / 10 && refused > rounds / 10); // both paths really ran
        assert!(
            early < refused / 2,
            "{early} of {refused} refused before the reference"
        );
    }

    #[test]
    fn protocol_violations_hang_up() {
        let unmasked = vec![0x81, 2, b'h', b'i'];
        let half = client(0x01, &vec![b'x'; MAX_FRAME / 2 + 1]);
        let too_long_in_total = [half, client(0x80, &vec![b'x'; MAX_FRAME / 2])].concat();
        for (what, bytes) in [
            ("unmasked", unmasked),
            ("reserved bit", client(0xc1, b"hi")),
            ("unknown opcode", client(0x83, b"hi")),
            ("unknown control opcode", client(0x8b, b"")),
            ("fragmented ping", client(0x09, b"")),
            ("long ping", client(0x89, &[0; 126])),
            ("nothing to continue", client(0x80, b"hi")),
            (
                "new message inside another",
                [client(0x01, b"a"), client(0x81, b"b")].concat(),
            ),
            ("invalid UTF-8", client(0x81, b"\xff")),
            (
                "invalid UTF-8 in pieces",
                [client(0x01, b"\xc3"), client(0x80, b"a")].concat(),
            ),
            (
                "empty piece in the middle",
                [client(0x01, b"a"), client(0x00, b"")].concat(),
            ),
            ("too long", client(0x81, &vec![b'x'; MAX_FRAME + 1])),
            ("too long in total", too_long_in_total),
        ] {
            for step in [1, bytes.len()] {
                let (got, ok) = run(&bytes, step);
                assert!(!ok && got.is_empty(), "{what}, split into {step}: {got:?}");
            }
        }
    }

    #[test]
    fn oversized_lengths_fail_before_the_payload_arrives() {
        let too_long = |n: u64| [&[0x81, 0xff][..], &n.to_be_bytes()].concat();
        for n in [MAX_FRAME as u64 + 1, 1 << 40, u64::MAX] {
            assert!(!run(&too_long(n), 1).1, "{n}");
        }
        assert!(run(&too_long(MAX_FRAME as u64), 1).1);
    }

    #[test]
    fn a_false_from_the_callback_stops_at_once() {
        let mut calls = 0;
        let mut two = [client(0x81, b"a"), client(0x81, b"b")].concat();
        assert!(!Decoder::default().feed(&mut two, |_| {
            calls += 1;
            false
        }));
        assert_eq!(calls, 1);
    }

    #[test]
    fn outgoing_frames() {
        let head = |n: usize| {
            let mut out = b"before".to_vec();
            put_json(&mut out, &"x".repeat(n - 2)); // the quotes make it n
            assert_eq!(&out[out.len() - n..][..2], b"\"x");
            out[6..out.len() - n].to_vec()
        };
        assert_eq!(head(125), [0x81, 125]);
        assert_eq!(head(126), [0x81, 126, 0, 126]);
        assert_eq!(head(65535), [0x81, 126, 0xff, 0xff]);
        assert_eq!(head(65536), [0x81, 127, 0, 0, 0, 0, 0, 1, 0, 0]);
        assert_eq!(pong(b"hi"), [0x8a, 2, b'h', b'i']);
        assert_eq!(close_reply(b""), EMPTY_CLOSE);
        assert_eq!(close_reply(b"\x03\xe8bye"), b"\x88\x05\x03\xe8bye");
        for bad in [&b"\x03"[..], b"\x03\xed", b"\x03\xe8\xff"] {
            assert_eq!(close_reply(bad), [0x88, 2, 0x03, 0xea]);
        }
    }
}
