#![allow(dead_code, unused_imports)]
use bytes::Bytes;
use mp4::{
    AacConfig, AudioObjectType, AvcConfig, ChannelConfig, Mp4Config, Mp4Reader, Mp4Sample,
    Mp4Writer, SampleFreqIndex, TrackConfig, TrackType,
};
use openh264::decoder::Decoder as OpenH264Decoder;
use openh264::formats::YUVSource;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use crate::audio::build_silent_aac_packet;
use crate::recorder::buffer::{AudioStemPackets, CompressedPacket, PacketKind, RingBuffer};
use crate::recorder::config::{parse_duration_secs, parse_resolution_pair, RecorderConfig};
use crate::recorder::encoder::{CodecContextInfo, EncoderPipeline};
use crate::recorder::priority;
use crate::tracker::{Event, EventSink};
use super::*;

pub fn compute_waveform_peaks_from_pcm(pcm: &[(f32, f32)], num_bins: usize) -> Vec<f32> {
    let bins = num_bins.clamp(8, 2048);
    if pcm.is_empty() {
        return vec![0.0; bins];
    }
    let total = pcm.len();
    let mut out = Vec::with_capacity(bins);
    let mut max_peak = 0.01f32;
    for b in 0..bins {
        let s_idx = (b * total) / bins;
        let e_idx = (((b + 1) * total) / bins).max(s_idx + 1).min(total);
        let mut peak = 0.0f32;
        let step = ((e_idx - s_idx) / 64).max(1);
        let mut idx = s_idx;
        while idx < e_idx {
            let (l, r) = pcm[idx];
            let m = l.abs().max(r.abs());
            if m > peak {
                peak = m;
            }
            idx += step;
        }
        if peak > max_peak {
            max_peak = peak;
        }
        out.push(peak);
    }
    for v in &mut out {
        *v = (*v / max_peak).clamp(0.0, 1.0);
    }
    out
}

pub fn compute_waveform_peaks_from_packets(
    packets: &[Arc<CompressedPacket>],
    _input_path: &Path,
    _track_index: usize,
    num_bins: usize,
) -> Vec<f32> {
    let bins = num_bins.clamp(16, 1024);
    if packets.is_empty() {
        return vec![0.0; bins];
    }
    let total = packets.len();
    let mut raw_bins = Vec::with_capacity(bins);
    let mut max_val = 1.0f32;
    for b in 0..bins {
        let s_idx = (b * total) / bins;
        let e_idx = (((b + 1) * total) / bins).max(s_idx + 1).min(total);
        let mut energy = 0.0f32;
        for pkt in &packets[s_idx..e_idx] {
            if pkt.data.len() <= 8 {
                continue;
            }
            let mut byte_var = 0u32;
            for w in pkt.data.windows(2).take(48) {
                byte_var += (w[0] as i32 - w[1] as i32).unsigned_abs();
            }
            let e = (pkt.data.len() as f32) * (byte_var as f32 / 48.0);
            if e > energy {
                energy = e;
            }
        }
        if energy > max_val {
            max_val = energy;
        }
        raw_bins.push(energy);
    }
    for v in &mut raw_bins {
        *v = (*v / max_val).clamp(0.04, 1.0);
    }
    raw_bins
}

#[derive(Clone, Debug)]
pub enum TimelineAssetMessage {
    KeyframesAndWaveforms {
        clip_path: PathBuf,
        keyframes_secs: Vec<f64>,
        master_waveform: Vec<f32>,
        stem_waveforms: HashMap<String, Vec<f32>>,
    },
    FilmstripSlot {
        clip_path: PathBuf,
        slot_index: usize,
        total_slots: usize,
        time_secs: f64,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
}

struct TimelineWorkerTask {
    clip_path: PathBuf,
    cancel_flag: Arc<AtomicBool>,
    kind: TimelineWorkerTaskKind,
}

enum TimelineWorkerTaskKind {
    ExtractWaveforms {
        num_bins: usize,
    },
    ExtractFilmstripBatch {
        total_slots: usize,
        duration_secs: f64,
        width: u32,
        height: u32,
    },
}

pub struct TimelineAssetWorkerPool {
    queue: Arc<(Mutex<VecDeque<TimelineWorkerTask>>, Condvar)>,
    stop_flag: Arc<AtomicBool>,
    active_cancel: Option<Arc<AtomicBool>>,
    rx: std::sync::mpsc::Receiver<TimelineAssetMessage>,
    handles: Vec<std::thread::JoinHandle<()>>,
}

impl TimelineAssetWorkerPool {
    pub fn new(worker_count: usize) -> Self {
        let count = worker_count.clamp(1, 4);
        let queue = Arc::new((
            Mutex::new(VecDeque::<TimelineWorkerTask>::new()),
            Condvar::new(),
        ));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        let mut handles = Vec::with_capacity(count);

        for idx in 0..count {
            let q_clone = Arc::clone(&queue);
            let stop_clone = Arc::clone(&stop_flag);
            let tx_clone = tx.clone();
            if let Ok(h) = std::thread::Builder::new()
                .name(format!("clotch-timeline-worker-{idx}"))
                .spawn(move || {
                    let _ = priority::set_background_priority();
                    loop {
                        let task_opt = {
                            let (lock, cvar) = &*q_clone;
                            let mut guard = match lock.lock() {
                                Ok(g) => g,
                                Err(p) => p.into_inner(),
                            };
                            while guard.is_empty() && !stop_clone.load(Ordering::Acquire) {
                                guard = match cvar.wait(guard) {
                                    Ok(g) => g,
                                    Err(p) => p.into_inner(),
                                };
                            }
                            if stop_clone.load(Ordering::Acquire) {
                                return;
                            }
                            guard.pop_front()
                        };
                        let Some(task) = task_opt else {
                            continue;
                        };
                        if task.cancel_flag.load(Ordering::Acquire)
                            || stop_clone.load(Ordering::Acquire)
                        {
                            continue;
                        }

                        match task.kind {
                            TimelineWorkerTaskKind::ExtractWaveforms { num_bins } => {
                                super::yield_briefly_during_playback_prime(
                                    &task.cancel_flag,
                                    &stop_clone,
                                );
                                if task.cancel_flag.load(Ordering::Acquire)
                                    || stop_clone.load(Ordering::Acquire)
                                {
                                    continue;
                                }
                                if let Ok((keyframes_secs, master_waveform, stem_waveforms)) =
                                    extract_waveforms_lightweight(&task.clip_path, num_bins)
                                {
                                    if !task.cancel_flag.load(Ordering::Acquire)
                                        && !stop_clone.load(Ordering::Acquire)
                                    {
                                        let _ = tx_clone.send(
                                            TimelineAssetMessage::KeyframesAndWaveforms {
                                                clip_path: task.clip_path,
                                                keyframes_secs,
                                                master_waveform,
                                                stem_waveforms,
                                            },
                                        );
                                    }
                                }
                            }
                            TimelineWorkerTaskKind::ExtractFilmstripBatch {
                                total_slots,
                                duration_secs,
                                width,
                                height,
                            } => {
                                let dur = duration_secs.max(0.5);
                                let slot_bytes = (width as usize) * (height as usize) * 4;
                                let cid = crate::clips::compute_stable_clip_id(&task.clip_path);
                                let mtime_secs = std::fs::metadata(&task.clip_path)
                                    .ok()
                                    .and_then(|m| m.modified().ok())
                                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                                    .map(|d| d.as_secs())
                                    .unwrap_or(0);
                                let fs_cache_path = crate::clips::resolve_filmstrips_cache_dir()
                                    .join(format!(
                                        "{cid:016x}_{mtime_secs}_{total_slots}_{width}x{height}.bin"
                                    ));

                                let entry_len = 8 + slot_bytes;
                                if fs_cache_path.exists() {
                                    if let Ok(raw) = std::fs::read(&fs_cache_path) {
                                        if raw.len() == total_slots * entry_len {
                                            for slot_index in 0..total_slots {
                                                if task.cancel_flag.load(Ordering::Acquire)
                                                    || stop_clone.load(Ordering::Acquire)
                                                {
                                                    break;
                                                }
                                                let base = slot_index * entry_len;
                                                let mut t_bytes = [0u8; 8];
                                                t_bytes.copy_from_slice(&raw[base..base + 8]);
                                                let time_secs = f64::from_le_bytes(t_bytes);
                                                let rgba = raw[base + 8..base + entry_len].to_vec();
                                                let _ = tx_clone.send(
                                                    TimelineAssetMessage::FilmstripSlot {
                                                        clip_path: task.clip_path.clone(),
                                                        slot_index,
                                                        total_slots,
                                                        time_secs,
                                                        width,
                                                        height,
                                                        rgba,
                                                    },
                                                );
                                            }
                                            continue;
                                        }
                                    }
                                }
                                let mut cache_blob = Vec::with_capacity(total_slots * entry_len);
                                let mut all_ok = true;
                                let dur_ms = (dur * 1000.0).round() as u64;
                                let mut slot_targets_ms = Vec::with_capacity(total_slots);
                                let mut slot_time_secs = Vec::with_capacity(total_slots);
                                for slot_index in 0..total_slots {
                                    let frac = (slot_index as f64 + 0.5) / (total_slots as f64);
                                    let time_secs = (frac * dur).clamp(0.0, dur);
                                    slot_time_secs.push(time_secs);
                                    slot_targets_ms.push((time_secs * 1000.0).round() as u64);
                                }

                                let mut slot_frames: Vec<Option<Vec<u8>>> = vec![None; total_slots];
                                super::yield_briefly_during_playback_prime(
                                    &task.cancel_flag,
                                    &stop_clone,
                                );
                                if task.cancel_flag.load(Ordering::Acquire)
                                    || stop_clone.load(Ordering::Acquire)
                                {
                                    continue;
                                }
                                #[cfg(windows)]
                                {
                                    let _ = mf_source_reader::decode_mp4_filmstrip_slots_fast(
                                        &task.clip_path,
                                        &slot_targets_ms,
                                        dur_ms,
                                        width,
                                        height,
                                        &task.cancel_flag,
                                        |slot_index, rgba| {
                                            if !stop_clone.load(Ordering::Acquire)
                                                && rgba.len() == slot_bytes
                                            {
                                                slot_frames[slot_index] = Some(rgba.clone());
                                                let _ = tx_clone.send(
                                                    TimelineAssetMessage::FilmstripSlot {
                                                        clip_path: task.clip_path.clone(),
                                                        slot_index,
                                                        total_slots,
                                                        time_secs: slot_time_secs[slot_index],
                                                        width,
                                                        height,
                                                        rgba,
                                                    },
                                                );
                                            }
                                        },
                                    );
                                }

                                #[cfg(windows)]
                                let mut reader_opt: Option<mf_source_reader::MfVideoSourceReader> =
                                    None;
                                for slot_index in 0..total_slots {
                                    if task.cancel_flag.load(Ordering::Acquire)
                                        || stop_clone.load(Ordering::Acquire)
                                    {
                                        all_ok = false;
                                        break;
                                    }
                                    let time_secs = slot_time_secs[slot_index];
                                    if let Some(rgba) = slot_frames[slot_index].take() {
                                        cache_blob.extend_from_slice(&time_secs.to_le_bytes());
                                        cache_blob.extend_from_slice(&rgba);
                                        continue;
                                    }
                                    let target_ms = slot_targets_ms[slot_index];
                                    let mut rgba = vec![0u8; slot_bytes];
                                    let mut slot_decoded = false;
                                    #[cfg(windows)]
                                    {
                                        if reader_opt.is_none() {
                                            reader_opt =
                                                mf_source_reader::MfVideoSourceReader::open(
                                                    &task.clip_path,
                                                );
                                        }
                                        if let Some(ref mut reader) = reader_opt {
                                            let sw = reader.dec_w.max(64);
                                            let sh = reader.dec_h.max(64);
                                            if reader
                                                .decode_keyframe_thumbnail_rgba(
                                                    target_ms, sw, sh, width, height, &mut rgba,
                                                )
                                                .is_some()
                                            {
                                                slot_decoded = true;
                                            }
                                        }
                                    }
                                    if !slot_decoded {
                                        if let Ok(fallback_rgba) =
                                            crate::editor::export::extract_frame_rgba(
                                                &task.clip_path,
                                                target_ms,
                                                width,
                                                height,
                                            )
                                        {
                                            if fallback_rgba.len() == slot_bytes {
                                                rgba = fallback_rgba;
                                                slot_decoded = true;
                                            }
                                        }
                                    }
                                    if slot_decoded {
                                        cache_blob.extend_from_slice(&time_secs.to_le_bytes());
                                        cache_blob.extend_from_slice(&rgba);
                                        let _ = tx_clone.send(TimelineAssetMessage::FilmstripSlot {
                                            clip_path: task.clip_path.clone(),
                                            slot_index,
                                            total_slots,
                                            time_secs,
                                            width,
                                            height,
                                            rgba,
                                        });
                                    } else {
                                        all_ok = false;
                                    }
                                }
                                if all_ok && cache_blob.len() == total_slots * entry_len {
                                    let _ = std::fs::write(&fs_cache_path, &cache_blob);
                                }
                            }
                        }
                    }
                })
            {
                handles.push(h);
            }
        }
        Self {
            queue,
            stop_flag,
            active_cancel: None,
            rx,
            handles,
        }
    }

    pub fn shutdown_nonblocking(&mut self) {
        if let Some(c) = self.active_cancel.take() {
            c.store(true, Ordering::Release);
        }
        self.stop_flag.store(true, Ordering::Release);
        let (lock, cvar) = &*self.queue;
        if let Ok(mut g) = lock.lock() {
            g.clear();
        }
        cvar.notify_all();
    }

    pub fn cancel_active_requests(&mut self) {
        if let Some(c) = self.active_cancel.take() {
            c.store(true, Ordering::Release);
        }
        let (lock, _) = &*self.queue;
        if let Ok(mut g) = lock.lock() {
            g.clear();
        }
    }

    pub fn request_clip_assets(
        &mut self,
        clip_path: PathBuf,
        duration_secs: f64,
        filmstrip_slots: usize,
        waveform_bins: usize,
    ) {
        if let Some(prev) = self.active_cancel.take() {
            prev.store(true, Ordering::Release);
        }
        let cancel_flag = Arc::new(AtomicBool::new(false));
        self.active_cancel = Some(Arc::clone(&cancel_flag));
        let (lock, cvar) = &*self.queue;
        let mut guard = match lock.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.clear();
        guard.push_back(TimelineWorkerTask {
            clip_path: clip_path.clone(),
            cancel_flag: Arc::clone(&cancel_flag),
            kind: TimelineWorkerTaskKind::ExtractWaveforms {
                num_bins: waveform_bins.clamp(64, 256),
            },
        });
        let slots = filmstrip_slots.clamp(4, 6);
        let dur = duration_secs.max(0.5);
        guard.push_back(TimelineWorkerTask {
            clip_path,
            cancel_flag,
            kind: TimelineWorkerTaskKind::ExtractFilmstripBatch {
                total_slots: slots,
                duration_secs: dur,
                width: 96,
                height: 54,
            },
        });
        cvar.notify_all();
    }

    pub fn try_recv(&self) -> Option<TimelineAssetMessage> {
        self.rx.try_recv().ok()
    }
}

impl Drop for TimelineAssetWorkerPool {
    fn drop(&mut self) {
        self.shutdown_nonblocking();
    }
}

#[cfg(test)]
mod bench_tests {
    use super::*;

    #[cfg(windows)]
    #[derive(Clone, Copy, Default)]
    struct ProcPerfSnap {
        cpu_us: u64,
        read_ops: u64,
        read_bytes: u64,
        page_faults: u32,
        working_set_bytes: usize,
        private_bytes: usize,
    }

    #[cfg(windows)]
    fn snap_proc_perf() -> ProcPerfSnap {
        #[repr(C)]
        #[derive(Default)]
        struct IoCounters {
            read_operation_count: u64,
            write_operation_count: u64,
            other_operation_count: u64,
            read_transfer_count: u64,
            write_transfer_count: u64,
            other_transfer_count: u64,
        }
        #[repr(C)]
        #[derive(Default)]
        struct FileTime {
            low: u32,
            high: u32,
        }
        #[repr(C)]
        struct ProcessMemoryCountersEx {
            cb: u32,
            page_fault_count: u32,
            peak_working_set_size: usize,
            working_set_size: usize,
            quota_peak_paged_pool_usage: usize,
            quota_paged_pool_usage: usize,
            quota_peak_non_paged_pool_usage: usize,
            quota_non_paged_pool_usage: usize,
            pagefile_usage: usize,
            peak_pagefile_usage: usize,
            private_usage: usize,
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn GetCurrentProcess() -> isize;
            fn GetProcessTimes(
                hprocess: isize,
                creation: *mut FileTime,
                exit: *mut FileTime,
                kernel: *mut FileTime,
                user: *mut FileTime,
            ) -> i32;
            fn GetProcessIoCounters(hprocess: isize, counters: *mut IoCounters) -> i32;
            fn K32GetProcessMemoryInfo(
                process: isize,
                ppsmemcounters: *mut ProcessMemoryCountersEx,
                cb: u32,
            ) -> i32;
        }
        let mut out = ProcPerfSnap::default();
        unsafe {
            let h = GetCurrentProcess();
            let (mut c, mut e, mut k, mut u) = (
                FileTime::default(),
                FileTime::default(),
                FileTime::default(),
                FileTime::default(),
            );
            if GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u) != 0 {
                let kt = ((k.high as u64) << 32) | (k.low as u64);
                let ut = ((u.high as u64) << 32) | (u.low as u64);
                out.cpu_us = (kt.saturating_add(ut)) / 10;
            }
            let mut io = IoCounters::default();
            if GetProcessIoCounters(h, &mut io) != 0 {
                out.read_ops = io.read_operation_count;
                out.read_bytes = io.read_transfer_count;
            }
            let mut pmc = std::mem::zeroed::<ProcessMemoryCountersEx>();
            pmc.cb = std::mem::size_of::<ProcessMemoryCountersEx>() as u32;
            if K32GetProcessMemoryInfo(h, &mut pmc, pmc.cb) != 0 {
                out.page_faults = pmc.page_fault_count;
                out.working_set_bytes = pmc.working_set_size;
                out.private_bytes = pmc.private_usage;
            }
        }
        out
    }

    #[test]
    #[ignore = "benchmark"]
    #[cfg(windows)]
    fn bench_clip_open_and_idle_cpu_disk_metrics() {
        let mut src_mp4 = PathBuf::from(r"D:\clotch_trailer_v3.mp4");
        if !src_mp4.is_file() {
            src_mp4 = PathBuf::from(r"C:\Users\eyuri\clotch_trailer_v3.mp4");
        }
        assert!(src_mp4.is_file(), "sample mp4 required for priority 3 benchmark");

        let uniq = format!(
            "clotch_p3_bench_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0)
        );
        let temp_dir = std::env::temp_dir().join(&uniq);
        let _ = std::fs::create_dir_all(&temp_dir);
        let cold_mp4 = temp_dir.join("cold_highlight.mp4");
        std::fs::copy(&src_mp4, &cold_mp4).expect("copy sample mp4");
        let thumb_path = temp_dir.join("cold_thumb.jpg");

        let meta_init = crate::editor::probe_clip_lightweight(&cold_mp4).expect("probe initial");
        let dur_secs = (meta_init.duration_ms as f64 / 1000.0).max(1.0);
        let sidecar = crate::clips::ClipSidecarMeta {
            display_title: "Bench Highlight".to_string(),
            game: "valorant".to_string(),
            tag: "kill".to_string(),
            event_kind: "kill".to_string(),
            primary_highlight: Some(crate::clips::CanonicalHighlightKind::Kill),
            tags: vec!["kill".to_string()],
            events: Vec::new(),
            map: String::new(),
            mode: String::new(),
            weapon: String::new(),
            kills: Some(1),
            favorite: false,
            created_epoch_secs: 1_795_570_000,
            duration_secs: Some(dur_secs),
            has_separated_stems: Some(false),
            stem_names: vec!["Master".to_string()],
            stem_sample_rates: vec![48_000],
            stems: Vec::new(),
            stem_fallback_reason: None,
            keyframe_timestamps_ms: meta_init.keyframe_timestamps_ms.clone(),
            video_width: Some(meta_init.width),
            video_height: Some(meta_init.height),
            video_fps: Some(meta_init.fps),
            video_codec: Some("h264".to_string()),
            audio_codec: Some("aac".to_string()),
            streak_id: None,
            priority_rank: None,
        };
        let _ = crate::clips::save_clip_sidecar(&cold_mp4, &sidecar);
        let cid = crate::clips::compute_stable_clip_id(&cold_mp4);
        let mtime_secs = std::fs::metadata(&cold_mp4)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let wf_cache = crate::clips::resolve_waveforms_cache_dir()
            .join(format!("{cid:016x}_{mtime_secs}_160.json"));
        let fs_cache = crate::clips::resolve_filmstrips_cache_dir()
            .join(format!("{cid:016x}_{mtime_secs}_6_96x54.bin"));
        let _ = std::fs::remove_file(&wf_cache);
        let _ = std::fs::remove_file(&fs_cache);

        // Warm up once on idle to initialize process runtime cleanly
        std::thread::sleep(Duration::from_millis(100));

        // 1. Pure idle measurement (500ms)
        let p_idle0 = snap_proc_perf();
        let t_idle0 = Instant::now();
        std::thread::sleep(Duration::from_millis(500));
        let idle_wall_ms = t_idle0.elapsed().as_millis();
        let p_idle1 = snap_proc_perf();
        let idle_cpu_ms = p_idle1.cpu_us.saturating_sub(p_idle0.cpu_us) as f64 / 1000.0;
        let idle_cpu_pct = (idle_cpu_ms / (idle_wall_ms.max(1) as f64)) * 100.0;

        // 2. Cold thumbnail + 8x warm cache thumbnail hit (Alt-Tab to newly saved clip + library)
        let (ui_tx, ui_rx) = crossbeam_channel::unbounded();
        let ctx = eframe::egui::Context::default();
        let mut thumb_pool = crate::gui::BoundedThumbnailPool::new(1, ui_tx, ctx);

        crate::editor::clear_demux_clip_cache();
        let p_thumb0 = snap_proc_perf();
        let t_thumb0 = Instant::now();
        let mut active_ids = std::collections::HashSet::new();
        active_ids.insert(cid);
        thumb_pool.submit_progressive_batch(
            vec![crate::gui::ThumbnailJob {
                clip_id: cid,
                video_path: cold_mp4.clone(),
                thumb_path: thumb_path.clone(),
                duration_secs: dur_secs,
                priority: crate::gui::ThumbnailPriority::Visible,
            }],
            &active_ids,
        );
        let _ = ui_rx.recv_timeout(Duration::from_secs(10));
        let cold_thumb_wall_ms = t_thumb0.elapsed().as_millis();
        let p_thumb1 = snap_proc_perf();

        // Now repeat 10 warm cache hits (existing clips in grid on Alt-Tab)
        let p_warm0 = snap_proc_perf();
        let t_warm0 = Instant::now();
        for i in 0..10u64 {
            let fake_id = cid ^ (i + 1);
            let mut s = std::collections::HashSet::new();
            s.insert(fake_id);
            thumb_pool.submit_progressive_batch(
                vec![crate::gui::ThumbnailJob {
                    clip_id: fake_id,
                    video_path: cold_mp4.clone(),
                    thumb_path: thumb_path.clone(),
                    duration_secs: dur_secs,
                    priority: crate::gui::ThumbnailPriority::Visible,
                }],
                &s,
            );
            let _ = ui_rx.recv_timeout(Duration::from_secs(5));
        }
        let warm_thumb10_wall_ms = t_warm0.elapsed().as_millis();
        let p_warm1 = snap_proc_perf();
        thumb_pool.shutdown_nonblocking();

        // 3. Cold Clip Open in Editor (UI metadata probe + VideoPreviewSession + TimelineAssetWorkerPool)
        crate::editor::clear_demux_clip_cache();
        let _ = std::fs::remove_file(&wf_cache);
        let _ = std::fs::remove_file(&fs_cache);
        let clip_item = crate::clips::ClipItem {
            id: cid,
            display_title: "Bench Highlight".to_string(),
            game: "valorant".to_string(),
            tag: "kill".to_string(),
            map: String::new(),
            mode: String::new(),
            weapon: String::new(),
            kills: Some(1),
            date_label: "Today".to_string(),
            duration_secs: dur_secs,
            duration_label: "0:30".to_string(),
            favorite: false,
            has_separate_stems: false,
            file_path: cold_mp4.clone(),
            thumb_path: thumb_path.clone(),
            mtime_secs,
            is_pending: false,
            stem_names: vec!["Master".to_string()],
            stem_sample_rates: vec![48_000],
            stems: Vec::new(),
            stem_fallback_reason: None,
            primary_highlight: crate::clips::CanonicalHighlightKind::Kill,
            tags: vec!["kill".to_string()],
            events: Vec::new(),
        };

        let mut asset_pool = TimelineAssetWorkerPool::new(1);
        let p_ed0 = snap_proc_perf();
        let t_ed0 = Instant::now();

        let _ed_state = crate::gui::EditorViewState::from_clip(&clip_item, vec![0.0, 2.0]);
        let mut sess = VideoPreviewSession::open_video_only(&cold_mp4).expect("open video");
        let _ = sess.decode_frame_rgba_shared_with_dims(0, 768, 432);
        sess.start_audio_if_needed();
        sess.set_preview_playing(true, Some(0));
        asset_pool.request_clip_assets(cold_mp4.clone(), dur_secs, 6, 160);

        let mut got_wf = false;
        let mut got_slots = 0usize;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && (!got_wf || got_slots < 6) {
            if let Some(msg) = asset_pool.try_recv() {
                match msg {
                    TimelineAssetMessage::KeyframesAndWaveforms { .. } => got_wf = true,
                    TimelineAssetMessage::FilmstripSlot { .. } => got_slots += 1,
                }
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let editor_open_wall_ms = t_ed0.elapsed().as_millis();
        let p_ed1 = snap_proc_perf();

        sess.set_preview_playing(false, None);
        asset_pool.shutdown_nonblocking();
        drop(sess);

        let cold_thumb_cpu_ms = p_thumb1.cpu_us.saturating_sub(p_thumb0.cpu_us) as f64 / 1000.0;
        let cold_thumb_read_kb = p_thumb1.read_bytes.saturating_sub(p_thumb0.read_bytes) as f64 / 1024.0;
        let cold_thumb_read_ops = p_thumb1.read_ops.saturating_sub(p_thumb0.read_ops);

        let warm_thumb_cpu_ms = p_warm1.cpu_us.saturating_sub(p_warm0.cpu_us) as f64 / 1000.0;
        let warm_thumb_read_kb = p_warm1.read_bytes.saturating_sub(p_warm0.read_bytes) as f64 / 1024.0;
        let warm_thumb_read_ops = p_warm1.read_ops.saturating_sub(p_warm0.read_ops);

        let ed_cpu_ms = p_ed1.cpu_us.saturating_sub(p_ed0.cpu_us) as f64 / 1000.0;
        let ed_read_kb = p_ed1.read_bytes.saturating_sub(p_ed0.read_bytes) as f64 / 1024.0;
        let ed_read_ops = p_ed1.read_ops.saturating_sub(p_ed0.read_ops);

        println!(
            "P3_IDLE: cpu_ms={idle_cpu_ms:.2} cpu_pct={idle_cpu_pct:.2}% ws_mb={:.1} priv_mb={:.1}",
            p_idle1.working_set_bytes as f64 / (1024.0 * 1024.0),
            p_idle1.private_bytes as f64 / (1024.0 * 1024.0),
        );
        println!(
            "P3_THUMB_COLD: wall_ms={cold_thumb_wall_ms} cpu_ms={cold_thumb_cpu_ms:.1} read_kb={cold_thumb_read_kb:.1} read_ops={cold_thumb_read_ops}"
        );
        println!(
            "P3_THUMB_WARM_10X: wall_ms={warm_thumb10_wall_ms} cpu_ms={warm_thumb_cpu_ms:.1} read_kb={warm_thumb_read_kb:.1} read_ops={warm_thumb_read_ops}"
        );
        println!(
            "P3_EDITOR_OPEN_COLD: wall_ms={editor_open_wall_ms} cpu_ms={ed_cpu_ms:.1} read_kb={ed_read_kb:.1} read_ops={ed_read_ops} wf={got_wf} slots={got_slots}"
        );

        let _ = std::fs::remove_file(&wf_cache);
        let _ = std::fs::remove_file(&fs_cache);
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}

