#![allow(dead_code, unused_imports)]
use bytes::Bytes;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SampleFormatKind {
    Pcm16,
    Pcm24,
    Pcm32,
    Float32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioFormatError {
    NullPointer,
    TruncatedHeader(usize),
    UnsupportedFormatTag(u16),
    UnsupportedBitDepth(u16),
    UnsupportedSubformat([u8; 16]),
}

impl std::fmt::Display for AudioFormatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NullPointer => write!(f, "null WAVEFORMATEX pointer"),
            Self::TruncatedHeader(n) => write!(f, "truncated WAVEFORMATEX header: {n} bytes"),
            Self::UnsupportedFormatTag(t) => write!(f, "unsupported WAVEFORMATEX tag: 0x{t:04x}"),
            Self::UnsupportedBitDepth(b) => write!(f, "unsupported PCM bit depth: {b}"),
            Self::UnsupportedSubformat(g) => write!(f, "unsupported WAVEFORMATEXTENSIBLE subformat: {g:02x?}"),
        }
    }
}

impl std::error::Error for AudioFormatError {}

pub const KSDATAFORMAT_SUBTYPE_PCM_BYTES: [u8; 16] = [
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];
pub const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT_BYTES: [u8; 16] = [
    0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

pub fn parse_wave_format_bytes(
    bytes: &[u8],
) -> Result<(SampleFormatKind, u16, u32, u16, u32), AudioFormatError> {
    if bytes.len() < 18 {
        return Err(AudioFormatError::TruncatedHeader(bytes.len()));
    }
    let format_tag = u16::from_le_bytes([bytes[0], bytes[1]]);
    let channels = u16::from_le_bytes([bytes[2], bytes[3]]).max(1);
    let sample_rate = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]).max(8_000);
    let block_align = u16::from_le_bytes([bytes[12], bytes[13]]);
    let bits = u16::from_le_bytes([bytes[14], bytes[15]]);
    let cb_size = u16::from_le_bytes([bytes[16], bytes[17]]) as usize;

    let mut channel_mask = 0u32;
    let kind = match format_tag {
        1 => match bits {
            16 => SampleFormatKind::Pcm16,
            24 => SampleFormatKind::Pcm24,
            32 => SampleFormatKind::Pcm32,
            other => return Err(AudioFormatError::UnsupportedBitDepth(other)),
        },
        3 => match bits {
            32 => SampleFormatKind::Float32,
            other => return Err(AudioFormatError::UnsupportedBitDepth(other)),
        },
        0xFFFE => {
            if cb_size < 22 || bytes.len() < 40 {
                return Err(AudioFormatError::TruncatedHeader(bytes.len()));
            }
            channel_mask = u32::from_le_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
            let mut subformat = [0u8; 16];
            subformat.copy_from_slice(&bytes[24..40]);
            if subformat == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT_BYTES {
                if bits != 32 {
                    return Err(AudioFormatError::UnsupportedBitDepth(bits));
                }
                SampleFormatKind::Float32
            } else if subformat == KSDATAFORMAT_SUBTYPE_PCM_BYTES {
                match bits {
                    16 => SampleFormatKind::Pcm16,
                    24 => SampleFormatKind::Pcm24,
                    32 => SampleFormatKind::Pcm32,
                    other => return Err(AudioFormatError::UnsupportedBitDepth(other)),
                }
            } else {
                return Err(AudioFormatError::UnsupportedSubformat(subformat));
            }
        }
        other => return Err(AudioFormatError::UnsupportedFormatTag(other)),
    };

    let min_align = channels.saturating_mul((bits / 8).max(1));
    let eff_align = block_align.max(min_align);
    Ok((kind, channels, sample_rate, eff_align, channel_mask))
}

pub fn decode_pcm24_le_to_f32(raw_bytes: &[u8]) -> Vec<f32> {
    let mut out = Vec::with_capacity(raw_bytes.len() / 3);
    for tri in raw_bytes.chunks_exact(3) {
        let b0 = tri[0] as i32;
        let b1 = (tri[1] as i32) << 8;
        let b2 = (tri[2] as i8 as i32) << 16;
        let signed = b0 | b1 | b2;
        out.push((signed as f32 / 8_388_608.0).clamp(-1.0, 1.0));
    }
    out
}

pub fn should_open_communications_endpoint(console_id: &str, comms_id: &str) -> bool {
    let a = console_id.trim();
    let b = comms_id.trim();
    !a.is_empty() && !b.is_empty() && !a.eq_ignore_ascii_case(b)
}

pub fn compute_aac_timestamp_ms_from_total_frames(
    base_start_ms: u64,
    total_frames_encoded: u64,
    sample_rate: u32,
) -> u64 {
    let sr = sample_rate.max(1) as u128;
    let delta_ms = ((total_frames_encoded as u128) * 1000) / sr;
    base_start_ms.wrapping_add(delta_ms as u64)
}

pub struct MicResampleBuffer {
    queue: VecDeque<(f32, f32)>,
    last_sample: (f32, f32),
}

impl Default for MicResampleBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl MicResampleBuffer {
    pub fn new() -> Self {
        Self {
            queue: VecDeque::with_capacity(4096),
            last_sample: (0.0, 0.0),
        }
    }

    pub fn push_samples(&mut self, samples: &[(f32, f32)], muted: bool) {
        if muted {
            self.queue
                .extend(std::iter::repeat((0.0f32, 0.0f32)).take(samples.len()));
        } else {
            self.queue.extend(samples.iter().copied());
        }
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    pub fn clear(&mut self) {
        self.queue.clear();
        self.last_sample = (0.0, 0.0);
    }

    pub fn pop_exact_frame(&mut self) -> (f32, f32) {
        if let Some(s) = self.queue.pop_front() {
            self.last_sample = s;
            s
        } else {
            let mut l_buf = [0.0f32; 1];
            let mut r_buf = [0.0f32; 1];
            fill_gap(&mut l_buf, self.last_sample.0, None);
            fill_gap(&mut r_buf, self.last_sample.1, None);
            self.last_sample = (l_buf[0], r_buf[0]);
            self.last_sample
        }
    }

    pub fn drain_frames(&mut self, count: usize) -> Vec<(f32, f32)> {
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            out.push(self.pop_exact_frame());
        }
        out
    }
}


pub fn fill_gap(buf: &mut [f32], last: f32, next: Option<f32>) {
    let history = [last; 8];
    fill_gap_with_history(buf, &history, next);
}

pub fn fill_gap_with_history(buf: &mut [f32], history: &[f32], next: Option<f32>) {
    let n = buf.len();
    if n == 0 {
        return;
    }
    let last = history.last().copied().unwrap_or(0.0);
    if let Some(target) = next {
        let denom = (n + 1) as f32;
        for (i, s) in buf.iter_mut().enumerate() {
            let t = (i + 1) as f32 / denom;
            *s = last + (target - last) * t;
        }
        return;
    }
    let tail_len = history.len().min(8).max(1);
    let tail_start = history.len().saturating_sub(tail_len);
    let tail = if history.is_empty() { &[0.0f32][..] } else { &history[tail_start..] };
    let fade_len = n.min(8);
    for i in 0..fade_len {
        let src = tail[i % tail.len()];
        let phase = std::f32::consts::PI * ((i + 1) as f32) / (fade_len as f32);
        let hann = 0.5 * (1.0 + phase.cos());
        buf[i] = src * hann;
    }
    for s in buf.iter_mut().skip(fade_len) {
        *s = 0.0;
    }
}


pub fn goertzel_magnitude(samples: &[f32], target_freq_hz: f64, sample_rate_hz: f64) -> f64 {
    if samples.is_empty() || sample_rate_hz <= 0.0 {
        return 0.0;
    }
    let n = samples.len() as f64;
    let k = ((n * target_freq_hz) / sample_rate_hz).round();
    let omega = (2.0 * std::f64::consts::PI * k) / n;
    let coeff = 2.0 * omega.cos();
    let mut q0;
    let mut q1 = 0.0f64;
    let mut q2 = 0.0f64;
    for &s in samples {
        q0 = coeff * q1 - q2 + (s as f64);
        q2 = q1;
        q1 = q0;
    }
    let mag_sq = q1 * q1 + q2 * q2 - q1 * q2 * coeff;
    (mag_sq.max(0.0).sqrt()) / n
}

pub fn soft_limit_sample(x: f32) -> f32 {
    if !x.is_finite() {
        return 0.0;
    }
    let ax = x.abs();
    if ax <= 0.96 {
        x
    } else {
        let excess = (ax - 0.96) / 0.04;
        let compressed = 0.96 + 0.04 * (excess / (1.0 + excess));
        compressed.copysign(x).clamp(-1.0, 1.0)
    }
}

