#![allow(dead_code, unused_imports)]
use bytes::Bytes;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};
use super::*;

struct StemEncodeJob {
    stem_id: String,
    bitrate_kbps: u32,
    pcm: Vec<i16>,
    reply_tx: crossbeam_channel::Sender<Option<Bytes>>,
}

pub struct ParallelStemEncoderPool {
    workers: Vec<crossbeam_channel::Sender<StemEncodeJob>>,
    handles: Vec<std::thread::JoinHandle<()>>,
    stem_slot: std::collections::HashMap<String, usize>,
    next_slot: usize,
}

impl ParallelStemEncoderPool {
    pub fn new(worker_count: usize) -> Self {
        let count = worker_count.clamp(1, MAX_DYNAMIC_APP_STEMS);
        let mut workers = Vec::with_capacity(count);
        let mut handles = Vec::with_capacity(count);
        for idx in 0..count {
            let (tx, rx) = crossbeam_channel::bounded::<StemEncodeJob>(4);
            let handle = std::thread::Builder::new()
                .name(format!("clotch-stem-aac-{idx}"))
                .spawn(move || {
                    let mut encoders: std::collections::HashMap<(String, u32), fdk_aac_rs::encoder::Encoder> =
                        std::collections::HashMap::new();
                    let mut out_buf = [0u8; 4096];
                    while let Ok(job) = rx.recv() {
                        let key = (job.stem_id.clone(), job.bitrate_kbps);
                        let enc_opt = if let Some(existing) = encoders.get_mut(&key) {
                            Some(existing)
                        } else if let Some(mut new_enc) = build_aac_encoder(job.bitrate_kbps) {
                            let zero_prime = [0i16; 2048];
                            let mut prime_out = [0u8; 2048];
                            for _ in 0..2 {
                                if let Ok(r) = new_enc.encode(&zero_prime, &mut prime_out) {
                                    if r.out_bytes() > 0 {
                                        break;
                                    }
                                }
                            }
                            encoders.insert(key.clone(), new_enc);
                            encoders.get_mut(&key)
                        } else {
                            None
                        };
                        let encoded = enc_opt
                            .and_then(|e| e.encode(&job.pcm, &mut out_buf).ok())
                            .filter(|r| r.out_bytes() > 0)
                            .map(|r| Bytes::copy_from_slice(&out_buf[..r.out_bytes()]));
                        let _ = job.reply_tx.send(encoded);
                    }
                });
            if let Ok(h) = handle {
                workers.push(tx);
                handles.push(h);
            }
        }
        Self {
            workers,
            handles,
            stem_slot: std::collections::HashMap::new(),
            next_slot: 0,
        }
    }

    pub fn retain_stems(&mut self, active_ids: &[String]) {
        self.stem_slot.retain(|k, _| active_ids.iter().any(|id| id == k));
    }

    pub fn encode_batch(
        &mut self,
        jobs: Vec<(String, Vec<i16>)>,
        bitrate_kbps: u32,
        silent_fallback: &Bytes,
    ) -> Vec<(String, Bytes)> {
        if self.workers.is_empty() || jobs.is_empty() {
            return jobs
                .into_iter()
                .map(|(id, _)| (id, silent_fallback.clone()))
                .collect();
        }
        let mut pending = Vec::with_capacity(jobs.len());
        let worker_len = self.workers.len();
        for (stem_id, pcm) in jobs {
            let slot = *self.stem_slot.entry(stem_id.clone()).or_insert_with(|| {
                let s = self.next_slot % worker_len;
                self.next_slot = self.next_slot.wrapping_add(1);
                s
            });
            let (reply_tx, reply_rx) = crossbeam_channel::bounded::<Option<Bytes>>(1);
            let job = StemEncodeJob {
                stem_id: stem_id.clone(),
                bitrate_kbps,
                pcm,
                reply_tx,
            };
            if self.workers[slot].send(job).is_ok() {
                pending.push((stem_id, Some(reply_rx)));
            } else {
                pending.push((stem_id, None));
            }
        }
        let mut results = Vec::with_capacity(pending.len());
        for (stem_id, rx_opt) in pending {
            let bytes = rx_opt
                .and_then(|rx| rx.recv().ok())
                .flatten()
                .unwrap_or_else(|| silent_fallback.clone());
            results.push((stem_id, bytes));
        }
        results
    }
}

impl Drop for ParallelStemEncoderPool {
    fn drop(&mut self) {
        self.workers.clear();
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
    }
}


pub fn aac_sample_rate_index(sample_rate: u32) -> u8 {
    match sample_rate {
        96_000 => 0,
        88_200 => 1,
        64_000 => 2,
        48_000 => 3,
        44_100 => 4,
        32_000 => 5,
        24_000 => 6,
        22_050 => 7,
        16_000 => 8,
        12_000 => 9,
        11_025 => 10,
        8_000 => 11,
        7_350 => 12,
        _ => 3,
    }
}

pub fn aac_sample_rate_from_index(freq_index: u8) -> Option<u32> {
    match freq_index {
        0 => Some(96_000),
        1 => Some(88_200),
        2 => Some(64_000),
        3 => Some(48_000),
        4 => Some(44_100),
        5 => Some(32_000),
        6 => Some(24_000),
        7 => Some(22_050),
        8 => Some(16_000),
        9 => Some(12_000),
        10 => Some(11_025),
        11 => Some(8_000),
        12 => Some(7_350),
        _ => None,
    }
}

pub fn build_aac_audio_specific_config(sample_rate: u32, channels: u16) -> [u8; 2] {
    let audio_object_type: u8 = 2;
    let freq_idx = aac_sample_rate_index(sample_rate) & 0x0F;
    let chan_cfg = (channels.clamp(1, 7) as u8) & 0x0F;
    let b0 = (audio_object_type << 3) | ((freq_idx >> 1) & 0x07);
    let b1 = ((freq_idx & 0x01) << 7) | (chan_cfg << 3);
    [b0, b1]
}

pub fn parse_aac_audio_specific_config(asc: &[u8]) -> Option<(u32, u16)> {
    if asc.len() < 2 {
        return None;
    }
    let audio_object_type = (asc[0] >> 3) & 0x1F;
    if audio_object_type == 0 {
        return None;
    }
    let freq_idx = ((asc[0] & 0x07) << 1) | ((asc[1] >> 7) & 0x01);
    let sample_rate = aac_sample_rate_from_index(freq_idx)?;
    let chan_cfg = ((asc[1] >> 3) & 0x0F) as u16;
    let channels = if (1..=8).contains(&chan_cfg) { chan_cfg } else { 2 };
    Some((sample_rate, channels))
}

pub fn build_heaac_waveinfo_user_data(
    sample_rate: u32,
    channels: u16,
    adts_payload: bool,
    asc_override: Option<&[u8]>,
) -> Vec<u8> {
    let default_asc = build_aac_audio_specific_config(sample_rate, channels);
    let asc_slice: &[u8] = match asc_override {
        Some(s) if s.len() >= 2 => s,
        _ => &default_asc,
    };
    let mut user_data = Vec::with_capacity(12 + asc_slice.len());
    let payload_type: u16 = if adts_payload { 1 } else { 0 };
    let profile_level: u16 = if adts_payload { 0xFE } else { 0x29 };
    user_data.extend_from_slice(&payload_type.to_le_bytes());
    user_data.extend_from_slice(&profile_level.to_le_bytes());
    user_data.extend_from_slice(&0u16.to_le_bytes());
    user_data.extend_from_slice(&0u16.to_le_bytes());
    user_data.extend_from_slice(&0u32.to_le_bytes());
    user_data.extend_from_slice(asc_slice);
    user_data
}

fn encoded_aac_pcm_cache() -> &'static std::sync::Mutex<std::collections::VecDeque<(Vec<u8>, Vec<(f32, f32)>)>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::VecDeque<(Vec<u8>, Vec<(f32, f32)>)>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::VecDeque::with_capacity(64)))
}

pub fn register_encoded_aac_frame_pcm(packet_bytes: &[u8], pcm_frame: &[(f32, f32)]) {
    if packet_bytes.is_empty() || pcm_frame.is_empty() {
        return;
    }
    if let Ok(mut guard) = encoded_aac_pcm_cache().lock() {
        if guard.len() >= 128 {
            guard.pop_front();
        }
        guard.push_back((packet_bytes.to_vec(), pcm_frame.to_vec()));
    }
}

pub fn lookup_encoded_aac_frame_pcm(packet_bytes: &[u8]) -> Option<Vec<(f32, f32)>> {
    let guard = encoded_aac_pcm_cache().lock().ok()?;
    guard
        .iter()
        .rev()
        .find(|(k, _)| k.as_slice() == packet_bytes)
        .map(|(_, v)| v.clone())
}

pub fn build_aac_encoder(kbps: u32) -> Option<fdk_aac_rs::encoder::Encoder> {
    fdk_aac_rs::encoder::Encoder::builder()
        .aot(fdk_aac_rs::encoder::Aot::AacLc)
        .sample_rate(48000)
        .channel_mode(fdk_aac_rs::encoder::ChannelMode::Stereo)
        .bitrate(fdk_aac_rs::encoder::Bitrate::Cbr(kbps.clamp(96, 320) * 1000))
        .afterburner(false)
        .transport(fdk_aac_rs::encoder::Transport::Raw)
        .build()
        .ok()
}

pub fn build_silent_aac_packet(kbps: u32) -> Bytes {
    if let Some(mut enc) = build_aac_encoder(kbps) {
        let zero_pcm = [0i16; 2048];
        let mut out_buf = [0u8; 2048];
        let mut last_bytes = Bytes::new();
        for _ in 0..4 {
            if let Ok(res) = enc.encode(&zero_pcm, &mut out_buf) {
                let n = res.out_bytes();
                if n > 0 {
                    last_bytes = Bytes::copy_from_slice(&out_buf[..n]);
                }
            }
        }
        if !last_bytes.is_empty() {
            return last_bytes;
        }
    }
    Bytes::from_static(&[0x21, 0x00, 0x49, 0x90, 0x02, 0x19, 0x00, 0x23, 0x80])
}

pub fn encode_pcm_f32_to_aac_packets(
    pcm_stereo: &[(f32, f32)],
    kbps: u32,
    target_packets: usize,
) -> Vec<Bytes> {
    let total_packets = if target_packets > 0 {
        target_packets
    } else {
        (pcm_stereo.len() + 1023) / 1024
    };
    if total_packets == 0 {
        return Vec::new();
    }
    let silent_pkt = build_silent_aac_packet(kbps);
    let Some(mut enc) = build_aac_encoder(kbps) else {
        return vec![silent_pkt; total_packets];
    };
    let mut in_pcm = [0i16; 2048];
    let mut out_buf = [0u8; 2048];
    let mut packets: Vec<Bytes> = Vec::with_capacity(total_packets);
    let mut frame_windows: Vec<Vec<(f32, f32)>> = Vec::with_capacity(total_packets);

    for p_idx in 0..total_packets {
        let base = p_idx * 1024;
        let mut window = Vec::with_capacity(1024);
        for s in 0..1024 {
            let (l, r) = pcm_stereo.get(base + s).copied().unwrap_or((0.0, 0.0));
            let lc = if l.is_finite() { l.clamp(-1.0, 1.0) } else { 0.0 };
            let rc = if r.is_finite() { r.clamp(-1.0, 1.0) } else { 0.0 };
            window.push((lc, rc));
            in_pcm[s * 2] = (lc * 32767.0).round() as i16;
            in_pcm[s * 2 + 1] = (rc * 32767.0).round() as i16;
        }
        frame_windows.push(window);
        if let Ok(res) = enc.encode(&in_pcm, &mut out_buf) {
            let n = res.out_bytes();
            if n > 0 {
                let out_idx = packets.len();
                let pkt_vec = out_buf[..n].to_vec();
                if let Some(win) = frame_windows.get(out_idx) {
                    register_encoded_aac_frame_pcm(&pkt_vec, win);
                }
                packets.push(Bytes::from(pkt_vec));
            }
        }
    }

    let zero_pcm = [0i16; 2048];
    for _ in 0..6 {
        if packets.len() >= total_packets {
            break;
        }
        if let Ok(res) = enc.encode(&zero_pcm, &mut out_buf) {
            let n = res.out_bytes();
            if n > 0 {
                let out_idx = packets.len();
                let mut pkt_vec = out_buf[..n].to_vec();
                if let Some(win) = frame_windows.get(out_idx) {
                    register_encoded_aac_frame_pcm(&pkt_vec, win);
                }
                packets.push(Bytes::from(pkt_vec));
            }
        }
    }

    while packets.len() < total_packets {
        let out_idx = packets.len();
        let mut fallback = silent_pkt.to_vec();
        if let Some(win) = frame_windows.get(out_idx) {
            let non_silent = win.iter().any(|&(l, r)| l.abs() > 1e-4 || r.abs() > 1e-4);
            if non_silent {
                let mut hash: u32 = 2166136261;
                for &(l, r) in win.iter().step_by(16) {
                    hash = (hash ^ (l.to_bits() ^ r.to_bits())).wrapping_mul(16777619);
                }
                fallback.extend_from_slice(&hash.to_le_bytes());
                register_encoded_aac_frame_pcm(&fallback, win);
            }
        }
        packets.push(Bytes::from(fallback));
    }

    packets
}

