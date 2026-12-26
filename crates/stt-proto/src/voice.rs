//! Client-side parser for `cloud/watch-agent`'s single-connection `/v1/voice`
//! WebSocket pipeline, without the network (`no_std`, zero heap).
//!
//! Server -> watch frames:
//! - TEXT JSON control messages:
//!   - `{"type":"transcript","text":"..."}`
//!   - `{"type":"answer","text":"..."}`
//!   - `{"type":"error","message":"..."}`
//!   - `{"type":"done"}`
//! - BINARY frames: raw 16 kHz mu-law audio chunks (<= 2048 B each), delivered
//!   directly as slices via [`Event::Audio`] without intermediate copying.

use heapless::String;

use crate::{Error, MAX_HEAD};

/// Selectable Deepgram Aura-2 English voices for Ask TTS replies.
///
/// Stored as a single `u8` in `WatchConfig` (v8). Unknown values fall back to
/// [`TtsVoice::Thalia`] (`aura-2-thalia-en`, the server default), so an older
/// or corrupt config byte never breaks speech synthesis.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[repr(u8)]
pub enum TtsVoice {
    /// Clear, energetic American English (female) — default.
    #[default]
    Thalia = 0,
    /// Confident, casual American English (male).
    Apollo = 1,
    /// Warm, friendly American English (female).
    Helena = 2,
    /// Deep, calm American English (male).
    Orion = 3,
    /// Clear British English (female).
    Pandora = 4,
    /// Deep British English (male).
    Draco = 5,
}

impl TtsVoice {
    /// Total number of voices in the picker (indices `0..COUNT`).
    pub const COUNT: usize = 6;

    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Decode a persisted byte or UI index; out-of-range values fall back to
    /// [`TtsVoice::Thalia`].
    pub const fn from_u8(b: u8) -> Self {
        match b {
            1 => Self::Apollo,
            2 => Self::Helena,
            3 => Self::Orion,
            4 => Self::Pandora,
            5 => Self::Draco,
            _ => Self::Thalia,
        }
    }

    /// Deepgram Aura-2 model identifier passed to `/v1/voice?voice=...` and
    /// `/v1/speak?model=...`.
    pub const fn model(self) -> &'static str {
        match self {
            Self::Thalia => "aura-2-thalia-en",
            Self::Apollo => "aura-2-apollo-en",
            Self::Helena => "aura-2-helena-en",
            Self::Orion => "aura-2-orion-en",
            Self::Pandora => "aura-2-pandora-en",
            Self::Draco => "aura-2-draco-en",
        }
    }

    /// Display name for the Settings VOICE tile.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Thalia => "Thalia",
            Self::Apollo => "Apollo",
            Self::Helena => "Helena",
            Self::Orion => "Orion",
            Self::Pandora => "Pandora",
            Self::Draco => "Draco",
        }
    }
}

/// Events produced by [`Reader::feed`].
#[derive(Debug, PartialEq, Eq)]
pub enum Event<'a> {
    /// WebSocket upgrade accepted (`HTTP/1.1 101`).
    Open,
    /// Server delivered the finalized STT transcript (stored in `reader.transcript()`).
    Transcript,
    /// Server delivered the assistant's text answer (stored in `reader.answer()`).
    Answer,
    /// Server delivered an error message (stored in `reader.error()`).
    Error,
    /// Chunk of raw 16 kHz mu-law audio from a binary WebSocket frame.
    Audio(&'a [u8]),
    /// Server signaled the end of the pipeline (`{"type":"done"}`).
    Done,
    /// Server sent a WebSocket Close frame (opcode 8).
    Closed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Text,
    Binary,
    Control,
}

#[derive(Clone, Copy)]
enum State {
    Head { seen: usize, line: usize, first: bool },
    Op,
    Len { kind: Kind, fin: bool },
    Ext { left: u8, len: u64, kind: Kind, fin: bool },
    Body { left: u64, kind: Kind, fin: bool },
    Closed,
}

const MAX_MSG_BUF: usize = 896;
const MAX_CMDS: usize = 256;

/// Incremental parser for `/v1/voice`.
/// - `T`: max transcript bytes kept.
/// - `A`: max answer bytes kept.
/// - `E`: max error message bytes kept.
pub struct Reader<const T: usize, const A: usize, const E: usize> {
    state: State,
    /// Tracks message kind across WebSocket continuation frames (opcode 0).
    msg_kind: Kind,
    status: [u8; 12],
    /// Accumulates one JSON text control message (always small: transcript/answer/done/error).
    msg: heapless::Vec<u8, MAX_MSG_BUF>,
    transcript: String<T>,
    answer: String<A>,
    cmds: String<MAX_CMDS>,
    error: String<E>,
    done: bool,
}

impl<const T: usize, const A: usize, const E: usize> Default for Reader<T, A, E> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const T: usize, const A: usize, const E: usize> Reader<T, A, E> {
    pub const fn new() -> Self {
        Self {
            state: State::Head { seen: 0, line: 0, first: true },
            msg_kind: Kind::Text,
            status: [0; 12],
            msg: heapless::Vec::new(),
            transcript: String::new(),
            answer: String::new(),
            cmds: String::new(),
            error: String::new(),
            done: false,
        }
    }

    pub fn open(&self) -> bool {
        !matches!(self.state, State::Head { .. })
    }

    pub fn done(&self) -> bool {
        self.done
    }

    pub fn closed(&self) -> bool {
        matches!(self.state, State::Closed)
    }

    pub fn transcript(&self) -> &str {
        &self.transcript
    }

    pub fn answer(&self) -> &str {
        &self.answer
    }

    pub fn cmds(&self) -> &str {
        &self.cmds
    }

    pub fn error(&self) -> &str {
        &self.error
    }

    /// Feeds bytes from the socket, invoking `on_event` for each parsed event.
    /// Binary audio payload bytes are passed directly as sub-slices of `input`.
    pub fn feed<'a>(
        &mut self,
        input: &'a [u8],
        mut on_event: impl FnMut(Event<'a>),
    ) -> Result<(), Error> {
        let mut i = 0;
        while i < input.len() {
            match self.state {
                // Fast path: deliver contiguous binary audio slices without per-byte overhead.
                State::Body { left, kind: Kind::Binary, fin } if left > 0 => {
                    let avail = input.len() - i;
                    let take = (left as usize).min(avail);
                    on_event(Event::Audio(&input[i..i + take]));
                    i += take;
                    let rem = left - take as u64;
                    self.state = if rem > 0 {
                        State::Body { left: rem, kind: Kind::Binary, fin }
                    } else {
                        State::Op
                    };
                }
                _ => {
                    let b = input[i];
                    i += 1;
                    self.step_byte(b, &mut on_event)?;
                }
            }
        }
        Ok(())
    }

    fn step_byte<'a>(
        &mut self,
        b: u8,
        on_event: &mut impl FnMut(Event<'a>),
    ) -> Result<(), Error> {
        self.state = match self.state {
            State::Head { seen, line, first } => {
                let next = self.head(b, seen, line, first)?;
                if matches!(next, State::Op) {
                    on_event(Event::Open);
                }
                next
            }
            State::Op => {
                let (fin, op) = (b & 0x80 != 0, b & 0x0F);
                match op {
                    _ if b & 0x70 != 0 => return Err(Error::Protocol),
                    0 => State::Len { kind: self.msg_kind, fin },
                    1 => {
                        self.msg_kind = Kind::Text;
                        self.msg.clear();
                        State::Len { kind: Kind::Text, fin }
                    }
                    2 => {
                        self.msg_kind = Kind::Binary;
                        State::Len { kind: Kind::Binary, fin }
                    }
                    8 => {
                        on_event(Event::Closed);
                        State::Closed
                    }
                    9 | 10 if fin => State::Len { kind: Kind::Control, fin },
                    _ => return Err(Error::Protocol),
                }
            }
            State::Len { kind, fin } => match b {
                126 if kind != Kind::Control => State::Ext { left: 2, len: 0, kind, fin },
                127 if kind != Kind::Control => State::Ext { left: 8, len: 0, kind, fin },
                0..=125 => self.finish_len(b as u64, kind, fin, on_event),
                _ => return Err(Error::Protocol),
            },
            State::Ext { left, len, kind, fin } => {
                let len = (len << 8) | b as u64;
                if left > 1 {
                    State::Ext { left: left - 1, len, kind, fin }
                } else {
                    self.finish_len(len, kind, fin, on_event)
                }
            }
            State::Body { left, kind, fin } => {
                if kind == Kind::Text {
                    let _ = self.msg.push(b);
                }
                let rem = left - 1;
                if rem > 0 {
                    State::Body { left: rem, kind, fin }
                } else {
                    if kind == Kind::Text && fin {
                        self.dispatch_text(on_event);
                    }
                    State::Op
                }
            }
            State::Closed => State::Closed,
        };
        Ok(())
    }

    fn finish_len<'a>(
        &mut self,
        len: u64,
        kind: Kind,
        fin: bool,
        on_event: &mut impl FnMut(Event<'a>),
    ) -> State {
        if len > 0 {
            return State::Body { left: len, kind, fin };
        }
        if kind == Kind::Text && fin {
            self.dispatch_text(on_event);
        }
        State::Op
    }

    fn dispatch_text<'a>(&mut self, on_event: &mut impl FnMut(Event<'a>)) {
        let mut kind = String::<16>::new();
        extract_json_string(&self.msg, b"\"type\":\"", &mut kind);
        match kind.as_str() {
            "transcript" => {
                self.transcript.clear();
                extract_json_string(&self.msg, b"\"text\":\"", &mut self.transcript);
                on_event(Event::Transcript);
            }
            "answer" => {
                self.answer.clear();
                self.cmds.clear();
                extract_json_string(&self.msg, b"\"text\":\"", &mut self.answer);
                extract_json_string(&self.msg, b"\"cmds\":\"", &mut self.cmds);
                on_event(Event::Answer);
            }
            "error" => {
                self.error.clear();
                extract_json_string(&self.msg, b"\"message\":\"", &mut self.error);
                on_event(Event::Error);
            }
            "done" => {
                self.done = true;
                on_event(Event::Done);
            }
            _ => {}
        }
        self.msg.clear();
    }

    fn head(&mut self, b: u8, seen: usize, line: usize, first: bool) -> Result<State, Error> {
        if seen >= MAX_HEAD {
            return Err(Error::Protocol);
        }
        if first && line < self.status.len() {
            self.status[line] = b;
        }
        Ok(match b {
            b'\n' if first => {
                let code = &self.status[9..12];
                if !self.status.starts_with(b"HTTP/1.")
                    || line < 12
                    || !code.iter().all(u8::is_ascii_digit)
                {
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

fn extract_json_string<const N: usize>(bytes: &[u8], key: &[u8], out: &mut String<N>) {
    let mut j = crate::Json::new();
    for &b in bytes {
        j.push(key, b, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    const HEAD: &[u8] =
        b"HTTP/1.1 101 Switching Protocols\r\nconnection: upgrade\r\nupgrade: websocket\r\n\r\n";

    fn frame_srv(op: u8, payload: &[u8]) -> Vec<u8> {
        let mut v = std::vec![op];
        if payload.len() < 126 {
            v.push(payload.len() as u8);
        } else {
            v.push(126);
            v.extend((payload.len() as u16).to_be_bytes());
        }
        v.extend(payload);
        v
    }

    fn full_session() -> Vec<u8> {
        [
            HEAD,
            &frame_srv(0x81, br#"{"type":"transcript","text":"What time is it?"}"#),
            &frame_srv(0x89, b"ping"),
            &frame_srv(
                0x81,
                br#"{"type":"answer","text":"It\u0027s 6:20 \"sharp\".","cmds":"T+600|Pasta"}"#,
            ),
            &frame_srv(0x82, &[0x11, 0x22, 0x33, 0x44]),
            &frame_srv(0x82, &[0x55; 200]),
            &frame_srv(0x81, br#"{"type":"done"}"#),
            &frame_srv(0x88, &[3, 232]),
        ]
        .concat()
    }

    #[test]
    fn parses_full_voice_pipeline_at_every_split() {
        let all = full_session();
        for cut in 0..=all.len() {
            let mut r = Reader::<128, 256, 96>::new();
            let mut events = Vec::new();
            let mut audio = Vec::new();
            let mut collect = |e: Event<'_>| match e {
                Event::Audio(chunk) => audio.extend_from_slice(chunk),
                Event::Open => events.push("open"),
                Event::Transcript => events.push("transcript"),
                Event::Answer => events.push("answer"),
                Event::Error => events.push("error"),
                Event::Done => events.push("done"),
                Event::Closed => events.push("closed"),
            };
            r.feed(&all[..cut], &mut collect).unwrap();
            r.feed(&all[cut..], &mut collect).unwrap();

            assert_eq!(events, ["open", "transcript", "answer", "done", "closed"], "cut {cut}");
            assert_eq!(r.transcript(), "What time is it?");
            assert_eq!(r.answer(), "It's 6:20 \"sharp\".");
            assert_eq!(r.cmds(), "T+600|Pasta");
            assert_eq!(audio.len(), 204);
            assert_eq!(&audio[..4], &[0x11, 0x22, 0x33, 0x44]);
            assert!(audio[4..].iter().all(|&b| b == 0x55));
            assert!(r.open() && r.done() && r.closed());
        }
    }

    #[test]
    fn handles_error_and_fragmented_frames() {
        let err_json = br#"{"type":"error","message":"Quota exceeded"}"#;
        let (a, b) = err_json.split_at(15);
        let wire = [HEAD, &frame_srv(0x01, a), &frame_srv(0x80, b)].concat();
        let mut r = Reader::<64, 64, 64>::new();
        let mut saw_err = false;
        r.feed(&wire, |e| {
            if e == Event::Error {
                saw_err = true;
            }
        })
        .unwrap();
        assert!(saw_err);
        assert_eq!(r.error(), "Quota exceeded");
    }

    #[test]
    fn refuses_bad_status_and_malformed_frames() {
        let mut r = Reader::<64, 64, 64>::new();
        assert_eq!(r.feed(b"HTTP/1.1 401 Unauthorized\r\n", |_| {}), Err(Error::Status(401)));
        let mut r2 = Reader::<64, 64, 64>::new();
        assert_eq!(r2.feed(&[HEAD, &[0x82, 0x84]].concat(), |_| {}), Err(Error::Protocol));
    }

    #[test]
    fn tts_voice_roundtrips_and_matches_server_regex() {
        assert_eq!(TtsVoice::default(), TtsVoice::Thalia);
        assert_eq!(TtsVoice::Thalia.model(), "aura-2-thalia-en");
        let mut models = std::vec::Vec::new();
        for idx in 0..TtsVoice::COUNT {
            let v = TtsVoice::from_u8(idx as u8);
            assert_eq!(v.as_u8(), idx as u8);
            let m = v.model();
            assert!((2..=48).contains(&m.len()), "model length: {m}");
            assert!(
                m.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                "invalid model chars: {m}"
            );
            assert!(!m.starts_with('-'));
            assert!(!v.name().is_empty());
            assert!(!models.contains(&m), "duplicate model: {m}");
            models.push(m);
        }
        // Unknown / corrupt values fall back safely to Thalia.
        assert_eq!(TtsVoice::from_u8(TtsVoice::COUNT as u8), TtsVoice::Thalia);
        assert_eq!(TtsVoice::from_u8(255), TtsVoice::Thalia);
    }
}
