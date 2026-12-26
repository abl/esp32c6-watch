//! One HTTPS request on one connection (spec 2026-12-24 §4).
//!
//! [`request`] sends a request to a [`Host`] and hands the response body to the
//! caller piece by piece as it arrives, so its size costs time but no memory.
//! HTTP itself is the host-tested `https-proto` crate; verification, timeouts and
//! memory are `net/tls.rs`.
//!
//! **A body that may have been cut short is an error**, never a short success.
//! With a declared length or chunks the parser notices. Without either only TLS
//! can: the body is complete if the server ended the connection properly, and
//! [`TlsError::Truncated`] if it just broke off.
//!
//! **Secrets:** headers carry API keys. Nothing here logs a header or a body, and
//! no error contains any of either.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::alloc::Layout;
use core::future::Future;
use core::pin::Pin;
use core::ptr::NonNull;

use embassy_net::Stack;
use embassy_time::{with_timeout, Duration, Instant};
use esp_println::println;
use https_proto::{write_head, write_head_keep_alive, HeadError, ParseError, Parser, Step};

use crate::net::tls::{self, Host, TlsConn, TlsError};
use crate::net::tls_mem;

/// Room for a request head. The key is the only long part.
const HEAD_LEN: usize = 1024;
/// Read size. Larger is no faster: the radio delivers 1.4 KB at a time.
const READ_LEN: usize = 1024;

/// A request. Not `Debug`, because `headers` holds the API key.
pub struct Request<'a> {
    pub host: Host,
    pub method: &'a str,
    /// Path and query, percent-encoded.
    pub path: &'a str,
    /// Extra headers. `Host`, `Connection` and `Content-Length` are added.
    pub headers: &'a [(&'a str, &'a str)],
    pub body: Option<&'a [u8]>,
    /// The longest response body to accept.
    pub max_body: usize,
}

/// A complete response. Any status counts, also an error like 401.
#[derive(Clone, Copy, Debug)]
pub struct Response {
    pub status: u16,
    pub body_len: usize,
    /// From the end of the request to the first byte of the response.
    pub first_byte_ms: u32,
    pub tls: tls::Stats,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum HttpsError {
    /// No connection, or it failed.
    Tls(TlsError),
    /// A field of the request is not allowed in HTTP, or the head is over 1 KB.
    Request(HeadError),
    /// The server did not answer in valid HTTP.
    Response(ParseError),
    /// The body is longer than `max_body`. The sink got the part up to there.
    TooLarge,
}

impl From<TlsError> for HttpsError {
    fn from(e: TlsError) -> Self {
        HttpsError::Tls(e)
    }
}

impl From<ParseError> for HttpsError {
    fn from(e: ParseError) -> Self {
        match e {
            // One name for one thing, whichever layer noticed.
            ParseError::Truncated => HttpsError::Tls(TlsError::Truncated),
            e => HttpsError::Response(e),
        }
    }
}

/// `len` zeroed bytes, or an error. `vec![]` reboots the watch when it fails.
fn buffer(len: usize) -> Result<Vec<u8>, HttpsError> {
    let mut buf = Vec::new();
    buf.try_reserve_exact(len).map_err(|_| TlsError::NoMemory)?;
    buf.resize(len, 0);
    Ok(buf)
}

/// Sends `req` and passes the response's status and body to `sink`, part by part.
///
/// The sink sees the parts before anyone knows whether the rest will arrive: act
/// on them only once this returns `Ok`, or be ready to undo it.
///
/// Box the future, see `net/tls.rs`. Dropping it is safe at any point. There is
/// no limit on the total time, only 30 s without progress; a caller that needs
/// one wraps this in `with_timeout`.
pub async fn request(
    stack: Stack<'static>,
    req: &Request<'_>,
    mut sink: impl FnMut(u16, &[u8]),
) -> Result<Response, HttpsError> {
    let host = req.host.name().ok_or(TlsError::NotConfigured)?;
    // Before connecting, so that a request that cannot be sent costs nothing.
    let mut head = buffer(HEAD_LEN)?;
    let fields = https_proto::Request {
        method: req.method,
        host,
        path: req.path,
        headers: req.headers,
        body_len: req.body.map(<[u8]>::len),
    };
    let head_len = write_head(&fields, &mut head).map_err(HttpsError::Request)?;

    let mut conn = tls::connect(stack, req.host).await?;
    let result = exchange(&mut conn, req, &head[..head_len], &mut sink)
        .await
        .map(|(resp, _)| resp);
    conn.close().await;
    result
}

/// Sends `req` on an already-open [`TlsConn`], optionally requesting
/// `Connection: keep-alive`.
///
/// Returns `(Response, reusable)`. When `reusable` is `true`, the response was
/// explicitly delimited (`Content-Length`, `chunked`, or `204`/`304`) with no
/// leftover unread bytes, so the caller may issue another request on `conn`
/// with zero TCP/TLS handshake overhead.
pub async fn request_on(
    conn: &mut TlsConn<'_>,
    req: &Request<'_>,
    keep_alive: bool,
    mut sink: impl FnMut(u16, &[u8]),
) -> Result<(Response, bool), HttpsError> {
    let host = req.host.name().ok_or(TlsError::NotConfigured)?;
    let mut head = buffer(HEAD_LEN)?;
    let fields = https_proto::Request {
        method: req.method,
        host,
        path: req.path,
        headers: req.headers,
        body_len: req.body.map(<[u8]>::len),
    };
    let head_len = if keep_alive {
        write_head_keep_alive(&fields, &mut head)
    } else {
        write_head(&fields, &mut head)
    }
    .map_err(HttpsError::Request)?;

    let (resp, explicit_end) = exchange(conn, req, &head[..head_len], &mut sink).await?;
    Ok((resp, keep_alive && explicit_end))
}

async fn exchange(
    conn: &mut TlsConn<'_>,
    req: &Request<'_>,
    head: &[u8],
    sink: &mut impl FnMut(u16, &[u8]),
) -> Result<(Response, bool), HttpsError> {
    let mut buf = buffer(READ_LEN)?;
    conn.write(head).await?;
    if let Some(body) = req.body {
        conn.write(body).await?;
    }

    let sent = Instant::now();
    let mut response = Response { status: 0, body_len: 0, first_byte_ms: 0, tls: conn.stats() };
    let mut parser = Parser::new();
    let mut waiting = true;
    loop {
        let n = conn.read(&mut buf).await?;
        if n == 0 {
            // Ended properly, but was that the end of the response as well?
            parser.finish()?;
            return Ok((response, false));
        }
        if core::mem::take(&mut waiting) {
            response.first_byte_ms = sent.elapsed().as_millis() as u32;
        }
        let mut input = &buf[..n];
        loop {
            let (used, step) = parser.feed(input)?;
            input = &input[used..];
            match step {
                Step::More => break,
                Step::Head(head) => response.status = head.status,
                Step::Body(part) => {
                    let room = req.max_body - response.body_len;
                    let part = &part[..part.len().min(room + 1)];
                    if part.len() > room {
                        sink(response.status, &part[..room]);
                        return Err(HttpsError::TooLarge);
                    }
                    sink(response.status, part);
                    response.body_len += part.len();
                }
                // Reusable only when no trailing bytes were left unconsumed.
                Step::Done => return Ok((response, input.is_empty())),
            }
        }
    }
}

/// `Box::pin` that fails instead of rebooting the watch when memory is short.
pub fn try_pin<F: Future>(future: F) -> Option<Pin<Box<F>>> {
    let layout = Layout::new::<F>();
    if layout.size() == 0 {
        return Some(Box::pin(future)); // allocates nothing
    }
    // SAFETY: the layout's size is not 0.
    let ptr = NonNull::new(unsafe { alloc::alloc::alloc(layout) })?.cast::<F>();
    // SAFETY: fresh memory of the global allocator with `F`'s own layout, which is
    // what `Box` expects, and it is initialised first.
    let boxed = unsafe {
        ptr.write(future);
        Box::from_raw(ptr.as_ptr())
    };
    Some(Box::into_pin(boxed))
}

// ============================================================================
// Proof request (`https` on the debug console)
// ============================================================================

const KEY: &str = match option_env!("AGENT_API_KEY") {
    Some(key) => key,
    None => match option_env!("BIFROST_API_KEY") {
        Some(key) => key,
        None => "",
    },
};
/// `Bearer <key>`, put together at build time: it is in the image anyway, and
/// this way there is no copy of it in RAM to look after.
pub(super) const AUTHORIZATION: &str = {
    const SCHEME: &[u8] = b"Bearer ";
    const BYTES: [u8; SCHEME.len() + KEY.len()] = {
        let mut out = [0; SCHEME.len() + KEY.len()];
        let mut i = 0;
        while i < out.len() {
            out[i] = if i < SCHEME.len() { SCHEME[i] } else { KEY.as_bytes()[i - SCHEME.len()] };
            i += 1;
        }
        out
    };
    match core::str::from_utf8(&BYTES) {
        Ok(text) => text,
        Err(_) => panic!("AGENT_API_KEY / BIFROST_API_KEY is not UTF-8"),
    }
};

/// This build has a key for the LLM gateway.
pub(super) const fn has_key() -> bool {
    !KEY.is_empty()
}

/// Raw bearer key for the consolidated `watch-agent` host.
pub(super) const fn key() -> &'static str {
    KEY
}

/// More than any list of models needs.
const PROOF_MAX_BODY: usize = 256 * 1024;
/// Bounds how long the request can keep `net_task` from its other work.
const PROOF_TIMEOUT: Duration = Duration::from_secs(60);

/// Asks the LLM gateway for its models, which needs the key but costs nothing, and
/// prints how it went: status, size and timings, never the content.
pub async fn proof(stack: Stack<'static>) {
    if KEY.is_empty() {
        println!("[HTTPS] failed: AGENT_API_KEY / BIFROST_API_KEY is not set in this build");
        return;
    }
    let req = Request {
        host: Host::LlmGateway,
        method: "GET",
        path: "/v1/models",
        headers: &[
            ("Authorization", AUTHORIZATION),
            ("Accept", "application/json"),
            ("User-Agent", "generic-client"),
        ],
        body: None,
        max_body: PROOF_MAX_BODY,
    };
    let start = Instant::now();
    let result = match with_timeout(PROOF_TIMEOUT, request(stack, &req, |_, _| {})).await {
        Ok(result) => result,
        Err(_) => Err(HttpsError::Tls(TlsError::Timeout)),
    };
    let total_ms = start.elapsed().as_millis();
    match result {
        Ok(r) => println!(
            "[HTTPS] status={} body={} B {} {} dns={} tcp={} handshake={} first_byte={} total={total_ms} ms, block_spare={} B",
            r.status,
            r.body_len,
            if r.tls.tls13 { "tls1.3" } else { "tls1.2" },
            if r.tls.resumed { "resumed" } else { "full" },
            r.tls.dns_ms,
            r.tls.tcp_ms,
            r.tls.handshake_ms,
            r.first_byte_ms,
            r.tls.spare,
        ),
        Err(e) => println!("[HTTPS] failed: {e:?} after {total_ms} ms"),
    }
    let (free, largest) = tls_mem::pool();
    println!(
        "[HTTPS] heap free={} reclaimed free={free} largest={largest}",
        esp_alloc::HEAP.free(),
    );
}
