//! HTTP/1.1 client framing for the on-watch HTTPS client.
//!
//! Pure logic, `no_std`, no dependencies, no heap: [`write_head`] builds a
//! request head, [`Parser`] takes a response apart as its bytes arrive, and
//! [`utc`] turns NTP time into the calendar date that certificate checks need.
//! The socket, TLS and timeouts live in the firmware, which cannot be built on
//! the host; everything that can be got wrong about the bytes lives here,
//! where it can be tested.
//!
//! Why not an existing crate: one request per connection needs little of HTTP,
//! and the usual `no_std` parser, `httparse`, wants the whole head in one
//! buffer. With one TLS connection already costing 24-37 KB of heap, this
//! parser instead reads a byte at a time and keeps only the status and the
//! framing.
//!
//! **Adversarial input.** The server is authenticated by TLS, but its bytes are
//! still not trusted. No input panics, every number is range-checked, every
//! part that could go on forever has a limit, and anything ambiguous about
//! where the body ends is an error, not a guess. Clippy denies indexing,
//! unwrapping and unchecked arithmetic outside the tests to keep it that way.
//!
//! # Reading a response
//!
//! Call [`Parser::feed`] until it returns [`Step::More`] or [`Step::Done`],
//! even when no input is left: `Done` often needs no further byte.
//!
//! ```
//! use https_proto::{ParseError, Parser, Step};
//!
//! /// `reads` stands for the socket; it ends when the peer closes.
//! fn receive(reads: &[&[u8]]) -> Result<(u16, usize), ParseError> {
//!     let mut parser = Parser::new();
//!     let (mut status, mut body_len) = (0, 0);
//!     for mut input in reads.iter().copied() {
//!         loop {
//!             let (used, step) = parser.feed(input)?;
//!             input = &input[used..];
//!             match step {
//!                 Step::More => break, // read again
//!                 Step::Head(head) => status = head.status,
//!                 Step::Body(part) => body_len += part.len(),
//!                 Step::Done => return Ok((status, body_len)),
//!             }
//!         }
//!     }
//!     parser.finish()?; // closed: was that the end, or a loss?
//!     Ok((status, body_len))
//! }
//!
//! let reads: [&[u8]; 2] = [b"HTTP/1.1 200 OK\r\nContent-Le", b"ngth: 2\r\n\r\nhi"];
//! assert_eq!(receive(&reads), Ok((200, 2)));
//! assert_eq!(receive(&reads[..1]), Err(ParseError::Truncated));
//! ```
//!
//! # Not supported
//!
//! - **`HEAD` requests.** Their replies look like any other but have no body,
//!   and the parser is not told about the request. A declared length then ends
//!   as [`ParseError::Truncated`].
//! - **`CONNECT` and protocol upgrades** (WebSocket): what follows such a reply
//!   is not HTTP.
//! - **More than one response per connection.** Every request says
//!   `Connection: close`.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(
        clippy::arithmetic_side_effects,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::unwrap_used
    )
)]

mod request;
mod response;
pub mod utc;

pub use request::{HeadError, Request, write_head, write_head_keep_alive};
pub use response::{
    Head, MAX_CHUNK_DIGITS, MAX_CHUNK_LINE, MAX_HEAD, MAX_LINE, MAX_TRAILER, ParseError, Parser,
    Step,
};
