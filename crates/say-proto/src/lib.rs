//! Spoken messages between watches, without the radio.
//!
//! A message is broadcast, so nobody confirms it. The sender therefore repeats every frame a
//! few times, and the receiver shows only the first copy ([`Repeats`]). One frame holds
//! [`FRAME`] bytes of text; a longer message becomes several, numbered ones ([`parts`]).

#![cfg_attr(not(test), no_std)]

use core::fmt::Write;
use heapless::String;

/// Bytes of text in one frame, and in one card of the notification shade.
pub const FRAME: usize = 96;
/// What is left of it after `(1/3) `.
const NUMBERED: usize = FRAME - 6;
/// A copy arriving later than this is a new message. Sending all copies takes up to 11 s.
const WINDOW_MS: u64 = 15_000;

/// The frames of a message. Cut between words, and numbered if there is more than one. The
/// end of a text of more than nine frames is lost.
pub fn parts(text: &str) -> impl Iterator<Item = String<FRAME>> + '_ {
    let text = text.trim();
    let whole = text.len() <= FRAME;
    let total = if whole { 1 } else { pieces(text).count().min(9) };
    let single = Some(text).filter(|t| whole && !t.is_empty());
    let several = Some(text).filter(|_| !whole).into_iter().flat_map(pieces).take(9).enumerate();
    single.into_iter().map(|t| (0, t)).chain(several).map(move |(i, piece)| {
        let mut out = String::new();
        if total > 1 {
            let _ = write!(out, "({}/{total}) ", i + 1);
        }
        let _ = out.push_str(piece); // fits, by NUMBERED
        out
    })
}

fn pieces(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = text;
    core::iter::from_fn(move || {
        rest = rest.trim_start();
        if rest.is_empty() {
            return None;
        }
        let mut end = rest.len().min(NUMBERED);
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        if end < rest.len() && !rest[end..].starts_with(' ') {
            end = rest[..end].rfind(' ').unwrap_or(end);
        }
        let (piece, after) = rest.split_at(end);
        rest = after;
        Some(piece.trim_end())
    })
}

/// The latest frames received, to recognise copies.
#[derive(Default)]
pub struct Repeats {
    seen: [Option<(u8, u32, u64)>; 8],
    next: usize,
}

impl Repeats {
    /// Whether this frame from watch `from` has not been seen lately; remembers it.
    pub fn is_new(&mut self, from: u8, text: &str, now_ms: u64) -> bool {
        let hash = text.bytes().fold(0x811C_9DC5u32, |h, b| (h ^ b as u32).wrapping_mul(0x0100_0193));
        let copy = |&(id, h, at): &(u8, u32, u64)| id == from && h == hash && now_ms.saturating_sub(at) < WINDOW_MS;
        if self.seen.iter().flatten().any(copy) {
            return false;
        }
        self.seen[self.next] = Some((from, hash, now_ms));
        self.next = (self.next + 1) % self.seen.len();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(text: &str) -> Vec<std::string::String> {
        parts(text).map(|p| p.as_str().into()).collect()
    }

    #[test]
    fn short_messages_stay_whole() {
        assert_eq!(all(" Dinner is ready. "), ["Dinner is ready."]);
        assert_eq!(all(&"x".repeat(FRAME)), ["x".repeat(FRAME)]);
        assert!(all("  ").is_empty());
    }

    #[test]
    fn long_messages_lose_nothing() {
        for word in ["word", "é", "unbreakable-unbreakable"] {
            let text = vec![word; 60].join(" ")[..].to_string();
            let sent = all(&text);
            let n = sent.len();
            assert!(n > 1 || text.len() <= FRAME);
            let mut back = Vec::new();
            for (i, p) in sent.iter().enumerate() {
                assert!(p.len() <= FRAME);
                back.push(p.strip_prefix(&format!("({}/{n}) ", i + 1)).expect("numbered"));
            }
            if n < 9 {
                assert_eq!(back.join(" "), text);
            }
        }
        // No spaces at all, and a cut that would land inside a character.
        assert_eq!(all(&"é".repeat(60)).len(), 2);
    }

    #[test]
    fn copies_are_dropped_and_new_messages_are_not() {
        let mut r = Repeats::default();
        assert!(r.is_new(1, "(1/2) a", 0) && r.is_new(1, "(2/2) b", 1));
        assert!(!r.is_new(1, "(1/2) a", 9_000) && !r.is_new(1, "(2/2) b", 9_001));
        assert!(r.is_new(2, "(1/2) a", 9_002)); // someone else
        assert!(r.is_new(1, "(1/2) a", WINDOW_MS)); // said again
    }
}
