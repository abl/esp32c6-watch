//! Speech to text straight from the watch: mic PCM to Deepgram over a WebSocket while the
//! button is held, the transcript back a moment after it is released.
//!
//! The same job as [`super::voice_stt`], without the bridge. Protocol: `crates/stt-proto`.
//!
//! **Buffer while connecting.** The caller starts the mic the instant the button goes down
//! and compresses chunks into [`CaptureBuf`] (~4.25 KB/s ADPCM). When a resumable TLS
//! session is cached (≤ 5 ms freeze), we open immediately in parallel, drain the buffer,
//! and switch to live 16 kHz PCM. On a first handshake (~280 ms RSA freeze that would
//! overrun the 48 ms mic DMA ring), we wait until either capture finishes or the buffer
//! nears capacity before handshaking, so short utterances lose zero audio.

use core::cell::RefCell;

use embassy_net::Stack;
use embassy_time::{with_timeout, Duration, Instant, Timer};
use esp_println::println;
use heapless::String;
use stt_proto::{frame, Error, Reader, BINARY, FRAME_EXTRA, TEXT};

use crate::peripherals::mic_capture::MicReceiver;

use super::tls::{self, Host, TlsConn, TlsError};
use super::voice_buf::{BufferedSource, CaptureBuf};
use super::voice_stt::{PcmSource, MAX_TRANSCRIPT};

pub(super) const KEY: &str = match option_env!("DEEPGRAM_API_KEY") {
    Some(k) => k,
    None => "",
};
/// The WebSocket key only proves that no old HTTP cache is in the way, which TLS already
/// does, so a constant will do.
const HEAD: [&str; 2] = [
    "GET /v1/listen?model=nova-3&language=en&encoding=linear16&sample_rate=16000&channels=1\
     &smart_format=true&interim_results=false HTTP/1.1\r\nHost: api.deepgram.com\r\n\
     Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\n\
     Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nAuthorization: Token ",
    "\r\n\r\n",
];
/// 32 ms of audio per message: two mic chunks.
const AUDIO: usize = 1024;
/// Wait for WiFi association + DHCP while audio is buffered in RAM.
const WIFI_TIMEOUT: Duration = Duration::from_secs(20);
/// Once WiFi is up: bounds DNS + TCP + TLS + WebSocket 101 upgrade.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
/// From the end of the audio to the last word. Measured from a Mac: 0.06 s.
const FINISH_TIMEOUT: Duration = Duration::from_secs(5);

/// This build can transcribe without the bridge.
pub const fn enabled() -> bool {
    !KEY.is_empty()
}

/// Transcribes one utterance while mic audio is already being buffered into `buf`.
/// Returns `Ok("")` on quick-tap / user cancel (`buf.cancelled` or `< min_chunks`).
/// Box the future (`https::try_pin`).
pub async fn utterance(
    stack: Stack<'static>,
    buf: &RefCell<CaptureBuf>,
    rx: &MicReceiver,
    min_chunks: u32,
) -> Result<String<MAX_TRANSCRIPT>, &'static str> {
    let result = run(stack, buf, rx, min_chunks).await;
    buf.borrow_mut().over = true;
    result
}

async fn run(
    stack: Stack<'static>,
    buf: &RefCell<CaptureBuf>,
    rx: &MicReceiver,
    min_chunks: u32,
) -> Result<String<MAX_TRANSCRIPT>, &'static str> {
    // 1. Wait for WiFi + DHCP (bounded). Audio keeps buffering in CaptureBuf meanwhile.
    let wifi_ok = with_timeout(WIFI_TIMEOUT, async {
        loop {
            {
                let b = buf.borrow();
                if b.cancelled || (b.capture_done && b.captured_chunks < min_chunks) {
                    return Ok(false);
                }
            }
            if super::net_task::snapshot().phase.ready() {
                return Ok(true);
            }
            Timer::after(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        println!("[STT] WiFi not ready after {} s", WIFI_TIMEOUT.as_secs());
        Err("WiFi failed")
    })?;
    if !wifi_ok {
        return Ok(String::new());
    }

    // 2. On a first (non-resumed) TLS handshake, defer the ~280 ms blocking verify step
    // until either the user releases or the buffer nears capacity. Resumed sessions
    // freeze <= 5 ms and open immediately in parallel.
    while !tls::has_session(Host::Deepgram) {
        let (done_cancel, ready_to_open) = {
            let b = buf.borrow();
            let cancel = b.cancelled || (b.capture_done && b.captured_chunks < min_chunks);
            (cancel, b.capture_done || b.near_full())
        };
        if done_cancel {
            return Ok(String::new());
        }
        if ready_to_open {
            break;
        }
        Timer::after(Duration::from_millis(30)).await;
    }

    {
        let b = buf.borrow();
        if b.cancelled || (b.capture_done && b.captured_chunks < min_chunks) {
            return Ok(String::new());
        }
    }

    // 3. Open TLS + WebSocket to Deepgram.
    let start = Instant::now();
    let (mut conn, mut reader) = with_timeout(OPEN_TIMEOUT, open(stack, buf))
        .await
        .unwrap_or_else(|_| {
            println!("[STT] not open after {} s", OPEN_TIMEOUT.as_secs());
            Err("Speech service timed out")
        })?;
    let open_ms = start.elapsed().as_millis();
    let resumed = conn.stats().resumed;

    // 4. Stream buffered ADPCM (decoded to 16 kHz PCM), then live 16 kHz PCM until release.
    let mut source = BufferedSource::new(buf, rx);
    let r = talk(&mut conn, &mut reader, &mut source, buf, open_ms, resumed).await;
    conn.close().await;
    r
}

async fn open(
    stack: Stack<'static>,
    buf: &RefCell<CaptureBuf>,
) -> Result<(TlsConn<'static>, Reader<MAX_TRANSCRIPT>), &'static str> {
    let mut conn = loop {
        if buf.borrow().cancelled {
            return Err("Cancelled");
        }
        match tls::connect_for_stt(stack).await {
            Ok(c) => break c,
            // Just after boot: the time sync or the WiFi list may be using the connection.
            Err(TlsError::Busy | TlsError::ClockNotSet) => {
                Timer::after(Duration::from_millis(200)).await;
            }
            Err(e) => return Err(explain(e)),
        }
    };
    println!("[STT] connected ({:?})", conn.stats());
    for part in [HEAD[0], KEY, HEAD[1]] {
        conn.stream(part.as_bytes()).await.map_err(explain)?;
    }
    let mut reader = Reader::new();
    while !reader.open() {
        receive(&mut conn, &mut reader).await?;
    }
    Ok((conn, reader))
}

/// One read. `Ok(false)` at the end of the connection.
async fn receive(conn: &mut TlsConn<'_>, reader: &mut Reader<MAX_TRANSCRIPT>) -> Result<bool, &'static str> {
    let mut buf = [0u8; 512];
    let n = conn.read(&mut buf).await.map_err(explain)?;
    reader.feed(&buf[..n]).map_err(|e| {
        println!("[STT] refused: {e:?}");
        match e {
            Error::Status(401 | 403) => "Speech key refused",
            Error::Status(402 | 429) => "Speech quota used up",
            _ => "Speech service error",
        }
    })?;
    Ok(n > 0)
}

async fn talk<S: PcmSource>(
    conn: &mut TlsConn<'_>,
    reader: &mut Reader<MAX_TRANSCRIPT>,
    source: &mut S,
    cap: &RefCell<CaptureBuf>,
    open_ms: u64,
    resumed: bool,
) -> Result<String<MAX_TRANSCRIPT>, &'static str> {
    let rng = esp_hal::rng::Rng::new();
    let mut pcm = [0u8; AUDIO];
    let mut out = [0u8; AUDIO + FRAME_EXTRA];
    let (mut sent, mut done) = (0usize, false);
    while !done {
        let mut have = 0;
        while have < AUDIO {
            let n = source.next_chunk(&mut pcm[have..]).await;
            if n == 0 {
                done = true;
                break;
            }
            have += n;
        }
        if have > 0 {
            let len = frame(BINARY, &pcm[..have], rng.random().to_le_bytes(), &mut out).ok_or("Speech service error")?;
            conn.stream(&out[..len]).await.map_err(explain)?;
            sent += have;
        }
        // Phrases arrive while we talk; left unread, they would fill the socket. Only when
        // something is there, because a read must not be dropped halfway.
        while conn.readable() {
            receive(conn, reader).await?;
        }
    }
    let stopped = Instant::now();
    let len = frame(TEXT, b"{\"type\":\"CloseStream\"}", rng.random().to_le_bytes(), &mut out).ok_or("Speech service error")?;
    conn.write(&out[..len]).await.map_err(explain)?;
    let rest = with_timeout(FINISH_TIMEOUT, async {
        while !reader.closed() && receive(conn, reader).await? {}
        Ok(())
    })
    .await
    .unwrap_or(Err("No answer from speech service"));
    let (buf_ms, peak_slabs, dropped) = {
        let b = cap.borrow();
        (b.buffered_ms(), b.peak_slabs, b.dropped_chunks)
    };
    println!(
        "[STT] open={open_ms} ms ({}) buf={buf_ms} ms ({peak_slabs} slabs, {dropped} drop) audio={} ms answer={} ms text={} B {}",
        if resumed { "resumed" } else { "full" },
        sent / 32,
        stopped.elapsed().as_millis(),
        reader.text().len(),
        if rest.is_ok() { "ok" } else { "cut short" },
    );
    let mut text = String::new();
    let _ = text.push_str(reader.text()); // same capacity
    // Better part of a sentence than none.
    if text.is_empty() {
        rest?;
    }
    Ok(text)
}

fn explain(e: TlsError) -> &'static str {
    println!("[STT] connection: {e:?}");
    match e {
        TlsError::NoMemory => "Out of memory - close a game",
        TlsError::Certificate(_) => "Speech service not trusted",
        TlsError::Timeout => "Speech service timed out",
        _ => "No connection to speech service",
    }
}
