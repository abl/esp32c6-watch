# On-watch HTTPS Client — Design Spec

**Date:** 2026-12-24
**Branch:** `build/firmware-installation`
**Status:** design, awaiting review
**Goal:** let the watch make verified HTTPS requests by itself, proven by one authenticated request
to the LLM gateway. Sub-project 2 of 5 toward on-watch voice Q&A (see
`2026-12-01-esp-hal-1.2-upgrade-design.md` §1).

---

## 0. TL;DR for the reviewer

1. **It fits.** A spike ran real TLS connections on the watch with the full firmware up: one
   connection costs 24-37 KB of heap at its peak and 14-29 KB while open.
2. **TLS 1.2, unmodified `mbedtls-rs` 0.4** (user decisions, 2026-12-23).
3. **One connection at a time.** Two at once, plus opening a screen, crashed the watch in the spike.
4. **Connect before audio starts.** A first handshake freezes the UI and audio for up to ~340 ms.
   Later ones resume a saved session in 30-300 ms with no freeze worth noting (≤ 6 ms).
5. **Nothing is sent until the server is verified**, and running out of memory is reported as that,
   not as a bad certificate.

---

## 1. Scope

**In:** DNS, TCP, TLS with full certificate checks, session resumption, HTTP/1.1 requests and
responses, clear errors, and a debug-console command that makes one authenticated `GET /v1/models`.

**Out:** WebSocket and Deepgram audio (sub-project 3), chat requests and speech (4), the Ask screen
(5), and moving existing plain-HTTP features (weather, OTA, bridge) to HTTPS.

## 2. What the spike measured (2026-12-23, on a C6 watch)

| | Deepgram | LLM gateway |
|---|---|---|
| First handshake, TLS 1.2 | ~420 ms | ~1,330-1,540 ms |
| Longest freeze, plain TLS 1.2 | 337 ms | 1,067 ms |
| Longest freeze, with `ecp-restartable` | ~340 ms | ~48 ms |
| Resumed handshake, TLS 1.2 | 30-34 ms | 106-302 ms |
| Largest inbound record seen | 4,654 B | 3,419 B (handshake), 4,152 B (data) |

- `ecp-restartable` is a stock crate feature and works only with TLS 1.2. It splits elliptic-curve
  work into slices. Deepgram's freeze is a single RSA/P-384 step it cannot split.
- Hardware AES made AES-GCM **slower** (57 ms vs 51 ms per 16 KB). ChaCha20-Poly1305 took 6 ms.
- 20 connect/close cycles leaked nothing. mbedTLS returned a clean error at all 20 injected
  allocation failures, but sometimes disguised it as certificate error `-0x2700`.
- The **exact combination chosen here was not measured**: stock crates, 8 KB/2 KB buffers, slim
  algorithms, `ecp-restartable`, reclaimed pool first. The smooth numbers came from a build with
  patched 6 KB buffers and a fragment limit. The first implementation task is to measure this one.

## 3. Configuration

| Choice | Value | Why |
|---|---|---|
| Crates | `mbedtls-rs` =0.4.0, `mbedtls-rs-sys-esp` =0.1.0, unmodified | user decision |
| Version | TLS 1.2 only | restartable ECC and working resumption |
| Buffers | 8 KB in, 2 KB out | smallest stock size above Deepgram's 4.6 KB certificate message |
| Ciphers | ChaCha20-Poly1305 and AES-GCM, in mbedTLS's default order | ChaCha20 comes first, and both servers pick it (checked 2026-12-24). The crate has no setting for the order |
| Acceleration | SHA, RSA, ECC. Not AES | measured |
| Roots | ISRG Root X1 and X2 (1.9 KB) | cover both servers |
| Checks | chain, hostname, dates | all shown to fail correctly in the spike |

**Accepted risk:** without the library patch we cannot ask servers for smaller records. A server that
sends a record over 8 KB breaks that connection with a clear error. None did in testing, but
Deepgram's audio stream has not been tested yet. If it happens there, the patch comes back up.

## 4. Structure

| Unit | Responsibility | Depends on |
|---|---|---|
| `crates/https-proto` (new, host-tested, `no_std`, no heap) | build a request head; parse status, headers, `Content-Length` and chunked bodies incrementally | nothing |
| `src/net/tls.rs` (new) | the library instance, memory hooks, clock, roots, saved sessions; `connect`, `read`, `write`, `close` | embassy-net, mbedtls-rs |
| `src/net/https.rs` (new) | one request on one connection: send head and body, stream the response to a caller's sink | the two above |
| `src/debug_console.rs` | `https` command: run the proof request, print status, size and timings | `https.rs` |

```rust
// net/tls.rs
pub enum Host { LlmGateway, Deepgram }          // fixed list: name, roots, session slot
pub async fn connect(stack: Stack<'static>, host: Host) -> Result<TlsConn<'static>, TlsError>;
```

- `Host` is a closed list, so code cannot send a key to an arbitrary server. Hostnames come from
  build settings (`LLM_HOST`, default none), not source, because this repo is public.
- A lock inside `tls.rs` allows one connection at a time. A second caller gets `TlsError::Busy`.
- The connection future is boxed, so it costs heap only while in use, not static RAM.
- **No new Embassy task.** The proof request runs in the existing `net_task`, as a new `NetCmd`.
- Everything sits behind an `https` cargo feature, on by default for the C6 watch only.

## 5. Memory

- **Pool:** TLS allocates from the 64 KB reclaimed pool first, then the main pool. The UI grows in the
  main pool, so this keeps them apart. In the spike, TLS in the main pool left it ~300 B free. This
  needs the reclaimed region tagged `External` as well as `Internal`, so TLS can ask for it by name;
  WiFi and ordinary allocations see it as before. The heap logs that report PSRAM must not count it.
- **Before connecting,** `connect` requires 45 KB free in total and one free block of 9 KB, else
  `TlsError::NoMemory`. A running game holds 51 KB and will hit this; that is the intended answer.
- **Our own buffers** use fallible allocation. A plain `vec![]` rebooted the watch in the spike.
- **Static RAM and stack:** expect ~3.3-4.5 KB less stack margin. The default build has 9,984 B, but
  `story,debug-console` has only 3,640 B and may go under. The gate decides; if it does, trim the main
  heap by the shortfall. `STACK_FLOOR` is never lowered.
- **Flash:** 210-465 KB of 1.5 MB free.

## 6. Time and randomness

- Certificate dates need real time. The clock is set **only from NTP**, never from the mesh or the
  battery-backed clock, because any nearby device can send mesh time and it is written to that clock.
- With no NTP time yet, `connect` returns `TlsError::ClockNotSet` without opening a connection.
- Randomness is the hardware generator, which is a true random source while the radio is on. `connect`
  requires WiFi to be up, so that always holds.

## 7. Errors

`Busy`, `NoMemory`, `ClockNotSet`, `Dns`, `Tcp`, `Timeout`, `Certificate(flags)`, `RecordTooLarge`,
`Closed`, `Protocol(code)`.

- The memory hook counts failed allocations. If any failed during a handshake, the result is
  `NoMemory`, whatever code mbedTLS gave.
- A failed resume is retried once as a full handshake, and the saved session is dropped.
- Timeouts: DNS 5 s, TCP 7 s, handshake 10 s, and 30 s with no data while reading.
- Certificate errors are never retried and there is no "ignore" option.

## 8. Secrets

- Keys stay in the gitignored `.cargo/config.toml` and are compiled in, as already decided. Anyone
  holding a firmware image can extract them.
- A key is written only after the handshake has verified that server.
- Keys and `Authorization` headers are never logged, including in debug builds.

## 9. Testing

**Host tests:** `https-proto` against split reads at every byte position, chunked bodies, missing
length, oversized headers, and malformed input. The date conversion for the clock hook.

**On the watch** (new, each compared with the build before this change where it applies):

1. Proof request returns 200 with the key, and 401/403 with a wrong key.
2. Wrong root, wrong hostname, and wrong date each fail as `Certificate`; no clock as `ClockNotSet`.
3. Freeze during handshake: ≤ 60 ms for the gateway and ≤ 400 ms for Deepgram on first connect,
   ≤ 20 ms resumed.
4. 50 connect/close cycles: no leak, and the largest free block returns to its starting size.
5. One connection open while walking every screen: no crash. With a game running: `NoMemory`.
6. 20-boot soak, all nine build variants, and the UI suite still pass.

**Build tools:** these options compile mbedTLS from source, so building needs clang, cmake and ninja
(`brew install llvm@22 cmake ninja`; CI needs the same). README and the CI workflow are updated.

## 10. Done means

- All tests in §9 pass and the numbers are recorded here.
- The watch makes one authenticated HTTPS request to the gateway from the debug console.
- With the `https` feature off, the firmware is unchanged.
