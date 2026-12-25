# HTTPS Client Implementation Plan

> **For agentic workers:** execute task by task with superpowers:subagent-driven-development.

**Goal:** one verified, authenticated HTTPS request from the watch, on a reusable client.
**Spec:** `docs/superpowers/specs/2026-12-24-https-client-design.md`
**Architecture:** `crates/https-proto` (pure, host-tested) and `src/net/tls.rs` (library, memory, clock,
roots, sessions) are independent; `src/net/https.rs` joins them; `net_task` runs the proof request.

Tasks 1 and 2 run in parallel. Everything after Task 1 depends on its measurements.

## Fixed interface: `crates/https-proto`

```rust
pub struct Request<'a> {
    pub method: &'a str, pub host: &'a str, pub path: &'a str,
    pub headers: &'a [(&'a str, &'a str)], pub body_len: Option<usize>,
}
/// Writes the head; adds Host, Connection: close, and Content-Length when body_len is Some.
pub fn write_head(req: &Request<'_>, out: &mut [u8]) -> Result<usize, HeadError>; // TooLong | BadField

pub struct Head { pub status: u16, pub content_length: Option<u64> }
pub enum Step<'a> { More, Head(Head), Body(&'a [u8]), Done }
pub struct Parser { /* fixed size, no heap */ }
impl Parser {
    pub const fn new() -> Self;
    /// Consumes a prefix of `input`; returns (bytes consumed, step). Call until `More` or `Done`.
    pub fn feed<'a>(&mut self, input: &'a [u8]) -> Result<(usize, Step<'a>), ParseError>;
    /// The peer closed. Ok only if the response was complete or had no declared length.
    pub fn finish(&mut self) -> Result<(), ParseError>;
}
pub mod utc { pub struct Civil { pub year: i32, pub month: u8, pub day: u8, pub hour: u8, pub min: u8, pub sec: u8 }
              pub fn from_unix(secs: u64) -> Civil; }
```

`BadField` rejects CR, LF, NUL and other control bytes in every request field, so a value can never add a
header. `ParseError`: `BadStatusLine`, `BadHeader`, `HeadTooLarge`, `BadChunk`, `BadLength`, `Truncated`.
Both `Content-Length` and `Transfer-Encoding` present, or two different lengths, is `BadLength`.
1xx responses are skipped. 204, 304 and HEAD have no body.

## Tasks

- [ ] **1. Measure the chosen configuration** (throwaway, not merged): spec §3 exactly, unmodified crates.
      Gate for the rest: freezes, memory, resumption, UI walk with one connection open, stack margins.
- [ ] **2. `crates/https-proto`**, test-first, every split position of every fixture.
- [ ] **3. Memory and build:** `https` feature, dependencies, reclaimed-pool tag, allocation hooks with a
      failure counter, all nine variants inside budget, CI and README build tools.
- [ ] **4. `src/net/tls.rs`:** `Host`, one-at-a-time lock, preconditions, NTP-only clock, roots, sessions,
      timeouts, error mapping (spec §4-§7).
- [ ] **5. `src/net/https.rs`, `NetCmd`, `https` console command:** proof request; no key in any log.
- [ ] **6. On-watch tests** (spec §9), numbers into spec §10, CHANGELOG, final review.
