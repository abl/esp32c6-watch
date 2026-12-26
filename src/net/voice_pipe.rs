//! Single-connection proxied voice pipeline (`GET /v1/voice` WebSocket on
//! `cloud/watch-agent`).
//!
//! Replaces the old 3-connection, 2-host Ask flow (Deepgram STT -> watch-agent
//! LLM -> Deepgram TTS) with **one** resumed TLS connection to [`Host::LlmGateway`]:
//!
//! 1. [`open_and_upload`] upgrades `/v1/voice?mode={ask|stt}&speak={1|0}`,
//!    streams 16 kHz s16le mic PCM as binary WebSocket frames while the button
//!    is held, sends `{"type":"end"}` on release, and returns once the server
//!    delivers the finalized transcript — keeping the TLS socket open.
//! 2. [`VoiceSession::wait_answer`] reads the assistant's text answer on that
//!    same socket (caching any piggybacked audio bytes in `early_audio`).
//! 3. [`VoiceSession::speak`] streams the server's <= 2048 B binary mu-law
//!    audio frames directly into the ES8311 playback ring on that same socket.
//!
//! All large state lives on the heap via fallible allocation so the main loop's
//! static stack budget is unchanged.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::alloc::Layout;
use core::cell::RefCell;
use core::fmt::Write as _;
use core::ptr::NonNull;

use embassy_futures::select::{select, Either};
use embassy_net::Stack;
use embassy_time::{with_timeout, Duration, Instant, Timer};
use esp_println::println;
use heapless::String;
use stt_proto::voice::{Event, Reader, TtsVoice};
use stt_proto::{frame, Error, BINARY, FRAME_EXTRA, TEXT};

use crate::peripherals::mic_capture::MicReceiver;

use super::ask::{AskReply, MAX_ANSWER};
use super::https;
use super::tls::{self, Host, TlsConn, TlsError};
use super::voice_buf::{BufferedSource, CaptureBuf};
use super::voice_stt::{PcmSource, MAX_TRANSCRIPT};

/// 16 ms of mic audio per binary WS frame (one mic DMA chunk; keeps the boxed
/// upload future small and cuts mic-to-wire latency in half).
const AUDIO: usize = 512;
const WIFI_TIMEOUT: Duration = Duration::from_secs(20);
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
const TRANSCRIPT_TIMEOUT: Duration = Duration::from_secs(8);
const ANSWER_TIMEOUT: Duration = Duration::from_secs(20);
const LOOK: Duration = Duration::from_millis(60);

/// True when the single-connection `/v1/voice` pipeline on `watch-agent` should
/// be used instead of direct Deepgram + separate `/v1/chat/completions`.
pub const fn enabled() -> bool {
    super::ask::enabled() && (tls::is_cloudflare_gateway() || !super::deepgram::enabled())
}

/// Fallible `Box::new`: returns `None` instead of rebooting on OOM.
fn try_box<T>(value: T) -> Option<Box<T>> {
    let layout = Layout::new::<T>();
    if layout.size() == 0 {
        return Some(Box::new(value));
    }
    // SAFETY: layout size > 0.
    let ptr = NonNull::new(unsafe { alloc::alloc::alloc(layout) })?.cast::<T>();
    // SAFETY: fresh global-allocator memory matching `T`'s layout, initialized before boxing.
    unsafe {
        ptr.write(value);
        Some(Box::from_raw(ptr.as_ptr()))
    }
}

/// Open `/v1/voice` session carried across STT -> Thinking -> Speaking on one
/// TLS connection. Always heap-allocated (`Box<VoiceSession>`).
pub struct VoiceSession {
    conn: TlsConn<'static>,
    reader: Reader<MAX_TRANSCRIPT, MAX_ANSWER, 96>,
    /// Any mu-law bytes that arrived in the same TLS record as `{"type":"answer"}`.
    early_audio: Vec<u8>,
    done: bool,
    started: Instant,
}

impl VoiceSession {
    /// Finalized transcript produced during [`open_and_upload`].
    pub fn transcript(&self) -> &str {
        self.reader.transcript()
    }

    /// Waits for `{"type":"answer"}` on the already-open connection.
    /// `Ok(None)` means the user tapped to cancel.
    pub async fn wait_answer(
        &mut self,
        should_stop: &mut dyn FnMut() -> bool,
    ) -> Result<Option<AskReply>, &'static str> {
        if !self.reader.answer().is_empty() {
            let cmds = self.reader.cmds();
            return Ok(Some(AskReply {
                text: self.reader.answer().into(),
                cmds: if cmds.is_empty() { None } else { Some(cmds.into()) },
            }));
        }
        if self.done || self.reader.closed() {
            return Err("The assistant had no answer");
        }
        let stopped = async {
            while !should_stop() {
                Timer::after(LOOK).await;
            }
        };
        let wait = async {
            let mut buf = [0u8; 512];
            loop {
                let n = self.conn.read(&mut buf).await.map_err(explain_ask)?;
                if n == 0 {
                    return Err("No answer from assistant");
                }
                let mut got_answer = false;
                let mut got_error = false;
                self.reader
                    .feed(&buf[..n], |ev| match ev {
                        Event::Answer => got_answer = true,
                        Event::Error => got_error = true,
                        Event::Audio(chunk) => {
                            if self.early_audio.try_reserve(chunk.len()).is_ok() {
                                self.early_audio.extend_from_slice(chunk);
                            }
                        }
                        Event::Done | Event::Closed => self.done = true,
                        _ => {}
                    })
                    .map_err(explain_proto)?;
                if got_error {
                    println!("[VOICE] server error: {}", self.reader.error());
                    return Err("Assistant error");
                }
                if got_answer {
                    let text = self.reader.answer();
                    let cmds = self.reader.cmds();
                    println!(
                        "[VOICE] answer={} B cmds={} B after {} ms",
                        text.len(),
                        cmds.len(),
                        self.started.elapsed().as_millis(),
                    );
                    if text.is_empty() {
                        return Err("The assistant had no answer");
                    }
                    return Ok(AskReply {
                        text: text.into(),
                        cmds: if cmds.is_empty() { None } else { Some(cmds.into()) },
                    });
                }
                if self.done || self.reader.closed() {
                    return Err("The assistant had no answer");
                }
            }
        };
        match select(with_timeout(ANSWER_TIMEOUT, wait), stopped).await {
            Either::First(Ok(res)) => res.map(Some),
            Either::First(Err(_)) => {
                println!("[VOICE] answer timeout after {} s", ANSWER_TIMEOUT.as_secs());
                Err("No answer in time")
            }
            Either::Second(()) => {
                println!("[VOICE] cancelled while thinking");
                Ok(None)
            }
        }
    }

    /// Streams raw 16 kHz mu-law audio frames from the already-open WebSocket
    /// directly into the ES8311 playback ring.
    #[cfg(feature = "tts")]
    pub async fn speak<I: embedded_hal::i2c::I2c>(
        &mut self,
        amp: &mut esp_hal::gpio::Output<'static>,
        codec: &mut crate::peripherals::audio::Es8311<I>,
        should_stop: &mut dyn FnMut() -> bool,
    ) -> Result<crate::net::voice_tts::Spoken, &'static str> {
        speech::speak_stream(self, amp, codec, should_stop).await
    }

    /// Cleanly closes the WebSocket / TLS connection (keeping the saved session warm).
    pub async fn close(self) {
        self.conn.close().await;
    }
}

/// Connects to `/v1/voice` while mic audio is already being buffered into `buf`,
/// drains the ADPCM backlog then streams live 16 kHz PCM, and returns the still-open
/// [`VoiceSession`] once the transcript arrives (`Ok(None)` on quick-tap / cancel).
///
/// When `ask_mode` is `false`, uses `mode=stt&speak=0` (Message / Story note).
/// Box the future (`https::try_pin`).
pub async fn open_and_upload(
    stack: Stack<'static>,
    buf: &RefCell<CaptureBuf>,
    rx: &MicReceiver,
    min_chunks: u32,
    ask_mode: bool,
    speak: bool,
    voice: TtsVoice,
    schedule: &str,
) -> Result<Option<Box<VoiceSession>>, &'static str> {
    let result = run_upload(stack, buf, rx, min_chunks, ask_mode, speak, voice, schedule).await;
    buf.borrow_mut().over = true;
    result
}

#[allow(clippy::too_many_arguments)]
async fn run_upload(
    stack: Stack<'static>,
    buf: &RefCell<CaptureBuf>,
    rx: &MicReceiver,
    min_chunks: u32,
    ask_mode: bool,
    speak: bool,
    voice: TtsVoice,
    schedule: &str,
) -> Result<Option<Box<VoiceSession>>, &'static str> {
    // 1. Wait for WiFi + DHCP while CaptureBuf compresses mic audio in RAM.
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
        println!("[VOICE] WiFi not ready after {} s", WIFI_TIMEOUT.as_secs());
        Err("WiFi failed")
    })?;
    if !wifi_ok {
        return Ok(None);
    }

    // 2. For legacy non-Cloudflare gateways using software P-384, defer a cold
    // handshake until capture ends or the buffer nears capacity. For Cloudflare
    // (TLS 1.3 + hardware-accelerated RSA-2048 + P-256 ECC), even a cold
    // handshake stalls < 15 ms (well inside the 48 ms mic DMA ring), so open
    // immediately in parallel!
    while !tls::is_cloudflare_gateway() && !tls::has_session(Host::LlmGateway) {
        let (done_cancel, ready_to_open) = {
            let b = buf.borrow();
            let cancel = b.cancelled || (b.capture_done && b.captured_chunks < min_chunks);
            (cancel, b.capture_done || b.near_full())
        };
        if done_cancel {
            return Ok(None);
        }
        if ready_to_open {
            break;
        }
        Timer::after(Duration::from_millis(30)).await;
    }

    {
        let b = buf.borrow();
        if b.cancelled || (b.capture_done && b.captured_chunks < min_chunks) {
            return Ok(None);
        }
    }

    // 3. Open TLS + WebSocket `/v1/voice`.
    let started = Instant::now();
    let mut session = with_timeout(OPEN_TIMEOUT, open(stack, buf, ask_mode, speak, voice, schedule))
        .await
        .unwrap_or_else(|_| {
            println!("[VOICE] not open after {} s", OPEN_TIMEOUT.as_secs());
            Err("Voice service timed out")
        })?;
    let open_ms = started.elapsed().as_millis();
    let resumed = session.conn.stats().resumed;

    // 4. Drain buffered ADPCM (decoded to 16 kHz PCM), then live 16 kHz PCM.
    let mut source = BufferedSource::new(buf, rx);
    match upload_and_wait_transcript(&mut session, &mut source, buf, open_ms, resumed).await {
        Ok(()) => Ok(Some(session)),
        Err(e) => {
            session.close().await;
            Err(e)
        }
    }
}

async fn open(
    stack: Stack<'static>,
    buf: &RefCell<CaptureBuf>,
    ask_mode: bool,
    speak: bool,
    voice: TtsVoice,
    schedule: &str,
) -> Result<Box<VoiceSession>, &'static str> {
    let host = Host::LlmGateway.name().ok_or("Voice host not configured")?;
    let mut conn = loop {
        if buf.borrow().cancelled {
            return Err("Cancelled");
        }
        match tls::connect_for_voice(stack).await {
            Ok(c) => break c,
            Err(TlsError::Busy | TlsError::ClockNotSet) => {
                Timer::after(Duration::from_millis(200)).await
            }
            Err(e) => return Err(explain_stt(e)),
        }
    };
    println!("[VOICE] connected ({:?})", conn.stats());

    let mode = if ask_mode { "ask" } else { "stt" };
    let speak_flag = if ask_mode && speak { "1" } else { "0" };
    let voice_model = voice.model();
    let sigil = crate::net::sigil::get().sigil.as_str();

    {
        let mut head = String::<512>::new();
        let mut ok = write!(
            head,
            "GET /v1/voice?mode={mode}&speak={speak_flag}&voice={voice_model} HTTP/1.1\r\n\
             Host: {host}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Authorization: {}\r\n\
             X-Watch-Sigil: {sigil}\r\n",
            https::AUTHORIZATION,
        )
        .is_ok();
        if ok && ask_mode && !schedule.is_empty() {
            ok = write!(head, "X-Watch-Schedule: {schedule}\r\n").is_ok();
        }
        if ok {
            ok = head.push_str("\r\n").is_ok();
        }
        if !ok {
            conn.close().await;
            return Err("Voice request too large");
        }
        if let Err(e) = conn.write(head.as_bytes()).await {
            conn.close().await;
            return Err(explain_stt(e));
        }
    }

    let mut session = match try_box(VoiceSession {
        conn,
        reader: Reader::new(),
        early_audio: Vec::new(),
        done: false,
        started: Instant::now(),
    }) {
        Some(s) => s,
        None => {
            println!("[VOICE] oom boxing VoiceSession, heap free={}", esp_alloc::HEAP.free());
            return Err("Out of memory - close a game");
        }
    };

    let mut buf = [0u8; 256];
    while !session.reader.open() {
        let n = match session.conn.read(&mut buf).await {
            Ok(0) => {
                session.close().await;
                return Err("Voice service closed");
            }
            Ok(n) => n,
            Err(e) => {
                session.close().await;
                return Err(explain_stt(e));
            }
        };
        if let Err(e) = session.reader.feed(&buf[..n], |_| {}) {
            session.close().await;
            return Err(explain_proto(e));
        }
    }
    Ok(session)
}

async fn upload_and_wait_transcript<S: PcmSource>(
    session: &mut VoiceSession,
    source: &mut S,
    cap: &RefCell<CaptureBuf>,
    open_ms: u64,
    resumed: bool,
) -> Result<(), &'static str> {
    let rng = esp_hal::rng::Rng::new();
    let mut sent = 0usize;
    {
        let mut pcm = [0u8; AUDIO];
        let mut out = [0u8; AUDIO + FRAME_EXTRA];
        let mut done_mic = false;

        while !done_mic {
            let mut have = 0;
            while have < AUDIO {
                let n = source.next_chunk(&mut pcm[have..]).await;
                if n == 0 {
                    done_mic = true;
                    break;
                }
                have += n;
            }
            if have > 0 {
                let len = frame(BINARY, &pcm[..have], rng.random().to_le_bytes(), &mut out)
                    .ok_or("Voice service error")?;
                session.conn.stream(&out[..len]).await.map_err(explain_stt)?;
                sent += have;
            }
            // Drain any early server messages without blocking capture.
            while session.conn.readable() {
                let n = session.conn.read(&mut out[..256]).await.map_err(explain_stt)?;
                if n == 0 {
                    session.done = true;
                    break;
                }
                let mut got_err = false;
                session
                    .reader
                    .feed(&out[..n], |ev| match ev {
                        Event::Error => got_err = true,
                        Event::Done | Event::Closed => session.done = true,
                        _ => {}
                    })
                    .map_err(explain_proto)?;
                if got_err {
                    println!("[VOICE] server error: {}", session.reader.error());
                    return Err("Speech service error");
                }
            }
        }

        let len = frame(TEXT, b"{\"type\":\"end\"}", rng.random().to_le_bytes(), &mut out)
            .ok_or("Voice service error")?;
        session.conn.write(&out[..len]).await.map_err(explain_stt)?;
    }

    let stopped = Instant::now();
    let wait = async {
        let mut buf = [0u8; 384];
        let mut got_transcript = false;
        while !got_transcript && !session.done && !session.reader.closed() {
            let n = session.conn.read(&mut buf).await.map_err(explain_stt)?;
            if n == 0 {
                session.done = true;
                break;
            }
            let mut got_err = false;
            session
                .reader
                .feed(&buf[..n], |ev| match ev {
                    Event::Transcript => got_transcript = true,
                    Event::Error => got_err = true,
                    Event::Audio(chunk) => {
                        if session.early_audio.try_reserve(chunk.len()).is_ok() {
                            session.early_audio.extend_from_slice(chunk);
                        }
                    }
                    Event::Done | Event::Closed => session.done = true,
                    _ => {}
                })
                .map_err(explain_proto)?;
            if got_err {
                println!("[VOICE] server error: {}", session.reader.error());
                return Err("Speech service error");
            }
        }
        Ok(())
    };

    let res = with_timeout(TRANSCRIPT_TIMEOUT, wait)
        .await
        .unwrap_or(Err("No answer from speech service"));

    let (buf_ms, peak_slabs, dropped) = {
        let b = cap.borrow();
        (b.buffered_ms(), b.peak_slabs, b.dropped_chunks)
    };
    println!(
        "[VOICE] open={open_ms} ms ({}) buf={buf_ms} ms ({peak_slabs} slabs, {dropped} drop) audio={} ms stt={} ms text={} B",
        if resumed { "resumed" } else { "full" },
        sent / 32,
        stopped.elapsed().as_millis(),
        session.reader.transcript().len(),
    );
    res
}

fn explain_stt(e: TlsError) -> &'static str {
    println!("[VOICE] connection: {e:?}");
    match e {
        TlsError::NoMemory => "Out of memory - close a game",
        TlsError::Certificate(_) => "Voice service not trusted",
        TlsError::Timeout => "Voice service timed out",
        _ => "No connection to voice service",
    }
}

fn explain_ask(e: TlsError) -> &'static str {
    println!("[VOICE] ask connection: {e:?}");
    match e {
        TlsError::NoMemory => "Out of memory - close a game",
        TlsError::Certificate(_) => "Assistant not trusted",
        _ => "No connection to assistant",
    }
}

fn explain_proto(e: Error) -> &'static str {
    println!("[VOICE] protocol: {e:?}");
    match e {
        Error::Status(401 | 403) => "Voice key refused",
        Error::Status(402 | 429) => "Voice quota used up",
        _ => "Voice service error",
    }
}

#[cfg(feature = "tts")]
mod speech {
    use alloc::vec::Vec;
    use core::cell::RefCell;
    use core::future::pending;

    use embedded_hal::i2c::I2c;
    use esp_hal::gpio::Output;

    use super::*;
    use crate::net::voice_tts::{pump, Pump, Spoken, StreamGuard};
    use crate::peripherals::audio::Es8311;
    use crate::peripherals::audio_out::{self, PLAY_CHUNK};

    const RING: [usize; 3] = [12 * 1024, 8 * 1024, 4 * 1024];
    const AHEAD: usize = 3 * 1024;
    const CHUNK: usize = PLAY_CHUNK / 2;
    const STALL_TIMEOUT: Duration = Duration::from_secs(6);
    const MAX_AUDIO: usize = 40 * 16_000;

    #[derive(Default)]
    struct Ring {
        buf: Vec<u8>,
        at: usize,
        len: usize,
        end: Option<Result<(), &'static str>>,
    }

    impl Ring {
        fn put(&mut self, data: &[u8]) -> usize {
            let n = data.len().min(self.buf.len() - self.len);
            for &b in &data[..n] {
                let i = (self.at + self.len) % self.buf.len();
                self.buf[i] = b;
                self.len += 1;
            }
            n
        }
        fn take(&mut self, out: &mut [u8]) -> usize {
            let n = out.len().min(self.len);
            for o in &mut out[..n] {
                *o = self.buf[self.at];
                self.at = (self.at + 1) % self.buf.len();
            }
            self.len -= n;
            n
        }
    }

    pub async fn speak_stream<I: I2c>(
        session: &mut VoiceSession,
        amp: &mut Output<'static>,
        codec: &mut Es8311<I>,
        should_stop: &mut dyn FnMut() -> bool,
    ) -> Result<Spoken, &'static str> {
        let buf = RING.iter().find_map(|&len| {
            let mut v = Vec::new();
            v.try_reserve_exact(len).ok()?;
            v.resize(len, 0);
            Some(v)
        });
        let Some(buf) = buf else {
            println!("[VOICE] oom allocating tts ring, heap free={}", esp_alloc::HEAP.free());
            return Err("Out of memory - close a game");
        };
        let ring = RefCell::new(Ring { buf, at: 0, len: 0, end: None });

        let download = async {
            let res = recv_audio(session, &ring).await;
            ring.borrow_mut().end = Some(res);
            pending::<()>().await
        };
        match select(play(&ring, amp, codec, should_stop), download).await {
            Either::First(res) => res,
            Either::Second(()) => Err("Voice error"),
        }
    }

    async fn push_all(ring: &RefCell<Ring>, mut data: &[u8]) {
        while !data.is_empty() {
            let n = ring.borrow_mut().put(data);
            data = &data[n..];
            if !data.is_empty() {
                Timer::after(Duration::from_millis(5)).await;
            }
        }
    }

    async fn recv_audio(
        session: &mut VoiceSession,
        ring: &RefCell<Ring>,
    ) -> Result<(), &'static str> {
        let mut total = 0usize;
        if !session.early_audio.is_empty() {
            let early = core::mem::take(&mut session.early_audio);
            total += early.len();
            push_all(ring, &early).await;
        }
        let mut raw = [0u8; 1024];
        let mut scratch = [0u8; 1024];
        while !session.done && !session.reader.closed() && total < MAX_AUDIO {
            let n = with_timeout(STALL_TIMEOUT, session.conn.read(&mut raw))
                .await
                .map_err(|_| "Voice stream stalled")?
                .map_err(explain_stt)?;
            if n == 0 {
                session.done = true;
                break;
            }
            let mut audio_len = 0usize;
            let mut got_err = false;
            session
                .reader
                .feed(&raw[..n], |ev| match ev {
                    Event::Audio(chunk) => {
                        let space = scratch.len().saturating_sub(audio_len);
                        let take = chunk.len().min(space);
                        scratch[audio_len..audio_len + take].copy_from_slice(&chunk[..take]);
                        audio_len += take;
                    }
                    Event::Error => got_err = true,
                    Event::Done | Event::Closed => session.done = true,
                    _ => {}
                })
                .map_err(explain_proto)?;
            if got_err {
                println!("[VOICE] tts error: {}", session.reader.error());
                return Err("Voice service error");
            }
            if audio_len > 0 {
                total += audio_len;
                push_all(ring, &scratch[..audio_len]).await;
            }
        }
        println!(
            "[VOICE] tts stream done: {} B, largest record {} B",
            total,
            session.conn.largest_record(),
        );
        Ok(())
    }

    async fn play<I: I2c>(
        ring: &RefCell<Ring>,
        amp: &mut Output<'static>,
        codec: &mut Es8311<I>,
        should_stop: &mut dyn FnMut() -> bool,
    ) -> Result<Spoken, &'static str> {
        let start = Instant::now();
        let mut looked = start;
        let (mut chunk, mut pcm) = ([0u8; CHUNK], [0u8; PLAY_CHUNK]);
        let (mut played, mut poll, mut gaps) = (0usize, 0u8, 0u32);
        let mut stream = None;
        let mut need = AHEAD;
        let outcome = loop {
            let (n, end) = {
                let mut ring = ring.borrow_mut();
                let n = if ring.len >= need || ring.end.is_some() {
                    ring.take(&mut chunk)
                } else {
                    0
                };
                (n, ring.end)
            };
            if n == 0 {
                match end {
                    Some(Err(e)) if played == 0 => return Err(e),
                    Some(Err(_)) => break Spoken::Interrupted { bytes: played },
                    Some(Ok(())) => break Spoken::Complete { bytes: played },
                    None => {}
                }
                if need < AHEAD {
                    need = AHEAD;
                    gaps += 1;
                }
                audio_out::service_amp(amp, codec);
                if looked.elapsed() >= LOOK {
                    looked = Instant::now();
                    if should_stop() {
                        break Spoken::Cancelled { bytes: played };
                    }
                }
                Timer::after(Duration::from_millis(5)).await;
                continue;
            }
            if stream.is_none() {
                println!("[VOICE] first sound after {} ms", start.elapsed().as_millis());
                audio_out::begin_stream();
                stream = Some(StreamGuard);
            }
            need = CHUNK;
            for (two, &byte) in pcm.chunks_exact_mut(2).zip(&chunk[..n]) {
                two.copy_from_slice(&tts_proto::mulaw(byte).to_le_bytes());
            }
            if let Pump::Stop(why) =
                pump(&pcm[..2 * n], &mut played, &mut poll, amp, codec, should_stop).await
            {
                audio_out::drain_queue();
                break why.with_bytes(played);
            }
        };
        audio_out::service_amp(amp, codec);
        println!(
            "[VOICE] {} {} ms of speech, {gaps} gaps",
            outcome.label(),
            outcome.duration_ms(),
        );
        Ok(outcome)
    }
}
