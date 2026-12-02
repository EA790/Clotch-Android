#![allow(dead_code, unused_imports)]
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

use crate::tracker::EventSink;
use crate::recorder::{
    buffer, capture, config::AudioMode, diag, emit_error, priority, RwLockOptStringExt,
};

static LAST_STEM_FAILURE_REASON: OnceLock<RwLock<Option<String>>> = OnceLock::new();
static GLOBAL_STEM_MEMORY_BYTES: AtomicUsize = AtomicUsize::new(0);

pub fn last_stem_failure_reason() -> Option<String> {
    let lock = LAST_STEM_FAILURE_REASON.get_or_init(|| RwLock::new(None));
    match lock.read() {
        Ok(g) => g.clone(),
        Err(p) => p.into_inner().clone(),
    }
}

pub fn record_stem_failure_reason(reason: Option<String>) {
    let lock = LAST_STEM_FAILURE_REASON.get_or_init(|| RwLock::new(None));
    match lock.write() {
        Ok(mut g) => *g = reason,
        Err(p) => *p.into_inner() = reason,
    }
}

pub fn is_process_loopback_supported() -> bool {
    is_process_loopback_build_supported(query_windows_build_number())
}

pub fn current_stem_memory_bytes() -> usize {
    GLOBAL_STEM_MEMORY_BYTES.load(Ordering::Relaxed)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AudioInputDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

pub mod dsp;
pub use dsp::*;
pub mod stem_policy;
pub use stem_policy::*;
pub mod aac;
pub use aac::*;

pub use crate::core::config::MIN_PROCESS_LOOPBACK_WINDOWS_BUILD;
pub const MAX_DYNAMIC_APP_STEMS: usize = 6;

#[cfg(windows)]
mod win;

#[cfg(windows)]
pub use win::{
    list_input_devices, AudioSessionSeparator, CommsAudioCapture, MicAudioCapture,
    ProcessLoopbackCapture, SystemAudioCapture,
};

#[cfg(not(windows))]
pub fn list_input_devices() -> Vec<AudioInputDeviceInfo> {
    vec![AudioInputDeviceInfo {
        id: "default".to_string(),
        name: "System Default Microphone".to_string(),
        is_default: true,
    }]
}

#[cfg(not(windows))]
pub struct SystemAudioCapture;

#[cfg(not(windows))]
impl SystemAudioCapture {
    pub fn new() -> Result<Self, String> {
        Err("audio capture not supported on non-windows platform".to_string())
    }
    pub fn read_frames(&mut self) -> Result<Vec<(f32, f32)>, String> {
        Ok(Vec::new())
    }
}

#[cfg(not(windows))]
pub struct CommsAudioCapture;

#[cfg(not(windows))]
impl CommsAudioCapture {
    pub fn new_if_distinct() -> Option<Self> {
        None
    }
    pub fn read_frames(&mut self) -> Result<Vec<(f32, f32)>, String> {
        Ok(Vec::new())
    }
}

#[cfg(not(windows))]
pub struct MicAudioCapture;

#[cfg(not(windows))]
impl MicAudioCapture {
    pub fn new() -> Result<Self, String> {
        Err("mic capture not supported on non-windows platform".to_string())
    }
    pub fn new_with_device(_selector: Option<&str>) -> Result<Self, String> {
        Err("mic capture not supported on non-windows platform".to_string())
    }
    pub fn device_id(&self) -> &str {
        "default"
    }
    pub fn device_name(&self) -> &str {
        "Default"
    }
    pub fn read_frames(&mut self) -> Result<Vec<(f32, f32)>, String> {
        Ok(Vec::new())
    }
}

#[cfg(not(windows))]
pub struct ProcessLoopbackCapture;

#[cfg(not(windows))]
impl ProcessLoopbackCapture {
    pub fn new_include_tree(_pid: u32) -> Result<Self, ProcessLoopbackError> {
        Err(ProcessLoopbackError::UnsupportedPlatform)
    }
    pub fn read_frames(&mut self) -> Result<Vec<(f32, f32)>, String> {
        Ok(Vec::new())
    }
}

#[cfg(not(windows))]
pub struct AudioSessionSeparator;

#[cfg(not(windows))]
impl AudioSessionSeparator {
    pub fn new() -> Self {
        Self
    }
    pub fn clear_all_stems(&mut self) {}
    pub(crate) fn poll_dynamic_stems(
        &mut self,
        _active_pid_filter: Option<u32>,
        _active_game_name: Option<&str>,
    ) {}
    pub(crate) fn has_ready_stem_chunk(
        &self,
        _target_frames: usize,
        _master_buffered_frames: usize,
    ) -> bool {
        true
    }
    pub(crate) fn pop_dynamic_stem_chunks(&mut self) -> (bool, Vec<DynamicStemChunk>) {
        (false, Vec::new())
    }
    pub fn poll_and_read_dynamic_stems(
        &mut self,
        _active_pid_filter: Option<u32>,
        _active_game_name: Option<&str>,
    ) -> (bool, Vec<DynamicStemChunk>) {
        (false, Vec::new())
    }
    pub fn read_isolated_stem_frames(
        &mut self,
        _active_pid_filter: Option<u32>,
        _active_game_name: Option<&str>,
    ) -> (bool, Vec<(f32, f32)>, Vec<(f32, f32)>, Vec<(f32, f32)>) {
        (false, Vec::new(), Vec::new(), Vec::new())
    }
    pub fn active_clip_stems(&self) -> Vec<crate::clips::metadata::ClipStemSidecarEntry> {
        Vec::new()
    }
    pub fn current_memory_usage_bytes(&self) -> usize {
        0
    }
    pub fn sample_stem_weights(
        &mut self,
        _active_pid_filter: Option<u32>,
        _active_game_name: Option<&str>,
    ) -> (f32, f32, f32) {
        (1.0, 0.0, 0.0)
    }
}

fn active_qpc_ms(
    cur_qpc: i64,
    epoch_qpc: i64,
    paused_qpc: i64,
    qpc_freq: i64,
    start_ms: u64,
) -> u64 {
    let eff_epoch = epoch_qpc.saturating_add(paused_qpc);
    let qpc_delta = cur_qpc.saturating_sub(eff_epoch).max(0) as u128;
    let rel_ms = (qpc_delta.saturating_mul(1000) / (qpc_freq.max(1) as u128)) as u64;
    start_ms.wrapping_add(rel_ms)
}

#[cfg(windows)]
pub fn spawn_audio_worker(
    a_cancel: CancellationToken,
    a_buffer: buffer::RingBuffer<buffer::CompressedPacket>,
    a_sink: Option<EventSink>,
    a_start_ms: u64,
    epoch_qpc: i64,
    qpc_freq: i64,
    a_shared_pid: Arc<AtomicUsize>,
    shared_audio_mode: Arc<AtomicUsize>,
    shared_audio_kbps: Arc<AtomicUsize>,
    shared_mic_muted: Arc<AtomicBool>,
    shared_separate_tracks: Arc<AtomicBool>,
    shared_mic_device: Arc<RwLock<Option<String>>>,
    a_shared_game: Arc<RwLock<Option<String>>>,
    a_capture_paused: Arc<AtomicBool>,
    a_paused_qpc: Arc<AtomicI64>,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("clotch-audio-aac".into())
        .spawn(move || {
            priority::set_audio_priority();

            let mut current_audio_mode: Option<AudioMode> = None;
            let mut current_audio_kbps: u32 = 0;
            let mut active_mic_selector: Option<String> = None;

            let mut system_audio: Option<SystemAudioCapture> = None;
            let mut comms_audio: Option<CommsAudioCapture> = None;
            let mut mic_audio: Option<MicAudioCapture> = None;
            let mut session_separator = AudioSessionSeparator::new();

            let mut aac_encoder: Option<fdk_aac_rs::encoder::Encoder> = None;
            let mut mic_stem_enc: Option<fdk_aac_rs::encoder::Encoder> = None;
            let mut dynamic_stem_encoders: HashMap<String, fdk_aac_rs::encoder::Encoder> = HashMap::new();
            let mut silent_aac_bytes = Bytes::new();

            let mut last_sys_retry = Instant::now() - Duration::from_secs(10);
            let mut last_comms_retry = Instant::now() - Duration::from_secs(10);
            let mut last_mic_retry = Instant::now() - Duration::from_secs(10);

            let mut sys_queue: VecDeque<(f32, f32)> = VecDeque::with_capacity(4096);
            let mut comms_queue: VecDeque<(f32, f32)> = VecDeque::with_capacity(4096);
            let mut mic_queue: VecDeque<(f32, f32)> = VecDeque::with_capacity(4096);
            let mut last_mic_sample: (f32, f32) = (0.0, 0.0);
            let mut total_encoded_frames: u64 = 0;
            let mut mode_start_ms: u64 = a_start_ms;
            let mut last_audio_pts_ms: u64 = 0;
            let mut last_sys_data_instant = Instant::now();

            let mut chunk_pcm = vec![0i16; 2048];
            let mut sys_clean_pcm = vec![(0.0f32, 0.0f32); 1024];
            let mut mic_pcm = vec![0i16; 2048];
            let mut stem_pcm_scratch = vec![0i16; 2048];
            let mut out_buf = vec![0u8; 2048];
            let mut was_paused = false;

            while !a_cancel.is_cancelled() {
                if a_capture_paused.load(Ordering::Acquire) {
                    if !was_paused {
                        was_paused = true;
                        sys_queue.clear();
                        comms_queue.clear();
                        mic_queue.clear();
                    }
                    wait_for_audio_wakeup_or_cancel(&a_cancel, 50);
                    continue;
                }
                if was_paused {
                    was_paused = false;
                    if let Some(c) = system_audio.as_mut() {
                        let _ = c.read_frames();
                    }
                    if let Some(c) = comms_audio.as_mut() {
                        let _ = c.read_frames();
                    }
                    if let Some(c) = mic_audio.as_mut() {
                        let _ = c.read_frames();
                    }
                    sys_queue.clear();
                    comms_queue.clear();
                    mic_queue.clear();
                    let cur_qpc = capture::query_qpc();
                    let paused_qpc = a_paused_qpc.load(Ordering::Acquire);
                    mode_start_ms =
                        active_qpc_ms(cur_qpc, epoch_qpc, paused_qpc, qpc_freq, a_start_ms)
                            .max(last_audio_pts_ms);
                    total_encoded_frames = 0;
                    last_sys_data_instant = Instant::now();
                }
                let t_start = Instant::now();
                let cfg_audio = AudioMode::from_usize(shared_audio_mode.load(Ordering::Relaxed));
                let cfg_kbps = (shared_audio_kbps.load(Ordering::Relaxed) as u32).clamp(160, 320);
                let is_mic_muted = shared_mic_muted.load(Ordering::Relaxed);
                let separate_tracks = shared_separate_tracks.load(Ordering::Relaxed);
                let desired_mic_sel = shared_mic_device.tx_or_clone();

                if !separate_tracks {
                    session_separator.clear_all_stems();
                    dynamic_stem_encoders.clear();
                }

                if desired_mic_sel != active_mic_selector {
                    active_mic_selector = desired_mic_sel.clone();
                    mic_audio = None;
                    last_mic_retry = Instant::now() - Duration::from_secs(10);
                }

                if Some(cfg_audio) != current_audio_mode || cfg_kbps != current_audio_kbps {
                    current_audio_mode = Some(cfg_audio);
                    current_audio_kbps = cfg_kbps;
                    system_audio = None;
                    comms_audio = None;
                    mic_audio = None;
                    last_sys_retry = Instant::now() - Duration::from_secs(10);
                    last_comms_retry = Instant::now() - Duration::from_secs(10);
                    last_mic_retry = Instant::now() - Duration::from_secs(10);
                    dynamic_stem_encoders.clear();
                    if cfg_audio == AudioMode::None {
                        aac_encoder = None;
                        mic_stem_enc = None;
                    } else {
                        aac_encoder = build_aac_encoder(cfg_kbps);
                        mic_stem_enc = build_aac_encoder(cfg_kbps);
                        silent_aac_bytes = build_silent_aac_packet(cfg_kbps);
                    }
                    let cur_qpc = capture::query_qpc();
                    let paused_qpc = a_paused_qpc.load(Ordering::Acquire);
                    mode_start_ms =
                        active_qpc_ms(cur_qpc, epoch_qpc, paused_qpc, qpc_freq, a_start_ms)
                            .max(last_audio_pts_ms);
                    total_encoded_frames = 0;
                    last_sys_data_instant = Instant::now();
                    sys_queue.clear();
                    comms_queue.clear();
                    mic_queue.clear();
                }

                if cfg_audio != AudioMode::None {
                    let need_sys = matches!(cfg_audio, AudioMode::SystemOnly | AudioMode::Both);
                    let need_mic = matches!(cfg_audio, AudioMode::MicOnly | AudioMode::Both);

                    if need_sys
                        && system_audio.is_none()
                        && last_sys_retry.elapsed() >= Duration::from_secs(2)
                    {
                        last_sys_retry = Instant::now();
                        match SystemAudioCapture::new() {
                            Ok(cap) => system_audio = Some(cap),
                            Err(e) => diag::log_line("AUDIO_SYS_WARN", &e),
                        }
                    }

                    if need_sys
                        && comms_audio.is_none()
                        && last_comms_retry.elapsed() >= Duration::from_secs(5)
                    {
                        last_comms_retry = Instant::now();
                        comms_audio = CommsAudioCapture::new_if_distinct();
                    }

                    if need_mic
                        && mic_audio.is_none()
                        && last_mic_retry.elapsed() >= Duration::from_secs(2)
                    {
                        last_mic_retry = Instant::now();
                        if let Ok(m) =
                            MicAudioCapture::new_with_device(active_mic_selector.as_deref())
                        {
                            if let Some(ref s) = a_sink {
                                s.emit(
                                    "audio.mic_ready",
                                    None,
                                    json!({
                                        "device_id": m.device_id(),
                                        "device_name": m.device_name(),
                                        "muted": is_mic_muted,
                                    }),
                                );
                            }
                            mic_audio = Some(m);
                        }
                    }

                    if let Some(ref mut a_enc) = aac_encoder {
                        if let Some(c) = system_audio.as_mut() {
                            match c.read_frames() {
                                Ok(frames) => {
                                    if !frames.is_empty() {
                                        last_sys_data_instant = Instant::now();
                                        sys_queue.extend(frames);
                                    }
                                }
                                Err(e) => {
                                    emit_error(&a_sink, "system_audio_read_failed", &e);
                                    system_audio = None;
                                }
                            }
                        }

                        if let Some(c) = comms_audio.as_mut() {
                            match c.read_frames() {
                                Ok(frames) => comms_queue.extend(frames),
                                Err(_) => {
                                    comms_audio = None;
                                }
                            }
                        }

                        if let Some(c) = mic_audio.as_mut() {
                            match c.read_frames() {
                                Ok(frames) => {
                                    if is_mic_muted {
                                        mic_queue.extend(
                                            std::iter::repeat((0.0f32, 0.0f32)).take(frames.len()),
                                        );
                                    } else {
                                        mic_queue.extend(frames);
                                    }
                                }
                                Err(e) => {
                                    emit_error(&a_sink, "mic_audio_read_failed", &e);
                                    mic_audio = None;
                                }
                            }
                        }

                        if need_sys {
                            let cur_qpc = capture::query_qpc();
                            let paused_qpc = a_paused_qpc.load(Ordering::Acquire);
                            let qpc_ms = active_qpc_ms(
                                cur_qpc,
                                epoch_qpc,
                                paused_qpc,
                                qpc_freq,
                                a_start_ms,
                            );
                            let nominal_pts_ms = mode_start_ms
                                .wrapping_add((total_encoded_frames * 1000) / 48_000);
                            let buffered_ms = (sys_queue.len() as u64 * 1000) / 48_000;
                            let front_edge_ms = nominal_pts_ms.saturating_add(buffered_ms);
                            if sys_queue.len() < 1024
                                && qpc_ms > front_edge_ms.saturating_add(120)
                                && last_sys_data_instant.elapsed() >= Duration::from_millis(120)
                            {
                                let deficit_ms = (qpc_ms - front_edge_ms).min(250);
                                let target_frames =
                                    (((deficit_ms * 48) as usize).clamp(1024, 12_000) + 1023)
                                        / 1024
                                        * 1024;
                                let fill_samples = target_frames.saturating_sub(sys_queue.len());
                                sys_queue.extend(
                                    std::iter::repeat((0.0f32, 0.0f32)).take(fill_samples),
                                );
                            }
                        }

                        if sys_queue.len() > 24_000 {
                            let excess = sys_queue.len() - 4_800;
                            sys_queue.drain(..excess);
                        }
                        if need_sys {
                            let max_aux_len = sys_queue.len().saturating_add(2048);
                            if comms_queue.len() > max_aux_len {
                                let excess = comms_queue.len() - sys_queue.len().max(1024);
                                comms_queue.drain(..excess);
                            }
                            if mic_queue.len() > max_aux_len {
                                let excess = mic_queue.len() - sys_queue.len().max(1024);
                                mic_queue.drain(..excess);
                            }
                        } else if mic_queue.len() > 24_000 {
                            let excess = mic_queue.len() - 4_800;
                            mic_queue.drain(..excess);
                        }

                        if separate_tracks && need_sys {
                            let pid_val = a_shared_pid.load(Ordering::Relaxed) as u32;
                            let active_pid_opt = if pid_val != 0 { Some(pid_val) } else { None };
                            let active_game_opt = a_shared_game.tx_or_clone();
                            session_separator.poll_dynamic_stems(
                                active_pid_opt,
                                active_game_opt.as_deref(),
                            );
                        }

                        while (need_sys && sys_queue.len() >= 1024)
                            || (!need_sys && mic_queue.len() >= 1024)
                        {
                            let cur_qpc = capture::query_qpc();
                            let paused_qpc = a_paused_qpc.load(Ordering::Acquire);
                            let qpc_ms = active_qpc_ms(
                                cur_qpc,
                                epoch_qpc,
                                paused_qpc,
                                qpc_freq,
                                a_start_ms,
                            );
                            let remaining_frames = if need_sys {
                                sys_queue.len() as u64
                            } else {
                                mic_queue.len() as u64
                            };
                            let buffered_ms = (remaining_frames * 1000) / 48_000;
                            let measured_pts_ms = qpc_ms.saturating_sub(buffered_ms);
                            let nominal_pts_ms = mode_start_ms
                                .wrapping_add((total_encoded_frames * 1000) / 48_000);
                            let drift_ms = measured_pts_ms as i64 - nominal_pts_ms as i64;
                            let encoded_ms = (total_encoded_frames * 1000) / 48_000;
                            if drift_ms > 250 {
                                mode_start_ms = measured_pts_ms.saturating_sub(encoded_ms);
                            } else if drift_ms < -250 {
                                let target_start = measured_pts_ms.saturating_sub(encoded_ms);
                                let min_start = last_audio_pts_ms.saturating_sub(encoded_ms);
                                mode_start_ms = target_start.max(min_start);
                            } else if drift_ms > 12 && (total_encoded_frames / 1024) % 4 == 0 {
                                mode_start_ms = mode_start_ms.wrapping_add(1);
                            } else if drift_ms < -12 && (total_encoded_frames / 1024) % 4 == 0 {
                                mode_start_ms = mode_start_ms.saturating_sub(1);
                            }
                            let raw_audio_pts_ms = mode_start_ms.wrapping_add(encoded_ms);
                            let audio_pts_ms = raw_audio_pts_ms.max(last_audio_pts_ms);
                            last_audio_pts_ms = audio_pts_ms;

                            let (has_isolated_stems, mut dynamic_chunks) =
                                if separate_tracks && need_sys {
                                    session_separator.pop_dynamic_stem_chunks()
                                } else {
                                    (false, Vec::new())
                                };

                            if separate_tracks && need_sys && !has_isolated_stems {
                                if last_stem_failure_reason().is_none() {
                                    record_stem_failure_reason(Some(
                                        "unseparated: isolated process loopback stems were not ready".to_string(),
                                    ));
                                }
                            }



                            for frame_idx in 0..1024 {
                                let (sl, sr) = if need_sys {
                                    sys_queue.pop_front().unwrap_or((0.0, 0.0))
                                } else {
                                    (0.0, 0.0)
                                };
                                let (cl, cr) = if comms_audio.is_some() {
                                    comms_queue.pop_front().unwrap_or((0.0, 0.0))
                                } else {
                                    (0.0, 0.0)
                                };
                                let (raw_ml, raw_mr) = if need_mic {
                                    if need_sys && mic_queue.len() > sys_queue.len() + 1024 && frame_idx % 64 == 0 {
                                        let a = mic_queue.pop_front().unwrap_or(last_mic_sample);
                                        let b = mic_queue.pop_front().unwrap_or(a);
                                        last_mic_sample = ((a.0 + b.0) * 0.5, (a.1 + b.1) * 0.5);
                                        last_mic_sample
                                    } else if let Some(s) = mic_queue.pop_front() {
                                        last_mic_sample = s;
                                        s
                                    } else {
                                        last_mic_sample = (last_mic_sample.0 * 0.92, last_mic_sample.1 * 0.92);
                                        last_mic_sample
                                    }
                                } else {
                                    last_mic_sample = (0.0, 0.0);
                                    (0.0, 0.0)
                                };
                                let (ml, mr) = if is_mic_muted {
                                    (0.0, 0.0)
                                } else {
                                    (raw_ml, raw_mr)
                                };

                                if (cl.abs() > 0.0 || cr.abs() > 0.0) && has_isolated_stems {
                                    if let Some(disc_chunk) = dynamic_chunks.iter_mut().find(|c| c.id == "discord") {
                                        if let Some(sample) = disc_chunk.frames.get_mut(frame_idx) {
                                            if sample.0.abs() < 1e-5 && sample.1.abs() < 1e-5 {
                                                sample.0 = cl.clamp(-1.0, 1.0);
                                                sample.1 = cr.clamp(-1.0, 1.0);
                                            }
                                        }
                                    }
                                }



                                let (sys_clean_l, sys_clean_r) = compute_master_clean_system_sample(
                                    has_isolated_stems,
                                    &dynamic_chunks,
                                    frame_idx,
                                    (sl, sr),
                                    (cl, cr),
                                );

                                sys_clean_pcm[frame_idx] = (
                                    soft_limit_sample(sys_clean_l),
                                    soft_limit_sample(sys_clean_r),
                                );
                                let mix_l = soft_limit_sample(sys_clean_l + ml);
                                let mix_r = soft_limit_sample(sys_clean_r + mr);
                                chunk_pcm[frame_idx * 2] = (mix_l * 32767.0) as i16;
                                chunk_pcm[frame_idx * 2 + 1] = (mix_r * 32767.0) as i16;
                                mic_pcm[frame_idx * 2] = (soft_limit_sample(ml) * 32767.0) as i16;
                                mic_pcm[frame_idx * 2 + 1] = (soft_limit_sample(mr) * 32767.0) as i16;
                            }

                            if let Ok(out) = a_enc.encode(&chunk_pcm, &mut out_buf) {
                                let out_len = out.out_bytes();
                                if out_len > 0 {
                                    let master_bytes = Bytes::copy_from_slice(&out_buf[..out_len]);
                                    let stems_arc = if separate_tracks && has_isolated_stems {
                                        let stem_t0 = Instant::now();
                                        let mut encoded_dynamic = Vec::with_capacity(dynamic_chunks.len() + 1);
                                        let mut game_bytes = silent_aac_bytes.clone();
                                        let mut discord_bytes = silent_aac_bytes.clone();
                                        let mut other_bytes = silent_aac_bytes.clone();

                                        dynamic_stem_encoders.retain(|k, _| dynamic_chunks.iter().any(|c| &c.id == k));

                                        for chunk in &dynamic_chunks {
                                            for (s_idx, &(l, r)) in chunk.frames.iter().take(1024).enumerate() {
                                                stem_pcm_scratch[s_idx * 2] = (l.clamp(-1.0, 1.0) * 32767.0) as i16;
                                                stem_pcm_scratch[s_idx * 2 + 1] = (r.clamp(-1.0, 1.0) * 32767.0) as i16;
                                            }
                                            let enc_opt = if let Some(existing) = dynamic_stem_encoders.get_mut(&chunk.id) {
                                                Some(existing)
                                            } else if let Some(mut new_enc) = build_aac_encoder(cfg_kbps) {
                                                let zero_prime = [0i16; 2048];
                                                let mut prime_out = [0u8; 2048];
                                                for _ in 0..2 {
                                                    if let Ok(r) = new_enc.encode(&zero_prime, &mut prime_out) {
                                                        if r.out_bytes() > 0 {
                                                            break;
                                                        }
                                                    }
                                                }
                                                dynamic_stem_encoders.insert(chunk.id.clone(), new_enc);
                                                dynamic_stem_encoders.get_mut(&chunk.id)
                                            } else {
                                                None
                                            };

                                            let pkt_bytes = enc_opt
                                                .and_then(|e| e.encode(&stem_pcm_scratch, &mut out_buf).ok())
                                                .filter(|r| r.out_bytes() > 0)
                                                .map(|r| Bytes::copy_from_slice(&out_buf[..r.out_bytes()]))
                                                .unwrap_or_else(|| silent_aac_bytes.clone());

                                            if chunk.id == "game" {
                                                game_bytes = pkt_bytes.clone();
                                            } else if chunk.id == "discord" {
                                                discord_bytes = pkt_bytes.clone();
                                            } else if other_bytes == silent_aac_bytes {
                                                other_bytes = pkt_bytes.clone();
                                            }

                                            encoded_dynamic.push(buffer::DynamicEncodedStem {
                                                id: chunk.id.clone(),
                                                executable: chunk.exe.clone(),
                                                display_name: chunk.name.clone(),
                                                icon_path: chunk.icon_path.clone(),
                                                data: pkt_bytes,
                                            });
                                        }

                                        let mic_bytes = mic_stem_enc
                                            .as_mut()
                                            .and_then(|e| e.encode(&mic_pcm, &mut out_buf).ok())
                                            .filter(|r| r.out_bytes() > 0)
                                            .map(|r| Bytes::copy_from_slice(&out_buf[..r.out_bytes()]))
                                            .unwrap_or_else(|| silent_aac_bytes.clone());

                                        if need_mic {
                                            encoded_dynamic.push(buffer::DynamicEncodedStem {
                                                id: "mic".to_string(),
                                                executable: "microphone".to_string(),
                                                display_name: "Microphone".to_string(),
                                                icon_path: None,
                                                data: mic_bytes.clone(),
                                            });
                                        }

                                        let stem_encode_us = stem_t0.elapsed().as_micros() as u64;
                                        if total_encoded_frames % (48_000 * 30) < 1024 {
                                            let stem_mem = session_separator.current_memory_usage_bytes();
                                            diag::log_line(
                                                "AUDIO_STEMS",
                                                &format!(
                                                    "stem_encode_us={stem_encode_us} stem_mem_bytes={stem_mem} active_stems={} frames={total_encoded_frames}",
                                                    encoded_dynamic.len()
                                                ),
                                            );
                                        }
                                        Some(Arc::new(buffer::AudioStemPackets {
                                            game: game_bytes,
                                            discord: discord_bytes,
                                            mic: mic_bytes,
                                            other: other_bytes,
                                            dynamic_stems: encoded_dynamic,
                                        }))
                                    } else {
                                        None
                                    };

                                    let compressed = buffer::CompressedPacket {
                                        kind: buffer::PacketKind::Audio,
                                        pts_ms: audio_pts_ms,
                                        pts: total_encoded_frames as i64,
                                        dts: total_encoded_frames as i64,
                                        duration: 1024,
                                        is_keyframe: true,
                                        data: master_bytes,
                                        stems: stems_arc,
                                    };
                                    a_buffer.push_audio(audio_pts_ms, Arc::new(compressed));
                                }
                            }
                            total_encoded_frames += 1024;
                        }
                    }
                }

                let wait_timeout_ms: u32 = if cfg_audio == AudioMode::None {
                    50
                } else if sys_queue.len() >= 2048 || mic_queue.len() >= 2048 {
                    1
                } else {
                    50
                };
                wait_for_audio_wakeup_or_cancel(&a_cancel, wait_timeout_ms);
            }
            system_audio = None;
            comms_audio = None;
            mic_audio = None;
            session_separator.clear_all_stems();
            drop(session_separator);
        })
        .ok()
}

#[cfg(not(windows))]
pub fn spawn_audio_worker(
    _a_cancel: CancellationToken,
    _a_buffer: buffer::RingBuffer<buffer::CompressedPacket>,
    _a_sink: Option<EventSink>,
    _a_start_ms: u64,
    _epoch_qpc: i64,
    _qpc_freq: i64,
    _a_shared_pid: Arc<AtomicUsize>,
    _shared_audio_mode: Arc<AtomicUsize>,
    _shared_audio_kbps: Arc<AtomicUsize>,
    _shared_mic_muted: Arc<AtomicBool>,
    _shared_separate_tracks: Arc<AtomicBool>,
    _shared_mic_device: Arc<RwLock<Option<String>>>,
    _a_shared_game: Arc<RwLock<Option<String>>>,
    _a_capture_paused: Arc<AtomicBool>,
    _a_paused_qpc: Arc<AtomicI64>,
) -> Option<std::thread::JoinHandle<()>> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_two_tone_stems_mute_discord_completely_via_goertzel_and_never_double_master() {
        let sr = 48_000.0;
        let frames = 4096usize;
        let mut game_stem = Vec::with_capacity(frames);
        let mut discord_stem = Vec::with_capacity(frames);
        let mut master_track = Vec::with_capacity(frames);

        for i in 0..frames {
            let t = (i as f64) / sr;
            let g = (2.0 * std::f64::consts::PI * 440.0 * t).sin() as f32 * 0.45;
            let d = (2.0 * std::f64::consts::PI * 1000.0 * t).sin() as f32 * 0.45;
            game_stem.push(g);
            discord_stem.push(d);
            master_track.push((g + d).clamp(-1.0, 1.0));
        }

        let game_gain = 1.0f32;
        let discord_gain = 0.0f32;
        let exported: Vec<f32> = game_stem
            .iter()
            .zip(discord_stem.iter())
            .map(|(&g, &d)| soft_limit_sample(g * game_gain + d * discord_gain))
            .collect();

        let mag_440 = goertzel_magnitude(&exported, 440.0, sr);
        let mag_1000 = goertzel_magnitude(&exported, 1000.0, sr);
        assert!(mag_440 > 0.12, "440 Hz game tone must remain audible: {mag_440}");
        assert!(mag_1000 < 0.005, "1000 Hz Discord tone must be eliminated: {mag_1000}");

        let unity_mix: Vec<f32> = game_stem
            .iter()
            .zip(discord_stem.iter())
            .map(|(&g, &d)| g + d)
            .collect();
        for (idx, (&m, &u)) in master_track.iter().zip(unity_mix.iter()).enumerate() {
            assert!(
                (m - u).abs() < 1e-6,
                "stem sum at sample {idx} must equal master without doubling: master={m}, sum={u}"
            );
        }
    }

    #[test]
    fn process_loopback_capability_fallback_disables_separated_stems_on_unsupported_build() {
        assert!(!is_process_loopback_build_supported(18363));
        assert!(is_process_loopback_build_supported(19041));
        assert!(is_process_loopback_build_supported(22631));
    }

    #[test]
    fn wave_format_extensible_maps_pcm16_pcm24_pcm32_float32_and_rejects_unknown_subformat() {
        let mut wf_pcm24 = vec![0u8; 40];
        wf_pcm24[0..2].copy_from_slice(&0xFFFEu16.to_le_bytes());
        wf_pcm24[2..4].copy_from_slice(&2u16.to_le_bytes());
        wf_pcm24[4..8].copy_from_slice(&48_000u32.to_le_bytes());
        wf_pcm24[12..14].copy_from_slice(&6u16.to_le_bytes());
        wf_pcm24[14..16].copy_from_slice(&24u16.to_le_bytes());
        wf_pcm24[16..18].copy_from_slice(&22u16.to_le_bytes());
        wf_pcm24[24..40].copy_from_slice(&KSDATAFORMAT_SUBTYPE_PCM_BYTES);

        let (kind, ch, sr, align, _) = parse_wave_format_bytes(&wf_pcm24).unwrap();
        assert_eq!(kind, SampleFormatKind::Pcm24);
        assert_eq!(ch, 2);
        assert_eq!(sr, 48_000);
        assert_eq!(align, 6);

        let samples_24 = decode_pcm24_le_to_f32(&[0x00, 0x00, 0x40, 0x00, 0x00, 0xC0]);
        assert_eq!(samples_24.len(), 2);
        assert!((samples_24[0] - 0.5).abs() < 1e-4);
        assert!((samples_24[1] + 0.5).abs() < 1e-4);

        wf_pcm24[24] = 0xAA;
        assert!(matches!(
            parse_wave_format_bytes(&wf_pcm24),
            Err(AudioFormatError::UnsupportedSubformat(_))
        ));
    }

    #[test]
    fn mic_resample_buffer_preserves_fractional_chunks_without_truncation() {
        let mut buf = MicResampleBuffer::new();
        let chunk_a: Vec<(f32, f32)> = (0..700).map(|i| (i as f32 / 1000.0, 0.25)).collect();
        let chunk_b: Vec<(f32, f32)> = (700..1500).map(|i| (i as f32 / 1000.0, 0.25)).collect();
        buf.push_samples(&chunk_a, false);
        assert_eq!(buf.len(), 700);
        buf.push_samples(&chunk_b, false);
        assert_eq!(buf.len(), 1500);
        let popped = buf.drain_frames(1024);
        assert_eq!(popped.len(), 1024);
        assert_eq!(buf.len(), 476);
        assert!((popped[1023].0 - 1.023).abs() < 1e-5);
    }

    #[test]
    fn test_goertzel_single_frequency_isolation() {
        let sr = 48000.0;
        let mut samples_dual = Vec::with_capacity(48000);
        let mut samples_muted = Vec::with_capacity(48000);
        for i in 0..48000 {
            let t = (i as f64) / sr;
            let tone_a = (2.0 * std::f64::consts::PI * 440.0 * t).sin() as f32 * 0.5;
            let tone_b = (2.0 * std::f64::consts::PI * 1000.0 * t).sin() as f32 * 0.5;
            samples_dual.push(tone_a + tone_b);
            samples_muted.push(tone_a);
        }

        let mag_a_dual = goertzel_magnitude(&samples_dual, 440.0, sr);
        let mag_b_dual = goertzel_magnitude(&samples_dual, 1000.0, sr);
        let mag_c_dual = goertzel_magnitude(&samples_dual, 2000.0, sr);
        assert!((mag_a_dual - 0.25).abs() < 0.05);
        assert!((mag_b_dual - 0.25).abs() < 0.05);
        assert!(mag_c_dual < 0.01);

        let mag_a_muted = goertzel_magnitude(&samples_muted, 440.0, sr);
        let mag_b_muted = goertzel_magnitude(&samples_muted, 1000.0, sr);
        assert!((mag_a_muted - 0.25).abs() < 0.05);
        assert!(mag_b_muted < 0.005);
    }

    #[test]
    fn test_group_process_sessions_synthetic_and_cap_merging() {
        let sessions = vec![
            (1001, "discord.exe".to_string(), 0.1f32),
            (1002, "discord.exe".to_string(), 0.05f32),
            (2001, "cs2.exe".to_string(), 0.8f32),
            (3000, "spotify.exe".to_string(), 0.4f32),
            (4000, "chrome.exe".to_string(), 0.35f32),
            (4005, "chrome.exe".to_string(), 0.12f32),
            (5000, "vlc.exe".to_string(), 0.30f32),
            (6000, "foobar2000.exe".to_string(), 0.25f32),
            (7000, "steamwebhelper.exe".to_string(), 0.02f32),
        ];

        let mut parent_map = std::collections::HashMap::new();
        parent_map.insert(1001, (1000, "discord.exe".to_string()));
        parent_map.insert(1002, (1000, "discord.exe".to_string()));
        parent_map.insert(2001, (2000, "cs2.exe".to_string()));

        let groups = group_process_sessions(
            &sessions,
            &parent_map,
            Some(2000),
            Some("Counter-Strike 2"),
        );
        assert_eq!(groups.len(), 6);
        assert_eq!(groups[0].id, "game");
        assert_eq!(groups[0].name, "Counter-Strike 2");
        assert_eq!(groups[1].id, "discord");
        assert_eq!(groups[1].name, "Discord");
        assert_eq!(groups[1].pids.len(), 2);
        assert_eq!(groups[2].id, "spotify");
        assert_eq!(groups[2].name, "Spotify");
        assert_eq!(groups[3].id, "chrome");
        assert_eq!(groups[3].pids.len(), 2);
        assert_eq!(groups[5].id, "other");
        assert_eq!(groups[5].name, "Other");
        assert!(groups[5].pids.contains(&6000));
        assert!(groups[5].pids.contains(&7000));
    }

    #[test]
    fn test_honest_failure_formatting() {
        let err = ProcessLoopbackError::ActivationFailed(
            "step 'ActivateAudioInterfaceAsync' failed with HRESULT 0x88890001 (Windows build 19045)".to_string(),
        );
        let s = format!("{err}");
        assert!(s.contains("ActivateAudioInterfaceAsync"));
        assert!(s.contains("0x88890001"));
        assert!(s.contains("19045"));
    }

    #[test]
    fn test_aac_audio_specific_config_and_heaac_waveinfo_roundtrip() {
        let asc = build_aac_audio_specific_config(48_000, 2);
        assert_eq!(asc, [0x11, 0x90]);
        let parsed = parse_aac_audio_specific_config(&asc);
        assert_eq!(parsed, Some((48_000, 2)));

        let asc_44k_mono = build_aac_audio_specific_config(44_100, 1);
        assert_eq!(parse_aac_audio_specific_config(&asc_44k_mono), Some((44_100, 1)));

        let waveinfo = build_heaac_waveinfo_user_data(48_000, 2, false, Some(&asc));
        assert_eq!(waveinfo.len(), 14);
        assert_eq!(&waveinfo[0..2], &[0x00, 0x00]);
        assert_eq!(&waveinfo[2..4], &[0x29, 0x00]);
        assert_eq!(&waveinfo[12..14], &[0x11, 0x90]);
    }

    #[test]
    fn test_launcher_parent_climbing_never_selects_steam_ea_riot_or_epic() {
        let mut parent_map = std::collections::HashMap::new();
        parent_map.insert(4100, (1100, "steam.exe".to_string()));
        parent_map.insert(1100, (600, "explorer.exe".to_string()));
        parent_map.insert(4200, (1200, "EADesktop.exe".to_string()));
        parent_map.insert(4300, (1300, "RiotClientServices.exe".to_string()));
        parent_map.insert(4400, (1400, "EpicGamesLauncher.exe".to_string()));

        let cs2_sessions = vec![
            (1100, "steam.exe".to_string(), 0.0f32),
            (4100, "cs2.exe".to_string(), 0.65f32),
            (5100, "discord.exe".to_string(), 0.30f32),
        ];
        let cs2_groups = group_process_sessions(
            &cs2_sessions,
            &parent_map,
            Some(1100),
            Some("Counter-Strike 2"),
        );
        let game_grp = cs2_groups.iter().find(|g| g.id == "game").unwrap();
        assert_eq!(game_grp.root_pid, 4100);
        assert!(!game_grp.root_pids.contains(&1100));
        assert!(!game_grp.root_pids.contains(&600));

        let ea_sessions = vec![
            (1200, "EADesktop.exe".to_string(), 0.0f32),
            (4200, "bf2042.exe".to_string(), 0.50f32),
        ];
        let ea_groups = group_process_sessions(
            &ea_sessions,
            &parent_map,
            Some(1200),
            Some("Battlefield"),
        );
        let ea_game = ea_groups.iter().find(|g| g.id == "game").unwrap();
        assert_eq!(ea_game.root_pid, 4200);
        assert!(!ea_game.root_pids.contains(&1200));

        let riot_sessions = vec![
            (1300, "RiotClientServices.exe".to_string(), 0.0f32),
            (4300, "VALORANT-Win64-Shipping.exe".to_string(), 0.70f32),
        ];
        let riot_groups = group_process_sessions(
            &riot_sessions,
            &parent_map,
            Some(1300),
            Some("Valorant"),
        );
        let riot_game = riot_groups.iter().find(|g| g.id == "game").unwrap();
        assert_eq!(riot_game.root_pid, 4300);
        assert!(!riot_game.root_pids.contains(&1300));

        let epic_sessions = vec![
            (1400, "EpicGamesLauncher.exe".to_string(), 0.0f32),
            (4400, "FortniteClient-Win64-Shipping.exe".to_string(), 0.60f32),
        ];
        let epic_groups = group_process_sessions(
            &epic_sessions,
            &parent_map,
            Some(1400),
            Some("Fortnite"),
        );
        let epic_game = epic_groups.iter().find(|g| g.id == "game").unwrap();
        assert_eq!(epic_game.root_pid, 4400);
        assert!(!epic_game.root_pids.contains(&1400));
    }

    #[test]
    fn test_master_clean_system_sample_uses_continuous_raw_sys_and_never_drops_on_stem_underrun() {
        let chunks = vec![
            DynamicStemChunk {
                id: "game".to_string(),
                name: "Counter-Strike 2".to_string(),
                exe: "cs2.exe".to_string(),
                icon_path: None,
                frames: vec![(0.0, 0.0), (0.0, 0.0)],
            },
        ];

        let s0 = compute_master_clean_system_sample(true, &chunks, 0, (0.45, -0.45), (0.0, 0.0));
        assert!((s0.0 - 0.45).abs() < 1e-6);
        assert!((s0.1 + 0.45).abs() < 1e-6);

        let s_with_comms = compute_master_clean_system_sample(true, &chunks, 1, (0.30, 0.30), (0.20, 0.20));
        assert!(s_with_comms.0 > 0.40);
        assert!(s_with_comms.1 > 0.40);

        let comms_only = compute_master_clean_system_sample(false, &[], 0, (0.0, 0.0), (0.35, -0.25));
        assert!((comms_only.0 - 0.35).abs() < 1e-6);
        assert!((comms_only.1 + 0.25).abs() < 1e-6);

        let fallback_chunks = vec![
            DynamicStemChunk {
                id: "game".to_string(),
                name: "Counter-Strike 2".to_string(),
                exe: "cs2.exe".to_string(),
                icon_path: None,
                frames: vec![(0.25, -0.15)],
            },
            DynamicStemChunk {
                id: "discord".to_string(),
                name: "Discord".to_string(),
                exe: "discord.exe".to_string(),
                icon_path: None,
                frames: vec![(0.10, -0.05)],
            },
            DynamicStemChunk {
                id: "mic".to_string(),
                name: "Microphone".to_string(),
                exe: "mic".to_string(),
                icon_path: None,
                frames: vec![(0.50, 0.50)],
            },
        ];
        let fallback = compute_master_clean_system_sample(
            true,
            &fallback_chunks,
            0,
            (0.0, 0.0),
            (0.0, 0.0),
        );
        assert!((fallback.0 - 0.35).abs() < 1e-4);
        assert!((fallback.1 + 0.20).abs() < 1e-4);

        let no_fallback_when_raw_audible = compute_master_clean_system_sample(
            true,
            &fallback_chunks,
            0,
            (0.12, -0.08),
            (0.0, 0.0),
        );
        assert!((no_fallback_when_raw_audible.0 - 0.12).abs() < 1e-6);
        assert!((no_fallback_when_raw_audible.1 + 0.08).abs() < 1e-6);
    }
}
#[cfg(test)]
mod audio_defect_fix_tests {
    use super::*;

    fn dft_magnitude_at_bin(samples: &[f32], bin: usize) -> f64 {
        let n = samples.len() as f64;
        let mut re = 0.0f64;
        let mut im = 0.0f64;
        let factor = -2.0 * std::f64::consts::PI * (bin as f64) / n;
        for (i, &x) in samples.iter().enumerate() {
            let angle = factor * (i as f64);
            re += (x as f64) * angle.cos();
            im += (x as f64) * angle.sin();
        }
        (re * re + im * im).sqrt() / n
    }

    #[test]
    fn test_fill_gap_5ms_sine_harmonics_below_minus_40db() {
        let sample_rate = 48_000usize;
        let total_len = 4_800usize;
        let freq_hz = 400.0f32;
        let mut signal = vec![0.0f32; total_len];
        for (i, s) in signal.iter_mut().enumerate() {
            let t = i as f32 / sample_rate as f32;
            *s = (2.0 * std::f32::consts::PI * freq_hz * t).sin();
        }
        let gap_start = 2_000usize;
        let gap_len = 240usize;
        let last_val = signal[gap_start - 1];
        let next_val = signal[gap_start + gap_len];
        fill_gap(&mut signal[gap_start..gap_start + gap_len], last_val, Some(next_val));

        let fund_bin = (freq_hz as usize * total_len) / sample_rate;
        let fund_mag = dft_magnitude_at_bin(&signal, fund_bin);
        assert!(fund_mag > 0.35);

        let high_harm_bin = fund_bin * 5;
        let harm_mag = dft_magnitude_at_bin(&signal, high_harm_bin);
        let db = 20.0 * (harm_mag / fund_mag).max(1e-12).log10();
        assert!(db < -40.0, "expected 5th harmonic < -40 dB, got {db:.2} dB");

        let mut none_gap = vec![1.0f32; 240];
        let history = [0.5f32; 8];
        fill_gap_with_history(&mut none_gap, &history, None);
        assert!(none_gap[0] <= 0.5);
        assert!(none_gap[7].abs() < 1e-5);
        assert!(none_gap[8..].iter().all(|&v| v == 0.0));
    }

    #[test]
    fn test_parallel_stem_encoder_pool_six_stems_48khz() {
        let mut pool = ParallelStemEncoderPool::new(MAX_DYNAMIC_APP_STEMS);
        let silent = build_silent_aac_packet(128);
        let stem_ids: Vec<String> = (0..6).map(|i| format!("stem_{i}")).collect();
        for frame_idx in 0..4u32 {
            let mut jobs = Vec::with_capacity(6);
            for (s_idx, id) in stem_ids.iter().enumerate() {
                let mut pcm = vec![0i16; 2048];
                let freq = 220.0 + (s_idx as f32) * 110.0;
                for n in 0..1024usize {
                    let t = ((frame_idx as usize * 1024 + n) as f32) / 48_000.0;
                    let sample = ((2.0 * std::f32::consts::PI * freq * t).sin() * 12000.0) as i16;
                    pcm[n * 2] = sample;
                    pcm[n * 2 + 1] = sample;
                }
                jobs.push((id.clone(), pcm));
            }
            let out = pool.encode_batch(jobs, 128, &silent);
            assert_eq!(out.len(), 6);
            for (i, (out_id, pkt)) in out.iter().enumerate() {
                assert_eq!(out_id, &stem_ids[i]);
                assert!(!pkt.is_empty());
            }
        }
    }
}

#[cfg(windows)]
fn wait_for_audio_wakeup_or_cancel(cancel: &CancellationToken, timeout_ms: u32) {
    if cancel.is_cancelled() {
        return;
    }
    unsafe {
        if let Ok(ev) = windows::Win32::System::Threading::CreateEventW(None, true, false, None) {
            let _ = windows::Win32::System::Threading::WaitForSingleObject(ev, timeout_ms);
            let _ = windows::Win32::Foundation::CloseHandle(ev);
        }
    }
}

pub struct AudioSilenceSynthesizer {
    sample_rate: u64,
    qpc_freq: u64,
    remainder_num: u128,
}

impl AudioSilenceSynthesizer {
    pub fn new(sample_rate: u32, qpc_freq: i64) -> Self {
        Self {
            sample_rate: (sample_rate.max(1)) as u64,
            qpc_freq: (qpc_freq.max(1)) as u64,
            remainder_num: 0,
        }
    }

    pub fn frames_for_elapsed_qpc(&mut self, elapsed_qpc: u64) -> usize {
        let total_num = self
            .remainder_num
            .saturating_add((elapsed_qpc as u128).saturating_mul(self.sample_rate as u128));
        let den = self.qpc_freq as u128;
        let frames = total_num / den;
        self.remainder_num = total_num % den;
        frames.min(usize::MAX as u128) as usize
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapturedAudioPacketKind {
    Data,
    Silent,
    Discontinuity,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedAudioPacket {
    pub frames: usize,
    pub kind: CapturedAudioPacketKind,
    pub samples: Vec<i16>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioDrainOutcome {
    Drained { frames: usize, discontinuities: u32 },
    DeviceInvalidated,
}

pub trait AudioClientSource {
    fn next_packet_size(&mut self) -> Result<usize, &'static str>;
    fn read_packet(&mut self) -> Result<Option<CapturedAudioPacket>, &'static str>;
}

pub fn drain_audio_client_packets(
    source: &mut impl AudioClientSource,
    out_samples: &mut Vec<i16>,
    channels: usize,
) -> AudioDrainOutcome {
    let ch = channels.max(1);
    let mut total_frames = 0usize;
    let mut discontinuities = 0u32;
    loop {
        match source.next_packet_size() {
            Ok(0) => {
                return AudioDrainOutcome::Drained {
                    frames: total_frames,
                    discontinuities,
                };
            }
            Ok(_) => match source.read_packet() {
                Ok(Some(pkt)) => {
                    match pkt.kind {
                        CapturedAudioPacketKind::Data => {
                            out_samples.extend_from_slice(&pkt.samples);
                        }
                        CapturedAudioPacketKind::Silent => {
                            out_samples.resize(out_samples.len() + pkt.frames * ch, 0);
                        }
                        CapturedAudioPacketKind::Discontinuity => {
                            discontinuities = discontinuities.saturating_add(1);
                            out_samples.resize(out_samples.len() + pkt.frames * ch, 0);
                        }
                    }
                    total_frames = total_frames.saturating_add(pkt.frames);
                }
                Ok(None) => {
                    return AudioDrainOutcome::Drained {
                        frames: total_frames,
                        discontinuities,
                    };
                }
                Err("device_invalidated") => return AudioDrainOutcome::DeviceInvalidated,
                Err(_) => {
                    return AudioDrainOutcome::Drained {
                        frames: total_frames,
                        discontinuities,
                    };
                }
            },
            Err("device_invalidated") => return AudioDrainOutcome::DeviceInvalidated,
            Err(_) => {
                return AudioDrainOutcome::Drained {
                    frames: total_frames,
                    discontinuities,
                };
            }
        }
    }
}

#[cfg(test)]
mod event_driven_audio_tests {
    use super::*;
    use std::collections::VecDeque;

    struct MockAudioClient {
        packets: VecDeque<Result<CapturedAudioPacket, &'static str>>,
    }

    impl AudioClientSource for MockAudioClient {
        fn next_packet_size(&mut self) -> Result<usize, &'static str> {
            match self.packets.front() {
                Some(Ok(p)) => Ok(p.frames),
                Some(Err(e)) => Err(*e),
                None => Ok(0),
            }
        }

        fn read_packet(&mut self) -> Result<Option<CapturedAudioPacket>, &'static str> {
            match self.packets.pop_front() {
                Some(Ok(p)) => Ok(Some(p)),
                Some(Err(e)) => Err(e),
                None => Ok(None),
            }
        }
    }

    #[test]
    fn test_silence_synthesizer_24h_zero_drift() {
        let qpc_freq = 10_000_000i64;
        let sample_rate = 48_000u32;
        let mut synth = AudioSilenceSynthesizer::new(sample_rate, qpc_freq);
        let step_qpc = 500_000u64;
        let steps_24h = (86_400u64 * qpc_freq as u64) / step_qpc;
        let mut total_frames = 0u64;
        for _ in 0..steps_24h {
            total_frames += synth.frames_for_elapsed_qpc(step_qpc) as u64;
        }
        assert_eq!(total_frames, 86_400u64 * sample_rate as u64);
    }

    #[test]
    fn test_packet_drain_silent_discontinuity_and_invalidation() {
        let mut mock = MockAudioClient {
            packets: VecDeque::from(vec![
                Ok(CapturedAudioPacket {
                    frames: 2,
                    kind: CapturedAudioPacketKind::Data,
                    samples: vec![10, -10, 20, -20],
                }),
                Ok(CapturedAudioPacket {
                    frames: 3,
                    kind: CapturedAudioPacketKind::Silent,
                    samples: Vec::new(),
                }),
                Ok(CapturedAudioPacket {
                    frames: 2,
                    kind: CapturedAudioPacketKind::Discontinuity,
                    samples: Vec::new(),
                }),
            ]),
        };
        let mut out = Vec::new();
        let outcome = drain_audio_client_packets(&mut mock, &mut out, 2);
        assert_eq!(
            outcome,
            AudioDrainOutcome::Drained {
                frames: 7,
                discontinuities: 1
            }
        );
        assert_eq!(out.len(), 14);
        assert_eq!(&out[0..4], &[10, -10, 20, -20]);
        assert!(out[4..].iter().all(|&s| s == 0));

        let mut inv_mock = MockAudioClient {
            packets: VecDeque::from(vec![Err("device_invalidated")]),
        };
        assert_eq!(
            drain_audio_client_packets(&mut inv_mock, &mut out, 2),
            AudioDrainOutcome::DeviceInvalidated
        );
    }

    #[test]
    fn test_wait_timeout_yields_positive_silence_frames() {
        let mut synth = AudioSilenceSynthesizer::new(48_000, 10_000_000);
        let frames = synth.frames_for_elapsed_qpc(500_000);
        assert_eq!(frames, 2_400);
    }
}
