//! Debug console — **UI test automator** (cargo feature `debug-console`).
//!
//! Lets a HOST script drive + measure the watch UI over USB-Serial-JTAG or
//! WiFi TCP (port 5555, token-gated), replacing the manual flash-and-glass-test
//! loop. The host sends newline-delimited text commands; this task injects them
//! as *synthetic input on the exact same path as real touch* and reports UI
//! state + per-frame render timing. See `tools/ui_test.py` and `tools/watchctl`.
//!
//! ## WiFi debug TCP server (`debug_tcp_task`)
//!
//! When built with `debug-console` AND a non-empty `WATCH_DEBUG_TOKEN` (or
//! `WATCH_HA_TOKEN` fallback, matching `tools/watchctl::debug_token()`),
//! `debug_tcp_task` listens on `0.0.0.0:5555` whenever WiFi holds an IPv4
//! lease. If neither token is set, the server **fails closed** (never listens).
//!
//! - Single active client at a time; loops accepting the next after close.
//! - Client's first line MUST be `auth <token>\n` within 3 s, checked in
//!   constant time; any mismatch, missing prefix, or timeout drops the socket
//!   immediately without executing commands. Valid auth is accepted silently
//!   (no reply line) so pipelined commands (`auth <tok>\nping\n` / `logs\n`)
//!   stay aligned with `tools/ui_test.py` and `tools/watchctl`.
//! - Sending `logs` switches the connection into streaming mode: drains the
//!   buffered log ring and tails new lines until the client disconnects.
//! - Socket rx/tx buffers (1 KB each) and the inner server future are
//!   heap-allocated via fallible allocs so `.bss` (and the C6 stack gap) stays
//!   unaffected.
//!
//! ## Sharing the USB-Serial-JTAG with `println!` (esp-println)
//!
//! esp-println is the firmware's stdout. On the C6 it writes the USB-Serial-JTAG
//! **TX FIFO** directly via raw MMIO (`0x6000_F000`/`_F004`) under its own
//! critical section — it never owns the esp-hal peripheral, never uses
//! interrupts, and never touches the RX side. So we take the esp-hal
//! [`UsbSerialJtag`] peripheral here in **async, RX-only** mode: we `.read()`
//! incoming bytes (RX FIFO + the SERIAL_OUT_RECV_PKT interrupt) and we NEVER
//! call the HAL's TX — all our output goes back through `println!`. The two
//! coexist because their concerns are disjoint (esp-println = TX FIFO + wr_done
//! trigger, polled; console = RX FIFO + RX-packet IRQ); the only shared register
//! is `ep1_conf`, where esp-println writes a trigger bit and we read a status
//! bit — both single 32-bit accesses, non-destructive. `UsbSerialJtag::new`
//! deliberately does NOT reset the peripheral (that would drop the USB link).
//!
//! ## Commands (each reply is one line prefixed `[DBGCON] ` so the host can
//! parse deterministically):
//!   - `tap <x> <y>`      — synthesise a press+release click at (x,y)
//!   - `swipe up|down|left|right` — a navigation swipe
//!   - `launch <idx>`     — raise the app at registry index <idx>
//!   - `home`             — return to the watchface
//!   - `state`            — print AppState + key UI flags
//!   - `perf`             — print the last-N render-frame durations (µs) plus
//!                          the loop-body watchdog (`arm_max_us` /
//!                          `arm_over10ms`, #53 — both reset on read)
//!   - `beep`             — play the 800 Hz/50 ms test tone on the shared TX
//!                          ring (#23) — validates playback AND that the mic
//!                          still captures afterwards (run `launch` Sound next)
//!   - `https`            — one authenticated request to the LLM gateway, run by
//!                          net_task once WiFi and NTP time are there; prints
//!                          `[HTTPS] status=...`, sizes and timings, never the
//!                          key or the content (feature `https`)
//!   - `https release`    — free the saved TLS sessions, as a screen that uses
//!                          HTTPS does when it closes
//!   - `stt <ms>`         — on the Ask or Message screen: hold the talk button for that long
//!   - `ask <words>`      — on the Ask or Message screen: as if this had been said
//!   - `logs`             — (TCP only) stream buffered + live log lines until close
//!   - `ping` / `help`

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::alloc::Layout;
use core::cell::RefCell;
use core::fmt::Write as _;
use core::future::Future;
use core::pin::Pin;
use core::ptr::NonNull;

use critical_section::Mutex;
use embassy_futures::select::{select, Either};
use embassy_net::tcp::TcpSocket;
use embassy_net::Stack;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_sync::signal::Signal;
use embassy_time::{with_timeout, Duration, Timer};
use embedded_io_async::Read as _;
use esp_hal::usb::usb_serial_jtag::UsbSerialJtag;
use esp_hal::Async;
use esp_println::println;

use crate::apps::registry;
use crate::apps::AppState;
use crate::peripherals::touch::{SwipeDirection, TouchPoint};

// ============================================================================
// Synthetic input queue (console task -> main loop)
// ============================================================================

/// One synthetic input event. Drained one-per-tick by the main loop and merged
/// into the SAME `touch_point` / `swipe_event` variables that real touch feeds,
/// so `shell.handle_touch(...)` (and framebuffer `AppInput`) cannot tell the
/// difference. Zero overhead when the queue is empty.
#[derive(Clone, Copy)]
pub enum Inject {
    /// A raw touch frame. A click is two frames: a press (`point: Some`,
    /// `tap: false`) then a release (`point: None`, `swipe: Some(Tap)`,
    /// `tap: true`) — matching how real touch synthesises press→release across
    /// ticks. A navigation swipe is a single frame (`point: None`, `swipe:
    /// Some(dir)`); `handle_touch` drives paging off the swipe arg alone.
    Touch {
        point: Option<TouchPoint>,
        swipe: Option<SwipeDirection>,
        start_y: u16,
        tap: bool,
    },
    /// Raise the app at this registry index (same cell the launcher tile tap
    /// sets: `shell.req.launch`).
    Launch(usize),
    /// Return to the watchface (drop any framebuffer app, close overlays).
    Home,
    /// Start (`on`) or stop a scene cast to a WLED matrix at `ip`, `w`x`h`
    /// cells (feature `cast`).
    #[cfg(feature = "cast")]
    Cast { ip: [u8; 4], w: u8, h: u8, on: bool },
}

/// Parse a dotted-quad IPv4 (feature `cast`). None on any malformed field.
#[cfg(feature = "cast")]
fn parse_ipv4(s: &str) -> Option<[u8; 4]> {
    let mut it = s.split('.');
    let mut out = [0u8; 4];
    for slot in out.iter_mut() {
        *slot = it.next()?.parse::<u8>().ok()?;
    }
    if it.next().is_some() {
        return None;
    }
    Some(out)
}

const Q_DEPTH: usize = 16;
static INJECT_Q: Channel<CriticalSectionRawMutex, Inject, Q_DEPTH> = Channel::new();
/// Wakes the main-loop select the instant a command is queued (so the loop does
/// not wait out its idle tick). Payload is `()`; the data rides `INJECT_Q`.
static INJECT_WAKE: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// Awaited by the main-loop `select` so a queued command wakes the loop at once.
pub async fn wait_inject() {
    INJECT_WAKE.wait().await;
}

/// Pop one pending synthetic input (main loop, once per tick). Re-arms the wake
/// signal if more remain, so a multi-frame gesture (tap = press+release)
/// advances on the very next tick.
pub fn take_inject() -> Option<Inject> {
    match INJECT_Q.try_receive() {
        Ok(inj) => {
            if !INJECT_Q.is_empty() {
                INJECT_WAKE.signal(());
            }
            Some(inj)
        }
        Err(_) => None,
    }
}

fn queue(inj: Inject) -> bool {
    let ok = INJECT_Q.try_send(inj).is_ok();
    if ok {
        INJECT_WAKE.signal(());
    }
    ok
}

// ============================================================================
// UI state snapshot (main loop -> console `state`)
// ============================================================================

/// Snapshot of the UI the main loop publishes each awake tick.
#[derive(Clone, Copy)]
pub struct UiState {
    pub app: AppState,
    pub page: i32,
    pub screen_state: u8,
    pub wifi: bool,
    pub ble: bool,
    pub mesh_peers: u8,
    /// Shell-level modal (#54 swallow evidence): 0 none · 1 switcher ·
    /// 2 shade. Modals ride app_state == Watchface, so `app` alone can't
    /// tell the automator whether one is open (or got closed by a leak).
    pub modal: u8,
    /// Story overlay introspection (page, visible chapter rows, loading,
    /// playing) — the automator cannot see the glass, and a chapter tap that
    /// does nothing needs these to say whether the LIST ever had rows.
    pub story: (i32, usize, bool, bool),
    /// IPv4, if the stack holds one. `wifi=1 ip=none` is the
    /// associated-but-no-lease state (#89) that the bare `wifi` flag — and
    /// the '[WIFI] connected' log line — cannot distinguish.
    pub ip: Option<[u8; 4]>,
}

impl UiState {
    const fn boot() -> Self {
        UiState {
            app: AppState::Watchface,
            page: 0,
            screen_state: 3,
            wifi: false,
            ble: false,
            mesh_peers: 0,
            modal: 0,
            story: (0, 0, false, false),
            ip: None,
        }
    }
}

static UI_STATE: Mutex<RefCell<UiState>> = Mutex::new(RefCell::new(UiState::boot()));

/// Mark for the `heap` command's bracketed histogram. `None` until the first
/// `heap` call. Only compiled with `heap-hooks`, so a default build pays nothing
/// -- which matters because `.bss` here steals from the stack gap measured
/// against the 71,680 B floor.
#[cfg(feature = "heap-hooks")]
static HEAP_MARK: Mutex<RefCell<Option<crate::heap_hooks::Snapshot>>> =
    Mutex::new(RefCell::new(None));

/// Publish the current UI state (main loop, once per tick).
pub fn publish_state(s: UiState) {
    critical_section::with(|cs| *UI_STATE.borrow(cs).borrow_mut() = s);
}

/// Early-tick publish of the two fields that must NEVER go stale (see the
/// main-loop call site): `app` and `screen`. Runs before any `continue`, so
/// `state` tells the truth about where the loop actually is even on
/// screen-off ticks and in arms that never reach the full publish.
pub fn publish_app_screen(app: AppState, screen: u8) {
    critical_section::with(|cs| {
        let mut st = UI_STATE.borrow(cs).borrow_mut();
        st.app = app;
        st.screen_state = screen;
    });
}

// ============================================================================
// Render-frame perf ring (main loop -> console `perf`)
// ============================================================================

const PERF_N: usize = 32;

struct PerfRing {
    us: [u32; PERF_N],
    head: usize,
    /// Total frames recorded (saturating); `min(count, PERF_N)` are valid.
    count: u32,
}

static PERF: Mutex<RefCell<PerfRing>> = Mutex::new(RefCell::new(PerfRing {
    us: [0; PERF_N],
    head: 0,
    count: 0,
}));

/// Record one `shell.render(&mut display)` duration in microseconds (main loop).
/// This is the responsiveness metric that would have caught the theme-slow +
/// launcher-scroll regressions.
pub fn record_frame(micros: u32) {
    critical_section::with(|cs| {
        let mut r = PERF.borrow(cs).borrow_mut();
        let h = r.head;
        r.us[h] = micros;
        r.head = (h + 1) % PERF_N;
        r.count = r.count.saturating_add(1);
    });
}

// ============================================================================
// Loop-body ("arm") watchdog (#53) — enforces the >10ms-is-a-bug budget
// ============================================================================

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// The main-loop realtime budget (µs): after the net-task restructure no arm
/// may block/await longer than this. See the budget banner at the loop head
/// in main.rs for the rule + its documented exemptions.
pub const ARM_BUDGET_US: u32 = 10_000;

/// `stt <ms>`: a pretend hold of the talk button. 0 = none.
pub static STT_HOLD_MS: AtomicU32 = AtomicU32::new(0);
/// `ask <words>`: as if this had been said on the Ask or Message screen.
#[cfg(feature = "https")]
pub static ASK: Mutex<RefCell<Option<alloc::string::String>>> = Mutex::new(RefCell::new(None));
/// Worst loop-body duration since the last `perf` read (µs).
static ARM_MAX_US: AtomicU32 = AtomicU32::new(0);
/// Bodies over [`ARM_BUDGET_US`] since the last `perf` read.
static ARM_OVER_BUDGET: AtomicU32 = AtomicU32::new(0);
/// One-shot: the current iteration opted out (a *documented* park, e.g. the
/// voice PTT hold). Cleared by the guard's drop.
static ARM_EXEMPT: AtomicBool = AtomicBool::new(false);

/// RAII timer for one main-loop iteration. Constructed right after the wake
/// select; the drop (loop tail AND every `continue` path) records the body
/// duration into the watchdog counters — full-frame renders included, so the
/// metric measures what a user would feel as input latency.
pub struct ArmTimer(embassy_time::Instant);

impl ArmTimer {
    pub fn start() -> Self {
        ArmTimer(embassy_time::Instant::now())
    }
}

impl Drop for ArmTimer {
    fn drop(&mut self) {
        if ARM_EXEMPT.swap(false, Ordering::Relaxed) {
            return;
        }
        let us = (embassy_time::Instant::now() - self.0).as_micros() as u32;
        ARM_MAX_US.fetch_max(us, Ordering::Relaxed);
        if us > ARM_BUDGET_US {
            ARM_OVER_BUDGET.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Exempt the CURRENT iteration from the arm watchdog. For the documented
/// by-design parks only (voice PTT holds the loop while the finger is down);
/// everything else must fit the budget and gets measured.
pub fn arm_exempt() {
    ARM_EXEMPT.store(true, Ordering::Relaxed);
}

// ============================================================================
// Log ring buffer (for TCP `logs` streaming)
// ============================================================================

/// TCP port for the WiFi debug console (`watchctl` / `tools/ui_test.py`).
pub const DEBUG_TCP_PORT: u16 = 5555;
/// Max wait for the client's initial `auth <token>\n` line.
const TCP_AUTH_TIMEOUT: Duration = Duration::from_secs(3);
/// Heap-backed log ring capacity (bytes) drained by TCP `logs`.
const LOG_RING_CAP: usize = 3072;
/// Max TCP input line length (`auth ` + long token, or any console command).
const TCP_LINE_CAP: usize = 160;
/// Single-line `[DBGCON]` reply capacity (matches `report_perf` max length).
const REPLY_CAP: usize = 384;
/// TCP socket RX/TX buffer sizes (heap-allocated while listening).
const TCP_RX_BUF: usize = 1024;
const TCP_TX_BUF: usize = 1024;

const fn non_empty(o: Option<&'static str>) -> Option<&'static str> {
    match o {
        Some(s) if !s.is_empty() => Some(s),
        _ => None,
    }
}

/// Shared secret for the WiFi debug channel (`WATCH_DEBUG_TOKEN` preferred,
/// fallback `WATCH_HA_TOKEN`, matching `tools/watchctl::debug_token()`).
/// `None` when both are unset or empty -> fail closed.
const fn debug_token() -> Option<&'static str> {
    match non_empty(option_env!("WATCH_DEBUG_TOKEN")) {
        Some(t) => Some(t),
        None => non_empty(option_env!("WATCH_HA_TOKEN")),
    }
}

/// True iff a non-empty WiFi debug token was baked into this build.
pub const fn has_tcp_token() -> bool {
    debug_token().is_some()
}

/// Constant-time comparison against the fixed-length secret `expected`.
/// Always iterates `expected.len()` bytes without short-circuiting.
fn ct_eq(given: &[u8], expected: &[u8]) -> bool {
    let mut diff = if given.len() == expected.len() { 0u8 } else { 1u8 };
    for (i, &e) in expected.iter().enumerate() {
        let g = given.get(i).copied().unwrap_or(0);
        diff |= core::hint::black_box(g ^ e);
    }
    core::hint::black_box(diff) == 0
}

struct LogRing {
    buf: Vec<u8>,
    /// Total bytes written since boot (monotonic). Valid bytes live in
    /// `[total.saturating_sub(buf.len() as u64) .. total]` modulo `buf.len()`.
    total: u64,
}

static LOG_RING: Mutex<RefCell<LogRing>> = Mutex::new(RefCell::new(LogRing {
    buf: Vec::new(),
    total: 0,
}));
static LOG_RING_INIT: AtomicBool = AtomicBool::new(false);
static LOG_WAKE: Signal<CriticalSectionRawMutex, ()> = Signal::new();

fn ensure_log_ring() {
    if LOG_RING_INIT.swap(true, Ordering::AcqRel) {
        return;
    }
    let mut v = Vec::new();
    if v.try_reserve_exact(LOG_RING_CAP).is_ok() {
        v.resize(LOG_RING_CAP, 0);
        critical_section::with(|cs| {
            LOG_RING.borrow(cs).borrow_mut().buf = v;
        });
    }
}

/// Append one line (adding `\n` if absent) into the debug log ring and wake
/// any active TCP `logs` streamer.
pub fn log_line(line: &str) {
    if line.is_empty() {
        return;
    }
    ensure_log_ring();
    let bytes = line.as_bytes();
    let add_nl = !bytes.ends_with(b"\n");
    let wrote = critical_section::with(|cs| {
        let mut r = LOG_RING.borrow(cs).borrow_mut();
        let cap = r.buf.len();
        if cap == 0 {
            return false;
        }
        let push_slice = |r: &mut LogRing, data: &[u8]| {
            let cap = r.buf.len();
            let data = if data.len() > cap {
                &data[data.len() - cap..]
            } else {
                data
            };
            let start = (r.total as usize) % cap;
            let first = core::cmp::min(data.len(), cap - start);
            r.buf[start..start + first].copy_from_slice(&data[..first]);
            let rem = data.len() - first;
            if rem > 0 {
                r.buf[..rem].copy_from_slice(&data[first..]);
            }
            r.total = r.total.wrapping_add(data.len() as u64);
        };
        push_slice(&mut r, bytes);
        if add_nl {
            push_slice(&mut r, b"\n");
        }
        true
    });
    if wrote {
        LOG_WAKE.signal(());
    }
}

/// Format into a small stack buffer and push into the debug log ring.
pub fn log_fmt(args: core::fmt::Arguments<'_>) {
    let mut s: heapless::String<256> = heapless::String::new();
    let _ = s.write_fmt(args);
    log_line(s.as_str());
}

/// Format once, print to serial via `println!`, and mirror into the log ring.
pub fn log_println(args: core::fmt::Arguments<'_>) {
    let mut s: heapless::String<256> = heapless::String::new();
    let _ = s.write_fmt(args);
    println!("{}", s);
    log_line(s.as_str());
}

/// Starting cursor for a fresh `logs` stream: oldest retained byte, advanced
/// past any partial leading line after wrap.
fn log_ring_start_cursor() -> u64 {
    critical_section::with(|cs| {
        let r = LOG_RING.borrow(cs).borrow();
        let cap = r.buf.len() as u64;
        if cap == 0 || r.total == 0 {
            return r.total;
        }
        if r.total <= cap {
            return 0;
        }
        let oldest = r.total - cap;
        let mut c = oldest;
        while c < r.total {
            if r.buf[(c as usize) % (cap as usize)] == b'\n' {
                return c + 1;
            }
            c += 1;
        }
        r.total
    })
}

/// Copy up to `dst.len()` unread bytes starting at `*cursor`, advancing it.
fn log_ring_read(cursor: &mut u64, dst: &mut [u8]) -> usize {
    critical_section::with(|cs| {
        let r = LOG_RING.borrow(cs).borrow();
        let cap = r.buf.len();
        if cap == 0 {
            return 0;
        }
        let oldest = r.total.saturating_sub(cap as u64);
        if *cursor < oldest {
            let mut c = oldest;
            while c < r.total {
                if r.buf[(c as usize) % cap] == b'\n' {
                    c += 1;
                    break;
                }
                c += 1;
            }
            *cursor = c;
        }
        let avail = r.total.saturating_sub(*cursor) as usize;
        let n = core::cmp::min(avail, dst.len());
        if n == 0 {
            return 0;
        }
        let start = (*cursor as usize) % cap;
        let first = core::cmp::min(n, cap - start);
        dst[..first].copy_from_slice(&r.buf[start..start + first]);
        let rem = n - first;
        if rem > 0 {
            dst[first..n].copy_from_slice(&r.buf[..rem]);
        }
        *cursor += n as u64;
        n
    })
}

/// Fallible `Box::pin` so `debug_tcp_task`'s future stays off `.bss` without
/// risking an OOM panic.
fn try_pin<F: Future>(future: F) -> Option<Pin<Box<F>>> {
    let layout = Layout::new::<F>();
    if layout.size() == 0 {
        return Some(Box::pin(future));
    }
    // SAFETY: `layout.size() > 0`.
    let ptr = NonNull::new(unsafe { alloc::alloc::alloc(layout) })?.cast::<F>();
    // SAFETY: freshly allocated memory matching `F`'s layout, initialised
    // before handing ownership to `Box`.
    let boxed = unsafe {
        ptr.write(future);
        Box::from_raw(ptr.as_ptr())
    };
    Some(Box::into_pin(boxed))
}

// ============================================================================
// Console tasks (USB-Serial-JTAG + WiFi TCP)
// ============================================================================

/// The debug-console task: read newline-delimited commands from the
/// USB-Serial-JTAG RX, echo each command's result on the SAME serial (via
/// `println!`), and inject synthetic input / report state.
#[embassy_executor::task]
pub async fn debug_console_task(mut usb: UsbSerialJtag<'static, Async>) -> ! {
    log_println(format_args!("[DBGCON] ready"));
    let mut line = [0u8; 96];
    let mut len = 0usize;
    let mut buf = [0u8; 32];
    loop {
        let n = usb.read(&mut buf).await.unwrap_or(0);
        for &b in &buf[..n] {
            match b {
                b'\n' | b'\r' => {
                    if len > 0 {
                        let mut reply: heapless::String<REPLY_CAP> = heapless::String::new();
                        handle_line(&line[..len], &mut reply);
                        if !reply.is_empty() {
                            println!("{}", reply);
                            log_line(reply.as_str());
                        }
                        len = 0;
                    }
                }
                _ => {
                    if len < line.len() {
                        line[len] = b;
                        len += 1;
                    } else {
                        // Overflow: drop the line so parsing stays deterministic.
                        len = 0;
                        log_println(format_args!("[DBGCON] err line-too-long"));
                    }
                }
            }
        }
    }
}

/// WiFi TCP debug-console server (port 5555, token-gated, fail-closed).
/// Single active client at a time; fails closed immediately if neither
/// `WATCH_DEBUG_TOKEN` nor `WATCH_HA_TOKEN` was baked into this build.
#[embassy_executor::task]
pub async fn debug_tcp_task(stack: Stack<'static>) {
    let Some(token) = debug_token() else {
        log_println(format_args!(
            "[DBGCON-TCP] disabled (WATCH_DEBUG_TOKEN / WATCH_HA_TOKEN unset)"
        ));
        return;
    };
    match try_pin(run_tcp_server(stack, token)) {
        Some(fut) => fut.await,
        None => log_println(format_args!(
            "[DBGCON-TCP] failed: no heap memory to start"
        )),
    }
}

async fn run_tcp_server(stack: Stack<'static>, token: &'static str) -> ! {
    let mut rx_buf = Vec::new();
    let mut tx_buf = Vec::new();
    if rx_buf.try_reserve_exact(TCP_RX_BUF).is_err()
        || tx_buf.try_reserve_exact(TCP_TX_BUF).is_err()
    {
        log_println(format_args!(
            "[DBGCON-TCP] failed: no heap for socket buffers"
        ));
        loop {
            Timer::after(Duration::from_secs(3600)).await;
        }
    }
    rx_buf.resize(TCP_RX_BUF, 0);
    tx_buf.resize(TCP_TX_BUF, 0);

    let mut last_ip: Option<[u8; 4]> = None;
    loop {
        stack.wait_config_up().await;
        let cur_ip = stack.config_v4().map(|c| c.address.address().octets());
        if cur_ip != last_ip {
            if let Some([a, b, c, d]) = cur_ip {
                log_println(format_args!(
                    "[DBGCON-TCP] listening on {a}.{b}.{c}.{d}:{DEBUG_TCP_PORT}"
                ));
            }
            last_ip = cur_ip;
        }

        let mut socket = TcpSocket::new(stack, &mut rx_buf, &mut tx_buf);
        socket.set_timeout(None);
        match select(socket.accept(DEBUG_TCP_PORT), stack.wait_config_down()).await {
            Either::First(Ok(())) => {
                serve_tcp_client(&mut socket, token).await;
                socket.close();
                let _ = with_timeout(Duration::from_millis(500), socket.flush()).await;
                socket.abort();
            }
            Either::First(Err(_)) => {
                socket.abort();
                Timer::after(Duration::from_millis(250)).await;
            }
            Either::Second(()) => {
                socket.abort();
                last_ip = None;
            }
        }
    }
}

struct TcpRxBuf {
    buf: [u8; 128],
    pos: usize,
    len: usize,
}

enum LineResult {
    Line(usize),
    Eof,
    TooLong,
    Io,
}

async fn read_line(
    socket: &mut TcpSocket<'_>,
    rx: &mut TcpRxBuf,
    line_buf: &mut [u8],
) -> LineResult {
    let mut out_len = 0usize;
    let mut overflow = false;
    loop {
        while rx.pos < rx.len {
            let b = rx.buf[rx.pos];
            rx.pos += 1;
            if b == b'\n' {
                if overflow {
                    return LineResult::TooLong;
                }
                if out_len > 0 && line_buf[out_len - 1] == b'\r' {
                    out_len -= 1;
                }
                return LineResult::Line(out_len);
            }
            if out_len < line_buf.len() {
                line_buf[out_len] = b;
                out_len += 1;
            } else {
                overflow = true;
            }
        }
        rx.pos = 0;
        rx.len = 0;
        match socket.read(&mut rx.buf).await {
            Ok(0) => {
                if out_len > 0 && !overflow {
                    if line_buf[out_len - 1] == b'\r' {
                        out_len -= 1;
                    }
                    return LineResult::Line(out_len);
                }
                return LineResult::Eof;
            }
            Ok(n) => rx.len = n,
            Err(_) => return LineResult::Io,
        }
    }
}

async fn tcp_write_all(socket: &mut TcpSocket<'_>, mut buf: &[u8]) -> Result<(), ()> {
    while !buf.is_empty() {
        match socket.write(buf).await {
            Ok(0) | Err(_) => return Err(()),
            Ok(n) => buf = &buf[n..],
        }
    }
    Ok(())
}

async fn tcp_write_line(socket: &mut TcpSocket<'_>, line: &[u8]) -> Result<(), ()> {
    tcp_write_all(socket, line).await?;
    tcp_write_all(socket, b"\n").await
}

async fn serve_tcp_client(socket: &mut TcpSocket<'_>, token: &'static str) {
    let mut rx = TcpRxBuf {
        buf: [0u8; 128],
        pos: 0,
        len: 0,
    };
    let mut line_buf = [0u8; TCP_LINE_CAP];

    // Step 1: fail-closed auth — first line must be `auth <token>` within 3 s.
    // Accepted silently (no reply line) so pipelined commands stay in sync
    // with `tools/ui_test.py` and `tools/watchctl`.
    let auth_ok = match with_timeout(TCP_AUTH_TIMEOUT, read_line(socket, &mut rx, &mut line_buf)).await {
        Ok(LineResult::Line(n)) => match line_buf[..n].strip_prefix(b"auth ") {
            Some(given) => ct_eq(given, token.as_bytes()),
            None => false,
        },
        _ => false,
    };
    if !auth_ok {
        log_println(format_args!("[DBGCON-TCP] auth rejected/timeout"));
        return;
    }

    socket.set_keep_alive(Some(Duration::from_secs(15)));
    socket.set_timeout(Some(Duration::from_secs(30)));
    log_println(format_args!("[DBGCON-TCP] client connected"));

    let mut reply: heapless::String<REPLY_CAP> = heapless::String::new();
    loop {
        match read_line(socket, &mut rx, &mut line_buf).await {
            LineResult::Line(0) => continue,
            LineResult::Line(n) => {
                if let Ok(s) = core::str::from_utf8(&line_buf[..n]) {
                    if s.trim() == "logs" {
                        stream_logs(socket).await;
                        break;
                    }
                }
                reply.clear();
                handle_line(&line_buf[..n], &mut reply);
                if !reply.is_empty() {
                    println!("{}", reply);
                    log_line(reply.as_str());
                    if tcp_write_line(socket, reply.as_bytes()).await.is_err() {
                        break;
                    }
                }
            }
            LineResult::TooLong => {
                let msg = "[DBGCON] err line-too-long";
                println!("{}", msg);
                log_line(msg);
                if tcp_write_line(socket, msg.as_bytes()).await.is_err() {
                    break;
                }
            }
            LineResult::Eof | LineResult::Io => break,
        }
    }
    log_println(format_args!("[DBGCON-TCP] client disconnected"));
}

async fn stream_logs(socket: &mut TcpSocket<'_>) {
    let mut cursor = log_ring_start_cursor();
    let mut chunk = [0u8; 256];
    let mut rx_sink = [0u8; 32];
    loop {
        let n = log_ring_read(&mut cursor, &mut chunk);
        if n > 0 {
            if tcp_write_all(socket, &chunk[..n]).await.is_err() {
                return;
            }
            continue;
        }
        match select(LOG_WAKE.wait(), socket.read(&mut rx_sink)).await {
            Either::First(()) => {}
            Either::Second(Ok(0) | Err(_)) => return,
            Either::Second(Ok(_)) => {}
        }
    }
}

/// Listed in `help` only where it exists, like `heap`.
const HELP_HTTPS: &str = if cfg!(feature = "https") { " | stt <ms> | ask <words> | https [release]" } else { "" };

fn handle_line(bytes: &[u8], out: &mut heapless::String<REPLY_CAP>) {
    let s = match core::str::from_utf8(bytes) {
        Ok(s) => s.trim(),
        Err(_) => {
            let _ = out.push_str("[DBGCON] err non-utf8");
            return;
        }
    };
    if s.is_empty() {
        return;
    }
    let mut it = s.split_ascii_whitespace();
    let cmd = it.next().unwrap_or("");
    match cmd {
        "tap" => {
            let x = it.next().and_then(|v| v.parse::<u16>().ok());
            let y = it.next().and_then(|v| v.parse::<u16>().ok());
            match (x, y) {
                (Some(x), Some(y)) => {
                    // Press then release -> a click at (x,y). handle_touch turns
                    // the press into PointerPressed and the release (at the same
                    // last_pos, direction Tap so it is not treated as a nav
                    // swipe) into PointerReleased == a click.
                    let press = Inject::Touch {
                        point: Some(TouchPoint { x, y, fingers: 1 }),
                        swipe: None,
                        start_y: y,
                        tap: false,
                    };
                    // A REAL finger yields several point frames per contact, so
                    // Slint always sees Pressed -> Moved(s) -> Released. The
                    // original two-frame tap produced the one sequence real
                    // hardware never sends (Pressed with no Moved), and Slint
                    // fired no `clicked` for it — 2026-08-25, proven by the
                    // [TOUCH] evidence lines. The hold frame makes the synthetic
                    // gesture indistinguishable from the slowest real tap.
                    let hold = Inject::Touch {
                        point: Some(TouchPoint { x, y, fingers: 1 }),
                        swipe: None,
                        start_y: y,
                        tap: false,
                    };
                    let release = Inject::Touch {
                        point: None,
                        swipe: Some(SwipeDirection::Tap),
                        start_y: y,
                        tap: true,
                    };
                    if queue(press) && queue(hold) && queue(release) {
                        let _ = write!(out, "[DBGCON] ok tap {} {}", x, y);
                    } else {
                        let _ = out.push_str("[DBGCON] err queue-full");
                    }
                }
                _ => {
                    let _ = out.push_str("[DBGCON] err usage: tap <x> <y>");
                }
            }
        }
        "swipe" => {
            let dir = match it.next() {
                Some("up") => Some(SwipeDirection::Up),
                Some("down") => Some(SwipeDirection::Down),
                Some("left") => Some(SwipeDirection::Left),
                Some("right") => Some(SwipeDirection::Right),
                _ => None,
            };
            match dir {
                Some(d) => {
                    // Navigation is driven by the swipe arg alone (no press
                    // frame needed). Optional trailing start_y drives the
                    // edge-zone gestures (#29/#32: ≥427 bottom, ≤75 top);
                    // default 206 = mid-screen, clear of the power-page
                    // brightness-slider band AND both edge zones.
                    let start_y = it
                        .next()
                        .and_then(|v| v.parse::<u16>().ok())
                        .unwrap_or(206);
                    let f = Inject::Touch {
                        point: None,
                        swipe: Some(d),
                        start_y,
                        tap: false,
                    };
                    if queue(f) {
                        let _ = write!(out, "[DBGCON] ok swipe {} y={}", dir_name(d), start_y);
                    } else {
                        let _ = out.push_str("[DBGCON] err queue-full");
                    }
                }
                None => {
                    let _ = out.push_str("[DBGCON] err usage: swipe up|down|left|right [start_y]");
                }
            }
        }
        "launch" => match it.next().and_then(|v| v.parse::<usize>().ok()) {
            Some(idx) => match registry::launch_state(idx) {
                Some(st) => {
                    if queue(Inject::Launch(idx)) {
                        let _ = write!(out, "[DBGCON] ok launch {} ({:?})", idx, st);
                    } else {
                        let _ = out.push_str("[DBGCON] err queue-full");
                    }
                }
                None => {
                    let _ = write!(out, "[DBGCON] err launch: bad index {}", idx);
                }
            },
            None => {
                let _ = out.push_str("[DBGCON] err usage: launch <idx>");
            }
        },
        "home" => {
            if queue(Inject::Home) {
                let _ = out.push_str("[DBGCON] ok home");
            } else {
                let _ = out.push_str("[DBGCON] err queue-full");
            }
        }
        "state" => {
            let s = critical_section::with(|cs| *UI_STATE.borrow(cs).borrow());
            let mut ip: heapless::String<15> = heapless::String::new();
            match s.ip {
                Some([a, b, c, d]) => {
                    let _ = write!(ip, "{a}.{b}.{c}.{d}");
                }
                None => {
                    let _ = write!(ip, "none");
                }
            }
            let _ = write!(
                out,
                "[DBGCON] state app={:?} page={} launcher={} screen={} wifi={} ble={} mesh={} modal={} story={}/{}/{}/{} ip={}",
                s.app,
                s.page,
                (s.app == AppState::Launcher) as u8,
                s.screen_state,
                s.wifi as u8,
                s.ble as u8,
                s.mesh_peers,
                s.modal,
                s.story.0,
                s.story.1,
                s.story.2 as u8,
                s.story.3 as u8,
                ip
            );
        }
        "perf" => report_perf(out),
        "logs" => {
            let _ = out.push_str("[DBGCON] err logs: TCP only (serial already streams)");
        }
        #[cfg(feature = "bard")]
        "bard" => {
            // bard [prompt words...] — generate a short story on-device and
            // print it. Proves the SBRD engine fits + runs on real silicon.
            let rest = it.clone().collect::<heapless::Vec<&str, 16>>();
            let mut prompt: heapless::String<128> = heapless::String::new();
            for (i, w) in rest.iter().enumerate() {
                if i > 0 {
                    let _ = prompt.push(' ');
                }
                let _ = prompt.push_str(w);
            }
            let p = if prompt.is_empty() {
                "Once upon a time"
            } else {
                prompt.as_str()
            };
            // Seed varies per call so repeated invocations differ; derived
            // from uptime is unavailable here, so a fixed-but-distinct seed.
            crate::apps::bard::generate(p, 0xC0FFEE, 160);
            let _ = out.push_str("[DBGCON] ok bard");
        }
        #[cfg(feature = "cast")]
        "cast" => {
            // cast <a.b.c.d> <w> <h>  |  cast off
            if it.clone().next() == Some("off") {
                let _ = queue(Inject::Cast { ip: [0; 4], w: 0, h: 0, on: false });
                let _ = out.push_str("[DBGCON] ok cast off");
            } else {
                let ip = it.next().and_then(parse_ipv4);
                let w = it.next().and_then(|v| v.parse::<u8>().ok());
                let h = it.next().and_then(|v| v.parse::<u8>().ok());
                match (ip, w, h) {
                    (Some(ip), Some(w), Some(h)) if w > 0 && h > 0 => {
                        let _ = queue(Inject::Cast { ip, w, h, on: true });
                        let _ = write!(
                            out,
                            "[DBGCON] ok cast {}.{}.{}.{} {}x{}",
                            ip[0], ip[1], ip[2], ip[3], w, h
                        );
                    }
                    _ => {
                        let _ = out.push_str("[DBGCON] err usage: cast <a.b.c.d> <w> <h> | cast off");
                    }
                }
            }
        }
        "beep" => {
            // On-glass playback probe (#23): synthesize the Snake beep on the
            // stack and queue it. The amp rises via the main loop's per-tick
            // service_amp — no shared peripherals needed from this task. A
            // no-op input frame is queued too: it wakes the (possibly 1 Hz /
            // parked) main loop immediately, so the amp raise is prompt.
            let mut buf = [0u8; 1600];
            let n = mic_dsp::fill_tone_mono_s16le(&mut buf, 16_000, 800, 50, 12_000, 2);
            let queued = crate::peripherals::audio_out::play_pcm(&buf[..n]);
            let _ = queue(Inject::Touch { point: None, swipe: None, start_y: 0, tap: false });
            let _ = write!(out, "[DBGCON] ok beep ({} of {} B queued)", queued, n);
        }
        "chime" => {
            // Fire the FULL watch-ping chime (#58) on a single watch — the same
            // path a received ping takes (chime_task → play_all streams the whole
            // 480 ms melody, not play_pcm's 128 ms-truncated stub). Wakes the main
            // loop so the per-tick service_amp raises the amp promptly.
            let (sent, n, err) = crate::peripherals::audio_out::play_chime();
            let _ = queue(Inject::Touch { point: None, swipe: None, start_y: 0, tap: false });
            let _ = write!(out, "[DBGCON] ok chime sent={} first={}B err={}", sent, n, err);
        }
        #[cfg(feature = "https")]
        // On the Ask or Message screen: as if the button were held for this long.
        "stt" => match it.next().and_then(|v| v.parse::<u32>().ok()) {
            Some(ms @ 1..=20_000) => {
                STT_HOLD_MS.store(ms, Ordering::Relaxed);
                let _ = write!(out, "[DBGCON] ok stt {ms}");
            }
            _ => {
                let _ = out.push_str("[DBGCON] err usage: stt <ms>");
            }
        },
        #[cfg(feature = "https")]
        "ask" => match s.split_once(' ') {
            Some((_, question)) => {
                let question = Some(question.trim().into());
                critical_section::with(|cs| *ASK.borrow(cs).borrow_mut() = question);
                let _ = out.push_str("[DBGCON] ok ask");
            }
            None => {
                let _ = out.push_str("[DBGCON] err usage: ask <words>");
            }
        },
        #[cfg(feature = "https")]
        "https" => {
            use crate::net::{net_task, tls};
            match it.next() {
                None if tls::Host::LlmGateway.name().is_none() => {
                    let _ = out.push_str("[DBGCON] err https: LLM_HOST is not set in this build");
                }
                None if net_task::send(net_task::NetCmd::Https) => {
                    let _ = out.push_str("[DBGCON] ok https");
                }
                None => {
                    let _ = out.push_str("[DBGCON] err queue-full");
                }
                Some("release") => {
                    tls::release();
                    let (free, largest) = crate::net::tls_mem::pool();
                    let _ = write!(
                        out,
                        "[DBGCON] ok https release, reclaimed free={free} largest={largest}"
                    );
                }
                Some(_) => {
                    let _ = out.push_str("[DBGCON] err usage: https [release]");
                }
            }
        }
        "ping" => {
            let _ = out.push_str("[DBGCON] ok pong");
        }
        // Bracket an ARBITRARY runtime event with the heap-hooks size histogram
        // (#75). `heap_mark`/`heap_span` in main.rs only bracket boot spans
        // (scene / wifi / ble), so nothing could attribute an allocation burst
        // caused by a tap. First call marks, each later call reports the delta
        // since the mark and re-marks -- so `heap` / tap / `heap` yields the
        // per-size-class cost of that tap alone.
        //
        // This exists to test whether the CHAR page's measured ~10.7 KB is
        // `PartialRendererCache` (a slab doubling = ONE large-bucket alloc, plus
        // one 16 B `Box<PropertyTracker>` per rendered item = a burst in bucket
        // 0). `[POOL]` cannot answer it: that cache is a PRIVATE struct in
        // i-slint-core, so it is not reachable from the vendored renderer and
        // not addable to `pool_capacities()`.
        #[cfg(feature = "heap-hooks")]
        "heap" => {
            let now = crate::heap_hooks::snapshot();
            let prev = critical_section::with(|cs| HEAP_MARK.borrow(cs).replace(Some(now)));
            match prev {
                None => {
                    let _ = out.push_str("[DBGCON] ok heap mark");
                }
                Some(since) => {
                    crate::heap_hooks::report("dbgcon", &since);
                    let _ = out.push_str("[DBGCON] ok heap");
                }
            }
        }
        // `heap` is listed only when it EXISTS. A help text that advertises a
        // command which answers "err unknown" sends the reader looking for a typo
        // in their own input rather than at their feature flags.
        #[cfg(feature = "heap-hooks")]
        "help" => {
            let _ = write!(
                out,
                "[DBGCON] cmds: tap <x> <y> | swipe up|down|left|right | launch <idx> | home | state | perf | beep | chime | logs | ping | heap{HELP_HTTPS}"
            );
        }
        #[cfg(not(feature = "heap-hooks"))]
        "help" => {
            let _ = write!(
                out,
                "[DBGCON] cmds: tap <x> <y> | swipe up|down|left|right | launch <idx> | home | state | perf | beep | chime | logs | ping{HELP_HTTPS}"
            );
        }
        _ => {
            let _ = write!(out, "[DBGCON] err unknown: {}", cmd);
        }
    }
}

/// Copy the ring out under a short critical section, then format into `out`
/// OUTSIDE the CS (never hold interrupts off across a whole TX FIFO drain).
fn report_perf(out: &mut heapless::String<REPLY_CAP>) {
    let (samples, count) = critical_section::with(|cs| {
        let r = PERF.borrow(cs).borrow();
        let n = core::cmp::min(r.count as usize, PERF_N);
        let mut out = [0u32; PERF_N];
        // Reorder oldest -> newest into a local copy.
        for (i, slot) in out.iter_mut().enumerate().take(n) {
            *slot = r.us[(r.head + PERF_N - n + i) % PERF_N];
        }
        (out, r.count)
    });
    let n = core::cmp::min(count as usize, PERF_N);
    let mut max = 0u32;
    let mut sum: u64 = 0;
    let _ = write!(out, "[DBGCON] perf count={} n={} frames_us=[", count, n);
    for (i, &v) in samples.iter().take(n).enumerate() {
        max = max.max(v);
        sum += v as u64;
        if i > 0 {
            let _ = out.push(',');
        }
        let _ = write!(out, "{}", v);
    }
    let avg = if n > 0 { (sum / n as u64) as u32 } else { 0 };
    // Loop-body watchdog (#53): worst body + over-budget count since the last
    // read (both reset here so a host script gets per-test-step numbers).
    let arm_max = ARM_MAX_US.swap(0, Ordering::Relaxed);
    let arm_over = ARM_OVER_BUDGET.swap(0, Ordering::Relaxed);
    let _ = write!(
        out,
        "] max_us={} avg_us={} arm_max_us={} arm_over10ms={}",
        max, avg, arm_max, arm_over
    );
}

fn dir_name(d: SwipeDirection) -> &'static str {
    match d {
        SwipeDirection::Up => "up",
        SwipeDirection::Down => "down",
        SwipeDirection::Left => "left",
        SwipeDirection::Right => "right",
        SwipeDirection::Tap => "tap",
    }
}
