//! A spoken question answered: the transcript to a language model, and its answer to the
//! speaker by way of Deepgram's voices.
//!
//! [`answer`] is one HTTPS request to the gateway (`LLM_HOST`). [`speak`] fetches 16 kHz
//! mu-law audio, half the size of the PCM the speaker takes. Each needs the one TLS connection for
//! itself, so they run one after the other, after `net/deepgram.rs` is done with it.
//!
//! **Why [`speak`] has a buffer.** Deepgram sends about 2.5 times faster than real time,
//! but WiFi pauses, and the playback queue only covers 128 ms. The download runs beside the
//! playback and stays up to a second ahead of it.
//!
//! **Why it asks for a sentence at a time.** In a longer speech Deepgram gets so far ahead
//! of the player that it sends TLS records of up to 16 KB (on the watch after 9 s, measured
//! 2026-12-25). This build takes 8 KB, and the library cannot ask the server for less.
//!
//! Box these futures (`https::try_pin`). Dropping them is safe at any point.

use alloc::boxed::Box;

use embassy_futures::select::{select, Either};
use embassy_net::Stack;
use embassy_time::{with_timeout, Duration, Instant, Timer};
use esp_println::println;
use heapless::String;
use stt_proto::chat::{escape, Answer};

use super::https::{self, HttpsError, Request};
use super::tls::{Host, TlsError};

/// Which model answers, by the gateway's name for it. Fast matters most here.
const MODEL: &str = match option_env!("LLM_MODEL") {
    Some(m) => m,
    None => "cerebras/gpt-oss-120b",
};
/// The screen shows about 220 characters.
const INSTRUCTIONS: &str = "You answer questions asked by voice on a wristwatch. The answer is \
    read aloud, so reply in plain spoken English, in one to three short sentences of at most 14 \
    words each, without lists, Markdown, links or emoji. The question comes from speech \
    recognition and may contain mishearings.";
/// Longest answer kept: about 25 s of speech.
pub const MAX_ANSWER: usize = 400;
/// Includes the thoughts of a reasoning model, which are also why replies run to several KB.
const MAX_TOKENS: &str = "800";
const MAX_REPLY: usize = 64 * 1024;
/// From the question to the whole answer. Usually 1-2 s.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(20);
/// Between looks at the touch screen while waiting.
const LOOK: Duration = Duration::from_millis(60);

/// This build can answer questions.
pub const fn enabled() -> bool {
    https::has_key() && option_env!("LLM_HOST").is_some()
}

/// Answer from the assistant: spoken/display text plus optional watch-local
/// tool commands (`watch_cmds`, e.g. timers/alarms set via `cloud/watch-agent`).
pub struct AskReply {
    pub text: Box<str>,
    pub cmds: Option<Box<str>>,
}

/// Asks `question`. `Ok(None)`: `should_stop` returned true first. The answer is on the heap
/// because the caller, the main loop, would keep it in static RAM.
pub async fn answer(
    stack: Stack<'static>,
    question: &str,
    schedule: &str,
    should_stop: &mut dyn FnMut() -> bool,
) -> Result<Option<AskReply>, &'static str> {
    let stopped = async {
        while !should_stop() {
            Timer::after(LOOK).await;
        }
    };
    match select(with_timeout(ANSWER_TIMEOUT, ask(stack, question, schedule)), stopped).await {
        Either::First(Ok(result)) => result.map(Some),
        Either::First(Err(_)) => {
            println!("[ASK] no answer after {} s", ANSWER_TIMEOUT.as_secs());
            Err("No answer in time")
        }
        Either::Second(()) => {
            println!("[ASK] cancelled");
            Ok(None)
        }
    }
}

async fn ask(stack: Stack<'static>, question: &str, schedule: &str) -> Result<AskReply, &'static str> {
    let start = Instant::now();
    let mut body = String::<1400>::new();
    (|| {
        for part in ["{\"model\":\"", MODEL, "\",\"max_tokens\":", MAX_TOKENS, ",\"messages\":[{\"role\":\"system\",\"content\":\"", INSTRUCTIONS, "\"},{\"role\":\"user\",\"content\":\""] {
            body.push_str(part).ok()?;
        }
        escape(question, &mut body)?;
        body.push_str("\"}]}").ok()
    })()
    .ok_or("Question too long")?;
    let sigil = crate::net::sigil::get().sigil.as_str();
    let headers_with_sched = [
        ("Authorization", https::AUTHORIZATION),
        ("Content-Type", "application/json"),
        ("User-Agent", "generic-client"),
        ("X-Watch-Sigil", sigil),
        ("X-Watch-Schedule", schedule),
    ];
    let headers: &[(&str, &str)] = if schedule.is_empty() {
        &headers_with_sched[..4]
    } else {
        &headers_with_sched[..]
    };
    let req = Request {
        host: Host::LlmGateway,
        method: "POST",
        path: "/v1/chat/completions",
        headers,
        body: Some(body.as_bytes()),
        max_body: MAX_REPLY,
    };
    let mut reply = Answer::<MAX_ANSWER>::new();
    let result = loop {
        // Refused before anything was sent, so asking again is safe.
        match https::request(stack, &req, |status, part| if status == 200 { reply.feed(part) }).await {
            Err(HttpsError::Tls(TlsError::Busy | TlsError::ClockNotSet)) => Timer::after(Duration::from_millis(200)).await,
            r => break r,
        }
    };
    let r = result.map_err(|e| {
        println!("[ASK] failed: {e:?}");
        match e {
            HttpsError::Tls(TlsError::NoMemory) => "Out of memory - close a game",
            HttpsError::Tls(TlsError::Certificate(_)) => "Assistant not trusted",
            HttpsError::Tls(_) => "No connection to assistant",
            _ => "Assistant error",
        }
    })?;
    let text = reply.plain();
    let cmds = reply.cmds();
    println!(
        "[ASK] status={} {} handshake={} first_byte={} total={} ms reply={} B answer={} B cmds={} B",
        r.status,
        if r.tls.resumed { "resumed" } else { "full" },
        r.tls.handshake_ms,
        r.first_byte_ms,
        start.elapsed().as_millis(),
        r.body_len,
        text.len(),
        cmds.len(),
    );
    match r.status {
        200 if text.is_empty() => Err("The assistant had no answer"),
        200 => Ok(AskReply {
            text: text.as_str().into(),
            cmds: if cmds.is_empty() { None } else { Some(cmds.into()) },
        }),
        401 | 403 => Err("Assistant key refused"),
        402 | 429 => Err("Assistant quota used up"),
        _ => Err("Assistant error"),
    }
}

#[cfg(feature = "tts")]
pub use speech::speak;

#[cfg(feature = "tts")]
mod speech {
    use alloc::vec::Vec;
    use core::cell::RefCell;
    use core::future::pending;

    use embedded_hal::i2c::I2c;
    use esp_hal::gpio::Output;
    use https_proto::{Parser, Step};

    use super::*;
    use crate::net::deepgram;
    use crate::net::tls::{self, TlsConn};
    use crate::net::voice_tts::{pump, Pump, Spoken, StreamGuard};
    use crate::peripherals::audio::Es8311;
    use crate::peripherals::audio_out::{self, PLAY_CHUNK};
    use stt_proto::voice::TtsVoice;

    /// Audio kept ahead: 1 s, or half of that when memory is short.
    const RING: [usize; 2] = [16 * 1024, 8 * 1024];
    /// What must be there before playback starts, or starts again after running dry: 0.25 s.
    const AHEAD: usize = 4 * 1024;
    /// Bytes of mu-law in one chunk of PCM.
    const CHUNK: usize = PLAY_CHUNK / 2;
    /// Characters per request, see the top of this file.
    const PIECE: usize = 90;
    const START_TIMEOUT: Duration = Duration::from_secs(10);
    const STALL_TIMEOUT: Duration = Duration::from_secs(5);
    /// 40 s. A server that never stops must not hold the speaker for ever.
    const MAX_AUDIO: usize = 40 * 16_000;

    const HEAD: [&str; 4] = [
        "POST /v1/speak?model=",
        "&encoding=mulaw&sample_rate=16000&container=none \
         HTTP/1.1\r\nHost: api.deepgram.com\r\n\
         Content-Type: application/json\r\nAuthorization: Token ",
        "\r\nContent-Length: ",
        "\r\n\r\n",
    ];

    #[derive(Default)]
    struct Ring {
        buf: Vec<u8>,
        at: usize,
        len: usize,
        /// The largest TLS record so far, to see how close it gets to the limit.
        record: usize,
        /// Set once nothing more will come.
        end: Option<Result<(), &'static str>>,
    }

    impl Ring {
        /// Takes in as much of `data` as fits, and says how much that was.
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

    /// Reads `text` aloud. Runs on the main loop and holds it until the end, as
    /// `voice_tts::speak_text` does and for the same reasons: only here can the amplifier be
    /// switched on, and nothing may be drawn meanwhile. `should_stop` ends it early.
    pub async fn speak<I: I2c>(
        stack: Stack<'static>,
        text: &str,
        voice: TtsVoice,
        amp: &mut Output<'static>,
        codec: &mut Es8311<I>,
        should_stop: &mut dyn FnMut() -> bool,
    ) -> Result<Spoken, &'static str> {
        let ring = RefCell::new(Ring::default());
        let download = async {
            let result = fetch(stack, text, voice, &ring).await;
            ring.borrow_mut().end = Some(result);
            pending::<()>().await // the player decides when it is over
        };
        match select(play(&ring, amp, codec, should_stop), download).await {
            Either::First(result) => result,
            Either::Second(()) => Err("Voice error"), // cannot happen
        }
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
        // Bytes to wait for before the next chunk.
        let mut need = AHEAD;
        let outcome = loop {
            let (n, end) = {
                let mut ring = ring.borrow_mut();
                let n = if ring.len >= need || ring.end.is_some() { ring.take(&mut chunk) } else { 0 };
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
                    need = AHEAD; // ran dry: one longer gap is better than many short ones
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
                println!("[SAY] first sound after {} ms", start.elapsed().as_millis());
                audio_out::begin_stream();
                stream = Some(StreamGuard);
            }
            need = CHUNK;
            for (two, &byte) in pcm.chunks_exact_mut(2).zip(&chunk[..n]) {
                two.copy_from_slice(&tts_proto::mulaw(byte).to_le_bytes());
            }
            if let Pump::Stop(why) = pump(&pcm[..2 * n], &mut played, &mut poll, amp, codec, should_stop).await {
                audio_out::drain_queue();
                break why.with_bytes(played);
            }
        };
        audio_out::service_amp(amp, codec);
        println!("[SAY] {} {} ms of speech, {gaps} gaps, largest record {} B", outcome.label(), outcome.duration_ms(), ring.borrow().record);
        Ok(outcome)
    }

    async fn fetch(
        stack: Stack<'static>,
        text: &str,
        voice: TtsVoice,
        ring: &RefCell<Ring>,
    ) -> Result<(), &'static str> {
        let late = |_| "Voice service timed out";
        let mut conn = with_timeout(START_TIMEOUT, async {
            loop {
                match tls::connect_to_download(stack).await {
                    Err(TlsError::Busy) => Timer::after(Duration::from_millis(100)).await,
                    r => break r.map_err(explain),
                }
            }
        })
        .await
        .map_err(late)??;
        // After connecting, which checks that enough memory is left for the rest.
        let buf = RING.iter().find_map(|&len| {
            let mut buf = Vec::new();
            buf.try_reserve_exact(len).ok()?;
            buf.resize(len, 0);
            Some(buf)
        });
        ring.borrow_mut().buf = buf.ok_or("Out of memory - close a game")?;

        let mut total = 0;
        for piece in tts_proto::pieces(text, PIECE) {
            total += fetch_piece(&mut conn, piece, voice, ring).await?;
            if total >= MAX_AUDIO {
                break;
            }
        }
        ring.borrow_mut().end = Some(Ok(())); // do not keep the player waiting for this:
        conn.close().await;
        Ok(())
    }

    /// One request and its response; the connection can then take the next one. Returns the
    /// number of bytes.
    async fn fetch_piece(
        conn: &mut TlsConn<'_>,
        piece: &str,
        voice: TtsVoice,
        ring: &RefCell<Ring>,
    ) -> Result<usize, &'static str> {
        let mut body = String::<{ 2 * PIECE + 16 }>::new();
        (|| {
            body.push_str("{\"text\":\"").ok()?;
            escape(piece, &mut body)?;
            body.push_str("\"}").ok()
        })()
        .ok_or("Answer too long to speak")?;
        let mut digits = [0; 5];
        let length = decimal(body.len(), &mut digits);
        for part in [HEAD[0], voice.model(), HEAD[1], deepgram::KEY, HEAD[2], length, HEAD[3]] {
            conn.stream(part.as_bytes()).await.map_err(explain)?;
        }
        conn.write(body.as_bytes()).await.map_err(explain)?;

        let mut parser = Parser::new();
        let mut read = [0u8; 1024];
        let mut total = 0;
        loop {
            let n = with_timeout(STALL_TIMEOUT, conn.read(&mut read)).await.map_err(|_| "Voice service timed out")?.map_err(explain)?;
            if n == 0 {
                parser.finish().map_err(|_| "Voice cut short")?;
                return Ok(total);
            }
            ring.borrow_mut().record = conn.largest_record();
            let mut input = &read[..n];
            loop {
                let (used, step) = parser.feed(input).map_err(|_| "Voice service error")?;
                input = &input[used..];
                match step {
                    Step::More => break,
                    Step::Head(head) if head.status == 200 => {}
                    Step::Head(head) => {
                        println!("[SAY] refused: {}", head.status);
                        return Err(match head.status {
                            401 | 403 => "Speech key refused",
                            402 | 429 => "Speech quota used up",
                            _ => "Voice service error",
                        });
                    }
                    Step::Body(mut part) => {
                        total += part.len();
                        while !part.is_empty() {
                            let n = ring.borrow_mut().put(part);
                            part = &part[n..];
                            if n == 0 {
                                Timer::after(Duration::from_millis(5)).await;
                            }
                        }
                        if total >= MAX_AUDIO {
                            return Ok(total);
                        }
                    }
                    Step::Done => return Ok(total),
                }
            }
        }
    }

    /// `n` below 100,000 in digits.
    fn decimal(mut n: usize, out: &mut [u8; 5]) -> &str {
        let mut at = out.len();
        while at > 0 {
            at -= 1;
            out[at] = b'0' + (n % 10) as u8;
            n /= 10;
            if n == 0 {
                break;
            }
        }
        core::str::from_utf8(&out[at..]).unwrap_or("0")
    }

    fn explain(e: TlsError) -> &'static str {
        println!("[SAY] connection: {e:?}");
        match e {
            TlsError::NoMemory => "Out of memory - close a game",
            _ => "No connection to voice service",
        }
    }
}
