//! MC2 — mic capture: ES8311 ADC → I2S RX (stream DMA) → mono PCM chunks.
//!
//! Non-main.rs half of voice capture. Provides:
//!  - [`mic_capture_task`]: an embassy task that owns the built `I2sRx`, drains
//!    the stream DMA ring, extracts one channel to mono (16 kHz 16-bit LE),
//!    and pushes chunks into [`MIC_CHANNEL`] while [`RECORDING`] is set.
//!  - [`MicPcmSource`]: a [`voice_stt::PcmSource`] over the channel, so
//!    `voice_stt::stream_utterance` drains captured audio straight to the STT
//!    bridge. Ends (returns 0) as soon as `RECORDING` clears (push-to-talk release).
//!
//! The I2S RX peripheral + DMA ring are peripheral-owned, so MC5 constructs them
//! in main.rs and spawns [`mic_capture_task`] (see the module docs / hand-off
//! snippet). RX uses the blocking stream API polled from the task. The TX
//! side lives in [`silent_clock_task`]: the always-running full-duplex clock
//! master, which since v0.8.5 doubles as the playback seam (`audio_out`,
//! issue #23) — a clip swaps its idle silence loop for a fed playback stream.

use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU16, Ordering};

use embassy_futures::select::{select, Either};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::{Channel, Receiver};
use embassy_time::{Duration, Timer};
// The i2s-typed HALF of this module is capability-gated (#cyd-c5): the C5's
// esp-hal 1.1.x has no `i2s` module, so the two tasks and their helpers cannot
// even name their types there. The statics/constants/gain API below stay
// chip-agnostic — 28 consumer sites across main.rs, voice_tts and audio_out
// compile unchanged on every board, and a board without `has-audio` simply
// never spawns the tasks (the spawn sites live inside main.rs's gated audio
// bring-up block).
// Split by direction: the TX half (silent_clock_task + top_up) is the playback
// path (has-audio-out, C6 + S3); the RX half (mic_capture_task) is the capture
// path (has-audio-in, C6 only for now — the S3's ES8311-ASDOUT capture is phase 2).
#[cfg(feature = "has-audio-out")]
use esp_hal::{
    dma::{DmaLoopBuf, DmaTxStreamBuf},
    i2s::master::{I2sTx, I2sTxDmaTransfer},
};
#[cfg(feature = "has-audio-in")]
use esp_hal::{dma::DmaRxStreamBuf, i2s::master::I2sRx};
use esp_hal::Blocking;
use heapless::Vec;

use crate::net::voice_stt::{self, PcmSource};

/// Capture sample rate — matches the ES8311 ADC config + the STT bridge/Azure.
pub const MIC_SAMPLE_RATE: u32 = 16_000;
/// Which interleaved I2S slot carries the mic (confirm L/R on glass — MC6).
pub const MIC_RIGHT_CHANNEL: bool = false;
/// Starting ES8311 analog-PGA gain (reg 0x14 low nibble) for `enable_adc`;
/// tune on glass so a normal room sits mid-scale without railing (MC6).
pub const MIC_PGA_GAIN: u8 = 0x0A;
/// A capture chunk in MONO bytes: 512 B = 256 samples ≈ 16 ms @ 16 kHz.
pub const MONO_CHUNK: usize = 512;
/// The stereo read that yields one `MONO_CHUNK` (2× — interleaved L/R).
pub const STEREO_CHUNK: usize = MONO_CHUNK * 2;
/// RX capture stream ring: 3 × STEREO_CHUNK = 3072 B ≈ 48 ms @ 16 kHz stereo.
/// Allocated once in main.rs with `dma_rx_stream_buffer!`.
pub const MIC_RING_LEN: usize = STEREO_CHUNK * 3;
/// DMA descriptor size for BOTH I2S stream rings (mic RX, playback TX): 256 B
/// = 4 ms, so 12 descriptors per 3072 B ring. Ring lengths are unchanged from
/// esp-hal 1.1; only the descriptor granularity moved.
///
/// Two constraints. Correctness: esp-hal 1.2's stream buffers refuse fewer than
/// 4 descriptors (`Dma{Rx,Tx}StreamBuf::new` → `InsufficientDescriptors`,
/// esp-hal#2269) and the macros `unwrap()` that, i.e. panic at boot. Margin: the
/// GDMA fetches descriptors ahead of the data, latching each `next` pointer as
/// it goes, so a descriptor linked on behind one it has already fetched comes
/// too late. The stall a ring survives is therefore its length minus a few
/// DESCRIPTORS: coarse ones would eat most of the 48 ms, and
/// `story_play::PAINT_BUDGET_MS` (30 ms) relies on having it.
pub const STREAM_DESC_LEN: usize = 256;
const _: () = assert!(
    MIC_RING_LEN / STREAM_DESC_LEN >= 4
        && MIC_RING_LEN % STREAM_DESC_LEN == 0
        && STREAM_DESC_LEN % 4 == 0
);
#[cfg(feature = "has-audio-out")]
const _: () = assert!(
    crate::peripherals::audio_out::TX_RING_LEN / STREAM_DESC_LEN >= 4
        && crate::peripherals::audio_out::TX_RING_LEN % STREAM_DESC_LEN == 0
);
/// Idle silence loop: 256 B = 64 whole stereo frames (4 ms), one self-linked
/// descriptor. The content is all zeros, so the length only sets how often the
/// DMA re-reads that descriptor; it must stay a multiple of the 4-byte frame.
#[cfg(feature = "has-audio-out")]
pub const IDLE_LOOP_LEN: usize = 256;
#[cfg(feature = "has-audio-out")]
const _: () = assert!(IDLE_LOOP_LEN % 4 == 0);
/// Channel depth (chunks buffered between the capture task and the streamer).
pub const MIC_CHANNEL_DEPTH: usize = 8;

/// A single captured chunk of mono PCM (empty = never sent; end is signalled via
/// [`RECORDING`], not a sentinel).
pub type MicChunk = Vec<u8, MONO_CHUNK>;
/// Channel type MC5 allocates as a `static` and passes to the task + source.
pub type MicChannel = Channel<CriticalSectionRawMutex, MicChunk, MIC_CHANNEL_DEPTH>;
pub type MicReceiver = Receiver<'static, CriticalSectionRawMutex, MicChunk, MIC_CHANNEL_DEPTH>;

/// Push-to-talk gate. MC5 sets it true on the Voice-page press (after
/// `enable_adc`) and false on release; the capture task only pushes while set,
/// and [`MicPcmSource`] ends the utterance the instant it clears.
pub static RECORDING: AtomicBool = AtomicBool::new(false);

/// Meter gate (#28). Set while the SoundLevel screen is open; the capture task
/// pushes chunks whenever EITHER this OR [`RECORDING`] is set, so the shared
/// mic feeds the level meter (drained by the main loop → `mic_dsp::rms_dbfs`)
/// as well as voice PTT. Voice + meter are mutually-exclusive screens, so a
/// single [`MIC_CHANNEL`] with one active consumer at a time suffices.
pub static METER: AtomicBool = AtomicBool::new(false);

/// Live capture level in **dBFS** (integer) of the most recent window — written by
/// [`mic_capture_task`] whenever RECORDING/METER is set. The Voice PTT flow parks
/// the main loop for the whole hold, so it reads this atomic to drive the
/// "LISTENING" level bar + pulse in real time (see the PTT `monitor` future in
/// main.rs). Resets to [`mic_dsp::DBFS_FLOOR`] at the start of each utterance.
pub static MIC_LEVEL: AtomicI32 = AtomicI32::new(-60);

/// User-adjustable **digital** capture gain, Q8 fixed-point (256 = 1.0×), applied
/// in [`mic_capture_task`] to the mono PCM before it feeds the meter + STT stream.
/// The ES7210 analog PGA is near its ceiling (+36 dB), so this is the headroom the
/// Sound-app gain stepper drives to lift quiet speech past Azure's energy floor.
/// Set from [`GAIN_STEPS_Q8`] indexed by the UI. Note: digital gain lifts signal
/// AND noise equally (SNR unchanged) — it helps level, not intelligibility.
pub static MIC_GAIN_Q8: AtomicU16 = AtomicU16::new(256);
/// Digital-gain ladder the Sound-app stepper walks: 0..+18 dB in 3 dB steps.
/// Q8 factor = round(256 · 10^(dB/20)). Index into both tables in lock-step.
pub const GAIN_STEPS_Q8: [u16; 7] = [256, 362, 511, 722, 1020, 1439, 2032];
pub const GAIN_STEPS_DB: [u8; 7] = [0, 3, 6, 9, 12, 15, 18];

/// Re-arm flags. AOD light sleep (`Rtc::sleep_light`) clock-gates the I2S
/// peripheral, which permanently stalls the continuous silent-TX DMA (the shared
/// mic clock) and the RX capture DMA — after the first watchface AOD the mic
/// goes dead and never recovers. The main loop sets both true after every
/// light-sleep wake; [`silent_clock_task`] and [`mic_capture_task`] stop and
/// re-arm their transfers so the full-duplex clock + capture come back.
/// [`silent_clock_task`] also raises `RX_REARM` itself after each playback session.
pub static CLOCK_REARM: AtomicBool = AtomicBool::new(false);
pub static RX_REARM: AtomicBool = AtomicBool::new(false);

/// Session poll cadence: how often the ring is topped up while a clip plays.
/// Descriptors complete every 4 ms, so each poll refills about one. The ring is
/// 48 ms; the stall it survives is a few descriptors less (see
/// [`STREAM_DESC_LEN`]).
const PUSH_POLL_MS: u64 = 4;

/// No captured data for this long while armed = the RX stream stopped; re-arm.
#[cfg(feature = "has-audio-in")]
const RX_STALL_MS: u64 = 250;

/// Shared-clock generator + playback seam: a continuous TX that is SILENT
/// except while a queued SFX clip plays (issue #23). TX is the I2S
/// master (`signal_loopback`), so this free-runs BCLK/WS and lets the mic ADC
/// clock data onto ASDOUT while RX slaves to it. Owns `i2s_tx`; re-arms on
/// [`CLOCK_REARM`] (see its docs) so the clock survives AOD light sleep.
///
/// # Playback mechanics (esp-hal 1.2)
///
/// Idle is a `DmaLoopBuf` of silence ([`IDLE_LOOP_LEN`]): one self-linked
/// descriptor the DMA replays forever in hardware, so BCLK/WS free-run with no
/// CPU (the shared mic clock) exactly as the 1.1 circular ring did. A clip opens
/// a session:
/// stop the loop transfer, start a `DmaTxStreamBuf` transfer, and keep it fed
/// every `PUSH_POLL_MS` via [`audio_out::PlaybackFeeder`] (clip samples, then
/// the scrubbing silence tail). A stream chain is NULL-terminated: if the
/// executor stalls for about the ring's length (48 ms, less a few descriptors:
/// see [`STREAM_DESC_LEN`]; e.g. a full-frame repaint), the DMA reaches the end
/// and stops, the TX FIFO drains and the I2S goes idle (`tx_stop_en`) —
/// `is_done()` (`STATE.tx_idle`, the same signal a finite write completes on) is
/// the old `Late`. The session then resyncs a long clip (#58 chime) or abandons
/// a queued one, and the idle loop re-arms.
/// Every switch is the same sub-millisecond stop/start the old re-arm used.
///
/// Opening a session lands inside the half-duplex window (`PLAYBACK_ACTIVE` is
/// already set), but CLOSING one does not: the feeder clears `PLAYBACK_ACTIVE`
/// as it pushes the last of the tail, before the stream is stopped, so the mic
/// is live again when BCLK/WS break off and restart. That could slip the RX's
/// L/R slot alignment, so once the idle loop is running after a session this
/// task raises [`RX_REARM`] and the capture restarts on the new clock.
///
/// A fresh stream transfer first plays the ring's existing contents (~48 ms):
/// silence after a clean session (the feeder's tail scrubs it), possibly
/// stale clip bytes after an aborted one — the same property the 1.1 ring
/// had. The feeder's pushes land in descriptors as the DMA frees them.
///
/// Transfers own the driver in 1.2: `stop()` hands back `(I2sTx, buffer)`.
/// Never `drop` a transfer — that drops the driver with it.
#[cfg(feature = "has-audio-out")]
#[embassy_executor::task]
pub async fn silent_clock_task(
    i2s_tx: I2sTx<'static, Blocking>,
    idle_loop: DmaLoopBuf,
    play_ring: DmaTxStreamBuf,
) {
    use crate::peripherals::audio_out::{self, PlaybackFeeder};

    let mut feeder = PlaybackFeeder::new();
    // A clip chunk received while idle; opens a session on the next pass.
    let mut pending: Option<audio_out::PcmChunk> = None;
    // The driver and both buffers shuttle between transfers by value.
    let mut tx = Some(i2s_tx);
    let mut idle_buf = Some(idle_loop);
    let mut play_buf = Some(play_ring);
    // A session broke the clock: re-sync the mic RX once idle is back up.
    let mut resync_rx = false;
    loop {
        // === Playback session (fresh stream transfer per clip) ===
        if let Some(first) = pending.take() {
            resync_rx = true;
            // Hand the chunk over BEFORE the write: held across the error
            // branch's await it would be stored in the task future (static RAM).
            // `abort()` drops it again if the write fails.
            feeder.begin(first);
            let mut xfer = match tx.take().unwrap().write(play_buf.take().unwrap()) {
                Ok(x) => x,
                Err((_e, t, b)) => {
                    tx = Some(t);
                    play_buf = Some(b);
                    feeder.abort();
                    Timer::after(Duration::from_millis(50)).await;
                    continue;
                }
            };
            let clean = loop {
                // Sleep FIRST: the fresh ring is full (nothing to top up until
                // the first descriptor drains, ~4 ms), and `tx_idle` may still
                // read 1 for a few I2S clocks after `tx_start` — checking
                // `is_done()` immediately could see a false "ran dry".
                Timer::after(Duration::from_millis(PUSH_POLL_MS)).await;
                if CLOCK_REARM.swap(false, Ordering::Relaxed) {
                    break false; // light sleep gated the clock mid-clip
                }
                if !top_up(&mut xfer, &mut feeder) {
                    break false; // ring ran dry: executor stalled ~a ring
                }
                if feeder.is_idle() {
                    break true; // clip + silence tail pushed; ring is silence
                }
            };
            let (t, b) = xfer.stop();
            tx = Some(t);
            play_buf = Some(b);
            if !clean {
                // A long clip (the #58 ping chime) SURVIVES a stall; only a
                // queue-fed clip is abandoned.
                //
                // Why this matters: a received ping wakes the screen and forces a
                // full-frame repaint (~200 ms measured) — four times the 48 ms
                // ring — so the stream reliably runs dry on exactly the path the
                // chime exists for. The old unconditional `abort()` threw the
                // melody away, so a real ping made NO sound and logged NOTHING,
                // while the debug console's identical `play_chime()` worked
                // perfectly because nothing repaints after it.
                if feeder.resync() {
                    // Melody still has bytes left: re-open a session and keep
                    // streaming from where LONG_CLIP left off.
                    Timer::after(Duration::from_millis(2)).await;
                    pending = audio_out::next_resume_chunk();
                    continue;
                }
                feeder.abort();
                Timer::after(Duration::from_millis(2)).await;
            }
        }
        // === Idle: silence loops in hardware; hands off ===
        let xfer = match tx.take().unwrap().write(idle_buf.take().unwrap()) {
            Ok(x) => x,
            Err((_e, t, b)) => {
                tx = Some(t);
                idle_buf = Some(b);
                Timer::after(Duration::from_millis(50)).await;
                continue;
            }
        };
        if resync_rx {
            resync_rx = false;
            // Harmless without `has-audio-in`: nothing reads the flag there.
            RX_REARM.store(true, Ordering::Relaxed);
        }
        // Wake on the next queued clip (instant) or a CLOCK_REARM (polled) —
        // both stop the loop; the clip opens a session, the re-arm restarts it.
        match select(audio_out::next_clip(), rearm_requested()).await {
            Either::First(chunk) => pending = Some(chunk),
            Either::Second(()) => {} // post-light-sleep: re-arm the loop
        }
        let (t, b) = xfer.stop();
        tx = Some(t);
        idle_buf = Some(b);
        Timer::after(Duration::from_millis(2)).await;
    }
}

/// Resolves when [`CLOCK_REARM`] is raised (post light-sleep), consuming it.
async fn rearm_requested() {
    while !CLOCK_REARM.swap(false, Ordering::Relaxed) {
        Timer::after(Duration::from_millis(100)).await;
    }
}

/// Top the playback stream up with everything the DMA has consumed: clip
/// samples while the feeder has them, silence otherwise. Returns false if the
/// stream already ran dry (the DMA stopped at the chain's end — the 1.1
/// `Late`), so the caller ends the session.
///
/// `available_bytes()` grows as descriptors drain, so the stage buffer takes
/// it in ≤ STEREO_CHUNK slices; `& !3` guards whole stereo frames. Plain fn
/// (not async) so the 1 KB stage stays off the statically-allocated task
/// future.
#[cfg(feature = "has-audio-out")]
fn top_up(
    xfer: &mut I2sTxDmaTransfer<'static, Blocking, DmaTxStreamBuf>,
    feeder: &mut crate::peripherals::audio_out::PlaybackFeeder,
) -> bool {
    if xfer.is_done() {
        return false;
    }
    let mut stage = [0u8; STEREO_CHUNK];
    loop {
        let n = xfer.available_bytes().min(STEREO_CHUNK) & !3; // whole stereo frames
        if n == 0 {
            return true;
        }
        feeder.fill_stereo(&mut stage[..n]);
        if xfer.push(&stage[..n]) < n {
            return false; // short push would drop audio the feeder already gave up
        }
    }
}

/// [`PcmSource`] backed by [`MIC_CHANNEL`]. Hand `voice_stt::stream_utterance`
/// a `&mut MicPcmSource` while the button is held.
pub struct MicPcmSource {
    rx: MicReceiver,
}

impl MicPcmSource {
    pub fn new(rx: MicReceiver) -> Self {
        Self { rx }
    }
}

impl PcmSource for MicPcmSource {
    async fn next_chunk(&mut self, buf: &mut [u8]) -> usize {
        if !RECORDING.load(Ordering::Relaxed) {
            return 0; // push-to-talk released
        }
        // Wait for the next captured chunk, but bail immediately (end-of-utterance)
        // if RECORDING clears mid-wait so a release is always responsive.
        match select(self.rx.receive(), recording_cleared()).await {
            Either::First(chunk) => {
                let n = chunk.len().min(buf.len());
                buf[..n].copy_from_slice(&chunk[..n]);
                n
            }
            Either::Second(()) => 0,
        }
    }
}

/// Resolves when [`RECORDING`] goes false (polled cheaply).
pub async fn recording_cleared() {
    while RECORDING.load(Ordering::Relaxed) {
        Timer::after(Duration::from_millis(10)).await;
    }
}

/// Capture task: drain the ES8311 ADC over I2S RX stream DMA into mono chunks.
///
/// Owns the built `I2sRx` + the DMA stream ring. Runs forever: while
/// [`RECORDING`] it pops stereo frames, extracts mono, and `try_send`s chunks
/// (dropping on channel-full = shed oldest audio under backpressure); while idle
/// it drains-and-discards so the ring never fills and stops.
#[cfg(feature = "has-audio-in")]
#[embassy_executor::task]
pub async fn mic_capture_task(
    i2s_rx: I2sRx<'static, Blocking>,
    ring: DmaRxStreamBuf,
    sender: embassy_sync::channel::Sender<'static, CriticalSectionRawMutex, MicChunk, MIC_CHANNEL_DEPTH>,
) {
    // esp-hal 1.2 stream RX, consumed in WHOLE DESCRIPTORS only.
    //
    // Do NOT use `pop` (or consume part of a descriptor) here. In 1.2.x the
    // view's `peek` forgets the read offset when it is on the ring's LAST
    // descriptor, so after a partial consume it replays that descriptor's start
    // and drops its end (esp-hal PR #6590, fixed in 1.3.0). Fixed-size windows
    // do land there: `read()` arms a periodic RX EOF that closes a descriptor
    // short, which shifts every later window off the descriptor boundaries.
    // `peek().len().min(STREAM_DESC_LEN)` at offset 0 is exactly one descriptor,
    // full or short, and consuming all of it keeps the offset at 0.
    //
    // Short descriptors mean a descriptor boundary is NOT always a stereo-frame
    // boundary, so bytes are reassembled in `stage` and only whole STEREO_CHUNK
    // windows are used or discarded. `fill` is reset only by a re-arm; dropping
    // a partial window anywhere else would slip the L/R framing.
    //
    // If we fall a ring behind (executor stall of ~48 ms), the chain fills and
    // the DMA stops at its NULL end. Detected two ways, recovered by stop() +
    // re-arm (the 1.1 `Late` → re-arm, stale ring discarded):
    //  - overrun: more bytes available than all-but-one descriptor can hold, so
    //    EVERY descriptor is CPU-owned. Exact, not just sufficient, because EOFs
    //    are further apart (>= ~4 KB) than the ring is long: at most one of the
    //    descriptors in it is short.
    //  - no data for RX_STALL_MS: the catch-all (the DMA had already fetched the
    //    chain's end when we relinked behind it, a clock that never came back).
    // NOT `is_done()`: on RX it reads the latched I2S `rx_done` raw interrupt,
    // which marks the RX_EOF_NUM count (how a finite read completes), not a
    // stopped stream — it can latch on a healthy stream and would force
    // needless restarts.
    // NOTE (mic topology fix): the ES8311 record path is enabled in main.rs (enable_adc)
    // and clocked by the continuous SILENT full-duplex TX — signal_loopback=true makes the
    // SoC TX the single BCLK/WS master and this RX slaves to it. The earlier "HW-blocked"
    // verdict was OVERTURNED: vendor firmware captured JP's voice, proving the mic HW is
    // fine; the gap was the serial-clock topology, now fixed. This RX pipeline (DMA drain
    // + frame flow) was already proven end-to-end; see silent_clock_task for the clock.
    let mut rx = Some(i2s_rx);
    let mut buf = Some(ring);
    // Reassembly buffer: up to one window less a byte, plus one descriptor.
    let mut stage = [0u8; STEREO_CHUNK + STREAM_DESC_LEN];
    'restart: loop {
        let mut xfer = match rx.take().unwrap().read(buf.take().unwrap()) {
            Ok(x) => x,
            Err((_e, r, b)) => {
                rx = Some(r);
                buf = Some(b);
                Timer::after(Duration::from_millis(50)).await;
                continue 'restart; // RX DMA failed to start; retry
            }
        };
        let mut last_data = embassy_time::Instant::now();
        let mut fill = 0; // bytes staged; a fresh transfer starts frame-aligned
        loop {
            // Re-arm after an AOD light-sleep wake gated the RX DMA, or after a
            // playback session restarted the clock (see silent_clock_task).
            if RX_REARM.swap(false, Ordering::Relaxed) {
                break;
            }
            if xfer.available_bytes() > MIC_RING_LEN - STREAM_DESC_LEN {
                break; // overrun: chain full, DMA stopped — discard + re-arm
            }
            // Exactly one descriptor (see above); 0 = nothing complete yet.
            let data = xfer.peek();
            let n = data.len().min(STREAM_DESC_LEN);
            stage[fill..fill + n].copy_from_slice(&data[..n]);
            if n == 0 {
                if last_data.elapsed() > Duration::from_millis(RX_STALL_MS) {
                    break; // armed but silent: the stream stopped
                }
                // Recycle a zero-length CPU-owned head descriptor (`peek` reads
                // it as "no data", so it would block the ring); a no-op when the
                // head is DMA-owned or has since filled.
                xfer.consume(0);
                Timer::after(Duration::from_millis(4)).await;
                continue;
            }
            xfer.consume(n);
            fill += n;
            last_data = embassy_time::Instant::now();
            if fill < STEREO_CHUNK {
                continue;
            }
            // Half-duplex (#23): while a clip plays, the mic would only hear
            // the speaker (no AEC on the C6) — discard the window outright.
            // Idle/suppressed windows are drained and discarded the same way.
            let discard = crate::peripherals::audio_out::PLAYBACK_ACTIVE.load(Ordering::Relaxed)
                || (!RECORDING.load(Ordering::Relaxed) && !METER.load(Ordering::Relaxed));
            if !discard {
                let window = &stage[..STEREO_CHUNK];
                let mut mono_buf = [0u8; MONO_CHUNK];
                let m = voice_stt::stereo_to_mono_le(window, &mut mono_buf, MIC_RIGHT_CHANNEL);
                // Apply user digital gain (Q8) IN-PLACE so both the meter and the STT
                // stream see the boost; clamp to i16 so a hot setting saturates cleanly.
                let g = MIC_GAIN_Q8.load(Ordering::Relaxed) as i32;
                if g != 256 {
                    let mut k = 0;
                    while k + 1 < m {
                        let s = i16::from_le_bytes([mono_buf[k], mono_buf[k + 1]]) as i32;
                        let b = (((s * g) >> 8).clamp(-32768, 32767) as i16).to_le_bytes();
                        mono_buf[k] = b[0];
                        mono_buf[k + 1] = b[1];
                        k += 2;
                    }
                }
                // Live input level (dBFS) of this window → drives the PTT LISTENING bar.
                let samp_n = m / 2;
                let mut lvl_buf = [0i16; MONO_CHUNK / 2];
                for k in 0..samp_n {
                    lvl_buf[k] = i16::from_le_bytes([mono_buf[2 * k], mono_buf[2 * k + 1]]);
                }
                if samp_n > 0 {
                    let rms = mic_dsp::rms_dbfs(&lvl_buf[..samp_n]);
                    MIC_LEVEL.store(rms as i32, Ordering::Relaxed);
                    // Machine-verifiable audio-IN (debug-console builds only):
                    // emit the peak capture level ~1/s so a harness can tell "mic
                    // task alive" from "mic actually capturing" — the VALUE is the
                    // discriminator (silence floors ~-60 dBFS, signal reads higher),
                    // not merely that a line printed.
                    #[cfg(feature = "debug-console")]
                    {
                        // PEAK (loudest) window RMS over each ~1 s interval, not a
                        // single-window snapshot — so a transient between samples is
                        // not missed. The field is named rms_peak_1s so it cannot be
                        // misquoted as instantaneous or second-AVERAGED: each source
                        // window is 256 samples (16 ms @ 16 kHz) and rms_peak_1s is
                        // the max of the ~62 windows in the interval. dBFS: silence
                        // floors ~-60, louder reads higher, so a rising value is
                        // real audio arriving.
                        use core::sync::atomic::AtomicI32;
                        static MIC_PEAK: AtomicI32 = AtomicI32::new(i32::MIN);
                        static MIC_GATE: core::sync::atomic::AtomicU32 =
                            core::sync::atomic::AtomicU32::new(0);
                        MIC_PEAK.fetch_max(rms as i32, Ordering::Relaxed);
                        if MIC_GATE.fetch_add(1, Ordering::Relaxed) % 64 == 0 {
                            let peak = MIC_PEAK.swap(i32::MIN, Ordering::Relaxed);
                            esp_println::println!("[MIC] rms_peak_1s={} dbfs", peak);
                        }
                    }
                }
                if let Ok(chunk) = MicChunk::from_slice(&mono_buf[..m]) {
                    let _ = sender.try_send(chunk); // drop on full = shed oldest audio (bounded latency)
                }
            }
            // Used or discarded, the window is done: keep the remainder.
            stage.copy_within(STEREO_CHUNK..fill, 0);
            fill -= STEREO_CHUNK;
        }
        let (r, b) = xfer.stop();
        rx = Some(r);
        buf = Some(b);
    }
}
