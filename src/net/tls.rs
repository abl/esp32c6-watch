//! Verified TLS connections, one at a time (spec 2026-12-24 §4-§8).
//!
//! [`connect`] resolves a [`Host`], opens a TCP connection and does the
//! handshake. It returns only after the server's certificate chain, name and
//! dates have been checked, so nothing can be sent to the wrong server. There is
//! no way to skip a check.
//!
//! ## What a connection costs
//!
//! 28-36 KB at the top of the reclaimed pool ([`tls_mem`]) during the handshake and
//! less after it, plus 6-10 KB of socket buffers on the ordinary heap. The first handshake with Deepgram blocks the executor, and
//! with it the UI and audio, for up to 280 ms at a time (an RSA/P-384 step that
//! cannot be split); the gateway's for up to 50 ms. Later ones resume a saved
//! session within 6 ms per step, but a server may refuse that at any time, so do
//! not connect while audio plays.
//!
//! Futures from here are 1-2 KB. Box them: an async task keeps what it awaits in
//! static RAM, which this firmware pays for in stack.
//!
//! ## Giving the memory back
//!
//! Dropping a [`TlsConn`], or a [`connect`] in progress, frees all of it at once.
//! Saved sessions stay, and keep games from starting. The screen that made the
//! connections calls [`release`] when it closes.
//!
//! ## Time
//!
//! A certificate check is only as good as the clock. [`set_clock`] is called with
//! NTP results only. The battery-backed clock will not do: mesh time is written
//! to it, and any device nearby can send that.

use core::cell::RefCell;
use core::convert::Infallible;
use core::ffi::{c_int, c_void, CStr};
use core::ptr::null_mut;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use embassy_net::{dns::DnsQueryType, tcp::TcpSocket, IpAddress, Stack};
use embassy_sync::blocking_mutex::{raw::CriticalSectionRawMutex, Mutex};
use embassy_sync::once_lock::OnceLock;
use embassy_time::{with_timeout, Duration, Instant, TimeoutError};
use esp_hal::peripherals::{ECC, RSA, SHA};
use esp_hal::rng::Rng;
use esp_println::println;
use mbedtls_rs::io::{ErrorType, Read, Write};
use mbedtls_rs::sys::{self, hook};
use mbedtls_rs::{
    Certificate, ClientSessionConfig, SavedSession, Session, SessionConfig, SessionError, Tls,
    TlsGroup, TlsSigAlg, TlsVersion, X509,
};
use mbedtls_rs_sys_esp::EspAccel;
use static_cell::StaticCell;
use tls_core::{Evidence, Fault, Records};

use crate::drivers::framebuffer::Framebuffer;
use crate::net::tls_mem::{self, Block, Buffer, Use};

const DNS_TIMEOUT: Duration = Duration::from_secs(5);
const TCP_TIMEOUT: Duration = Duration::from_secs(7);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest wait for the peer while reading or writing.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Being polite when closing is not worth more than this.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(3);
const RESET_TIMEOUT: Duration = Duration::from_millis(200);

/// Socket buffers, on the ordinary heap.
const RX_LEN: usize = 4096;
const TX_LEN: usize = 2048;
/// Deepgram gets live audio, 32 KB/s. What is on its way counts until confirmed, so this
/// must cover the round trip: 6 KB is 190 ms.
const TX_AUDIO: usize = 6144;
/// For [`connect_to_download`]: the same memory, but most of it for receiving.
const RX_DOWNLOAD: usize = RX_LEN + TX_AUDIO - TX_LEN;
/// For [`connect_for_voice`]: `/v1/voice` is half-duplex (PCM up during STT,
/// <= 2048 B mu-law frames down during TTS), so 4 KB each way covers > 8x RTT
/// to Cloudflare while leaving 4 KB more heap for `VoicePage` + `CaptureBuf`.
const RX_VOICE: usize = RX_LEN;
const TX_VOICE: usize = 4096;

/// What must stay free for the UI beside a new connection. Opening a screen took
/// up to 24 KB of it on the watch, mostly from the main pool.
const UI_RESERVE: usize = 20 * 1024;
/// Smaller reserve while the Ask/Message screen is already open and parked in
/// push-to-talk: no new screen can open, and the buffered audio itself is freed
/// slab-by-slab as soon as streaming begins.
pub const STT_RESERVE: usize = 6 * 1024;

/// Slices of elliptic-curve work between returns to the executor, in mbedTLS's
/// unit. 250 gives the 50 ms freeze above; without it the gateway's is 1 s.
const ECP_MAX_OPS: u32 = 250;

/// How long a saved session is offered. Deepgram forgets them after 2-3 minutes,
/// and a refused one is no use. For the gateway a day: resuming does not look at
/// the certificate again, so it must not go on for ever after that expires.
const DEEPGRAM_SESSION_LIFE: Duration = Duration::from_secs(120);
const GATEWAY_SESSION_LIFE: Duration = Duration::from_secs(24 * 3600);

/// A resumed handshake brings about 133 bytes, a full one over 3,800: it carries
/// the certificates. The library does not say which one took place.
const RESUMED_BELOW: usize = 1000;

// The clock counts from the NTP result with embassy's timer, which stands still
// in light sleep. Certificates would then be checked against a time in the past.
const _: () = assert!(
    !crate::AOD_LIGHT_SLEEP,
    "light sleep stops the clock that net/tls.rs checks certificates with: count sleep in first",
);

// ============================================================================
// Hosts
// ============================================================================

/// `text` followed by a NUL. `N` must be one more than its length.
const fn with_nul<const N: usize>(text: &str) -> [u8; N] {
    let text = text.as_bytes();
    assert!(text.len() + 1 == N);
    let mut out = [0; N];
    let mut i = 0;
    while i < text.len() {
        // Caught here, a URL is a build error instead of a failing DNS lookup.
        assert!(
            text[i] > b' ' && !matches!(text[i], b'/' | b':'),
            "LLM_HOST must be a host name only: no scheme, port or path",
        );
        out[i] = text[i];
        i += 1;
    }
    out
}

const LLM_HOST: &str = match option_env!("LLM_HOST") {
    Some(name) => name,
    None => "",
};
const LLM_HOST_CLOUDFLARE: bool = match option_env!("LLM_HOST_ROOT") {
    Some(root) => {
        let b = root.as_bytes();
        b.len() == 10
            && b[0] == b'c'
            && b[1] == b'l'
            && b[2] == b'o'
            && b[3] == b'u'
            && b[4] == b'd'
            && b[5] == b'f'
            && b[6] == b'l'
            && b[7] == b'a'
            && b[8] == b'r'
            && b[9] == b'e'
    }
    None => false,
};
const LLM_HOST_C: &CStr = match CStr::from_bytes_with_nul(&with_nul::<{ LLM_HOST.len() + 1 }>(LLM_HOST)) {
    Ok(name) => name,
    Err(_) => panic!("LLM_HOST contains a NUL"),
};
const WIFI_LIST_HOST: &str = match option_env!("WIFI_LIST_HOST") {
    Some(name) => name,
    None => "",
};
const WIFI_LIST_HOST_C: &CStr = match CStr::from_bytes_with_nul(&with_nul::<{ WIFI_LIST_HOST.len() + 1 }>(WIFI_LIST_HOST)) {
    Ok(name) => name,
    Err(_) => panic!("WIFI_LIST_HOST contains a NUL"),
};

/// Whether `LLM_HOST` points at our Cloudflare Worker (`LLM_HOST_ROOT="cloudflare"`).
pub(super) const fn is_cloudflare_gateway() -> bool {
    LLM_HOST_CLOUDFLARE
}

/// The servers this firmware talks to. A closed list, so that no code can send an
/// API key to a server of someone else's choosing.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Host {
    /// `LLM_HOST` at build time. This repository is public, so it is not here.
    LlmGateway,
    /// Speech recognition (net/deepgram.rs).
    Deepgram,
    /// The WiFi list, `WIFI_LIST_HOST` at build time (`cloud/wifi-list`).
    WifiList,
}

/// Cloudflare RSA CA bundle: GTS WR1 intermediate (RSA-2048, valid until
/// 2029-02-20) plus self-signed GTS Root R1 (RSA-4096, valid until 2036-06-22).
/// Paired with RSA-only `signature_algorithms` and P-256 ECDHE, Cloudflare
/// negotiates TLS 1.3 (1-RTT) with its RSA-2048 leaf signed by WR1 — 100%
/// hardware-accelerated on ESP32-C6 (Op2048 RSA + P-256 ECC), with GTS Root R1
/// providing automatic fallback if Cloudflare ever rotates WR1.
const CLOUDFLARE_RSA_CA_BUNDLE: &CStr = match CStr::from_bytes_with_nul(
    concat!(include_str!("certs/cloudflare_rsa_bundle.pem"), "\0").as_bytes(),
) {
    Ok(pem) => pem,
    Err(_) => panic!("cloudflare_rsa_bundle.pem contains an interior NUL"),
};

impl Host {
    /// The host name, unless this build has none.
    pub fn name(self) -> Option<&'static str> {
        self.c_name()?.to_str().ok()
    }

    fn c_name(self) -> Option<&'static CStr> {
        match self {
            Host::LlmGateway if LLM_HOST.is_empty() => None,
            Host::LlmGateway => Some(LLM_HOST_C),
            Host::Deepgram => Some(c"api.deepgram.com"),
            Host::WifiList if WIFI_LIST_HOST.is_empty() => None,
            Host::WifiList => Some(WIFI_LIST_HOST_C),
        }
    }

    const fn uses_cloudflare_rsa_tls13(self) -> bool {
        matches!(self, Host::WifiList) || (matches!(self, Host::LlmGateway) && LLM_HOST_CLOUDFLARE)
    }

    /// Build the trusted CA chain for this host inside the current TLS arena.
    fn ca_chain(self) -> Result<Certificate<'static>, SessionError> {
        match self {
            Host::LlmGateway if LLM_HOST_CLOUDFLARE => {
                Certificate::new(X509::PEM(CLOUDFLARE_RSA_CA_BUNDLE)).map_err(SessionError::MbedTls)
            }
            Host::LlmGateway => Certificate::new_no_copy(include_bytes!("certs/isrg_root_x2.der")),
            // ISRG Root X1, valid until 2035-06-04
            Host::Deepgram => Certificate::new_no_copy(include_bytes!("certs/isrg_root_x1.der")),
            Host::WifiList => {
                Certificate::new(X509::PEM(CLOUDFLARE_RSA_CA_BUNDLE)).map_err(SessionError::MbedTls)
            }
        }
    }

    /// Bytes for one connection, without the socket buffers: the measured peak of a
    /// full handshake (32,128 B for TLS 1.3 RSA-2048) plus headroom.
    const fn connection_len(self) -> usize {
        match self {
            Host::LlmGateway | Host::WifiList => 33_280,
            Host::Deepgram => 36_352,
        }
    }

    /// Bytes for a saved session, which includes the server's certificate and
    /// TLS 1.3 resumption ticket.
    const fn session_len(self) -> usize {
        match self {
            Host::LlmGateway | Host::WifiList => 3_584,
            Host::Deepgram => 4_352,
        }
    }

    const fn session_use(self) -> Use {
        match self {
            Host::LlmGateway => Use::GatewaySession,
            Host::Deepgram => Use::DeepgramSession,
            Host::WifiList => Use::WifiListSession,
        }
    }

    /// How long after saving it a session is still offered.
    const fn session_life(self) -> Duration {
        match self {
            Host::LlmGateway | Host::WifiList => GATEWAY_SESSION_LIFE,
            Host::Deepgram => DEEPGRAM_SESSION_LIFE,
        }
    }
}

// ============================================================================
// Errors
// ============================================================================

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum TlsError {
    /// This build has no name for the host (`LLM_HOST`), or [`init`] never ran.
    NotConfigured,
    /// Another connection is open. There is room for one.
    Busy,
    /// Not enough memory, or a game is running. Closing screens may help.
    NoMemory,
    /// No NTP time since boot, so certificates cannot be checked.
    ClockNotSet,
    /// The name could not be resolved.
    Dns,
    /// No TCP connection: no WiFi or lease, refused, or no answer.
    Tcp,
    /// The server stopped answering.
    Timeout,
    /// The server's certificate was refused, with mbedTLS's reasons
    /// (`MBEDTLS_X509_BADCERT_*`: 1 expired, 4 wrong name, 8 not trusted,
    /// 0x200 not valid yet). Never retried.
    Certificate(u32),
    /// The server sent a record over 8 KB, the largest this build can receive.
    RecordTooLarge,
    /// The connection broke without the server ending it properly. What was read
    /// may not be all, and an attacker can cause this.
    Truncated,
    /// The server hung up during the handshake or while we were sending, or the
    /// connection had failed before.
    Closed,
    /// Any other TLS failure; mbedTLS's error code.
    Protocol(i32),
}

impl TlsError {
    /// Whether a failed resumption with this error deserves a full handshake, at an
    /// address looked up anew. Bad certificates and lack of memory would only fail
    /// again.
    fn may_be_the_session(self) -> bool {
        matches!(
            self,
            TlsError::Tcp | TlsError::Timeout | TlsError::Closed | TlsError::Protocol(_)
        )
    }
}

// ============================================================================
// The library
// ============================================================================

static LIBRARY: OnceLock<Tls<'static>> = OnceLock::new();

/// Sets the library up. Call once at boot; until then [`connect`] fails.
///
/// The accelerators stay clocked off until a connection uses them. AES is left to
/// software on purpose: per 16 KB the hardware was slower, and both servers pick
/// ChaCha20 anyway.
pub fn init(sha: SHA<'static>, rsa: RSA<'static>, ecc: ECC<'static>) {
    static ACCEL: StaticCell<EspAccel<'static>> = StaticCell::new();
    static RNG: StaticCell<RadioRng> = StaticCell::new();

    let accel = ACCEL.init(EspAccel::new().with_sha(sha).with_rsa(rsa).with_ecc(ecc));
    let running = accel.start();
    // SAFETY: this is the first use of mbedTLS, as all of these require. The
    // hooks are `'static`, and the accelerators keep running because neither
    // guard is ever dropped.
    unsafe {
        tls_mem::install_hooks();
        hook::timer::hook_timer(Some(&CLOCK));
        hook::wall_clock::hook_wall_clock(Some(&CLOCK));
        core::mem::forget(running.hook());
    }
    core::mem::forget(running);
    // Panics once a `Tls` exists.
    mbedtls_rs::ecp::set_restartable_max_ops(ECP_MAX_OPS);
    // Fails only if there is a `Tls` already, and this is the only one.
    if let Ok(tls) = Tls::new(RNG.init(RadioRng(Rng::new()))) {
        let _ = LIBRARY.init(tls);
    }
}

/// The hardware generator, vouched for as a source of keys.
struct RadioRng(Rng);

impl rand_core::TryRng for RadioRng {
    type Error = Infallible;
    fn try_next_u32(&mut self) -> Result<u32, Infallible> {
        self.0.try_next_u32()
    }
    fn try_next_u64(&mut self) -> Result<u64, Infallible> {
        self.0.try_next_u64()
    }
    fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Infallible> {
        self.0.try_fill_bytes(dst)
    }
}

// The generator is a true random source while the radio is on, and mbedTLS draws
// from it only within a connection, which `connect` opens only with WiFi up.
impl rand_core::TryCryptoRng for RadioRng {}

/// The one libc function mbedTLS needs that nothing else in the image provides.
///
/// # Safety
/// As in C: `s` must be valid for reads up to the match or `n` bytes.
#[unsafe(no_mangle)]
unsafe extern "C" fn memchr(s: *const c_void, c: c_int, n: usize) -> *mut c_void {
    let s = s.cast::<u8>();
    for i in 0..n {
        // SAFETY: `i < n`, and every byte before was no match. Volatile keeps the
        // compiler from recognising the loop and replacing it with a call to
        // `memchr`.
        if unsafe { s.add(i).read_volatile() } == c as u8 {
            // SAFETY: as above.
            return unsafe { s.add(i) }.cast_mut().cast();
        }
    }
    null_mut()
}

// ============================================================================
// Clock
// ============================================================================

/// Unix time at boot by NTP; 0 = not known.
static BOOT_UNIX: AtomicU32 = AtomicU32::new(0);

/// Sets the time certificates are checked against. **Only for NTP results**; see
/// the module docs.
pub fn set_clock(ntp_unix: u32) {
    let uptime = Instant::now().as_secs() as u32;
    BOOT_UNIX.store(ntp_unix.saturating_sub(uptime), Ordering::Relaxed);
}

fn unix_now() -> Option<u64> {
    match BOOT_UNIX.load(Ordering::Relaxed) {
        0 => None,
        boot => Some(u64::from(boot) + Instant::now().as_secs()),
    }
}

struct Clock;
static CLOCK: Clock = Clock;

impl hook::timer::MbedtlsTimer for Clock {
    fn now(&self) -> sys::mbedtls_ms_time_t {
        Instant::now().as_millis() as _
    }
}

impl hook::wall_clock::MbedtlsWallClock for Clock {
    /// Without a time mbedTLS takes every certificate for expired.
    fn instant(&self) -> Option<sys::tm> {
        let t = https_proto::utc::from_unix(unix_now()?);
        Some(sys::tm {
            tm_sec: t.sec.into(),
            tm_min: t.min.into(),
            tm_hour: t.hour.into(),
            tm_mday: t.day.into(),
            tm_mon: c_int::from(t.month) - 1,
            tm_year: t.year - 1900,
            // mbedTLS does not read these.
            tm_wday: 0,
            tm_yday: 0,
            tm_isdst: 0,
        })
    }
}

// ============================================================================
// Saved sessions
// ============================================================================

/// A saved session and the memory it lives in. Fields drop in this order.
struct Kept {
    session: Option<SavedSession>,
    since: Instant,
    /// Where it was made. Deepgram's name leads to another site every few seconds,
    /// and each site knows only its own sessions: with a new lookup every time, 1
    /// of 11 was taken up.
    ip: IpAddress,
    block: Block,
}

// SAFETY: a session is plain memory in a `Block`, which any thread may free.
// (Only one thread runs this code anyway; a `static` wants the promise.)
unsafe impl Send for Kept {}

/// One per host. While a connection is being made, its entry is empty and
/// [`connect`] owns the session, so [`release`] cannot free it under mbedTLS.
static KEPT: Mutex<CriticalSectionRawMutex, RefCell<[Option<Kept>; 3]>> =
    Mutex::new(RefCell::new([const { None }; 3]));

/// How often [`release`] was called: tells a handshake that was under way then
/// not to leave a session behind.
static RELEASES: AtomicU32 = AtomicU32::new(0);

impl Kept {
    /// Where to resume the host's session, if there is a saved ticket/session worth offering.
    fn address(host: Host) -> Option<IpAddress> {
        KEPT.lock(|k| {
            let kept = &k.borrow()[host as usize];
            kept.as_ref()
                .filter(|k| k.session.is_some() && k.since.elapsed() <= host.session_life())
                .map(|k| k.ip)
        })
    }

    /// The host's session, or room for one that is to be made at `ip`.
    fn take(host: Host, ip: IpAddress) -> Option<Self> {
        let kept = KEPT.lock(|k| k.borrow_mut()[host as usize].take());
        kept.or_else(|| {
            let block = Block::open(host.session_use(), host.session_len())?;
            Some(Kept { session: None, since: Instant::now(), ip, block })
        })
    }

    /// Keeps the session for next time, unless [`release`] was called since
    /// `releases` was read.
    fn put(self, host: Host, releases: u32) {
        if RELEASES.load(Ordering::Relaxed) == releases {
            KEPT.lock(|k| k.borrow_mut()[host as usize] = Some(self));
        }
    }

    /// Frees saved sessions for all hosts other than `keep` to make room in the
    /// reclaimed pool for a new connection.
    fn drop_others(keep: Host) {
        let dropped: [Option<Kept>; 3] = KEPT.lock(|k| {
            let mut arr = k.borrow_mut();
            let mut out = [const { None }; 3];
            for (i, slot) in arr.iter_mut().enumerate() {
                if i != keep as usize {
                    out[i] = slot.take();
                }
            }
            out
        });
        drop(dropped);
    }
}

/// Whether a fresh saved TLS session is cached for `host` (resumed handshakes
/// avoid the ~280 ms first-handshake stall and already own their session block).
pub fn has_session(host: Host) -> bool {
    Kept::address(host).is_some()
}

/// Frees the saved sessions, a few KB that otherwise keep games from starting.
/// The next connection to each host then takes a full handshake.
///
/// Call it when the screen that made the connections closes. An open connection
/// is not affected; one still being made will not leave a session behind.
pub fn release() {
    RELEASES.fetch_add(1, Ordering::Relaxed);
    let kept = KEPT.lock(|k| core::mem::take(&mut *k.borrow_mut()));
    drop(kept);
}

// ============================================================================
// Connections
// ============================================================================

/// The right to have a connection. Dropping it, on whatever path, passes it on.
struct Lock;

static LOCKED: AtomicBool = AtomicBool::new(false);

impl Lock {
    fn take() -> Option<Self> {
        (!LOCKED.swap(true, Ordering::Acquire)).then_some(Lock)
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        LOCKED.store(false, Ordering::Release);
    }
}

/// The socket, watched for record sizes on the way in.
struct Wire<'a> {
    socket: TcpSocket<'a>,
    records: Records,
}

impl ErrorType for Wire<'_> {
    type Error = embassy_net::tcp::Error;
}

impl Read for Wire<'_> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        let n = Read::read(&mut self.socket, buf).await?;
        self.records.feed(&buf[..n]);
        Ok(n)
    }
}

impl Write for Wire<'_> {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        Write::write(&mut self.socket, buf).await
    }
    async fn flush(&mut self) -> Result<(), Self::Error> {
        Write::flush(&mut self.socket).await
    }
}

impl Wire<'_> {
    /// Ends the TCP connection now, and lets the reset go out before the socket
    /// is dropped (embassy-net's contract for `abort`).
    async fn reset(&mut self) {
        self.socket.abort();
        let _ = with_timeout(RESET_TIMEOUT, self.socket.flush()).await;
    }
}

/// How a connection came about.
#[derive(Clone, Copy, Debug)]
pub struct Stats {
    /// The server took up a saved session.
    pub resumed: bool,
    /// True when TLS 1.3 was negotiated (1-RTT full handshake).
    pub tls13: bool,
    /// 0 when resuming, which goes to the address of last time.
    pub dns_ms: u32,
    pub tcp_ms: u32,
    pub handshake_ms: u32,
    /// Bytes of the connection's block that were never used.
    pub spare: usize,
}

/// A session with the buffers of its socket. Fields drop in this order.
struct Link<'a> {
    session: Session<'a, Wire<'a>>,
    _buffers: [Buffer; 2],
}

/// An open connection to a verified server.
///
/// Dropping it frees everything but tells the server nothing; prefer
/// [`TlsConn::close`].
pub struct TlsConn<'a> {
    // Fields drop in this order: each lives in, or relies on, the next.
    link: Link<'a>,
    block: Block,
    _lock: Lock,
    host: Host,
    releases: u32,
    session_saved: bool,
    stats: Stats,
    /// An operation failed. mbedTLS's state is then undefined.
    broken: bool,
}

/// Connects to `host`, resuming the last session with it if there is one.
///
/// Refuses, without opening a connection, while another one is open, a game is
/// running, memory is short, there is no NTP time, or WiFi is down. Takes at most
/// 5 s for DNS and 17 s to connect. Resuming needs no DNS; if it fails, that is
/// another 17 s before a full handshake is tried, once.
///
/// Dropping the future is safe at any point.
///
/// **Sockets:** embassy-net panics when its last socket slot is taken. Call this
/// where `StackResources` in `main.rs` has one counted for it: in `net_task`.
pub async fn connect(stack: Stack<'static>, host: Host) -> Result<TlsConn<'static>, TlsError> {
    let tx = if host == Host::Deepgram { TX_AUDIO } else { TX_LEN };
    connect_with(stack, host, [RX_LEN, tx], UI_RESERVE).await
}

/// [`connect`] to Deepgram for buffered push-to-talk STT. Uses [`STT_RESERVE`]
/// because the Ask/Message overlay is already open and parked (no other screen
/// can open during the call), leaving more heap for buffered speech.
pub async fn connect_for_stt(stack: Stack<'static>) -> Result<TlsConn<'static>, TlsError> {
    connect_with(stack, Host::Deepgram, [RX_LEN, TX_AUDIO], STT_RESERVE).await
}

/// [`connect`] to Deepgram for audio in the other direction: twice the receive buffer,
/// which is what limits the speed when the round trip is long.
#[cfg(feature = "tts")]
pub async fn connect_to_download(stack: Stack<'static>) -> Result<TlsConn<'static>, TlsError> {
    connect_with(stack, Host::Deepgram, [RX_DOWNLOAD, TX_LEN], UI_RESERVE).await
}

/// Like [`connect_to_download`], for any [`Host`] (e.g. Cloudflare HTTPS OTA).
pub async fn connect_to_download_host(
    stack: Stack<'static>,
    host: Host,
) -> Result<TlsConn<'static>, TlsError> {
    connect_with(stack, host, [RX_DOWNLOAD, TX_LEN], UI_RESERVE).await
}

/// Connects to [`Host::LlmGateway`] with half-duplex audio buffers for the
/// single-connection `/v1/voice` WebSocket pipeline (mic PCM up, mu-law down).
/// Uses [`STT_RESERVE`] because the Ask/Message overlay is already open and parked.
pub async fn connect_for_voice(stack: Stack<'static>) -> Result<TlsConn<'static>, TlsError> {
    connect_with(stack, Host::LlmGateway, [RX_VOICE, TX_VOICE], STT_RESERVE).await
}

async fn connect_with(
    stack: Stack<'static>,
    host: Host,
    buffers: [usize; 2],
    reserve: usize,
) -> Result<TlsConn<'static>, TlsError> {
    let (Some(library), Some(name)) = (LIBRARY.try_get(), host.name()) else {
        return Err(TlsError::NotConfigured);
    };
    let lock = Lock::take().ok_or(TlsError::Busy)?;
    if unix_now().is_none() {
        return Err(TlsError::ClockNotSet);
    }
    if !stack.is_link_up() || stack.config_v4().is_none() {
        return Err(TlsError::Tcp);
    }

    let releases = RELEASES.load(Ordering::Relaxed);
    let mut resume_at = Kept::address(host);
    loop {
        let start = Instant::now();
        let ip = match resume_at {
            Some(ip) => ip,
            None => lookup(stack, name).await?,
        };
        let dns_ms = start.elapsed().as_millis() as u32;

        // After the lookup, so that nothing is held while waiting for it, and
        // without an `await` in between, so that what is checked here stays true.
        if Framebuffer::live() {
            return Err(TlsError::NoMemory);
        }
        // The session's room first: it stays when the connection is gone, so it
        // must be above it. Below, it would split the pool.
        let mut kept = Kept::take(host, ip).ok_or(TlsError::NoMemory)?;
        if resume_at.is_none() {
            kept.session = None; // too old
            kept.ip = ip;
        }
        let block = match Block::open(Use::Connection, host.connection_len()) {
            Some(b) => b,
            None => {
                // Evict stale sessions for other hosts before giving up on pool room.
                Kept::drop_others(host);
                match Block::open(Use::Connection, host.connection_len()) {
                    Some(b) => b,
                    None => {
                        let (free, largest) = tls_mem::pool();
                        println!("[TLS] {host:?}: no room, pool free={free} largest={largest}");
                        return Err(TlsError::NoMemory);
                    }
                }
            }
        };
        if esp_alloc::HEAP.free() < reserve + buffers[0] + buffers[1] {
            println!("[TLS] {host:?}: too little left for the UI, heap free={}", esp_alloc::HEAP.free());
            return Err(TlsError::NoMemory);
        }

        let (link, mut stats) =
            match open(stack, library, host, ip, &block, buffers, kept.session.as_ref()).await {
                Ok(opened) => opened,
                Err(e) if resume_at.is_some() && e.may_be_the_session() => {
                    println!("[TLS] {host:?}: resuming failed ({e:?}) - full handshake");
                    resume_at = None;
                    continue; // drops the session
                }
                Err(e) => return Err(e),
            };
        stats.dns_ms = dns_ms;
        stats.spare = block.least_free();
        block.trim();

        // Keep the top-of-pool `Kept` block reserved in `KEPT`. For TLS 1.2 the
        // session is exported immediately; for TLS 1.3 Cloudflare delivers the
        // NewSessionTicket post-handshake (processed on the first `read()`),
        // so `TlsConn::try_save_session` fills it into this same reserved block.
        kept.session = None;
        let mut session_saved = false;
        if !stats.tls13 {
            match kept.block.during(|| link.session.save()) {
                Ok(session) => {
                    kept.session = Some(session);
                    kept.since = Instant::now();
                    session_saved = true;
                }
                Err(e) => println!("[TLS] {host:?}: session not saved ({e})"),
            }
        }
        kept.put(host, releases);
        return Ok(TlsConn {
            link,
            block,
            _lock: lock,
            host,
            releases,
            session_saved,
            stats,
            broken: false,
        });
    }
}

async fn lookup(stack: Stack<'static>, name: &str) -> Result<IpAddress, TlsError> {
    match with_timeout(DNS_TIMEOUT, stack.dns_query(name, DnsQueryType::A)).await {
        Ok(Ok(ips)) => ips.first().copied().ok_or(TlsError::Dns),
        _ => Err(TlsError::Dns),
    }
}

/// One try: TCP and handshake, in `block`. On error everything in it is freed.
async fn open(
    stack: Stack<'static>,
    library: &'static Tls<'static>,
    host: Host,
    ip: IpAddress,
    block: &Block,
    [rx_len, tx_len]: [usize; 2],
    resume: Option<&SavedSession>,
) -> Result<(Link<'static>, Stats), TlsError> {
    // Declared before the session, hence dropped after it.
    let mut buffers = [
        Buffer::new(rx_len).ok_or(TlsError::NoMemory)?,
        Buffer::new(tx_len).ok_or(TlsError::NoMemory)?,
    ];
    let [rx, tx] = &mut buffers;
    // SAFETY: called once each. The socket gets the slices and goes into the
    // session, which is dropped before the buffers here and in `Link`.
    let (rx, tx) = unsafe { (rx.as_static(), tx.as_static()) };
    let mut socket = TcpSocket::new(stack, rx, tx);
    // Also gives up on a peer that stops acknowledging what we send.
    socket.set_timeout(Some(IDLE_TIMEOUT));
    let wire = Wire { socket, records: Records::new() };

    // Setting up before connecting: running out of memory here then needs no
    // connection.
    let setup = host.ca_chain().and_then(|root| {
        let cf_tls13 = host.uses_cloudflare_rsa_tls13();
        let config = SessionConfig::Client(ClientSessionConfig {
            ca_chain: Some(root),
            server_name: host.c_name(),
            // P-256 is the only curve with ESP32-C6 hardware ECC acceleration.
            key_exchange_groups: Some(&[TlsGroup::Secp256r1]),
            // For Cloudflare, advertise RSA-SHA256 sigalgs only so Cloudflare
            // serves its RSA-2048 WR1 chain (100% hardware-accelerated on C6)
            // instead of its software-only P-384 ECDSA chain.
            signature_algorithms: if cf_tls13 {
                Some(&[TlsSigAlg::RsaPssRsaeSha256, TlsSigAlg::RsaPkcs1Sha256])
            } else {
                None
            },
            // TLS 1.3 (1-RTT) for hardware-accelerated Cloudflare RSA-2048;
            // TLS 1.2 for legacy hosts that rely on ecp-restartable.
            max_version: if cf_tls13 { None } else { Some(TlsVersion::Tls1_2) },
            // Authentication mode `Required` is the default.
            ..ClientSessionConfig::new()
        });
        Session::new(library.reference(), wire, &config)
    });
    let mut session = setup.map_err(|e| cause(e, block, 0, 0, TlsError::Closed))?;

    let start = Instant::now();
    let connecting = session.stream().socket.connect((ip, 443));
    if !matches!(with_timeout(TCP_TIMEOUT, connecting).await, Ok(Ok(()))) {
        return Err(TlsError::Tcp);
    }
    let tcp_ms = start.elapsed().as_millis() as u32;

    let start = Instant::now();
    let handshake = async {
        match resume {
            Some(saved) => session.connect_with_session(saved).await,
            None => session.connect().await,
        }
    };
    let result = with_timeout(HANDSHAKE_TIMEOUT, handshake).await;
    let handshake_ms = start.elapsed().as_millis() as u32;

    let flags = session.tls_verification_details();
    let records = &session.stream().records;
    let (largest, received) = (records.largest(), records.received());
    let verdict = match result {
        // Even if mbedTLS got through somehow: something it wanted is missing.
        _ if block.failed() > 0 => Err(TlsError::NoMemory),
        Err(TimeoutError) => Err(TlsError::Timeout),
        Ok(Err(e)) => Err(cause(e, block, flags, largest, TlsError::Closed)),
        // `Required` rules this out. Nothing is sent on its word alone.
        Ok(Ok(())) if flags != 0 => Err(TlsError::Certificate(flags)),
        Ok(Ok(())) => Ok(()),
    };
    if let Err(e) = verdict {
        session.stream().reset().await;
        return Err(e);
    }
    let tls13 = session.tls_version() == Some(TlsVersion::Tls1_3);
    let stats = Stats {
        resumed: received < RESUMED_BELOW,
        tls13,
        dns_ms: 0,
        tcp_ms,
        handshake_ms,
        spare: 0,
    };
    Ok((Link { session, _buffers: buffers }, stats))
}

/// What a library error means. `lost` is for a connection that just ended.
fn cause(e: SessionError, block: &Block, flags: u32, largest: usize, lost: TlsError) -> TlsError {
    let e = match e {
        SessionError::Io(_) if block.failed() == 0 => return lost,
        SessionError::Io(_) => return TlsError::NoMemory,
        SessionError::MbedTls(e) => e,
    };
    let evidence = Evidence {
        code: e.code(),
        verify_flags: flags,
        refused: block.failed(),
        largest_record: largest,
        record_limit: sys::MBEDTLS_SSL_IN_CONTENT_LEN as usize,
    };
    match evidence.fault() {
        Fault::NoMemory => TlsError::NoMemory,
        Fault::Certificate(flags) => TlsError::Certificate(flags),
        Fault::RecordTooLarge => TlsError::RecordTooLarge,
        Fault::Protocol(code) => TlsError::Protocol(code),
    }
}

impl TlsConn<'_> {
    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// Bytes of the largest record received so far. More than 8 KB is fatal.
    #[cfg(feature = "tts")]
    pub fn largest_record(&mut self) -> usize {
        self.link.session.stream().records.largest()
    }

    /// Something has arrived, so [`TlsConn::read`] will not wait for long.
    pub fn readable(&mut self) -> bool {
        !self.broken && self.link.session.stream().socket.can_recv()
    }

    /// Reads what has arrived, waiting up to 30 s for something. `Ok(0)` means
    /// that the server ended the connection properly: nothing is missing.
    ///
    /// `buf` must not be empty, or `Ok(0)` would claim an end that never came.
    pub async fn read(&mut self, buf: &mut [u8]) -> Result<usize, TlsError> {
        if self.broken {
            return Err(TlsError::Closed);
        }
        if buf.is_empty() {
            return Err(TlsError::Protocol(sys::MBEDTLS_ERR_SSL_BAD_INPUT_DATA));
        }
        // mbedTLS would also return 0 for a connection closed without notice, if
        // its transport reported the end of the stream. mbedtls-rs's never does;
        // it fails with `Io` instead, which becomes `Truncated` here.
        let result = with_timeout(IDLE_TIMEOUT, self.link.session.read(buf)).await;
        let out = self.judge(result, TlsError::Truncated);
        if out.is_ok() && !self.session_saved {
            self.try_save_session();
        }
        out
    }

    /// Captures a post-handshake TLS 1.3 NewSessionTicket into this host's
    /// already-reserved `Kept` block once mbedTLS has processed it.
    fn try_save_session(&mut self) {
        if self.session_saved || self.broken || RELEASES.load(Ordering::Relaxed) != self.releases {
            return;
        }
        let maybe_kept = KEPT.lock(|k| k.borrow_mut()[self.host as usize].take());
        let Some(mut kept) = maybe_kept else {
            return;
        };
        kept.session = None;
        if let Ok(saved) = kept.block.during(|| self.link.session.save()) {
            kept.session = Some(saved);
            kept.since = Instant::now();
            self.session_saved = true;
        }
        kept.put(self.host, self.releases);
    }

    /// Sends all of `data`, and waits until the server has it.
    pub async fn write(&mut self, data: &[u8]) -> Result<(), TlsError> {
        self.stream(data).await?;
        let result = with_timeout(IDLE_TIMEOUT, self.link.session.flush()).await;
        self.judge(result, TlsError::Closed)
    }

    /// Hands all of `data` to the socket, which sends it by itself. For live audio:
    /// waiting for the server's confirmation after every piece is slower than speech.
    pub async fn stream(&mut self, mut data: &[u8]) -> Result<(), TlsError> {
        if self.broken {
            return Err(TlsError::Closed);
        }
        while !data.is_empty() {
            let result = with_timeout(IDLE_TIMEOUT, self.link.session.write(data)).await;
            let sent = self.judge(result, TlsError::Closed)?;
            data = data.get(sent..).unwrap_or(&[]);
        }
        Ok(())
    }

    fn judge<T>(
        &mut self,
        result: Result<Result<T, SessionError>, TimeoutError>,
        lost: TlsError,
    ) -> Result<T, TlsError> {
        let error = match result {
            Ok(Ok(value)) => return Ok(value),
            Err(TimeoutError) => TlsError::Timeout,
            Ok(Err(e)) => {
                let largest = self.link.session.stream().records.largest();
                cause(e, &self.block, 0, largest, lost)
            }
        };
        self.broken = true;
        Err(error)
    }

    /// Tells the server that this is the end, and frees everything.
    pub async fn close(mut self) {
        self.try_save_session();
        if !self.broken {
            let _ = with_timeout(CLOSE_TIMEOUT, self.link.session.close()).await;
        }
        self.link.session.stream().reset().await;
    }
}
