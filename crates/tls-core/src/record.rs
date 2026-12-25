//! Reading the record headers of an inbound TLS stream.
//!
//! Two things the TLS library does not tell: that a record was too large for its
//! buffer (it reports a malformed record), and whether the server resumed a
//! session. The first shows in the headers, which are never encrypted. The
//! second shows in how much the server sent: a full handshake carries its
//! certificates.

/// Bytes of a record header: type, version (2), length (2).
const HEADER: usize = 5;

/// Follows a TLS stream without storing it. Feed it every byte that arrives.
#[derive(Debug, Default)]
pub struct Records {
    /// Position in the current header, or `HEADER` within a body.
    at: usize,
    /// Length of the current body, then what is left of it.
    left: u16,
    largest: u16,
    received: usize,
}

impl Records {
    pub const fn new() -> Self {
        Self {
            at: 0,
            left: 0,
            largest: 0,
            received: 0,
        }
    }

    /// Takes the next bytes of the stream, split anywhere.
    pub fn feed(&mut self, mut bytes: &[u8]) {
        self.received = self.received.saturating_add(bytes.len());
        while let Some((&byte, rest)) = bytes.split_first() {
            if self.at < HEADER {
                bytes = rest;
                match self.at {
                    3 => self.left = u16::from(byte) << 8,
                    4 => {
                        self.left |= u16::from(byte);
                        self.largest = self.largest.max(self.left);
                    }
                    _ => {}
                }
                self.at = self.at.saturating_add(1);
            } else {
                let body = usize::from(self.left).min(bytes.len());
                bytes = bytes.get(body..).unwrap_or(&[]);
                // `body` is at most `left`, so it fits.
                self.left = self.left.saturating_sub(body as u16);
            }
            if self.at == HEADER && self.left == 0 {
                self.at = 0;
            }
        }
    }

    /// The largest record length any header announced.
    pub fn largest(&self) -> usize {
        usize::from(self.largest)
    }

    /// All bytes so far.
    pub fn received(&self) -> usize {
        self.received
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(len: usize) -> Vec<u8> {
        // A body full of what could pass for headers.
        let mut r = vec![22, 3, 3, (len >> 8) as u8, len as u8];
        r.extend((0..len).map(|i| [23, 3, 3, 0xFF, 0xFF][i % 5]));
        r
    }

    #[test]
    fn finds_every_header_wherever_the_stream_is_split() {
        let stream = [record(90), record(0), record(1), record(4654), record(7)].concat();
        for step in [1, 2, 3, 4, 5, 6, 7, 64, 1000, stream.len()] {
            let mut r = Records::new();
            for part in stream.chunks(step) {
                r.feed(part);
            }
            assert_eq!(
                (r.largest(), r.received()),
                (4654, stream.len()),
                "step {step}"
            );
            assert_eq!(r.at, 0, "step {step}");
        }
        for split in 0..=200 {
            let mut r = Records::new();
            r.feed(&stream[..split]);
            r.feed(&stream[split..]);
            assert_eq!((r.largest(), r.at), (4654, 0), "split {split}");
        }
    }

    #[test]
    fn a_header_counts_before_its_body_arrives() {
        let mut r = Records::new();
        r.feed(&[23, 3, 3, 0x40]);
        assert_eq!(r.largest(), 0);
        r.feed(&[0x10]);
        assert_eq!(r.largest(), 0x4010);
    }
}
