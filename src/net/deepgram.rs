//! Speech to text straight from the watch: mic PCM to Deepgram over a WebSocket while the
//! button is held, the transcript back a moment after it is released.
//!
//! The same job as [`super::voice_stt`], without the bridge. Protocol: `crates/stt-proto`.
//!
//! **Connect first, then record.** A first handshake freezes the executor for about 0.3 s,
//! six times what the mic's DMA ring holds. So the caller starts the mic only at
//! [`Phase::Ready`]. Later presses resume the TLS session and are ready much sooner.

use core::cell::Cell;

use embassy_net::Stack;
use embassy_time::{with_timeout, Duration, Instant, Timer};
use esp_println::println;
use heapless::String;
use stt_proto::{frame, Error, Reader, BINARY, FRAME_EXTRA, TEXT};

use super::tls::{self, Host, TlsConn, TlsError};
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
/// WiFi is up by now; this bounds everything up to the server's "go ahead".
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
/// From the end of the audio to the last word. Measured from a Mac: 0.06 s.
const FINISH_TIMEOUT: Duration = Duration::from_secs(5);

/// Where an utterance is. Shared by the connection and whoever watches the button.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Phase {
    Connecting,
    /// Connected. The caller may start the mic, then set `Recording`.
    Ready,
    Recording,
    /// Released before `Ready`: set by the caller.
    Cancelled,
    /// Over, well or not. Nobody needs to watch the button any more.
    Over,
}

/// This build can transcribe without the bridge.
pub const fn enabled() -> bool {
    !KEY.is_empty()
}

/// Transcribes one utterance. `source` ends it by returning 0. Box the future.
pub async fn utterance<S: PcmSource>(
    stack: Stack<'static>,
    source: &mut S,
    phase: &Cell<Phase>,
) -> Result<String<MAX_TRANSCRIPT>, &'static str> {
    let start = Instant::now();
    let opened = with_timeout(OPEN_TIMEOUT, open(stack)).await.unwrap_or_else(|_| {
        println!("[STT] not open after {} s", OPEN_TIMEOUT.as_secs());
        Err("Speech service timed out")
    });
    let result = match opened {
        Ok((mut conn, mut reader)) => {
            let open_ms = start.elapsed().as_millis();
            let resumed = conn.stats().resumed;
            if phase.get() == Phase::Connecting {
                phase.set(Phase::Ready);
            }
            while phase.get() == Phase::Ready {
                Timer::after(Duration::from_millis(5)).await;
            }
            let r = if phase.get() == Phase::Recording {
                talk(&mut conn, &mut reader, source, open_ms, resumed).await
            } else {
                Ok(String::new())
            };
            conn.close().await;
            r
        }
        Err(e) => Err(e),
    };
    phase.set(Phase::Over);
    result
}

async fn open(stack: Stack<'static>) -> Result<(TlsConn<'static>, Reader<MAX_TRANSCRIPT>), &'static str> {
    let mut conn = loop {
        match tls::connect(stack, Host::Deepgram).await {
            Ok(c) => break c,
            // Just after boot: the time sync or the WiFi list may be using the connection.
            Err(TlsError::Busy | TlsError::ClockNotSet) => Timer::after(Duration::from_millis(200)).await,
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
    println!(
        "[STT] open={open_ms} ms ({}) audio={} ms answer={} ms text={} B {}",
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
