//! The client side of Deepgram's streaming speech-to-text, without the network.
//!
//! [`frame`] wraps audio and control messages as WebSocket frames. [`Reader`] takes the
//! server's bytes as they arrive, however they are split, and collects the transcript.
//!
//! The server sends one JSON text message per finished phrase, a few hundred bytes to a
//! few KB (it lists every word again). Only the first `"transcript"` string of each
//! message is kept, so nothing needs to hold a whole message. `interim_results` must be
//! off, or phrases would repeat.
//!
//! Not handled, because a connection lasts one utterance: pings are not answered, and
//! `Sec-WebSocket-Accept` is not checked (TLS has already verified the server).

#![cfg_attr(not(test), no_std)]

pub mod adpcm;
pub mod chat;
pub mod voice;

use heapless::String;

pub const TEXT: u8 = 1;
pub const BINARY: u8 = 2;
/// A frame's header and mask are at most this much longer than its payload.
pub const FRAME_EXTRA: usize = 8;
pub(crate) const MAX_HEAD: usize = 4096;

/// Writes one masked frame. `None` if `out` is too small or `payload` is over 64 KB.
pub fn frame(opcode: u8, payload: &[u8], mask: [u8; 4], out: &mut [u8]) -> Option<usize> {
    let short = payload.len() < 126;
    let at = if short { 6 } else { 8 };
    let len = at + payload.len();
    if out.len() < len {
        return None;
    }
    out[0] = 0x80 | opcode;
    if short {
        out[1] = 0x80 | payload.len() as u8;
    } else {
        out[1] = 0x80 | 126;
        out[2..4].copy_from_slice(&u16::try_from(payload.len()).ok()?.to_be_bytes());
    }
    out[at - 4..at].copy_from_slice(&mask);
    for (i, (o, p)) in out[at..len].iter_mut().zip(payload).enumerate() {
        *o = p ^ mask[i % 4];
    }
    Some(len)
}

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Error {
    /// The upgrade was refused. 401 or 403: the key; 402: no credit.
    Status(u16),
    /// Not HTTP, or not a WebSocket frame a server may send.
    Protocol,
}

#[derive(Clone, Copy)]
enum State {
    /// `line`: bytes of the current header line, `status` parsed from the first one.
    Head { seen: usize, line: usize, first: bool },
    Op,
    Len { data: bool, fin: bool },
    Ext { left: u8, len: u64, data: bool, fin: bool },
    Body { left: u64, data: bool, fin: bool },
    Closed,
}

/// Reads the server's side, from the HTTP reply on. `N`: transcript bytes kept.
pub struct Reader<const N: usize> {
    state: State,
    status: [u8; 12],
    json: Json,
    text: String<N>,
}

impl<const N: usize> Default for Reader<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> Reader<N> {
    pub const fn new() -> Self {
        Self { state: State::Head { seen: 0, line: 0, first: true }, status: [0; 12], json: Json::new(), text: String::new() }
    }

    /// The server accepted the upgrade; audio may be sent.
    pub fn open(&self) -> bool {
        !matches!(self.state, State::Head { .. })
    }
    /// The server said it has sent everything.
    pub fn closed(&self) -> bool {
        matches!(self.state, State::Closed)
    }
    /// The phrases so far, joined by spaces, cut at `N` bytes.
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn feed(&mut self, input: &[u8]) -> Result<(), Error> {
        for &b in input {
            self.state = match self.state {
                State::Head { seen, line, first } => self.head(b, seen, line, first)?,
                State::Op => {
                    let (fin, op) = (b & 0x80 != 0, b & 0x0F);
                    match op {
                        _ if b & 0x70 != 0 => return Err(Error::Protocol),
                        0..=2 => State::Len { data: true, fin },
                        8 => State::Closed,
                        9 | 10 if fin => State::Len { data: false, fin },
                        _ => return Err(Error::Protocol),
                    }
                }
                // The top bit means masked, which servers must not do.
                State::Len { data, fin } => match b {
                    126 if data => State::Ext { left: 2, len: 0, data, fin },
                    127 if data => State::Ext { left: 8, len: 0, data, fin },
                    0..=125 => self.body(b as u64, data, fin),
                    _ => return Err(Error::Protocol),
                },
                State::Ext { left, len, data, fin } => {
                    let len = len << 8 | b as u64;
                    if left > 1 {
                        State::Ext { left: left - 1, len, data, fin }
                    } else {
                        self.body(len, data, fin)
                    }
                }
                State::Body { left, data, fin } => {
                    if data {
                        self.json.push(KEY, b, &mut self.text);
                    }
                    self.body(left - 1, data, fin)
                }
                State::Closed => State::Closed,
            };
        }
        Ok(())
    }

    fn body(&mut self, left: u64, data: bool, fin: bool) -> State {
        if left > 0 {
            return State::Body { left, data, fin };
        }
        if data && fin {
            self.json = Json::new(); // next message
        }
        State::Op
    }

    fn head(&mut self, b: u8, seen: usize, line: usize, first: bool) -> Result<State, Error> {
        if seen >= MAX_HEAD {
            return Err(Error::Protocol);
        }
        if first && line < self.status.len() {
            self.status[line] = b; // "HTTP/1.1 101"
        }
        Ok(match b {
            b'\n' if first => {
                let code = &self.status[9..12];
                if !self.status.starts_with(b"HTTP/1.") || line < 12 || !code.iter().all(u8::is_ascii_digit) {
                    return Err(Error::Protocol);
                }
                let code = code.iter().fold(0u16, |n, d| n * 10 + (d - b'0') as u16);
                if code != 101 {
                    return Err(Error::Status(code));
                }
                State::Head { seen: seen + 1, line: 0, first: false }
            }
            b'\n' if line == 0 => State::Op,
            b'\n' => State::Head { seen: seen + 1, line: 0, first },
            b'\r' => State::Head { seen: seen + 1, line, first },
            _ => State::Head { seen: seen + 1, line: line + 1, first },
        })
    }
}

const KEY: &[u8] = b"\"transcript\":\"";

/// Finds the first `"key":"..."` of a message and decodes the string. `key` is given with
/// its quotes and colon, up to the quote that opens the string.
pub(crate) enum Json {
    Seek(usize),
    /// `gap`: a space is due before the first character of this phrase.
    Text { utf8: u32, more: u8, gap: bool },
    Escape { gap: bool },
    Hex { left: u8, code: u16, high: u16, gap: bool },
    /// After the first half of a pair of `\uD8xx\uDCxx`.
    Pair { high: u16, slash: bool, gap: bool },
    Done,
}

impl Json {
    pub(crate) const fn new() -> Self {
        Json::Seek(0)
    }

    pub(crate) fn push<const N: usize>(&mut self, key: &[u8], b: u8, out: &mut String<N>) {
        *self = match *self {
            // Inside other strings a quote is escaped, so `key` cannot appear there.
            Json::Seek(n) if b == key[n] => {
                if n + 1 == key.len() {
                    Json::Text { utf8: 0, more: 0, gap: !out.is_empty() }
                } else {
                    Json::Seek(n + 1)
                }
            }
            Json::Seek(_) => Json::Seek((b == key[0]) as usize),
            Json::Text { utf8, more, gap } if more > 0 => {
                let utf8 = utf8 << 6 | (b & 0x3F) as u32;
                if more > 1 { Json::Text { utf8, more: more - 1, gap } } else { put(char::from_u32(utf8), gap, out) }
            }
            Json::Text { gap, .. } => match b {
                b'"' => Json::Done,
                b'\\' => Json::Escape { gap },
                0..=0x7F => put(Some(b as char), gap, out),
                0xF0.. => Json::Text { utf8: (b & 7) as u32, more: 3, gap },
                0xE0.. => Json::Text { utf8: (b & 15) as u32, more: 2, gap },
                _ => Json::Text { utf8: (b & 31) as u32, more: 1, gap },
            },
            Json::Escape { gap } => match b {
                b'u' => Json::Hex { left: 4, code: 0, high: 0, gap },
                b'n' | b't' | b'r' | b'b' | b'f' => put(Some(' '), gap, out),
                _ => put(Some(b as char), gap, out),
            },
            Json::Hex { left, code, high, gap } => {
                let code = code << 4 | (b as char).to_digit(16).unwrap_or(0) as u16;
                match (left, high, code) {
                    (2.., _, _) => Json::Hex { left: left - 1, code, high, gap },
                    (_, 0, 0xD800..=0xDBFF) => Json::Pair { high: code, slash: false, gap },
                    (_, 0, _) => put(char::from_u32(code as u32), gap, out),
                    _ => put(char::decode_utf16([high, code]).next().and_then(Result::ok), gap, out),
                }
            }
            Json::Pair { high, slash, gap } => match (slash, b) {
                (false, b'\\') => Json::Pair { high, slash: true, gap },
                (true, b'u') => Json::Hex { left: 4, code: 0, high, gap },
                _ => Json::Done, // not valid JSON
            },
            Json::Done => Json::Done,
        }
    }
}

fn put<const N: usize>(c: Option<char>, gap: bool, out: &mut String<N>) -> Json {
    let c = c.unwrap_or('?');
    // Stop at the first character that does not fit, instead of dropping some.
    if out.len() + c.len_utf8() + gap as usize > N {
        return Json::Done;
    }
    if gap {
        let _ = out.push(' ');
    }
    let _ = out.push(c);
    Json::Text { utf8: 0, more: 0, gap: false }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    const HEAD: &[u8] = b"HTTP/1.1 101 Switching Protocols\r\nconnection: upgrade\r\nupgrade: websocket\r\n\r\n";
    fn msg(op: u8, p: &[u8]) -> Vec<u8> {
        let mut v = std::vec![op];
        if p.len() < 126 { v.push(p.len() as u8) } else { v.push(126); v.extend((p.len() as u16).to_be_bytes()) }
        v.extend(p);
        v
    }
    /// The shape of a real reply (2026-12-25), words shortened.
    fn result(t: &str) -> Vec<u8> {
        msg(0x81, std::format!(r#"{{"type":"Results","channel_index":[0,1],"duration":2.24,"start":0.0,"is_final":true,"speech_final":true,"channel":{{"alternatives":[{{"transcript":"{t}","confidence":1.0,"words":[{{"word":"what","start":0.08,"end":0.24,"confidence":0.99,"punctuated_word":"What"}}]}}]}},"metadata":{{"request_id":"x"}}}}"#).as_bytes())
    }
    fn session() -> Vec<u8> {
        [HEAD, &result("What is it?"), &msg(0x89, b"hi"), &result(r#"Caf\u00e9 é \"ok\" \ud83d\ude00."#), &result(""), &msg(0x81, br#"{"type":"Metadata","sha256":"f1"}"#), &msg(0x88, &[3, 232])].concat()
    }
    const WANT: &str = "What is it? Café é \"ok\" 😀.";

    #[test]
    fn collects_phrases_at_every_split() {
        let all = session();
        for cut in 0..=all.len() {
            let mut r = Reader::<256>::new();
            r.feed(&all[..cut]).unwrap();
            r.feed(&all[cut..]).unwrap();
            assert_eq!((r.text(), r.open(), r.closed()), (WANT, true, true), "cut {cut}");
        }
        let mut r = Reader::<256>::new();
        all.iter().for_each(|b| r.feed(&[*b]).unwrap());
        assert_eq!(r.text(), WANT);
    }
    #[test]
    fn fragmented_message_and_overflow() {
        let m = result("one two");
        let (a, b) = m[4..].split_at(200);
        let mut r = Reader::<5>::new();
        r.feed(&[HEAD, &msg(0x01, a), &msg(0x80, b), &result("x")].concat()).unwrap();
        assert_eq!(r.text(), "one t"); // " x" no longer fits
    }
    #[test]
    fn refusals() {
        let e = |b: &[u8]| Reader::<64>::new().feed(b).unwrap_err();
        assert_eq!(e(b"HTTP/1.1 401 Unauthorized\r\n"), Error::Status(401));
        assert_eq!(e(b"<html>\n"), Error::Protocol);
        assert_eq!(e(b"HTTP/1.1 10\r\n"), Error::Protocol);
        assert_eq!(e(&[HEAD, &[0x81, 0x85]].concat()), Error::Protocol); // masked
        assert_eq!(e(&[HEAD, &[0xC1]].concat()), Error::Protocol); // reserved bit
        assert_eq!(e(&[HEAD, &[0x83]].concat()), Error::Protocol); // unknown opcode
        assert_eq!(e(&std::vec![b'a'; 5000]), Error::Protocol); // endless head
    }
    #[test]
    fn frames_out() {
        let mut o = [0; 1100];
        assert_eq!(frame(TEXT, b"Hello", [0x37, 0xfa, 0x21, 0x3d], &mut o), Some(11));
        assert_eq!(&o[..11], &[0x81, 0x85, 0x37, 0xfa, 0x21, 0x3d, 0x7f, 0x9f, 0x4d, 0x51, 0x58]); // RFC 6455 5.7
        assert_eq!(frame(BINARY, &[1; 1024], [0; 4], &mut o), Some(1024 + FRAME_EXTRA));
        assert_eq!(&o[..9], &[0x82, 0xFE, 4, 0, 0, 0, 0, 0, 1]);
        assert_eq!(frame(BINARY, &[1; 1094], [0; 4], &mut o), None);
    }
    #[test]
    fn survives_noise() {
        let (mut x, base) = (0x1234_5678u32, session());
        for _ in 0..50_000 {
            let mut v = base.clone();
            for _ in 0..3 {
                x ^= x << 13; x ^= x >> 17; x ^= x << 5;
                let i = x as usize % v.len();
                v[i] = (x >> 24) as u8;
            }
            let _ = Reader::<64>::new().feed(&v);
        }
    }
}
