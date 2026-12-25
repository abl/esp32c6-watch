//! Incremental response parser: a state machine over single bytes.
//!
//! Nothing is buffered. Header names are compared as they arrive, values are
//! folded into a number or a match position, and body bytes are handed back as
//! slices of the caller's own input. Where a read happens to end therefore
//! cannot matter, and a head may be far larger than the memory spent on it.
//!
//! Where RFC 9112 leaves a choice:
//! - **Bare LF** is refused as a line ending everywhere. The RFC lets a
//!   recipient accept it in a head but not in chunk framing; one strict rule is
//!   easier to trust, and real servers send CR LF.
//! - **The space after the status code** may be missing if the reason is too;
//!   some servers do that. Codes 600-999 are passed on, below 100 refused.
//! - **`Transfer-Encoding`** must be the single coding `chunked`, in any case
//!   (codings are case-insensitive), at most once, and not in HTTP/1.0, which
//!   does not have it.
//! - **A `Content-Length` list** (`5, 5`) is refused; only repeated lines with
//!   the same value are accepted.
//! - **Blanks after a chunk size** are accepted: some servers pad with them.
//! - **Trailers** must be well formed but are dropped, framing names included.

use crate::request::is_token_byte;

// The limits bound time and radio traffic, not memory: nothing below is stored.

/// Longest status, header or trailer line, CR LF included. More than three times
/// the LLM gateway's whole head, which leaves room for long cookies and policies.
pub const MAX_LINE: u16 = 2048;
/// Most bytes before the body, over **all** heads of one response, so endless
/// `100 Continue`s end too. The LLM gateway sends about 600 bytes and CDNs send
/// more; 16 KB is also the default limit of Node.js.
pub const MAX_HEAD: u16 = 16 * 1024;
/// Most bytes of trailers after the last chunk, final empty line included.
/// Separate from [`MAX_HEAD`], so a large head cannot make a trailer fail.
pub const MAX_TRAILER: u16 = 2048;
/// Longest chunk-size line, CR LF included. Extensions are ignored and hardly
/// used, but a server could hide endless data in them.
pub const MAX_CHUNK_LINE: u16 = 256;
/// Most digits in a chunk size, leading zeros included. Allows just under
/// 4 GiB, more than the watch could ever receive, and some zero padding.
pub const MAX_CHUNK_DIGITS: u8 = 8;

/// The final response head. Interim (1xx) heads are never reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Head {
    /// 200-999.
    pub status: u16,
    /// The declared `Content-Length`. A claim by the server: check it before
    /// reserving memory. With status 304 it describes a body that is not sent.
    pub content_length: Option<u64>,
}

/// What a call to [`Parser::feed`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step<'a> {
    /// All input was consumed; more is needed.
    More,
    /// The head is complete. Comes once, before any body.
    Head(Head),
    /// The next part of the body, never empty.
    Body(&'a [u8]),
    /// The response is complete. Input after it was not consumed.
    Done,
}

/// Why a response was refused. Permanent: the connection is of no more use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    /// Not an HTTP/1.0 or HTTP/1.1 status line.
    BadStatusLine,
    /// A malformed or folded header or trailer, or a `Transfer-Encoding` other
    /// than `chunked`.
    BadHeader,
    /// [`MAX_LINE`], [`MAX_HEAD`] or [`MAX_TRAILER`] was exceeded.
    HeadTooLarge,
    /// Malformed chunk framing, or [`MAX_CHUNK_DIGITS`] or [`MAX_CHUNK_LINE`]
    /// was exceeded.
    BadChunk,
    /// `Content-Length` is not a number below 2^64, was given with different
    /// values, or together with `Transfer-Encoding`.
    BadLength,
    /// The peer closed before the response was complete.
    Truncated,
}

/// Parses one response. See the crate docs for the loop around it.
#[derive(Debug)]
pub struct Parser {
    state: State,
    /// Bytes left of the body or the chunk; also the chunk size being read.
    remaining: u64,
    content_length: Option<u64>,
    /// Bytes left of `MAX_HEAD`, later of `MAX_TRAILER`.
    budget: u16,
    /// Bytes of the current line so far.
    line: u16,
    status: u16,
    http_1_0: bool,
    chunked: bool,
    in_trailer: bool,
}

/// What the next byte must be. `...Lf` states have seen a CR.
#[derive(Debug, Clone, Copy)]
enum State {
    /// Within [`VERSION`]; the number of bytes matched.
    Version(u8),
    MinorVersion,
    BeforeStatus,
    /// The number of digits seen.
    Status(u8),
    AfterStatus,
    Reason,
    StatusLf,

    /// Start of a header or trailer line, or of the empty line at the end.
    LineStart,
    Name(Name),
    Value(Value),
    ValueLf,
    EndLf,

    /// The number of digits seen.
    ChunkSize(u8),
    ChunkBlank,
    ChunkExtension,
    ChunkSizeLf,
    ChunkData,
    ChunkDataCr,
    ChunkDataLf,

    /// A body of declared length.
    Fixed,
    /// A body that ends when the peer closes.
    UntilClose,

    Done,
    Failed(ParseError),
}

const VERSION: &[u8] = b"HTTP/1.";
const CONTENT_LENGTH: &[u8] = b"content-length";
const TRANSFER_ENCODING: &[u8] = b"transfer-encoding";
const CHUNKED: &[u8] = b"chunked";

/// A header name so far: its length, and which known names it still matches.
#[derive(Debug, Clone, Copy)]
struct Name {
    /// Saturates, far above the length of any known name.
    len: u8,
    content_length: bool,
    transfer_encoding: bool,
}

impl Name {
    const EMPTY: Self = Self {
        len: 0,
        content_length: true,
        transfer_encoding: true,
    };

    fn push(self, b: u8) -> Self {
        Self {
            len: self.len.saturating_add(1),
            content_length: self.content_length && matches_at(CONTENT_LENGTH, self.len, b),
            transfer_encoding: self.transfer_encoding && matches_at(TRANSFER_ENCODING, self.len, b),
        }
    }

    /// The start of the value that belongs to this name.
    fn value(self) -> Value {
        let len = usize::from(self.len);
        if self.content_length && len == CONTENT_LENGTH.len() {
            Value::ContentLength {
                value: None,
                ended: false,
            }
        } else if self.transfer_encoding && len == TRANSFER_ENCODING.len() {
            Value::TransferEncoding {
                matched: 0,
                ended: false,
            }
        } else {
            Value::Ignored
        }
    }
}

/// A header value so far. `ended` means a blank was seen after it, so only
/// blanks may follow.
#[derive(Debug, Clone, Copy)]
enum Value {
    Ignored,
    ContentLength {
        value: Option<u64>,
        ended: bool,
    },
    /// `matched` counts the bytes of [`CHUNKED`] seen.
    TransferEncoding {
        matched: u8,
        ended: bool,
    },
}

impl Value {
    fn push(self, b: u8) -> Result<Self, ParseError> {
        if !is_text(b) {
            return Err(ParseError::BadHeader);
        }
        let blank = is_blank(b);
        Ok(match self {
            Self::Ignored => self,
            Self::ContentLength { value, .. } if blank => Self::ContentLength {
                value,
                ended: value.is_some(),
            },
            Self::ContentLength {
                value,
                ended: false,
            } => {
                let digit = digit(b, 10).ok_or(ParseError::BadLength)?;
                let value = append(value.unwrap_or(0), 10, digit).ok_or(ParseError::BadLength)?;
                Self::ContentLength {
                    value: Some(value),
                    ended: false,
                }
            }
            Self::ContentLength { ended: true, .. } => return Err(ParseError::BadLength),
            Self::TransferEncoding { matched, .. } if blank => Self::TransferEncoding {
                matched,
                ended: matched > 0,
            },
            Self::TransferEncoding {
                matched,
                ended: false,
            } if matches_at(CHUNKED, matched, b) => Self::TransferEncoding {
                matched: matched.saturating_add(1),
                ended: false,
            },
            Self::TransferEncoding { .. } => return Err(ParseError::BadHeader),
        })
    }
}

impl Default for Parser {
    fn default() -> Self {
        Self::new()
    }
}

impl Parser {
    /// A parser at the start of a response.
    pub const fn new() -> Self {
        Self {
            state: State::Version(0),
            remaining: 0,
            content_length: None,
            budget: MAX_HEAD,
            line: 0,
            status: 0,
            http_1_0: false,
            chunked: false,
            in_trailer: false,
        }
    }

    /// Consumes a prefix of `input` and returns its length with what it held.
    ///
    /// Call again with the rest, **even if that is empty**, until the step is
    /// [`Step::More`] or [`Step::Done`]. Every other step has consumed at least
    /// one byte, so such a loop always ends. Once this has failed, it returns
    /// the same error forever.
    ///
    /// The body as a whole is not limited; that is for the caller to do.
    pub fn feed<'a>(&mut self, input: &'a [u8]) -> Result<(usize, Step<'a>), ParseError> {
        let mut rest = input;
        let step = loop {
            match self.state {
                State::Failed(e) => return Err(e),
                State::Done => break Step::Done,
                _ => {}
            }
            let Some((&b, tail)) = rest.split_first() else {
                break Step::More;
            };
            let head = match self.state {
                State::Fixed | State::ChunkData | State::UntilClose => {
                    let body;
                    (body, rest) = self.take_body(rest);
                    break Step::Body(body);
                }
                State::ChunkSize(_)
                | State::ChunkBlank
                | State::ChunkExtension
                | State::ChunkSizeLf
                | State::ChunkDataCr
                | State::ChunkDataLf => self.chunk_byte(b).map(|()| None),
                _ => self.head_byte(b),
            };
            rest = tail;
            match head {
                Ok(None) => {}
                Ok(Some(head)) => break Step::Head(head),
                Err(e) => return Err(self.fail(e)),
            }
        };
        Ok((input.len().saturating_sub(rest.len()), step))
    }

    /// The peer closed the connection. `Ok` if the response was complete, or
    /// had no declared length, so that closing is how it ends.
    ///
    /// In the second case nothing in HTTP tells the end from a loss. Call this
    /// only after a proper TLS `close_notify`; treat a connection that just
    /// broke off as an error, or an attacker who cuts it can shorten the body
    /// unnoticed.
    pub fn finish(&mut self) -> Result<(), ParseError> {
        match self.state {
            State::Done => Ok(()),
            State::UntilClose => {
                self.state = State::Done;
                Ok(())
            }
            State::Failed(e) => Err(e),
            _ => Err(self.fail(ParseError::Truncated)),
        }
    }

    fn fail(&mut self, e: ParseError) -> ParseError {
        self.state = State::Failed(e);
        e
    }

    /// Splits `rest` into the body bytes at its start and what follows them.
    fn take_body<'a>(&mut self, rest: &'a [u8]) -> (&'a [u8], &'a [u8]) {
        if matches!(self.state, State::UntilClose) {
            return (rest, &[]);
        }
        let len = usize::try_from(self.remaining).unwrap_or(usize::MAX);
        let (body, tail) = rest.split_at_checked(len).unwrap_or((rest, &[]));
        self.remaining = self.remaining.saturating_sub(body.len() as u64);
        if self.remaining == 0 {
            self.state = match self.state {
                State::ChunkData => State::ChunkDataCr,
                _ => State::Done,
            };
        }
        (body, tail)
    }

    /// One byte of a status line, header or trailer. Returns the head when `b`
    /// completes the final one.
    fn head_byte(&mut self, b: u8) -> Result<Option<Head>, ParseError> {
        self.budget = self.budget.checked_sub(1).ok_or(ParseError::HeadTooLarge)?;
        self.count_line_byte(MAX_LINE, ParseError::HeadTooLarge)?;

        self.state = match self.state {
            State::Version(n) if VERSION.get(usize::from(n)) == Some(&b) => {
                let n = n.saturating_add(1);
                if usize::from(n) == VERSION.len() {
                    State::MinorVersion
                } else {
                    State::Version(n)
                }
            }
            State::MinorVersion if matches!(b, b'0' | b'1') => {
                self.http_1_0 = b == b'0';
                State::BeforeStatus
            }
            State::BeforeStatus if b == b' ' => {
                self.status = 0;
                State::Status(0)
            }
            State::Status(n) if b.is_ascii_digit() && (n, b) != (0, b'0') => {
                let digit = u16::from(b.saturating_sub(b'0'));
                self.status = self.status.saturating_mul(10).saturating_add(digit);
                if n == 2 {
                    State::AfterStatus
                } else {
                    State::Status(n.saturating_add(1))
                }
            }
            State::AfterStatus if b == b' ' => State::Reason,
            State::Reason if is_text(b) => State::Reason,
            State::AfterStatus | State::Reason if b == b'\r' => State::StatusLf,
            State::StatusLf if b == b'\n' => self.next_line(),
            State::Version(_)
            | State::MinorVersion
            | State::BeforeStatus
            | State::Status(_)
            | State::AfterStatus
            | State::Reason
            | State::StatusLf => return Err(ParseError::BadStatusLine),

            // A folded line starts with a blank, which no name may contain.
            State::LineStart if b == b'\r' => State::EndLf,
            State::LineStart if is_token_byte(b) => State::Name(Name::EMPTY.push(b)),
            State::Name(name) if is_token_byte(b) => State::Name(name.push(b)),
            State::Name(_) if b == b':' && self.in_trailer => State::Value(Value::Ignored),
            State::Name(name) if b == b':' => State::Value(name.value()),
            State::Value(value) if b == b'\r' => {
                self.accept(value)?;
                State::ValueLf
            }
            State::Value(value) => State::Value(value.push(b)?),
            State::ValueLf if b == b'\n' => self.next_line(),
            State::EndLf if b == b'\n' && self.in_trailer => State::Done,
            State::EndLf if b == b'\n' => return self.end_of_head(),
            _ => return Err(ParseError::BadHeader),
        };
        Ok(None)
    }

    fn next_line(&mut self) -> State {
        self.line = 0;
        State::LineStart
    }

    fn count_line_byte(&mut self, max: u16, e: ParseError) -> Result<(), ParseError> {
        if self.line >= max {
            return Err(e);
        }
        self.line = self.line.saturating_add(1);
        Ok(())
    }

    /// Takes over a complete header value.
    fn accept(&mut self, value: Value) -> Result<(), ParseError> {
        match value {
            Value::Ignored => {}
            Value::ContentLength { value, .. } => {
                let new = value.ok_or(ParseError::BadLength)?;
                if self.chunked || self.content_length.is_some_and(|old| old != new) {
                    return Err(ParseError::BadLength);
                }
                self.content_length = Some(new);
            }
            Value::TransferEncoding { matched, .. } => {
                if usize::from(matched) != CHUNKED.len() || self.chunked {
                    return Err(ParseError::BadHeader);
                }
                if self.content_length.is_some() {
                    return Err(ParseError::BadLength);
                }
                self.chunked = true;
            }
        }
        Ok(())
    }

    /// After the empty line: decides how the body is framed.
    fn end_of_head(&mut self) -> Result<Option<Head>, ParseError> {
        if self.chunked && self.http_1_0 {
            return Err(ParseError::BadHeader);
        }
        self.line = 0;
        if self.status < 200 {
            // Interim. Its headers say nothing about the final response, but
            // its size stays charged to the budget.
            self.content_length = None;
            self.chunked = false;
            self.state = State::Version(0);
            return Ok(None);
        }
        self.state = match (self.status, self.content_length) {
            (204 | 304, _) | (_, Some(0)) => State::Done,
            _ if self.chunked => State::ChunkSize(0),
            (_, Some(len)) => {
                self.remaining = len;
                State::Fixed
            }
            (_, None) => State::UntilClose,
        };
        Ok(Some(Head {
            status: self.status,
            content_length: self.content_length,
        }))
    }

    /// One byte of chunk framing.
    fn chunk_byte(&mut self, b: u8) -> Result<(), ParseError> {
        self.count_line_byte(MAX_CHUNK_LINE, ParseError::BadChunk)?;

        self.state = match self.state {
            State::ChunkSize(n) if b.is_ascii_hexdigit() && n < MAX_CHUNK_DIGITS => {
                let digit = digit(b, 16).ok_or(ParseError::BadChunk)?;
                self.remaining = append(self.remaining, 16, digit).ok_or(ParseError::BadChunk)?;
                State::ChunkSize(n.saturating_add(1))
            }
            // Everything below needs at least one digit.
            State::ChunkSize(0) => return Err(ParseError::BadChunk),
            State::ChunkSize(_) | State::ChunkBlank if is_blank(b) => State::ChunkBlank,
            State::ChunkSize(_) | State::ChunkBlank if b == b';' => State::ChunkExtension,
            State::ChunkExtension if is_text(b) => State::ChunkExtension,
            State::ChunkSize(_) | State::ChunkBlank | State::ChunkExtension if b == b'\r' => {
                State::ChunkSizeLf
            }
            State::ChunkSizeLf if b == b'\n' => {
                self.line = 0;
                if self.remaining == 0 {
                    self.in_trailer = true;
                    self.budget = MAX_TRAILER;
                    State::LineStart
                } else {
                    State::ChunkData
                }
            }
            State::ChunkDataCr if b == b'\r' => State::ChunkDataLf,
            State::ChunkDataLf if b == b'\n' => {
                self.line = 0;
                State::ChunkSize(0)
            }
            _ => return Err(ParseError::BadChunk),
        };
        Ok(())
    }
}

/// Is `b`, in any case, the byte at `at` of the lower-case `word`?
fn matches_at(word: &[u8], at: u8, b: u8) -> bool {
    word.get(usize::from(at)) == Some(&b.to_ascii_lowercase())
}

fn digit(b: u8, radix: u32) -> Option<u64> {
    char::from(b).to_digit(radix).map(u64::from)
}

/// `value` with one more digit, unless that overflows.
fn append(value: u64, radix: u64, digit: u64) -> Option<u64> {
    value.checked_mul(radix)?.checked_add(digit)
}

fn is_blank(b: u8) -> bool {
    matches!(b, b' ' | b'\t')
}

/// May `b` appear in a value, a reason or a chunk extension? Everything but
/// control characters; bytes from 0x80 are obsolete but still seen.
fn is_text(b: u8) -> bool {
    b == b'\t' || !b.is_ascii_control()
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- Harness ---------------------------------------------------------

    /// How a response ended.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum End {
        /// The parser said `Done`.
        Complete,
        /// The peer closed and `finish` accepted it.
        Closed,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Outcome {
        heads: Vec<Head>,
        body: Vec<u8>,
        /// Bytes consumed. Zero on error: how far a caller got is not defined.
        consumed: usize,
        end: Result<End, ParseError>,
    }

    /// Runs the documented caller loop over `pieces` as separate reads, then
    /// closes. Asserts the promises every call makes, so each test and every
    /// fuzz case checks them.
    fn run<'a>(pieces: impl IntoIterator<Item = &'a [u8]>) -> Outcome {
        let mut p = Parser::new();
        let mut out = Outcome {
            heads: vec![],
            body: vec![],
            consumed: 0,
            end: Ok(End::Closed),
        };
        for mut rest in pieces {
            loop {
                let (n, step) = match p.feed(rest) {
                    Ok(ok) => ok,
                    Err(e) => return failed(p, out, e),
                };
                assert!(n <= rest.len(), "consumed more than it was given");
                let (used, unused) = rest.split_at(n);
                rest = unused;
                out.consumed += n;
                match step {
                    Step::More => {
                        assert!(rest.is_empty(), "More with input left");
                        break;
                    }
                    Step::Head(h) => {
                        assert!(n > 0, "Head without progress");
                        assert!(out.heads.is_empty() && out.body.is_empty(), "late Head");
                        out.heads.push(h);
                    }
                    Step::Body(b) => {
                        assert!(!b.is_empty() && !out.heads.is_empty());
                        // The very bytes of the input, up to what was consumed.
                        assert_eq!(b.as_ptr_range().end, used.as_ptr_range().end);
                        assert!(b.len() <= used.len());
                        out.body.extend_from_slice(b);
                    }
                    Step::Done => {
                        assert_eq!(out.heads.len(), 1);
                        assert_eq!(p.feed(b"HTTP/1.1 "), Ok((0, Step::Done)));
                        assert_eq!(p.finish(), Ok(()));
                        out.end = Ok(End::Complete);
                        return out;
                    }
                }
            }
        }
        if let Err(e) = p.finish() {
            return failed(p, out, e);
        }
        assert_eq!(p.finish(), Ok(()));
        assert_eq!(p.feed(b"late"), Ok((0, Step::Done)));
        out
    }

    /// After an error every further call must repeat it.
    fn failed(mut p: Parser, mut out: Outcome, e: ParseError) -> Outcome {
        assert_eq!(p.feed(b""), Err(e));
        assert_eq!(p.feed(b"HTTP/1.1 200 OK\r\n\r\n"), Err(e));
        assert_eq!(p.finish(), Err(e));
        out.consumed = 0;
        out.end = Err(e);
        out
    }

    fn whole(input: &[u8]) -> Outcome {
        run([input])
    }

    /// Runs `input` whole, split in two at every position, and byte by byte.
    /// All must agree.
    fn every_split(input: &[u8]) -> Outcome {
        let want = whole(input);
        for at in 0..=input.len() {
            let (a, b) = input.split_at(at);
            assert_eq!(run([a, b]), want, "split at {at}: {}", input.escape_ascii());
        }
        assert_eq!(
            run(input.chunks(1)),
            want,
            "byte by byte: {}",
            input.escape_ascii()
        );
        want
    }

    fn err(input: &[u8]) -> ParseError {
        match every_split(input).end {
            Err(e) => e,
            Ok(end) => panic!("accepted ({end:?}): {}", input.escape_ascii()),
        }
    }

    // --- Fixtures --------------------------------------------------------

    struct Fixture {
        name: &'static str,
        raw: Vec<u8>,
        status: u16,
        content_length: Option<u64>,
        body: Vec<u8>,
        end: End,
        /// Length of everything before the body, interim responses included.
        head_len: usize,
    }

    fn fixtures() -> Vec<Fixture> {
        let mut all = vec![];
        let mut add = |name, head: &str, framed: &str, status, content_length, body: &str, end| {
            all.push(Fixture {
                name,
                raw: format!("{head}{framed}").into_bytes(),
                status,
                content_length,
                body: body.as_bytes().to_vec(),
                end,
                head_len: head.len(),
            });
        };
        let ok = "HTTP/1.1 200 OK\r\n";
        let chunked = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
        use End::*;

        add(
            "content-length",
            &format!("{ok}Content-Length: 5\r\n\r\n"),
            "hello",
            200,
            Some(5),
            "hello",
            Complete,
        );
        add(
            "zero length",
            &format!("{ok}Content-Length: 0\r\n\r\n"),
            "",
            200,
            Some(0),
            "",
            Complete,
        );
        add(
            "same length twice",
            &format!("{ok}Content-Length: 2\r\ncontent-length: 02\r\n\r\n"),
            "hi",
            200,
            Some(2),
            "hi",
            Complete,
        );
        add(
            "chunked, one",
            chunked,
            "5\r\nhello\r\n0\r\n\r\n",
            200,
            None,
            "hello",
            Complete,
        );
        add(
            "chunked, none",
            chunked,
            "0\r\n\r\n",
            200,
            None,
            "",
            Complete,
        );
        add(
            "chunked, many",
            chunked,
            "1\r\na\r\n0002\r\n\r\n\r\nA\r\n0123456789\r\n1a\r\nabcdefghijklmnopqrstuvwxyz\r\n000\r\n\r\n",
            200,
            None,
            "a\r\n0123456789abcdefghijklmnopqrstuvwxyz",
            Complete,
        );
        add(
            "chunked, extensions",
            chunked,
            "3;a=b\r\nabc\r\n2 \t;x=\"q;\\\" \"\r\nde\r\n1  \r\nf\r\n0;last\r\n\r\n",
            200,
            None,
            "abcdef",
            Complete,
        );
        add(
            "chunked, trailers",
            chunked,
            // Framing names in a trailer are data, never framing.
            "3\r\nabc\r\n0\r\nX-Sum: 1\r\nContent-Length: x\r\nTransfer-Encoding: gzip\r\n\r\n",
            200,
            None,
            "abc",
            Complete,
        );
        add(
            "read to close",
            &format!("{ok}Content-Type: text/plain\r\n\r\n"),
            "all of it\r\n\r\n",
            200,
            None,
            "all of it\r\n\r\n",
            Closed,
        );
        add(
            "read to close, HTTP/1.0",
            "HTTP/1.0 200 OK\r\n\r\n",
            "old",
            200,
            None,
            "old",
            Closed,
        );
        add(
            "100 then 200",
            "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n",
            "ok",
            200,
            Some(2),
            "ok",
            Complete,
        );
        add(
            // Nothing in an interim head may leak into the final one.
            "103s with framing, then chunked",
            "HTTP/1.1 103 Early Hints\r\nLink: </a>\r\nContent-Length: 9\r\n\r\n\
             HTTP/1.1 103 Early Hints\r\nTransfer-Encoding: chunked\r\n\r\n\
             HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n",
            "1\r\nz\r\n0\r\n\r\n",
            200,
            None,
            "z",
            Complete,
        );
        add(
            "204",
            "HTTP/1.1 204 No Content\r\nServer: x\r\n\r\n",
            "",
            204,
            None,
            "",
            Complete,
        );
        add(
            "304 with length",
            "HTTP/1.1 304 Not Modified\r\nContent-Length: 900\r\n\r\n",
            "",
            304,
            Some(900),
            "",
            Complete,
        );
        add(
            "204 chunked",
            "HTTP/1.1 204 No Content\r\nTransfer-Encoding: chunked\r\n\r\n",
            "",
            204,
            None,
            "",
            Complete,
        );
        add(
            "401 with body",
            "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Bearer\r\nContent-Length: 15\r\n\r\n",
            "{\"error\":\"key\"}",
            401,
            Some(15),
            "{\"error\":\"key\"}",
            Complete,
        );
        add(
            "name case, no space",
            &format!("{ok}cOnTeNt-LeNgTh:3\r\n\r\n"),
            "abc",
            200,
            Some(3),
            "abc",
            Complete,
        );
        add(
            "name case, much space",
            &format!("{ok}CONTENT-LENGTH: \t 3 \t\r\n\r\n"),
            "abc",
            200,
            Some(3),
            "abc",
            Complete,
        );
        add(
            "coding case and space",
            &format!("{ok}TRANSFER-ENCODING:\t Chunked \r\n\r\n"),
            "1\r\nq\r\n0\r\n\r\n",
            200,
            None,
            "q",
            Complete,
        );
        add(
            "names that only resemble framing",
            &format!(
                "{ok}Content-Lengt: 7\r\nContent-Length-X: 2\r\nXContent-Length: 3\r\n\
                 Transfer-Encodin: x\r\nTransfer-Encodings: y\r\nContent-Length: 1\r\n\r\n"
            ),
            "!",
            200,
            Some(1),
            "!",
            Complete,
        );
        add(
            "odd but legal head",
            // No reason (nor its space), empty value, obs-text, a colon in a value.
            "HTTP/1.1 299\r\nX-Empty:\r\nX-Blank:  \r\nX-Bin: \u{e9}\t: x\r\nContent-Length: 0\r\n\r\n",
            "",
            299,
            Some(0),
            "",
            Complete,
        );
        add(
            "empty reason, odd status",
            "HTTP/1.1 999 \r\nContent-Length: 0\r\n\r\n",
            "",
            999,
            Some(0),
            "",
            Complete,
        );

        let json = "{\"data\":[{\"id\":\"model-large\",\"object\":\"model\",\"created\":1677610602,\
                    \"owned_by\":\"gateway\"},{\"id\":\"model-small\",\"object\":\"model\",\
                    \"created\":1677610602,\"owned_by\":\"gateway\"}],\"object\":\"list\"}";
        let gateway = |framing: &str| {
            format!(
                "HTTP/1.1 200 OK\r\nDate: Thu, 24 Dec 2026 10:00:00 GMT\r\n\
                 Content-Type: application/json\r\n{framing}\r\nConnection: close\r\n\
                 Server: gateway\r\nX-Request-Id: 00000000-0000-4000-8000-000000000000\r\n\
                 X-Gateway-Version: 1.2.3\r\nX-RateLimit-Remaining-Requests: 999\r\n\
                 X-RateLimit-Remaining-Tokens: 99999\r\nCache-Control: no-store\r\n\
                 Vary: Origin, Accept-Encoding\r\nX-Content-Type-Options: nosniff\r\n\
                 Strict-Transport-Security: max-age=31536000; includeSubDomains\r\n\
                 Set-Cookie: route=abcdef0123456789; Path=/; Secure; HttpOnly; SameSite=None\r\n\
                 Alt-Svc: h3=\":443\"; ma=86400\r\n\r\n"
            )
        };
        let len = json.len();
        add(
            "gateway JSON",
            &gateway(&format!("Content-Length: {len}")),
            json,
            200,
            Some(len as u64),
            json,
            Complete,
        );
        let (a, b) = json.split_at(100);
        let framed = format!("{:x}\r\n{a}\r\n{:X}\r\n{b}\r\n0\r\n\r\n", a.len(), b.len());
        add(
            "gateway JSON, chunked",
            &gateway("Transfer-Encoding: chunked"),
            &framed,
            200,
            None,
            json,
            Complete,
        );
        all
    }

    // --- Valid responses -------------------------------------------------

    #[test]
    fn every_fixture_parses_the_same_at_every_split() {
        for f in fixtures() {
            let got = every_split(&f.raw);
            let want = Outcome {
                heads: vec![Head {
                    status: f.status,
                    content_length: f.content_length,
                }],
                body: f.body,
                consumed: f.raw.len(),
                end: Ok(f.end),
            };
            assert_eq!(got, want, "{}", f.name);
        }
    }

    #[test]
    fn bytes_after_a_complete_response_are_left_alone() {
        for f in fixtures().iter().filter(|f| f.end == End::Complete) {
            let mut raw = f.raw.clone();
            raw.extend_from_slice(b"HTTP/1.1 500 No\r\n\r\n");
            let got = every_split(&raw);
            assert_eq!(got.consumed, f.raw.len(), "{}", f.name);
            assert_eq!(
                (got.body, got.end),
                (f.body.clone(), Ok(f.end)),
                "{}",
                f.name
            );
        }
    }

    #[test]
    fn truncation_is_noticed_at_every_byte() {
        for f in fixtures() {
            for at in 0..f.raw.len() {
                let got = whole(&f.raw[..at]).end;
                // Without a declared length a close after the head is the end.
                let want = if f.end == End::Closed && at >= f.head_len {
                    Ok(End::Closed)
                } else {
                    Err(ParseError::Truncated)
                };
                assert_eq!(got, want, "{} cut at {at}", f.name);
            }
        }
    }

    #[test]
    fn body_slices_are_as_long_as_the_input_allows() {
        let mut p = Parser::new();
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nabcd\r\n0\r\n\r\n";
        let (n, step) = p.feed(raw).unwrap();
        assert!(matches!(step, Step::Head(_)));
        assert_eq!(p.feed(&raw[n..]), Ok((7, Step::Body(b"abcd"))));
        assert_eq!(p.feed(&raw[n + 7..]), Ok((7, Step::Done)));
    }

    #[test]
    fn a_reply_to_head_is_reported_as_truncated() {
        // HEAD is unsupported: the parser cannot know that no body follows.
        // It must fail, not pretend an empty body was received.
        let got = whole(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n");
        assert_eq!(got.heads.len(), 1);
        assert_eq!(got.end, Err(ParseError::Truncated));
    }

    // --- Malformed input -------------------------------------------------

    #[test]
    fn bad_status_lines() {
        for raw in [
            "\r\nHTTP/1.1 200 OK\r\n\r\n",
            " HTTP/1.1 200 OK\r\n\r\n",
            "http/1.1 200 OK\r\n\r\n",
            "HTTP/2 200\r\n\r\n",
            "HTTP/2.0 200 OK\r\n\r\n",
            "HTTP/1.2 200 OK\r\n\r\n",
            "HTTP/1. 200 OK\r\n\r\n",
            "HTTP/1.1200 OK\r\n\r\n",
            "HTTP/1.1  200 OK\r\n\r\n",
            "HTTP/1.1\t200 OK\r\n\r\n",
            "HTTP/1.1 20 OK\r\n\r\n",
            "HTTP/1.1 2000 OK\r\n\r\n",
            "HTTP/1.1 2x0 OK\r\n\r\n",
            "HTTP/1.1 099 OK\r\n\r\n",
            "HTTP/1.1 +20 OK\r\n\r\n",
            "HTTP/1.1 200OK\r\n\r\n",
            "HTTP/1.1 200\tOK\r\n\r\n",
            "HTTP/1.1 \r\n\r\n",
            "HTTP/1.1 200 O\0K\r\n\r\n",
            "HTTP/1.1 200 O\x7fK\r\n\r\n",
            "HTTP/1.1 200 OK\rX: y\r\n\r\n",
            "HTTP/1.1 200 OK\r\r\n\r\n",
            "HTTP/1.1 100 Continue\r\n\r\nX: y\r\n\r\n",
            "SSH-2.0-OpenSSH_9.9\r\n",
            "<html>",
        ] {
            assert_eq!(err(raw.as_bytes()), ParseError::BadStatusLine, "{raw:?}");
        }
    }

    #[test]
    fn bad_headers() {
        for line in [
            "NoColon",
            ": no name",
            "Space : before colon",
            "Tab\t: before colon",
            "In valid: x",
            "Par(en: x",
            "Nul\0: x",
            "Caf\u{e9}: x",
            "X: nul\0",
            "X: bell\x07",
            "X: del\x7f",
            "X: bare\rcr",
            "X: two\r",
            "X: a\r\n folded",
            "X: a\r\n\tfolded",
            " folded: first line",
            "Content-Length: 1\r\n 0",
            "Content-Length: 1\0",
            "Transfer-Encoding: gzip",
            "Transfer-Encoding: gzip, chunked",
            "Transfer-Encoding: chunked, chunked",
            "Transfer-Encoding: chunked;q=1",
            "Transfer-Encoding: chunke",
            "Transfer-Encoding: chunkedd",
            "Transfer-Encoding: chun ked",
            "Transfer-Encoding: identity",
            "Transfer-Encoding:",
            "Transfer-Encoding: chunked\r\nTransfer-Encoding: chunked",
        ] {
            let raw = format!("HTTP/1.1 200 OK\r\n{line}\r\n\r\n");
            assert_eq!(err(raw.as_bytes()), ParseError::BadHeader, "{line:?}");
        }
        // The header section must end in CR LF too.
        assert_eq!(err(b"HTTP/1.1 200 OK\r\n\rX"), ParseError::BadHeader);
        // HTTP/1.0 has no chunked coding: the framing is not to be trusted.
        assert_eq!(
            err(b"HTTP/1.0 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"),
            ParseError::BadHeader
        );
    }

    #[test]
    fn bare_line_feeds_are_refused_everywhere() {
        let chunked = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
        for (raw, want) in [
            ("HTTP/1.1 200 OK\n\n".to_string(), ParseError::BadStatusLine),
            ("HTTP/1.1 200\n\n".to_string(), ParseError::BadStatusLine),
            (
                "HTTP/1.1 200 OK\r\nX: y\n\r\n".to_string(),
                ParseError::BadHeader,
            ),
            (
                "HTTP/1.1 200 OK\r\nX:\n\r\n".to_string(),
                ParseError::BadHeader,
            ),
            (
                "HTTP/1.1 200 OK\r\nX: y\r\n\n".to_string(),
                ParseError::BadHeader,
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 1\n\r\nx".to_string(),
                ParseError::BadHeader,
            ),
            (format!("{chunked}1\nx\r\n0\r\n\r\n"), ParseError::BadChunk),
            (
                format!("{chunked}1;e\nx\r\n0\r\n\r\n"),
                ParseError::BadChunk,
            ),
            (format!("{chunked}1\r\nx\n0\r\n\r\n"), ParseError::BadChunk),
            (format!("{chunked}0\r\n\n"), ParseError::BadHeader),
            (format!("{chunked}0\r\nX: y\n\r\n"), ParseError::BadHeader),
        ] {
            assert_eq!(err(raw.as_bytes()), want, "{raw:?}");
        }
    }

    #[test]
    fn bad_lengths() {
        for lines in [
            "Content-Length:",
            "Content-Length:  ",
            "Content-Length: x",
            "Content-Length: -1",
            "Content-Length: +1",
            "Content-Length: 0x10",
            "Content-Length: 1.0",
            "Content-Length: 1 1",
            "Content-Length: 5, 5",
            "Content-Length: 18446744073709551616", // u64::MAX + 1
            "Content-Length: 99999999999999999999999999999999999999999",
            "Content-Length: 5\r\nContent-Length: 6",
            "Content-Length: 5\r\nX: y\r\ncontent-length: 5\r\nContent-Length: 0",
            "Content-Length: 5\r\nTransfer-Encoding: chunked",
            "Transfer-Encoding: chunked\r\nContent-Length: 5",
            "Transfer-Encoding: chunked\r\nX: y\r\nContent-Length: 0",
        ] {
            let raw = format!("HTTP/1.1 200 OK\r\n{lines}\r\n\r\nhello");
            assert_eq!(err(raw.as_bytes()), ParseError::BadLength, "{lines:?}");
        }
    }

    #[test]
    fn the_largest_length_is_accepted_and_then_truncated() {
        let raw = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: 00{}\r\n\r\nabc",
            u64::MAX
        );
        let got = every_split(raw.as_bytes());
        assert_eq!(got.heads[0].content_length, Some(u64::MAX));
        assert_eq!(got.body, b"abc");
        assert_eq!(got.end, Err(ParseError::Truncated));
    }

    #[test]
    fn bad_chunks() {
        for body in [
            "\r\n",
            " 1\r\nx\r\n",
            ";ext\r\n",
            "x\r\n",
            "-1\r\n",
            "0x1\r\nx\r\n",
            "1g\r\nx\r\n",
            "1 1\r\nx\r\n",
            "1\rx",
            "1;a\0\r\nx\r\n",
            "1;a\rb\r\nx\r\n",
            "1\r\nxy\r\n",
            "1\r\nx\rz",
            "1\r\nx0\r\n\r\n",
            "123456789\r\n",            // one digit too many
            "000000001\r\nx\r\n",       // even when they are zeros
            "ffffffffffffffffffff\r\n", // would overflow 64 bits
        ] {
            let raw = format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{body}");
            assert_eq!(err(raw.as_bytes()), ParseError::BadChunk, "{body:?}");
        }
    }

    #[test]
    fn the_largest_chunk_size_is_accepted_and_then_truncated() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nFfFfFfFf\r\nabc";
        let got = every_split(raw);
        assert_eq!(got.body, b"abc");
        assert_eq!(got.end, Err(ParseError::Truncated));
    }

    #[test]
    fn bad_trailers() {
        for (trailer, want) in [
            ("NoColon\r\n\r\n", ParseError::BadHeader),
            (" folded\r\n\r\n", ParseError::BadHeader),
            ("X: \0\r\n\r\n", ParseError::BadHeader),
            ("X: y\r\n\rz", ParseError::BadHeader),
            ("X: y\r\n", ParseError::Truncated),
        ] {
            let raw =
                format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n{trailer}");
            assert_eq!(err(raw.as_bytes()), want, "{trailer:?}");
        }
    }

    // --- Limits ----------------------------------------------------------

    /// A header line of exactly `len` bytes, CR LF included.
    fn line(len: usize) -> String {
        format!("X: {}\r\n", "v".repeat(len - 5))
    }

    /// Whole and byte by byte only: every split of 16 KB is quadratic.
    fn ends(raw: &str) -> Result<End, ParseError> {
        let want = whole(raw.as_bytes());
        assert_eq!(run(raw.as_bytes().chunks(1)), want);
        want.end
    }

    #[test]
    fn one_line_is_limited() {
        let max = usize::from(MAX_LINE);
        let tail = "Content-Length: 0\r\n\r\n";
        let ok = "HTTP/1.1 200 OK\r\n";
        assert_eq!(ends(&format!("{ok}{}{tail}", line(max))), Ok(End::Complete));
        assert_eq!(
            ends(&format!("{ok}{}{tail}", line(max + 1))),
            Err(ParseError::HeadTooLarge)
        );
        // The status line, the name and the blanks before a value count too.
        let reason = "r".repeat(max - 15);
        assert_eq!(
            ends(&format!("HTTP/1.1 200 {reason}\r\n{tail}")),
            Ok(End::Complete)
        );
        for endless in [
            "HTTP/1.1 200 ",
            "HTTP/1.1 200 OK\r\n",
            "HTTP/1.1 200 OK\r\nX:",
        ] {
            let fill = if endless.ends_with(':') { " " } else { "r" };
            let raw = format!("{endless}{}", fill.repeat(max + 1));
            assert_eq!(ends(&raw), Err(ParseError::HeadTooLarge));
        }
    }

    #[test]
    fn the_whole_head_is_limited() {
        let max = usize::from(MAX_HEAD);
        let start = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n";
        let filler = |total: usize| {
            let mut raw = start.to_string();
            while total - raw.len() - 2 > 1500 {
                raw += &line(1000);
            }
            raw += &line(total - raw.len() - 2);
            raw + "\r\n"
        };
        assert_eq!(filler(max).len(), max);
        assert_eq!(ends(&filler(max)), Ok(End::Complete));
        assert_eq!(ends(&filler(max + 1)), Err(ParseError::HeadTooLarge));
    }

    #[test]
    fn endless_interim_responses_hit_the_head_limit() {
        let raw = "HTTP/1.1 100 Continue\r\n\r\n".repeat(usize::from(MAX_HEAD) / 25 + 1);
        assert_eq!(ends(&raw), Err(ParseError::HeadTooLarge));
    }

    #[test]
    fn trailers_have_their_own_limit() {
        let max = usize::from(MAX_TRAILER);
        // A nearly full head must not leave a legal trailer without room.
        let mut head = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n".to_string();
        while head.len() < usize::from(MAX_HEAD) - 1100 {
            head += &line(1000);
        }
        let body = format!("{head}\r\n1\r\nx\r\n0\r\n");
        let fits = format!("{}{}\r\n", line(1000), line(max - 1002));
        assert_eq!(fits.len(), max);
        assert_eq!(ends(&format!("{body}{fits}")), Ok(End::Complete));
        let over = format!("{}{}\r\n", line(1000), line(max - 1001));
        assert_eq!(
            ends(&format!("{body}{over}")),
            Err(ParseError::HeadTooLarge)
        );
    }

    #[test]
    fn a_chunk_size_line_is_limited() {
        let chunked = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
        let max = usize::from(MAX_CHUNK_LINE);
        let size = |len: usize| format!("1;{}\r\nx\r\n", "e".repeat(len - 4));
        // Per line, not in total.
        let twice = format!("{chunked}{0}{0}0\r\n\r\n", size(max));
        assert_eq!(ends(&twice), Ok(End::Complete));
        assert_eq!(
            ends(&format!("{chunked}{}", size(max + 1))),
            Err(ParseError::BadChunk)
        );
        let blanks = format!("{chunked}1{}", " ".repeat(max));
        assert_eq!(ends(&blanks), Err(ParseError::BadChunk));
    }

    #[test]
    fn the_parser_is_small() {
        // It lives in a future on a chip with 80 KB of stack and no buffer
        // is needed: nothing in a head is kept but the status and framing.
        assert!(size_of::<Parser>() <= 64, "{}", size_of::<Parser>());
    }

    // --- Fuzz ------------------------------------------------------------

    /// xorshift64*: fixed seed, so a failure repeats.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }

        /// In `0..n`.
        fn below(&mut self, n: usize) -> usize {
            ((self.next() >> 32) as usize) % n
        }
    }

    /// Pieces that get random input past the first byte and into odd states.
    const SOUP: &[&str] = &[
        "HTTP/1.1 200 OK\r\n",
        "HTTP/1.0 200 OK\r\n",
        "HTTP/1.1 100 C\r\n\r\n",
        "HTTP/1.1 204\r\n",
        "Content-Length: ",
        "Transfer-Encoding: chunked\r\n",
        "Transfer-Encoding:",
        "X: y\r\n",
        "\r\n",
        "\r\n\r\n",
        "\r",
        "\n",
        " ",
        "\t",
        ":",
        ";",
        ",",
        "0",
        "1",
        "5",
        "f",
        "ffffffff",
        "0\r\n",
        "5\r\nhello\r\n",
        "0\r\n\r\n",
        "18446744073709551615",
        "\0",
        "\u{e9}",
        "chunked",
    ];

    fn mutate(raw: &mut Vec<u8>, rng: &mut Rng) {
        for _ in 0..=rng.below(3) {
            if raw.is_empty() {
                return;
            }
            let at = rng.below(raw.len());
            match rng.below(6) {
                0 => raw[at] = rng.next() as u8,
                1 => raw[at] ^= 1 << rng.below(8),
                2 => drop(raw.remove(at)),
                3 => raw.insert(at, rng.next() as u8),
                4 => raw.truncate(at),
                _ => {
                    let end = (at + rng.below(24)).min(raw.len());
                    let copy = raw[at..end].to_vec();
                    let to = rng.below(raw.len());
                    raw.splice(to..to, copy);
                }
            }
        }
    }

    #[test]
    fn fuzz_never_panics_never_stalls_and_ignores_read_boundaries() {
        const CASES: usize = 240_000;
        let mut rng = Rng(0x5EED_CAFE_F00D_0001);
        let valid: Vec<_> = fixtures().into_iter().map(|f| f.raw).collect();
        let (mut complete, mut closed) = (0, 0);
        let mut errors = [0; 6];
        for case in 0..CASES {
            let mut raw = vec![];
            match case % 4 {
                0 => raw.extend((0..rng.below(80)).map(|_| rng.next() as u8)),
                1 => {
                    raw.extend_from_slice(b"HTTP/1.1 200 OK\r\n");
                    for _ in 0..rng.below(12) {
                        raw.extend_from_slice(SOUP[rng.below(SOUP.len())].as_bytes());
                    }
                }
                _ => {
                    raw.clone_from(&valid[rng.below(valid.len())]);
                    mutate(&mut raw, &mut rng);
                }
            }
            // `run` asserts progress and bounds on every call.
            let want = whole(&raw);
            let mut pieces = vec![];
            let mut rest = &raw[..];
            while !rest.is_empty() {
                let (a, b) = rest.split_at((1 + rng.below(40)).min(rest.len()));
                pieces.push(a);
                rest = b;
            }
            assert_eq!(run(pieces), want, "case {case}: {}", raw.escape_ascii());
            match want.end {
                Ok(End::Complete) => complete += 1,
                Ok(End::Closed) => closed += 1,
                Err(e) => errors[e as usize] += 1,
            }
        }
        // A fuzzer that only ever sees one outcome tests nothing.
        // HeadTooLarge needs more bytes than these cases have.
        assert!(
            complete > 1000 && closed > 1000,
            "{complete} {closed} {errors:?}"
        );
        for e in [
            ParseError::BadStatusLine,
            ParseError::BadHeader,
            ParseError::BadChunk,
            ParseError::BadLength,
            ParseError::Truncated,
        ] {
            assert!(errors[e as usize] > 1000, "{e:?}: {errors:?}");
        }
    }
}
