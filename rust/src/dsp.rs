use std::collections::VecDeque;

use bytes::Bytes;

use crate::config::NormMode;

const MIN_VOLUME_DB: f64 = -48.0;
const INTRO_SOFT_START_DB: f64 = -4.0;
const INTRO_SOFT_HOLD_SEC: f64 = 0.3;
const INTRO_SOFT_RAMP_END_SEC: f64 = 2.5;

/// Gentle gain attenuation for the first ~2.5s of a normalized track to soften 1-pass overshoot.
pub fn intro_soft_start_gain(elapsed_bytes: u64, byte_rate: usize, norm_mode: NormMode) -> f64 {
    if norm_mode == NormMode::Off || byte_rate == 0 {
        return 1.0;
    }
    let t = (elapsed_bytes as f64) / (byte_rate as f64);
    if t >= INTRO_SOFT_RAMP_END_SEC {
        return 1.0;
    }
    let db = if t <= INTRO_SOFT_HOLD_SEC {
        INTRO_SOFT_START_DB
    } else {
        let ratio = (t - INTRO_SOFT_HOLD_SEC) / (INTRO_SOFT_RAMP_END_SEC - INTRO_SOFT_HOLD_SEC);
        INTRO_SOFT_START_DB * (1.0 - ratio)
    };
    10.0_f64.powf(db / 20.0)
}

/// Convert UI slider percentage (0..=100) to linear amplitude gain via a -48dB..0dB logarithmic curve.
pub fn volume_pct_to_gain(pct: f64) -> f64 {
    if !pct.is_finite() {
        return 0.0;
    }
    let clamped = pct.clamp(0.0, 100.0);
    if clamped <= 0.0 {
        return 0.0;
    }
    if clamped >= 100.0 {
        return 1.0;
    }
    let db = MIN_VOLUME_DB * (1.0 - clamped / 100.0);
    10.0_f64.powf(db / 20.0)
}

/// Fast xorshift64* PRNG for TPDF dithering (no allocation, sub-microsecond per chunk).
pub struct DitherRng {
    state: u64,
}

impl DitherRng {
    pub fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 {
                0x9e37_79b9_7f4a_7c15
            } else {
                seed
            },
        }
    }

    #[inline]
    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// Uniform float in [0.0, 1.0)
    #[inline]
    fn next_f64(&mut self) -> f64 {
        // Use top 53 bits for full f64 mantissa precision
        ((self.next_u64() >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
    }

    /// Triangular PDF dither sample in (-1.0, 1.0) LSB (mean 0, variance 1/6 LSB^2)
    #[inline]
    pub fn next_tpdf(&mut self) -> f64 {
        self.next_f64() - self.next_f64()
    }
}

pub fn drain_pcm(buf: &mut VecDeque<u8>, need: usize) -> Vec<u8> {
    let mut out = vec![0u8; need];
    let take = need.min(buf.len());
    for byte in out.iter_mut().take(take) {
        if let Some(b) = buf.pop_front() {
            *byte = b;
        }
    }
    out
}

pub fn apply_volume_s16be(
    buf: &[u8],
    start_gain: f64,
    end_gain: f64,
    rng: &mut DitherRng,
    silence: &Bytes,
) -> Bytes {
    // 100% (0.0 dB) steady: bit-perfect passthrough without dithering
    if start_gain >= 0.999_999 && end_gain >= 0.999_999 {
        return Bytes::copy_from_slice(buf);
    }
    // 0% (mute) steady: pure silence without dither noise floor
    if start_gain <= 0.0 && end_gain <= 0.0 {
        return silence.clone();
    }
    let mut out = vec![0u8; buf.len()];
    let frames = buf.len() / 4; // stereo s16be = 4 bytes per frame
    let ramp = (end_gain - start_gain).abs() > 1e-7 && frames > 1;
    let denom = if frames > 1 { (frames - 1) as f64 } else { 1.0 };

    for f in 0..frames {
        let gain = if ramp {
            start_gain + (end_gain - start_gain) * (f as f64 / denom)
        } else {
            end_gain
        };
        let base = f * 4;
        for ch in 0..2 {
            let i = base + ch * 2;
            let s = i16::from_be_bytes([buf[i], buf[i + 1]]) as f64;
            let dithered = s * gain + rng.next_tpdf();
            let scaled = dithered.round().clamp(-32768.0, 32767.0) as i16;
            let be = scaled.to_be_bytes();
            out[i] = be[0];
            out[i + 1] = be[1];
        }
    }
    Bytes::from(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_volume_pct_to_gain_log_curve() {
        assert_eq!(volume_pct_to_gain(0.0), 0.0);
        assert_eq!(volume_pct_to_gain(100.0), 1.0);
        assert_eq!(volume_pct_to_gain(f64::NAN), 0.0);
        // 50% -> -24.0 dB -> 10^(-24/20) = 0.0630957...
        let g50 = volume_pct_to_gain(50.0);
        assert!((g50 - 0.0630957).abs() < 1e-4, "g50={g50}");
        // 75% -> -12.0 dB -> 10^(-12/20) = 0.2511886...
        let g75 = volume_pct_to_gain(75.0);
        assert!((g75 - 0.2511886).abs() < 1e-4, "g75={g75}");
        assert!(volume_pct_to_gain(1.0) > 0.0);
    }

    #[test]
    fn test_apply_volume_s16be_bypass_mute_and_dither() {
        let mut rng = DitherRng::new(42);
        let silence = Bytes::from(vec![0u8; 8]);
        let mut raw = Vec::new();
        for s in [1000i16, -1000, 32767, -32768] {
            raw.extend_from_slice(&s.to_be_bytes());
        }

        // 100% bit-perfect passthrough
        let pass = apply_volume_s16be(&raw, 1.0, 1.0, &mut rng, &silence);
        assert_eq!(&pass[..], &raw[..]);

        // 0% pure silence
        let muted = apply_volume_s16be(&raw, 0.0, 0.0, &mut rng, &silence);
        assert!(muted.iter().all(|&b| b == 0));

        // Low volume with TPDF dither: constant input should produce slight +/-1 LSB variation around target
        let mut const_buf = Vec::with_capacity(2000);
        for _ in 0..1000 {
            const_buf.extend_from_slice(&1000i16.to_be_bytes());
        }
        let gain = volume_pct_to_gain(25.0); // -36 dB -> ~15.85 LSB
        let out = apply_volume_s16be(&const_buf, gain, gain, &mut rng, &silence);
        let mut min_s = i16::MAX;
        let mut max_s = i16::MIN;
        let mut sum: i64 = 0;
        for chunk in out.as_chunks::<2>().0 {
            let v = i16::from_be_bytes([chunk[0], chunk[1]]);
            min_s = min_s.min(v);
            max_s = max_s.max(v);
            sum += v as i64;
        }
        let mean = sum as f64 / 1000.0;
        let expected = 1000.0 * gain;
        assert!((mean - expected).abs() < 0.25, "mean={mean}, expected={expected}");
        assert!(max_s > min_s, "expected TPDF dither spread, got min={min_s} max={max_s}");

        // Gain ramp smoothing: 0.0 -> 1.0 should ramp smoothly across stereo frames
        let ramped = apply_volume_s16be(&const_buf, 0.0, 1.0, &mut rng, &silence);
        let first_l = i16::from_be_bytes([ramped[0], ramped[1]]);
        let last_l = i16::from_be_bytes([ramped[1996], ramped[1997]]);
        assert!(first_l.abs() <= 2, "expected ramp start near 0, got {first_l}");
        assert!((last_l - 1000).abs() <= 2, "expected ramp end near 1000, got {last_l}");
    }
}
