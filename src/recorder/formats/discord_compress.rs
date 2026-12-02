use crate::recorder::engine::buffer::{CompressedPacket, PacketKind, RingBuffer};
use crate::recorder::engine::config::RecorderConfig;
use crate::recorder::engine::encoder::{CodecContextInfo, EncoderPipeline};
use crate::recorder::engine::priority;
use bytes::Bytes;
use mp4::{Mp4Reader, TrackType};
use openh264::decoder::Decoder as OpenH264Decoder;
use openh264::formats::YUVSource;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub const DEFAULT_DISCORD_TARGET_MB: f64 = 10.0;
pub const DISCORD_OVERHEAD_MARGIN: f64 = 0.045;
pub const MIN_DISCORD_BPP: f64 = 0.045;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscordOverflowMode {
    AutoSplit,
    Trim,
}

impl Default for DiscordOverflowMode {
    fn default() -> Self {
        Self::AutoSplit
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DiscordCompressOptions {
    pub target_mb: f64,
    pub output_path: Option<PathBuf>,
    pub max_fps: Option<u32>,
    pub prefer_hardware: bool,
    #[serde(default)]
    pub overflow_mode: DiscordOverflowMode,
    #[serde(default)]
    pub game_session_active: bool,
    #[serde(skip)]
    pub cancel_flag: Option<Arc<AtomicBool>>,
}

impl Default for DiscordCompressOptions {
    fn default() -> Self {
        Self {
            target_mb: DEFAULT_DISCORD_TARGET_MB,
            output_path: None,
            max_fps: None,
            prefer_hardware: true,
            overflow_mode: DiscordOverflowMode::AutoSplit,
            game_session_active: false,
            cancel_flag: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DiscordCompressResult {
    pub input_path: PathBuf,
    pub output_path: PathBuf,
    pub input_bytes: u64,
    pub output_bytes: u64,
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub video_bitrate_kbps: u32,
    pub backend: String,
    pub elapsed_ms: u64,
    #[serde(default)]
    pub part_paths: Vec<PathBuf>,
    #[serde(default)]
    pub overflow_handled: Option<String>,
}

pub fn default_discord_output_path(input_path: &Path) -> PathBuf {
    let parent = input_path.parent().unwrap_or_else(|| Path::new("."));
    let stem = input_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip");
    let clean_stem = stem.strip_suffix("_discord").unwrap_or(stem);
    parent.join(format!("{clean_stem}_discord.mp4"))
}

pub fn choose_discord_audio_kbps(duration_secs: f64) -> u32 {
    if duration_secs <= 60.0 {
        64
    } else if duration_secs <= 120.0 {
        56
    } else {
        48
    }
}

pub fn compute_discord_bitrate_budget(
    target_bytes: u64,
    duration_secs: f64,
    overhead_margin: f64,
    audio_kbps: u32,
) -> u32 {
    let safety = if target_bytes <= 10 * 1024 * 1024 {
        overhead_margin.clamp(0.06, 0.10)
    } else {
        overhead_margin.clamp(0.04, 0.08)
    };
    let clamped_audio_bps = (audio_kbps.clamp(48, 128) as f64) * 1000.0;
    let dur = duration_secs.max(0.5);
    let total_bps = ((target_bytes as f64) * (1.0 - safety) * 8.0) / dur;
    let video_bps = ((total_bps * 0.98) - clamped_audio_bps).max(100_000.0);
    video_bps.round() as u32
}

pub fn choose_target_profile_bpp(
    src_w: u32,
    src_h: u32,
    src_fps: u32,
    target_video_bps: u32,
) -> (u32, u32, u32, f64, bool) {
    let base_fps = src_fps.clamp(15, 240);
    let mut fps_candidates = Vec::with_capacity(3);
    fps_candidates.push(base_fps.min(60));
    if base_fps > 30 {
        fps_candidates.push(30);
    }
    let candidate_long_edges = [1920u32, 1600, 1280, 960, 854, 640];
    let mut chosen_w = (src_w.max(64)) & !1;
    let mut chosen_h = (src_h.max(64)) & !1;
    let mut chosen_fps = fps_candidates[0];
    let mut chosen_bpp = 0.0f64;
    let mut met_threshold = false;
    let min_good_bpp = 0.068f64;

    'outer: for &cand_fps in &fps_candidates {
        for &max_edge in &candidate_long_edges {
            let (cand_w, cand_h) = if src_w.max(src_h) > max_edge && src_w > 0 && src_h > 0 {
                if src_w >= src_h {
                    let sh = ((src_h as u64 * max_edge as u64) / src_w as u64) as u32;
                    ((max_edge.max(64)) & !1, (sh.max(64)) & !1)
                } else {
                    let sw = ((src_w as u64 * max_edge as u64) / src_h as u64) as u32;
                    ((sw.max(64)) & !1, (max_edge.max(64)) & !1)
                }
            } else {
                ((src_w.max(64)) & !1, (src_h.max(64)) & !1)
            };
            let pixels_per_sec = (cand_w as f64) * (cand_h as f64) * (cand_fps as f64);
            let bpp = if pixels_per_sec > 0.0 {
                (target_video_bps as f64) / pixels_per_sec
            } else {
                0.0
            };
            chosen_w = cand_w;
            chosen_h = cand_h;
            chosen_fps = cand_fps;
            chosen_bpp = bpp;
            if bpp >= min_good_bpp {
                met_threshold = true;
                break 'outer;
            }
        }
    }

    (chosen_w, chosen_h, chosen_fps, chosen_bpp, !met_threshold && chosen_bpp < MIN_DISCORD_BPP)
}

fn apply_discord_worker_priority(game_session_active: bool) {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
            THREAD_PRIORITY_IDLE,
        };
        let prio = if game_session_active {
            THREAD_PRIORITY_IDLE
        } else {
            THREAD_PRIORITY_BELOW_NORMAL
        };
        let _ = SetThreadPriority(GetCurrentThread(), prio);
    }
    #[cfg(not(windows))]
    {
        let _ = game_session_active;
        priority::set_low_priority();
    }
}

fn avcc_to_annex_b(
    sample_bytes: &[u8],
    is_sync: bool,
    sps: &[u8],
    pps: &[u8],
    out: &mut Vec<u8>,
) {
    out.clear();
    if is_sync && !sps.is_empty() && !pps.is_empty() {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(sps);
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(pps);
    }

    if sample_bytes.len() >= 4
        && ((sample_bytes[0] == 0
            && sample_bytes[1] == 0
            && sample_bytes[2] == 0
            && sample_bytes[3] == 1)
            || (sample_bytes[0] == 0 && sample_bytes[1] == 0 && sample_bytes[2] == 1))
    {
        out.extend_from_slice(sample_bytes);
        return;
    }

    let mut offset = 0usize;
    while offset + 4 <= sample_bytes.len() {
        let nal_len = u32::from_be_bytes([
            sample_bytes[offset],
            sample_bytes[offset + 1],
            sample_bytes[offset + 2],
            sample_bytes[offset + 3],
        ]) as usize;
        offset += 4;
        if nal_len == 0 || offset + nal_len > sample_bytes.len() {
            break;
        }
        let nal_type = sample_bytes[offset] & 0x1F;
        if nal_type != 9 {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&sample_bytes[offset..offset + nal_len]);
        }
        offset += nal_len;
    }
}

fn scale_nv12_frame(
    raw_nv12: &[u8],
    dec_w: u32,
    dec_h: u32,
    active_w: u32,
    active_h: u32,
    dst_w: u32,
    dst_h: u32,
    x_map_y: &[usize],
    x_map_uv: &[usize],
    dst_nv12: &mut [u8],
) -> bool {
    let cand_strides = [
        dec_w as usize,
        ((dec_w + 15) & !15) as usize,
        ((dec_w + 31) & !31) as usize,
        ((dec_w + 63) & !63) as usize,
        ((dec_w + 127) & !127) as usize,
    ];
    let cand_heights = [
        dec_h as usize,
        ((dec_h + 15) & !15) as usize,
        active_h as usize,
        ((active_h + 15) & !15) as usize,
    ];

    let mut stride = dec_w.max(active_w) as usize;
    let mut buf_h = dec_h.max(active_h) as usize;
    let mut matched = false;

    for &s in &cand_strides {
        if s == 0 {
            continue;
        }
        for &h in &cand_heights {
            if h == 0 {
                continue;
            }
            if (s * h * 3) / 2 == raw_nv12.len() {
                stride = s;
                buf_h = h;
                matched = true;
                break;
            }
        }
        if matched {
            break;
        }
    }

    if !matched && stride > 0 {
        let inferred_h = (raw_nv12.len() * 2) / (stride * 3);
        if inferred_h >= active_h as usize {
            buf_h = inferred_h;
        }
    }

    let uv_offset = stride * buf_h;
    let src_w = (active_w as usize).min(stride);
    let src_h = (active_h as usize).min(buf_h);
    let dw = dst_w as usize;
    let dh = dst_h as usize;

    if src_w == 0 || src_h == 0 || uv_offset + stride * (src_h / 2) > raw_nv12.len() {
        return false;
    }

    if src_w == dw && src_h == dh {
        for y in 0..dh {
            let s_row = y * stride;
            let d_row = y * dw;
            dst_nv12[d_row..d_row + dw].copy_from_slice(&raw_nv12[s_row..s_row + dw]);
        }
        let dst_uv_base = dw * dh;
        for y in 0..(dh / 2) {
            let s_row = uv_offset + y * stride;
            let d_row = dst_uv_base + y * dw;
            dst_nv12[d_row..d_row + dw].copy_from_slice(&raw_nv12[s_row..s_row + dw]);
        }
        return true;
    }

    for y in 0..dh {
        let sy0 = (y * src_h) / dh;
        let sy1 = (sy0 + 1).min(src_h.saturating_sub(1));
        let s_row0 = sy0 * stride;
        let s_row1 = sy1 * stride;
        let d_row = y * dw;
        for (dx, &sx0) in x_map_y.iter().enumerate() {
            let sx1 = (sx0 + 1).min(src_w.saturating_sub(1));
            let p00 = raw_nv12[s_row0 + sx0] as u32;
            let p01 = raw_nv12[s_row0 + sx1] as u32;
            let p10 = raw_nv12[s_row1 + sx0] as u32;
            let p11 = raw_nv12[s_row1 + sx1] as u32;
            dst_nv12[d_row + dx] = ((p00 + p01 + p10 + p11 + 2) >> 2) as u8;
        }
    }

    let dst_uv_base = dw * dh;
    let src_uv_h = (src_h / 2).max(1);
    let dst_uv_h = (dh / 2).max(1);
    for y in 0..dst_uv_h {
        let sy0 = (y * src_uv_h) / dst_uv_h;
        let sy1 = (sy0 + 1).min(src_uv_h.saturating_sub(1));
        let s_row0 = uv_offset + sy0 * stride;
        let s_row1 = uv_offset + sy1 * stride;
        let d_row = dst_uv_base + y * dw;
        for (uv_idx, &sx_pair) in x_map_uv.iter().enumerate() {
            let sx_pair1 = (sx_pair + 2).min(src_w.saturating_sub(2));
            let dx = uv_idx * 2;
            let u0 = raw_nv12[s_row0 + sx_pair] as u32;
            let u1 = raw_nv12[s_row0 + sx_pair1] as u32;
            let u2 = raw_nv12[s_row1 + sx_pair] as u32;
            let u3 = raw_nv12[s_row1 + sx_pair1] as u32;
            let v0 = raw_nv12[s_row0 + sx_pair + 1] as u32;
            let v1 = raw_nv12[s_row0 + sx_pair1 + 1] as u32;
            let v2 = raw_nv12[s_row1 + sx_pair + 1] as u32;
            let v3 = raw_nv12[s_row1 + sx_pair1 + 1] as u32;
            dst_nv12[d_row + dx] = ((u0 + u1 + u2 + u3 + 2) >> 2) as u8;
            dst_nv12[d_row + dx + 1] = ((v0 + v1 + v2 + v3 + 2) >> 2) as u8;
        }
    }

    true
}

fn i420_to_scaled_nv12(
    y_plane: &[u8],
    u_plane: &[u8],
    v_plane: &[u8],
    _src_w: usize,
    src_h: usize,
    y_stride: usize,
    u_stride: usize,
    v_stride: usize,
    dst_w: usize,
    dst_h: usize,
    x_map_y: &[usize],
    x_map_uv: &[usize],
    dst_nv12: &mut [u8],
) {
    for y in 0..dst_h {
        let sy = (y * src_h) / dst_h;
        let s_row = sy * y_stride;
        let d_row = y * dst_w;
        for (dx, &sx) in x_map_y.iter().enumerate() {
            if s_row + sx < y_plane.len() {
                dst_nv12[d_row + dx] = y_plane[s_row + sx];
            }
        }
    }

    let dst_uv_base = dst_w * dst_h;
    let src_uv_h = (src_h / 2).max(1);
    let dst_uv_h = (dst_h / 2).max(1);
    for y in 0..dst_uv_h {
        let sy = (y * src_uv_h) / dst_uv_h;
        let u_row = sy * u_stride;
        let v_row = sy * v_stride;
        let d_row = dst_uv_base + y * dst_w;
        for (uv_idx, &sx_pair) in x_map_uv.iter().enumerate() {
            let su_x = sx_pair / 2;
            let dx = uv_idx * 2;
            if u_row + su_x < u_plane.len() && v_row + su_x < v_plane.len() {
                dst_nv12[d_row + dx] = u_plane[u_row + su_x];
                dst_nv12[d_row + dx + 1] = v_plane[v_row + su_x];
            }
        }
    }
}

struct DemuxedMp4Data {
    src_w: u32,
    src_h: u32,
    src_fps: u32,
    duration_ms: u64,
    sps: Vec<u8>,
    pps: Vec<u8>,
    video_samples: Vec<(u64, bool, Bytes)>,
    audio_packets: Vec<Arc<CompressedPacket>>,
    audio_total_bytes: u64,
}

fn slice_demuxed_window(
    src: &DemuxedMp4Data,
    start_ms: u64,
    end_ms: u64,
) -> DemuxedMp4Data {
    let aligned_start_ms = src
        .video_samples
        .iter()
        .rev()
        .find(|(pts, is_sync, _)| *is_sync && *pts <= start_ms)
        .map(|(pts, _, _)| *pts)
        .unwrap_or(start_ms);
    let mut video_samples = Vec::new();
    for (pts, is_sync, ref data) in &src.video_samples {
        if *pts >= aligned_start_ms && *pts <= end_ms {
            video_samples.push((pts.saturating_sub(aligned_start_ms), *is_sync, data.clone()));
        }
    }
    let mut audio_packets = Vec::new();
    let mut audio_total_bytes = 0u64;
    for pkt in &src.audio_packets {
        if pkt.pts_ms >= aligned_start_ms && pkt.pts_ms <= end_ms {
            let mut cloned = (**pkt).clone();
            cloned.pts_ms = cloned.pts_ms.saturating_sub(aligned_start_ms);
            cloned.stems = None;
            audio_total_bytes = audio_total_bytes.saturating_add(cloned.data.len() as u64);
            audio_packets.push(Arc::new(cloned));
        }
    }
    DemuxedMp4Data {
        src_w: src.src_w,
        src_h: src.src_h,
        src_fps: src.src_fps,
        duration_ms: end_ms.saturating_sub(aligned_start_ms).max(500),
        sps: src.sps.clone(),
        pps: src.pps.clone(),
        video_samples,
        audio_packets,
        audio_total_bytes,
    }
}

fn demux_mp4_file(input_path: &Path) -> Result<DemuxedMp4Data, String> {
    if let Ok(mut probe_f) = File::open(input_path) {
        use std::io::Read;
        let mut magic = [0u8; 4];
        if probe_f.read_exact(&mut magic).is_ok() && magic == [0x1A, 0x45, 0xDF, 0xA3] {
            let (
                src_w,
                src_h,
                src_fps,
                duration_ms,
                sps,
                pps,
                video_samples,
                mut audio_packets,
                audio_total_bytes,
            ) = crate::editor::demux_mkv_for_discord(input_path)?;
            for pkt in &mut audio_packets {
                if pkt.stems.is_some() {
                    let mut master_only = (**pkt).clone();
                    master_only.stems = None;
                    *pkt = Arc::new(master_only);
                }
            }
            return Ok(DemuxedMp4Data {
                src_w,
                src_h,
                src_fps,
                duration_ms,
                sps,
                pps,
                video_samples,
                audio_packets,
                audio_total_bytes,
            });
        }
    }
    let file = File::open(input_path).map_err(|e| format!("open mp4 failed: {e}"))?;
    let file_size = file
        .metadata()
        .map_err(|e| format!("metadata failed: {e}"))?
        .len();
    let reader = BufReader::with_capacity(2 * 1024 * 1024, file);
    let mut mp4 =
        Mp4Reader::read_header(reader, file_size).map_err(|e| format!("invalid mp4: {e}"))?;

    let mut video_track_id: Option<u32> = None;
    let mut audio_track_id: Option<u32> = None;
    let mut src_w = 1920u32;
    let mut src_h = 1080u32;
    let mut v_timescale = 1000u32;
    let mut v_sample_count = 0u32;
    let mut v_dur_ms = mp4.duration().as_millis() as u64;
    let mut sps = Vec::new();
    let mut pps = Vec::new();
    let mut a_timescale = 48_000u32;
    let mut a_sample_count = 0u32;

    let mut track_ids: Vec<u32> = mp4.tracks().keys().copied().collect();
    track_ids.sort_unstable();
    for tid in track_ids {
        let Some(track) = mp4.tracks().get(&tid) else {
            continue;
        };
        match track.track_type() {
            Ok(TrackType::Video) if video_track_id.is_none() => {
                video_track_id = Some(track.track_id());
                src_w = (track.width() as u32).max(64);
                src_h = (track.height() as u32).max(64);
                v_timescale = track.timescale().max(1);
                v_sample_count = track.sample_count();
                let td = track.duration().as_millis() as u64;
                if td > 0 {
                    v_dur_ms = td;
                }
                if let Ok(s) = track.sequence_parameter_set() {
                    sps = s.to_vec();
                }
                if let Ok(p) = track.picture_parameter_set() {
                    pps = p.to_vec();
                }
            }
            Ok(TrackType::Audio) if audio_track_id.is_none() => {
                audio_track_id = Some(track.track_id());
                a_timescale = track.timescale().max(1);
                a_sample_count = track.sample_count();
            }
            _ => {}
        }
    }

    let v_id = video_track_id.ok_or_else(|| "no video track found in MP4".to_string())?;
    let mut video_samples = Vec::with_capacity(v_sample_count as usize);

    for sample_idx in 1..=v_sample_count {
        if let Ok(Some(s)) = mp4.read_sample(v_id, sample_idx) {
            let pts_ms = (s.start_time.saturating_mul(1000)) / (v_timescale as u64);
            video_samples.push((pts_ms, s.is_sync, s.bytes));
        }
    }

    if video_samples.is_empty() {
        return Err("video track contains 0 readable samples".to_string());
    }

    if v_dur_ms == 0 {
        v_dur_ms = video_samples
            .last()
            .map(|(pts, _, _)| (*pts).max(1000))
            .unwrap_or(1000);
    }

    let src_fps =
        (((video_samples.len() as u64 * 1000) / v_dur_ms.max(1)) as u32).clamp(15, 240);

    let mut audio_candidates: Vec<(u32, u32, u32)> = Vec::new();
    if let Some(a_id) = audio_track_id {
        audio_candidates.push((a_id, a_timescale, a_sample_count));
    }
    let mut sorted_a_tids: Vec<u32> = mp4.tracks().keys().copied().collect();
    sorted_a_tids.sort_unstable();
    for tid in sorted_a_tids {
        if Some(tid) == audio_track_id {
            continue;
        }
        if let Some(track) = mp4.tracks().get(&tid) {
            if matches!(track.track_type(), Ok(TrackType::Audio)) && track.sample_count() > 0 {
                audio_candidates.push((track.track_id(), track.timescale().max(1), track.sample_count()));
            }
        }
    }
    let mut audio_packets = Vec::new();
    let mut audio_total_bytes = 0u64;
    for (a_id, a_ts, a_sc) in audio_candidates {
        for sample_idx in 1..=a_sc {
            if let Ok(Some(s)) = mp4.read_sample(a_id, sample_idx) {
                let pts_ms = (s.start_time.saturating_mul(1000)) / (a_ts as u64);
                let dur_ticks = if a_ts == 48_000 {
                    s.duration as i64
                } else {
                    ((s.duration as u64 * 48_000) / a_ts as u64) as i64
                };
                audio_total_bytes += s.bytes.len() as u64;
                audio_packets.push(Arc::new(CompressedPacket {
                    kind: PacketKind::Audio,
                    pts_ms,
                    pts: s.start_time as i64,
                    dts: s.start_time as i64,
                    duration: dur_ticks.max(1024),
                    is_keyframe: true,
                    data: s.bytes,
                    stems: None,
                }));
            }
        }
        if !audio_packets.is_empty() {
            break;
        }
    }

    Ok(DemuxedMp4Data {
        src_w,
        src_h,
        src_fps,
        duration_ms: v_dur_ms,
        sps,
        pps,
        video_samples,
        audio_packets,
        audio_total_bytes,
    })
}

#[cfg(not(windows))]
fn transcode_native_pipeline(
    _demuxed: &DemuxedMp4Data,
    _temp_output: &Path,
    _dst_w: u32,
    _dst_h: u32,
    _dst_fps: u32,
    _video_bitrate_bps: u32,
    _audio_kbps: u32,
    _force_software: bool,
    _cancel_flag: Option<&Arc<AtomicBool>>,
) -> Result<String, String> {
    Err("native Media Foundation pipeline requires Windows".to_string())
}

#[cfg(windows)]
fn transcode_native_pipeline(
    demuxed: &DemuxedMp4Data,
    temp_output: &Path,
    dst_w: u32,
    dst_h: u32,
    dst_fps: u32,
    video_bitrate_bps: u32,
    audio_kbps: u32,
    force_software: bool,
    cancel_flag: Option<&Arc<AtomicBool>>,
) -> Result<String, String> {
    let max_dur = std::time::Duration::from_millis(demuxed.duration_ms.saturating_add(10_000));
    let out_ring = RingBuffer::new_with_capacities(
        max_dur,
        demuxed.video_samples.len().max(128),
        64,
    );
    let out_codec_info: Arc<Mutex<Option<CodecContextInfo>>> = Arc::new(Mutex::new(None));

    let gop_frames = (dst_fps * 2).clamp(30, 240);
    let mut encoder = crate::recorder::engine::capture::HardwareH264Encoder::new_standalone_opt(
        dst_w,
        dst_h,
        dst_fps,
        video_bitrate_bps,
        gop_frames,
        0,
        &out_codec_info,
        force_software,
    )?;

    let backend_label = format!("MediaFoundation ({:?}, {}kbps AAC)", encoder.backend_kind, audio_kbps);

    let x_map_y: Vec<usize> = (0..dst_w as usize)
        .map(|dx| (dx * demuxed.src_w as usize) / dst_w as usize)
        .collect();
    let x_map_uv: Vec<usize> = (0..(dst_w as usize / 2))
        .map(|uv_dx| ((uv_dx * (demuxed.src_w as usize / 2)) / (dst_w as usize / 2)) * 2)
        .collect();

    let mut dst_nv12 = vec![0u8; ((dst_w * dst_h * 3) / 2) as usize];
    let mut annex_b_buf = Vec::with_capacity(256 * 1024);
    let mut avcc_scratch = Vec::with_capacity(256 * 1024);

    let frame_dur_hns = (10_000_000 / dst_fps.max(1) as i64).max(1);
    let min_step_ms = if dst_fps < demuxed.src_fps {
        (1000 / dst_fps.max(1)).saturating_sub(2) as u64
    } else {
        0
    };
    let mut next_keep_ms = 0u64;
    let mut encoded_count = 0usize;

    if let Ok(mut mft_dec) = crate::recorder::engine::capture::MftH264Decoder::new(
        demuxed.src_w,
        demuxed.src_h,
        &demuxed.sps,
        &demuxed.pps,
    ) {
        let mut pending_pts: std::collections::VecDeque<(u64, i64)> =
            std::collections::VecDeque::new();
        for (pts_ms, is_sync, ref sample_bytes) in &demuxed.video_samples {
            if cancel_flag.map(|c| c.load(Ordering::Acquire)).unwrap_or(false) {
                return Err("discord compression cancelled".to_string());
            }
            avcc_to_annex_b(
                sample_bytes,
                *is_sync,
                &demuxed.sps,
                &demuxed.pps,
                &mut annex_b_buf,
            );
            if annex_b_buf.is_empty() {
                continue;
            }
            let sample_hns = (*pts_ms as i64) * 10_000;
            if mft_dec.push_annex_b(&annex_b_buf, sample_hns).is_ok() {
                pending_pts.push_back((*pts_ms, sample_hns));
            }

            while mft_dec.pull_nv12_frame(|raw_nv12, dec_w, dec_h| {
                let (frame_pts_ms, frame_hns) =
                    pending_pts.pop_front().unwrap_or((*pts_ms, sample_hns));
                if encoded_count > 0 && min_step_ms > 0 && frame_pts_ms < next_keep_ms {
                    return;
                }
                if scale_nv12_frame(
                    raw_nv12,
                    dec_w,
                    dec_h,
                    demuxed.src_w,
                    demuxed.src_h,
                    dst_w,
                    dst_h,
                    &x_map_y,
                    &x_map_uv,
                    &mut dst_nv12,
                ) {
                    let force_idr = encoded_count == 0 || (encoded_count % (gop_frames as usize) == 0);
                    let _ = encoder.encode_nv12_bytes(
                        &dst_nv12,
                        frame_pts_ms,
                        frame_hns,
                        frame_dur_hns,
                        force_idr,
                        &mut avcc_scratch,
                        &out_ring,
                        &out_codec_info,
                    );
                    encoded_count += 1;
                    next_keep_ms = frame_pts_ms.saturating_add(min_step_ms);
                }
            }) {}
        }
        mft_dec.drain();
        let tail_pts = demuxed.video_samples.last().map(|(p, _, _)| *p).unwrap_or(0);
        let tail_hns = (tail_pts as i64) * 10_000;
        while mft_dec.pull_nv12_frame(|raw_nv12, dec_w, dec_h| {
            let (frame_pts_ms, frame_hns) =
                pending_pts.pop_front().unwrap_or((tail_pts, tail_hns));
            if encoded_count > 0 && min_step_ms > 0 && frame_pts_ms < next_keep_ms {
                return;
            }
            if scale_nv12_frame(
                raw_nv12,
                dec_w,
                dec_h,
                demuxed.src_w,
                demuxed.src_h,
                dst_w,
                dst_h,
                &x_map_y,
                &x_map_uv,
                &mut dst_nv12,
            ) {
                let force_idr = encoded_count == 0 || (encoded_count % (gop_frames as usize) == 0);
                let _ = encoder.encode_nv12_bytes(
                    &dst_nv12,
                    frame_pts_ms,
                    frame_hns,
                    frame_dur_hns,
                    force_idr,
                    &mut avcc_scratch,
                    &out_ring,
                    &out_codec_info,
                );
                encoded_count += 1;
                next_keep_ms = frame_pts_ms.saturating_add(min_step_ms);
            }
        }) {}
    }

    if encoded_count == 0 {
        let mut sw_dec = OpenH264Decoder::new()
            .map_err(|e| format!("OpenH264 fallback decoder init failed: {e}"))?;

        for (pts_ms, is_sync, ref sample_bytes) in &demuxed.video_samples {
            if cancel_flag.map(|c| c.load(Ordering::Acquire)).unwrap_or(false) {
                return Err("discord compression cancelled".to_string());
            }
            avcc_to_annex_b(
                sample_bytes,
                *is_sync,
                &demuxed.sps,
                &demuxed.pps,
                &mut annex_b_buf,
            );
            if annex_b_buf.is_empty() {
                continue;
            }
            if let Ok(Some(yuv)) = sw_dec.decode(&annex_b_buf) {
                let (w, h) = yuv.dimensions();
                let (ys, us, vs) = yuv.strides();
                i420_to_scaled_nv12(
                    yuv.y(),
                    yuv.u(),
                    yuv.v(),
                    w,
                    h,
                    ys,
                    us,
                    vs,
                    dst_w as usize,
                    dst_h as usize,
                    &x_map_y,
                    &x_map_uv,
                    &mut dst_nv12,
                );
                let sample_hns = (*pts_ms as i64) * 10_000;
                let force_idr = encoded_count == 0 || (encoded_count % (gop_frames as usize) == 0);
                let _ = encoder.encode_nv12_bytes(
                    &dst_nv12,
                    *pts_ms,
                    sample_hns,
                    frame_dur_hns,
                    force_idr,
                    &mut avcc_scratch,
                    &out_ring,
                    &out_codec_info,
                );
                encoded_count += 1;
            }
        }
    }

    let last_pts = demuxed
        .video_samples
        .last()
        .map(|(p, _, _)| *p)
        .unwrap_or(0);
    encoder.drain_output_packets(last_pts, &mut avcc_scratch, &out_ring, &out_codec_info);

    let (v_pkts, _) = out_ring.snapshot_since(Some(0));
    if v_pkts.is_empty() {
        return Err("native transcoder produced 0 video packets".to_string());
    }

    let info = out_codec_info
        .lock()
        .map_err(|_| "codec_info lock poisoned".to_string())?
        .clone()
        .ok_or_else(|| "missing SPS/PPS headers after native encode".to_string())?;

    let mut mux_cfg = RecorderConfig::default();
    mux_cfg.separate_audio_tracks = false;
    mux_cfg.audio_bitrate_kbps = audio_kbps.clamp(48, 64);
    EncoderPipeline::mux_clip(&v_pkts, &demuxed.audio_packets, temp_output, &mux_cfg, &info)?;
    Ok(backend_label)
}

fn transcode_segment_to_target(
    demuxed: &DemuxedMp4Data,
    out_path: &Path,
    max_target_bytes: u64,
    max_fps: Option<u32>,
    prefer_hardware: bool,
    cancel_flag: Option<&Arc<AtomicBool>>,
) -> Result<(u64, u32, u32, u32, u32, String), String> {
    let duration_secs = (demuxed.duration_ms as f64 / 1000.0).max(0.5);
    let actual_audio_kbps = (((demuxed.audio_total_bytes as f64) * 8.0)
        / (duration_secs * 1000.0))
        .ceil() as u32;
    let audio_kbps = choose_discord_audio_kbps(duration_secs).max(actual_audio_kbps.min(192));
    let base_video_bps = compute_discord_bitrate_budget(
        max_target_bytes,
        duration_secs,
        DISCORD_OVERHEAD_MARGIN,
        audio_kbps,
    );

    let tmp_dir = crate::clips::resolve_tmp_dir();
    let temp_output = tmp_dir.join(format!(
        "discord_tmp_{}_{}.mp4",
        std::process::id(),
        crate::recorder::engine::now_ms()
    ));

    let mut scale_factor = 1.0f64;
    let mut final_backend = String::new();
    let mut final_w = demuxed.src_w;
    let mut final_h = demuxed.src_h;
    let mut final_fps = demuxed.src_fps;
    let mut final_v_kbps = (base_video_bps / 1000).max(120);

    let mut force_software = !prefer_hardware;
    let effective_src_fps = max_fps.map(|m| demuxed.src_fps.min(m.max(15))).unwrap_or(demuxed.src_fps);
    let mut last_produced_size = 0u64;
    for attempt in 0..4 {
        if cancel_flag.map(|c| c.load(Ordering::Acquire)).unwrap_or(false) {
            let _ = std::fs::remove_file(&temp_output);
            return Err("discord compression cancelled".to_string());
        }

        let attempt_video_bps = ((base_video_bps as f64) * scale_factor).round().max(100_000.0) as u32;
        let (dst_w, dst_h, dst_fps, _bpp, _below) = choose_target_profile_bpp(
            demuxed.src_w,
            demuxed.src_h,
            effective_src_fps,
            attempt_video_bps,
        );
        final_w = dst_w;
        final_h = dst_h;
        final_fps = dst_fps;
        final_v_kbps = (attempt_video_bps / 1000).max(100);

        let _ = std::fs::remove_file(&temp_output);
        match transcode_native_pipeline(
            demuxed,
            &temp_output,
            dst_w,
            dst_h,
            dst_fps,
            attempt_video_bps,
            audio_kbps,
            force_software,
            cancel_flag,
        ) {
            Ok(b_name) => {
                final_backend = b_name;
            }
            Err(e) => {
                let _ = std::fs::remove_file(&temp_output);
                return Err(e);
            }
        }

        let produced_size = std::fs::metadata(&temp_output)
            .map(|m| m.len())
            .unwrap_or(0);
        last_produced_size = produced_size;

        if produced_size > 0 && produced_size <= max_target_bytes {
            break;
        }

        if produced_size > max_target_bytes {
            let overshoot_ratio = (max_target_bytes as f64 / produced_size as f64) * 0.92;
            scale_factor = (scale_factor * overshoot_ratio).clamp(0.08, 0.90);
            if produced_size > (max_target_bytes * 13) / 10 {
                force_software = true;
            }
        }
    }

    let output_bytes = std::fs::metadata(&temp_output)
        .map_err(|e| format!("failed to inspect compressed output: {e}"))?
        .len();
    if output_bytes > max_target_bytes {
        let _ = std::fs::remove_file(&temp_output);
        return Err(format!(
            "Clip is too long to fit under {:.1} MB without severe quality loss (smallest achieved: {:.1} MB). Try trimming the clip first.",
            max_target_bytes as f64 / (1024.0 * 1024.0),
            last_produced_size as f64 / (1024.0 * 1024.0),
        ));
    }

    if out_path.exists() {
        let _ = std::fs::remove_file(out_path);
    }
    if std::fs::rename(&temp_output, out_path).is_err() {
        std::fs::copy(&temp_output, out_path).map_err(|e| {
            let _ = std::fs::remove_file(&temp_output);
            format!("failed to move compressed video to '{}': {e}", out_path.display())
        })?;
        let _ = std::fs::remove_file(&temp_output);
    }

    Ok((
        output_bytes,
        final_w,
        final_h,
        final_fps,
        final_v_kbps,
        final_backend,
    ))
}

pub fn make_it_for_discord(
    input_path: impl AsRef<Path>,
    options: DiscordCompressOptions,
) -> Result<DiscordCompressResult, String> {
    apply_discord_worker_priority(options.game_session_active);
    let started = Instant::now();
    let in_path = input_path.as_ref().to_path_buf();

    let in_meta = std::fs::metadata(&in_path)
        .map_err(|e| format!("input video not found '{}': {e}", in_path.display()))?;
    let input_bytes = in_meta.len();
    if input_bytes == 0 {
        return Err("input video file is empty (0 bytes)".to_string());
    }

    let target_mb = if options.target_mb > 0.5 {
        options.target_mb.clamp(1.0, 500.0)
    } else {
        DEFAULT_DISCORD_TARGET_MB
    };
    let max_target_bytes = (target_mb * 1024.0 * 1024.0) as u64;
    let out_path = options
        .output_path
        .clone()
        .unwrap_or_else(|| default_discord_output_path(&in_path));

    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }

    let demuxed = demux_mp4_file(&in_path)?;
    let duration_ms = demuxed.duration_ms.max(500);
    let src_w = demuxed.src_w;
    let src_h = demuxed.src_h;
    let src_fps = demuxed.src_fps;

    if input_bytes <= max_target_bytes {
        if in_path != out_path {
            std::fs::copy(&in_path, &out_path)
                .map_err(|e| format!("failed to copy already-fitting video: {e}"))?;
            let _ = super::ensure_mp4_fast_start_in_file(&out_path);
        }
        return Ok(DiscordCompressResult {
            input_path: in_path,
            output_path: out_path.clone(),
            input_bytes,
            output_bytes: input_bytes,
            duration_ms,
            width: src_w,
            height: src_h,
            fps: src_fps,
            video_bitrate_kbps: ((input_bytes * 8) / duration_ms.max(1)) as u32,
            backend: "DirectCopy (Already Fits Discord)".to_string(),
            elapsed_ms: started.elapsed().as_millis() as u64,
            part_paths: vec![out_path],
            overflow_handled: None,
        });
    }

    let duration_secs = (duration_ms as f64 / 1000.0).max(0.5);
    let audio_kbps = choose_discord_audio_kbps(duration_secs);
    let full_video_bps = compute_discord_bitrate_budget(
        max_target_bytes,
        duration_secs,
        DISCORD_OVERHEAD_MARGIN,
        audio_kbps,
    );
    let (low_w, low_h, low_fps, _bpp, below_min_bpp) =
        choose_target_profile_bpp(src_w, src_h, src_fps, full_video_bps);

    if below_min_bpp {
        let min_req_bps =
            ((low_w as f64) * (low_h as f64) * (low_fps as f64) * MIN_DISCORD_BPP).max(250_000.0);
        match options.overflow_mode {
            DiscordOverflowMode::AutoSplit => {
                let num_parts = ((min_req_bps / (full_video_bps.max(1) as f64)).ceil() as usize)
                    .clamp(2, 12);
                let seg_dur_ms = (duration_ms / (num_parts as u64)).max(1000);
                let parent = out_path.parent().unwrap_or_else(|| Path::new("."));
                let stem = out_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("clip_discord");

                let mut part_paths = Vec::with_capacity(num_parts);
                let mut first_bytes = 0u64;
                let mut final_w = low_w;
                let mut final_h = low_h;
                let mut final_fps = low_fps;
                let mut final_kbps = 0u32;
                let mut final_backend = String::new();

                for idx in 0..num_parts {
                    let seg_start = (idx as u64) * seg_dur_ms;
                    let seg_end = if idx + 1 == num_parts {
                        duration_ms
                    } else {
                        ((idx + 1) as u64) * seg_dur_ms
                    };
                    let sliced = slice_demuxed_window(&demuxed, seg_start, seg_end);
                    let part_path = if idx == 0 {
                        out_path.clone()
                    } else {
                        parent.join(format!("{stem}_part{}.mp4", idx + 1))
                    };
                    let (p_bytes, pw, ph, pfps, pkbps, pback) = transcode_segment_to_target(
                        &sliced,
                        &part_path,
                        max_target_bytes,
                        options.max_fps,
                        options.prefer_hardware,
                        options.cancel_flag.as_ref(),
                    )?;
                    if idx == 0 {
                        first_bytes = p_bytes;
                        final_w = pw;
                        final_h = ph;
                        final_fps = pfps;
                        final_kbps = pkbps;
                        final_backend = pback;
                    }
                    part_paths.push(part_path);
                }

                return Ok(DiscordCompressResult {
                    input_path: in_path,
                    output_path: out_path,
                    input_bytes,
                    output_bytes: first_bytes,
                    duration_ms,
                    width: final_w,
                    height: final_h,
                    fps: final_fps,
                    video_bitrate_kbps: final_kbps,
                    backend: final_backend,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    part_paths,
                    overflow_handled: Some(format!("auto_split_{num_parts}_parts")),
                });
            }
            DiscordOverflowMode::Trim => {
                let ratio = ((full_video_bps as f64) / min_req_bps).clamp(0.15, 0.95);
                let max_dur_ms = ((duration_ms as f64) * ratio).round() as u64;
                let trimmed = slice_demuxed_window(&demuxed, 0, max_dur_ms.max(1000));
                let (output_bytes, final_w, final_h, final_fps, final_v_kbps, final_backend) =
                    transcode_segment_to_target(
                        &trimmed,
                        &out_path,
                        max_target_bytes,
                        options.max_fps,
                        options.prefer_hardware,
                        options.cancel_flag.as_ref(),
                    )?;
                return Ok(DiscordCompressResult {
                    input_path: in_path,
                    output_path: out_path.clone(),
                    input_bytes,
                    output_bytes,
                    duration_ms: trimmed.duration_ms,
                    width: final_w,
                    height: final_h,
                    fps: final_fps,
                    video_bitrate_kbps: final_v_kbps,
                    backend: final_backend,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    part_paths: vec![out_path],
                    overflow_handled: Some(format!("trimmed_to_{}ms", trimmed.duration_ms)),
                });
            }
        }
    }

    let (output_bytes, final_w, final_h, final_fps, final_v_kbps, final_backend) =
        transcode_segment_to_target(
            &demuxed,
            &out_path,
            max_target_bytes,
            options.max_fps,
            options.prefer_hardware,
            options.cancel_flag.as_ref(),
        )?;

    Ok(DiscordCompressResult {
        input_path: in_path,
        output_path: out_path.clone(),
        input_bytes,
        output_bytes,
        duration_ms,
        width: final_w,
        height: final_h,
        fps: final_fps,
        video_bitrate_kbps: final_v_kbps,
        backend: final_backend,
        elapsed_ms: started.elapsed().as_millis() as u64,
        part_paths: vec![out_path],
        overflow_handled: None,
    })
}
