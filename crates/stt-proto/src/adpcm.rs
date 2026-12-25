//! 16 kHz mono 16-bit PCM <-> 8 kHz 4-bit IMA ADPCM block codec.
//!
//! Used to buffer push-to-talk speech in SRAM while WiFi and TLS are still connecting.
//! Each 512-byte capture chunk (256 mono samples = 16 ms at 16 kHz) is low-pass decimated
//! 2:1 to 128 samples at 8 kHz and encoded as a self-contained 68-byte IMA ADPCM block
//! (~4.25 KB/s, 7.53× smaller than raw 16 kHz PCM). Decoding reverses IMA ADPCM and
//! linearly interpolates 2× back to 16 kHz mono 16-bit LE PCM.

/// Bytes of 16 kHz mono 16-bit LE PCM in one capture chunk (256 samples = 16 ms).
pub const PCM_CHUNK_BYTES: usize = 512;
/// Maximum 8 kHz samples encoded per block (half of 256).
pub const MAX_SAMPLES_8K: usize = 128;
/// Header: initial predictor (`i16` LE), initial `step_index` (`u8`), sample count (`u8`).
const HEADER_BYTES: usize = 4;
/// Encoded block size: 4-byte header + 64 bytes of nibbles (up to 127 deltas).
pub const BLOCK_BYTES: usize = HEADER_BYTES + 64;

const INDEX_TABLE: [i8; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];

const STEP_TABLE: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];

/// Stateful 16 kHz PCM -> 8 kHz IMA ADPCM block encoder.
///
/// Carries the anti-aliasing tail sample and step index across blocks so transitions
/// stay smooth, while still writing the full initial state into every block's header.
#[derive(Clone, Debug)]
pub struct Encoder {
    prev_16k: i16,
    has_prev: bool,
    step_index: u8,
}

impl Default for Encoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Encoder {
    pub const fn new() -> Self {
        Self { prev_16k: 0, has_prev: false, step_index: 0 }
    }

    /// Encodes up to [`PCM_CHUNK_BYTES`] bytes of 16 kHz mono 16-bit LE PCM into one
    /// [`BLOCK_BYTES`] block. Returns `false` if `pcm_le` has fewer than 4 bytes (one
    /// 8 kHz output sample).
    pub fn encode_chunk(&mut self, pcm_le: &[u8], out: &mut [u8; BLOCK_BYTES]) -> bool {
        let pairs = (pcm_le.len() / 4).min(MAX_SAMPLES_8K);
        if pairs == 0 {
            return false;
        }
        *out = [0u8; BLOCK_BYTES];

        let mut samples_8k = [0i16; MAX_SAMPLES_8K];
        for i in 0..pairs {
            let s0 = i16::from_le_bytes([pcm_le[4 * i], pcm_le[4 * i + 1]]);
            let s1 = i16::from_le_bytes([pcm_le[4 * i + 2], pcm_le[4 * i + 3]]);
            let filtered = if self.has_prev {
                (i32::from(self.prev_16k) + 2 * i32::from(s0) + i32::from(s1)) >> 2
            } else {
                (i32::from(s0) + i32::from(s1)) >> 1
            };
            self.prev_16k = s1;
            self.has_prev = true;
            samples_8k[i] = filtered.clamp(-32768, 32767) as i16;
        }

        let mut predictor = i32::from(samples_8k[0]);
        let mut step_index = (self.step_index as usize).min(STEP_TABLE.len() - 1);

        out[0..2].copy_from_slice(&samples_8k[0].to_le_bytes());
        out[2] = step_index as u8;
        out[3] = pairs as u8;

        for (j, &sample) in samples_8k[1..pairs].iter().enumerate() {
            let code = encode_nibble(sample, &mut predictor, &mut step_index);
            let slot = HEADER_BYTES + j / 2;
            if j % 2 == 0 {
                out[slot] = code & 0x0F;
            } else {
                out[slot] |= (code & 0x0F) << 4;
            }
        }
        self.step_index = step_index as u8;
        true
    }
}

/// Stateful 8 kHz IMA ADPCM -> 16 kHz mono 16-bit LE PCM block decoder.
///
/// Carries the last 8 kHz sample across blocks so 2× linear interpolation has no seam.
#[derive(Clone, Debug)]
pub struct Decoder {
    prev_8k: Option<i16>,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder {
    pub const fn new() -> Self {
        Self { prev_8k: None }
    }

    /// Decodes one [`BLOCK_BYTES`] block into 16 kHz mono 16-bit LE PCM in `out_pcm_le`.
    /// Returns the number of bytes written (up to [`PCM_CHUNK_BYTES`], bounded by `out_pcm_le`).
    pub fn decode_chunk(&mut self, block: &[u8; BLOCK_BYTES], out_pcm_le: &mut [u8]) -> usize {
        let pairs = (block[3] as usize).min(MAX_SAMPLES_8K).min(out_pcm_le.len() / 4);
        if pairs == 0 {
            return 0;
        }
        let s0 = i16::from_le_bytes([block[0], block[1]]);
        let mut predictor = i32::from(s0);
        let mut step_index = (block[2] as usize).min(STEP_TABLE.len() - 1);

        let mut written = 0;
        self.emit_upsampled(s0, &mut out_pcm_le[written..written + 4]);
        written += 4;

        for j in 0..(pairs - 1) {
            let byte = block[HEADER_BYTES + j / 2];
            let code = if j % 2 == 0 { byte & 0x0F } else { byte >> 4 };
            let sample = decode_nibble(code, &mut predictor, &mut step_index);
            self.emit_upsampled(sample, &mut out_pcm_le[written..written + 4]);
            written += 4;
        }
        written
    }

    fn emit_upsampled(&mut self, cur: i16, out: &mut [u8]) {
        let mid = match self.prev_8k {
            Some(prev) => ((i32::from(prev) + i32::from(cur)) >> 1) as i16,
            None => cur,
        };
        self.prev_8k = Some(cur);
        out[0..2].copy_from_slice(&mid.to_le_bytes());
        out[2..4].copy_from_slice(&cur.to_le_bytes());
    }
}

fn encode_nibble(sample: i16, predictor: &mut i32, step_index: &mut usize) -> u8 {
    let step = STEP_TABLE[*step_index];
    let mut diff = i32::from(sample) - *predictor;
    let mut code = 0u8;
    if diff < 0 {
        code = 8;
        diff = -diff;
    }
    let mut vpdiff = step >> 3;
    if diff >= step {
        code |= 4;
        diff -= step;
        vpdiff += step;
    }
    if diff >= (step >> 1) {
        code |= 2;
        diff -= step >> 1;
        vpdiff += step >> 1;
    }
    if diff >= (step >> 2) {
        code |= 1;
        vpdiff += step >> 2;
    }
    if code & 8 != 0 {
        *predictor -= vpdiff;
    } else {
        *predictor += vpdiff;
    }
    *predictor = (*predictor).clamp(-32768, 32767);
    *step_index = (*step_index as i32 + i32::from(INDEX_TABLE[code as usize])).clamp(0, 88) as usize;
    code
}

fn decode_nibble(code: u8, predictor: &mut i32, step_index: &mut usize) -> i16 {
    let step = STEP_TABLE[*step_index];
    let mut vpdiff = step >> 3;
    if code & 4 != 0 {
        vpdiff += step;
    }
    if code & 2 != 0 {
        vpdiff += step >> 1;
    }
    if code & 1 != 0 {
        vpdiff += step >> 2;
    }
    if code & 8 != 0 {
        *predictor -= vpdiff;
    } else {
        *predictor += vpdiff;
    }
    *predictor = (*predictor).clamp(-32768, 32767);
    *step_index =
        (*step_index as i32 + i32::from(INDEX_TABLE[(code & 0x0F) as usize])).clamp(0, 88) as usize;
    *predictor as i16
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    fn sine_pcm(freq_hz: f64, amp: f64, n_samples: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(n_samples * 2);
        for i in 0..n_samples {
            let t = i as f64 / 16_000.0;
            let s = (amp * (2.0 * core::f64::consts::PI * freq_hz * t).sin()) as i16;
            out.extend_from_slice(&s.to_le_bytes());
        }
        out
    }

    fn samples(pcm: &[u8]) -> Vec<i16> {
        pcm.chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect()
    }

    #[test]
    fn silence_stays_near_zero() {
        let mut enc = Encoder::new();
        let mut dec = Decoder::new();
        let pcm = [0u8; PCM_CHUNK_BYTES];
        let mut blk = [0u8; BLOCK_BYTES];
        let mut out = [0u8; PCM_CHUNK_BYTES];
        for _ in 0..10 {
            assert!(enc.encode_chunk(&pcm, &mut blk));
            assert_eq!(dec.decode_chunk(&blk, &mut out), PCM_CHUNK_BYTES);
            for s in samples(&out) {
                assert!(s.abs() <= 2, "expected near-zero silence, got {s}");
            }
        }
    }

    #[test]
    fn speech_band_sines_roundtrip_with_high_correlation() {
        // Test across the telephone / human speech band (300 Hz .. 2800 Hz).
        // Linear interpolation at 8 kHz has slightly lower waveform correlation near
        // 70% of Nyquist (2800 Hz), while remaining cleanly above 0.90.
        for (freq, min_corr) in [(300.0, 0.98), (800.0, 0.98), (1500.0, 0.96), (2800.0, 0.90)] {
            let input = sine_pcm(freq, 18_000.0, 256 * 16); // 256 ms
            let mut enc = Encoder::new();
            let mut dec = Decoder::new();
            let mut decoded = Vec::with_capacity(input.len());
            for chunk in input.chunks(PCM_CHUNK_BYTES) {
                let mut blk = [0u8; BLOCK_BYTES];
                assert!(enc.encode_chunk(chunk, &mut blk));
                let mut out = [0u8; PCM_CHUNK_BYTES];
                let n = dec.decode_chunk(&blk, &mut out);
                decoded.extend_from_slice(&out[..n]);
            }
            assert_eq!(decoded.len(), input.len());

            // Account for the ~1.5-sample group delay of decimation + upsampling by
            // taking the peak normalized cross-correlation over lag -4..=4.
            let x = samples(&input);
            let y = samples(&decoded);
            let mut best_corr = -1.0f64;
            for lag in -4isize..=4 {
                let (mut dot, mut ex, mut ey) = (0.0, 0.0, 0.0);
                for i in 64..(x.len() - 64) {
                    let a = x[i] as f64;
                    let b = y[(i as isize + lag) as usize] as f64;
                    dot += a * b;
                    ex += a * a;
                    ey += b * b;
                }
                let corr = dot / (ex.sqrt() * ey.sqrt());
                if corr > best_corr {
                    best_corr = corr;
                }
            }
            assert!(
                best_corr > min_corr,
                "freq {freq} Hz correlation too low: {best_corr:.4} (want > {min_corr})"
            );
        }
    }

    #[test]
    fn partial_and_empty_chunks() {
        let mut enc = Encoder::new();
        let mut dec = Decoder::new();
        let mut blk = [0u8; BLOCK_BYTES];
        assert!(!enc.encode_chunk(&[], &mut blk));
        assert!(!enc.encode_chunk(&[1, 2], &mut blk));

        // 20 bytes = 10 samples at 16 kHz = 5 samples at 8 kHz -> decodes back to 20 bytes.
        let input = sine_pcm(600.0, 12_000.0, 10);
        assert!(enc.encode_chunk(&input, &mut blk));
        assert_eq!(blk[3], 5);
        let mut out = [0u8; PCM_CHUNK_BYTES];
        assert_eq!(dec.decode_chunk(&blk, &mut out), 20);
    }

    #[test]
    fn handles_full_scale_extremes_and_corrupt_headers_without_panicking() {
        let mut enc = Encoder::new();
        let mut dec = Decoder::new();
        let mut extreme = [0u8; PCM_CHUNK_BYTES];
        for (i, c) in extreme.chunks_exact_mut(2).enumerate() {
            let v: i16 = if i % 4 < 2 { i16::MAX } else { i16::MIN };
            c.copy_from_slice(&v.to_le_bytes());
        }
        let mut blk = [0u8; BLOCK_BYTES];
        assert!(enc.encode_chunk(&extreme, &mut blk));
        let mut out = [0u8; PCM_CHUNK_BYTES];
        assert_eq!(dec.decode_chunk(&blk, &mut out), PCM_CHUNK_BYTES);

        // Out-of-range header fields are clamped safely.
        let bad = [0xFFu8; BLOCK_BYTES];
        assert_eq!(dec.decode_chunk(&bad, &mut out), PCM_CHUNK_BYTES);
        assert_eq!(dec.decode_chunk(&bad, &mut out[..16]), 16);
    }
}
