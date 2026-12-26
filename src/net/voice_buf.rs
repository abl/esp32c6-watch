//! Buffered push-to-talk audio queue (`CaptureBuf` + `BufferedSource`).
//!
//! Lets the user start talking the instant they press the button on Ask or Message,
//! even while WiFi is associating and Deepgram's TLS/WebSocket handshake is pending.
//!
//! Captured 16 kHz mono PCM chunks (512 B = 16 ms each) are compressed into 68 B
//! 8 kHz IMA ADPCM blocks (~4.25 KB/s, 7.53× smaller) packed into ~1 KB heap slabs.
//! Every slab allocation is fallible and checks heap + reclaimed-pool headroom so
//! buffered speech can never starve TLS's contiguous block or OOM the watch.
//!
//! Once the connection opens, [`BufferedSource`] drains the ADPCM slabs FIFO
//! (decoding back to 16 kHz PCM and dropping each slab as it empties). When the
//! backlog empties while the user is still holding, it flips `streaming_live` and
//! reads native 16 kHz PCM straight from `MIC_CH` with zero further allocations.

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::sync::atomic::Ordering;

use embassy_futures::select::{select, Either};
use stt_proto::adpcm::{self, BLOCK_BYTES};

use crate::peripherals::mic_capture::{self, MicReceiver};

use super::voice_stt::PcmSource;

/// ADPCM blocks per heap slab: 15 × 68 B = 1,020 B ≈ 240 ms of speech.
/// Small enough to fit in ordinary main-pool holes without crowding TLS's reclaimed pool.
const BLOCKS_PER_SLAB: usize = 15;
const SLAB_BYTES: usize = BLOCKS_PER_SLAB * BLOCK_BYTES;
/// Hard ceiling on buffered slabs: 48 × 240 ms ≈ 11.5 s (~49 KB max).
const MAX_SLABS: usize = 48;
/// Slabs of remaining headroom below which [`CaptureBuf::near_full`] signals an
/// early TLS connect during a long first utterance (6 slabs ≈ 1.44 s).
#[cfg(feature = "https")]
const NEAR_FULL_SLABS: usize = 6;

struct Slab {
    data: Vec<u8>,
    read_at: usize,
}

impl Slab {
    fn try_new() -> Option<Self> {
        let mut data = Vec::new();
        data.try_reserve_exact(SLAB_BYTES).ok()?;
        Some(Self { data, read_at: 0 })
    }

    fn has_room(&self) -> bool {
        self.data.len() + BLOCK_BYTES <= SLAB_BYTES
    }

    fn push(&mut self, block: &[u8; BLOCK_BYTES]) {
        self.data.extend_from_slice(block);
    }

    fn pop(&mut self) -> Option<&[u8; BLOCK_BYTES]> {
        if self.read_at + BLOCK_BYTES > self.data.len() {
            return None;
        }
        let start = self.read_at;
        self.read_at += BLOCK_BYTES;
        self.data[start..start + BLOCK_BYTES].try_into().ok()
    }

    fn is_drained(&self) -> bool {
        self.read_at >= self.data.len()
    }
}

/// Shared state between the button/capture monitor and the network uploader.
pub struct CaptureBuf {
    slabs: VecDeque<Slab>,
    enc: adpcm::Encoder,
    dec: adpcm::Decoder,
    /// User released the button and final `MIC_CH` chunks were drained.
    pub capture_done: bool,
    /// Uploader finished draining `slabs` while recording is still active;
    /// `MIC_CH` is now consumed directly by [`BufferedSource`].
    pub streaming_live: bool,
    /// Uploader has an open network connection (TLS blocks are already allocated).
    pub connected: bool,
    /// Uploader ended (success or error); monitor should stop waiting.
    pub over: bool,
    /// User tapped to cancel while waiting for WiFi after release.
    pub cancelled: bool,
    /// Total 16 ms capture chunks pushed into the buffer.
    pub captured_chunks: u32,
    /// Chunks dropped because heap headroom ran out before the connection opened.
    pub dropped_chunks: u32,
    /// High-water slab count (for serial diagnostics).
    pub peak_slabs: usize,
}

impl CaptureBuf {
    pub fn new() -> Self {
        Self {
            slabs: VecDeque::new(),
            enc: adpcm::Encoder::new(),
            dec: adpcm::Decoder::new(),
            capture_done: false,
            streaming_live: false,
            connected: false,
            over: false,
            cancelled: false,
            captured_chunks: 0,
            dropped_chunks: 0,
            peak_slabs: 0,
        }
    }

    /// Drains any pending chunks from `MIC_CH` into the ADPCM slab queue, unless
    /// the uploader has already switched to direct live streaming.
    pub fn poll_mic(&mut self, rx: &MicReceiver) {
        if self.streaming_live {
            return;
        }
        while let Ok(chunk) = rx.try_receive() {
            self.push_pcm(chunk.as_slice());
        }
    }

    /// Called once after `RECORDING` clears: drains any tail chunks and marks capture done.
    pub fn finish_capture(&mut self, rx: &MicReceiver) {
        self.poll_mic(rx);
        self.capture_done = true;
    }

    /// Encodes one 16 kHz PCM chunk and appends it to the tail slab (allocating a new
    /// slab if heap/TLS headroom allows).
    fn push_pcm(&mut self, pcm_le: &[u8]) {
        let mut block = [0u8; BLOCK_BYTES];
        if !self.enc.encode_chunk(pcm_le, &mut block) {
            return;
        }
        self.captured_chunks = self.captured_chunks.saturating_add(1);

        let need_slab = self.slabs.back().is_none_or(|s| !s.has_room());
        if need_slab {
            if self.remaining_slab_budget() == 0 || self.slabs.try_reserve(1).is_err() {
                self.dropped_chunks = self.dropped_chunks.saturating_add(1);
                return;
            }
            let Some(slab) = Slab::try_new() else {
                self.dropped_chunks = self.dropped_chunks.saturating_add(1);
                return;
            };
            self.slabs.push_back(slab);
            if self.slabs.len() > self.peak_slabs {
                self.peak_slabs = self.slabs.len();
            }
        }
        if let Some(tail) = self.slabs.back_mut() {
            tail.push(&block);
        }
    }

    /// Pops the oldest buffered ADPCM block and decodes it to 16 kHz PCM in `out`.
    /// Drops and frees the front slab as soon as its last block is consumed.
    fn pop_decoded(&mut self, out: &mut [u8]) -> Option<usize> {
        loop {
            let front = self.slabs.front_mut()?;
            if let Some(block) = front.pop() {
                let block = *block;
                if front.is_drained() {
                    self.slabs.pop_front();
                }
                return Some(self.dec.decode_chunk(&block, out));
            }
            self.slabs.pop_front();
        }
    }

    /// True when the buffer is within ~1.4 s of its memory ceiling (or already dropped
    /// a chunk), signalling a deferred first TLS handshake to open now so draining can
    /// start without losing audio.
    #[cfg(feature = "https")]
    pub fn near_full(&self) -> bool {
        if self.slabs.is_empty() {
            return false;
        }
        self.dropped_chunks > 0 || self.remaining_slab_budget() <= NEAR_FULL_SLABS
    }

    /// Milliseconds of speech that passed through the buffer (16 ms per chunk).
    #[cfg(feature = "https")]
    pub fn buffered_ms(&self) -> u32 {
        self.captured_chunks.saturating_mul(16)
    }

    /// How many more slabs can safely be allocated without crowding TLS or WiFi.
    fn remaining_slab_budget(&self) -> usize {
        let cap_left = MAX_SLABS.saturating_sub(self.slabs.len());
        if cap_left == 0 {
            return 0;
        }
        let heap_free = esp_alloc::HEAP.free();
        #[cfg(feature = "https")]
        if !self.connected {
            let (recl_need, sock_bytes) = if super::voice_pipe::enabled() {
                let has_session = super::tls::has_session(super::tls::Host::LlmGateway);
                // Gateway Connection (33,280 B) + optional Session (3,584 B) + ~1.5 KB slack.
                let recl = if has_session { 35 * 1024 } else { 38 * 1024 };
                (recl, 8 * 1024)
            } else {
                let has_session = super::tls::has_session(super::tls::Host::Deepgram);
                // Deepgram Connection (36,352 B) + optional Session (4,352 B) + ~3 KB slack.
                let recl = if has_session { 39 * 1024 } else { 44 * 1024 };
                (recl, 10 * 1024)
            };
            let (_recl_free, recl_largest) = super::tls_mem::pool();
            if recl_largest < recl_need + SLAB_BYTES {
                return 0;
            }
            // Extra 8 KB slack while WiFi is still associating so transient driver
            // buffers cannot squeeze the subsequent TLS handshake.
            let wifi_margin = if super::net_task::snapshot().phase.ready() {
                0
            } else {
                8 * 1024
            };
            // Reclaimed TLS blocks + socket buffers + STT_RESERVE (8 KB) + 4 KB slack.
            let total_need = recl_need + sock_bytes + super::tls::STT_RESERVE + 4 * 1024 + wifi_margin;
            let total_slabs = heap_free.saturating_sub(total_need) / SLAB_BYTES;
            return cap_left.min(total_slabs);
        }
        // Connected (or non-HTTPS build): keep 16 KB free for WiFi + UI.
        let total_slabs = heap_free.saturating_sub(16 * 1024) / SLAB_BYTES;
        cap_left.min(total_slabs)
    }
}

/// [`PcmSource`] that drains [`CaptureBuf`] FIFO and then switches seamlessly to live
/// 16 kHz PCM from `MIC_CH` until `RECORDING` clears.
pub struct BufferedSource<'a> {
    buf: &'a RefCell<CaptureBuf>,
    rx: &'a MicReceiver,
}

impl<'a> BufferedSource<'a> {
    pub fn new(buf: &'a RefCell<CaptureBuf>, rx: &'a MicReceiver) -> Self {
        Self { buf, rx }
    }
}

impl PcmSource for BufferedSource<'_> {
    async fn next_chunk(&mut self, out: &mut [u8]) -> usize {
        loop {
            let popped = {
                let mut b = self.buf.borrow_mut();
                b.connected = true;
                if let Some(n) = b.pop_decoded(out) {
                    Some(n)
                } else if b.capture_done {
                    return 0;
                } else {
                    b.streaming_live = true;
                    None
                }
            };
            if let Some(n) = popped {
                return n;
            }
            if !mic_capture::RECORDING.load(Ordering::Relaxed) {
                if let Ok(chunk) = self.rx.try_receive() {
                    let n = chunk.len().min(out.len());
                    out[..n].copy_from_slice(&chunk[..n]);
                    return n;
                }
                return 0;
            }
            match select(self.rx.receive(), mic_capture::recording_cleared()).await {
                Either::First(chunk) => {
                    let n = chunk.len().min(out.len());
                    out[..n].copy_from_slice(&chunk[..n]);
                    return n;
                }
                Either::Second(()) => {
                    if let Ok(chunk) = self.rx.try_receive() {
                        let n = chunk.len().min(out.len());
                        out[..n].copy_from_slice(&chunk[..n]);
                        return n;
                    }
                    return 0;
                }
            }
        }
    }
}
