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
use std::fs::File;
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::audio::build_silent_aac_packet;
use crate::recorder::buffer::{AudioStemPackets, CompressedPacket, PacketKind, RingBuffer};
use crate::recorder::config::{parse_duration_secs, parse_resolution_pair, RecorderConfig};
use crate::recorder::encoder::{CodecContextInfo, EncoderPipeline};
use crate::recorder::priority;
use crate::tracker::{Event, EventSink};

use super::*;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct EditJob {
    pub input_path: PathBuf,
    pub output_path: Option<PathBuf>,
    pub trim_start_ms: Option<u64>,
    pub trim_end_ms: Option<u64>,
    pub cut_mode: CutMode,
    pub rescale: Option<(u32, u32)>,
    #[serde(default)]
    pub crop_rect: Option<CropRect>,
    pub target_fps: Option<u32>,
    pub video_bitrate_kbps: Option<u32>,
    pub audio_mix: Option<AudioStemMixConfig>,
    pub mute_all_audio: bool,
    pub prefer_hardware: bool,
    #[serde(default)]
    pub target_size_mb: Option<f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EditResult {
    pub input_path: PathBuf,
    pub output_path: PathBuf,
    pub input_bytes: u64,
    pub output_bytes: u64,
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub audio_tracks_written: usize,
    pub backend: String,
    pub elapsed_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SplitResult {
    pub input_path: PathBuf,
    pub parts: Vec<EditResult>,
    pub elapsed_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExportedStemFile {
    pub role: AudioTrackRole,
    pub label: String,
    pub m4a_path: PathBuf,
    pub aac_path: PathBuf,
    pub bytes: u64,
    pub duration_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StemExportResult {
    pub input_path: PathBuf,
    pub stems: Vec<ExportedStemFile>,
    pub elapsed_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportStage {
    Preparing,
    EncodingVideo,
    MixingAudio,
    WritingFile,
    Completed,
    Cancelled,
    Failed,
}

impl ExportStage {
    pub fn label(self) -> &'static str {
        match self {
            Self::Preparing => "Preparing",
            Self::EncodingVideo => "Encoding video",
            Self::MixingAudio => "Mixing audio",
            Self::WritingFile => "Writing file",
            Self::Completed => "Completed",
            Self::Cancelled => "Cancelled",
            Self::Failed => "Failed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExportProgressSnapshot {
    pub stage: ExportStage,
    pub stage_label: String,
    pub percent: f32,
    pub processed_units: u64,
    pub total_units: u64,
    pub elapsed_secs: f64,
    pub estimated_remaining_secs: Option<f64>,
    pub output_path: Option<PathBuf>,
}

pub fn compute_export_progress_snapshot(
    stage: ExportStage,
    stage_fraction: f32,
    processed_units: u64,
    total_units: u64,
    elapsed_secs: f64,
    prev_percent: f32,
    output_path: Option<PathBuf>,
) -> ExportProgressSnapshot {
    let frac = stage_fraction.clamp(0.0, 1.0);
    let raw_pct = match stage {
        ExportStage::Preparing => frac * 10.0,
        ExportStage::EncodingVideo => 10.0 + frac * 55.0,
        ExportStage::MixingAudio => 65.0 + frac * 20.0,
        ExportStage::WritingFile => 85.0 + frac * 14.0,
        ExportStage::Completed => 100.0,
        ExportStage::Cancelled | ExportStage::Failed => prev_percent.clamp(0.0, 100.0),
    };
    let percent = if stage == ExportStage::Completed {
        100.0
    } else {
        raw_pct.max(prev_percent).clamp(0.0, 99.5)
    };
    let estimated_remaining_secs = if stage == ExportStage::Completed {
        Some(0.0)
    } else if percent >= 1.0 && elapsed_secs > 0.02 {
        let rem = elapsed_secs * ((100.0 - percent as f64) / (percent as f64));
        Some(rem.max(0.0))
    } else {
        None
    };
    ExportProgressSnapshot {
        stage,
        stage_label: stage.label().to_string(),
        percent,
        processed_units,
        total_units,
        elapsed_secs,
        estimated_remaining_secs,
        output_path,
    }
}

pub(crate) fn crc32_compute(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

pub(crate) fn write_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], payload: &[u8]) {
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(payload);
    let crc = crc32_compute(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

pub fn encode_rgba_to_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    let row_bytes = (width as usize) * 4;
    if rgba.len() < row_bytes * (height as usize) {
        return Err("insufficient RGBA buffer for PNG encoding".to_string());
    }
    let mut raw_scanlines = Vec::with_capacity((row_bytes + 1) * (height as usize));
    for y in 0..(height as usize) {
        raw_scanlines.push(0u8);
        let s = y * row_bytes;
        raw_scanlines.extend_from_slice(&rgba[s..s + row_bytes]);
    }

    let mut zlib_stream =
        Vec::with_capacity(raw_scanlines.len() + (raw_scanlines.len() / 65535 + 2) * 5 + 8);
    zlib_stream.push(0x78);
    zlib_stream.push(0x01);

    let total_len = raw_scanlines.len();
    let mut offset = 0usize;
    let mut s1 = 1u32;
    let mut s2 = 0u32;

    while offset < total_len {
        let chunk_len = (total_len - offset).min(65535);
        let is_last = offset + chunk_len >= total_len;
        zlib_stream.push(if is_last { 0x01 } else { 0x00 });
        let len_u16 = chunk_len as u16;
        let nlen_u16 = !len_u16;
        zlib_stream.extend_from_slice(&len_u16.to_le_bytes());
        zlib_stream.extend_from_slice(&nlen_u16.to_le_bytes());
        let slice = &raw_scanlines[offset..offset + chunk_len];
        zlib_stream.extend_from_slice(slice);
        for &b in slice {
            s1 = (s1 + (b as u32)) % 65521;
            s2 = (s2 + s1) % 65521;
        }
        offset += chunk_len;
    }
    let adler = (s2 << 16) | s1;
    zlib_stream.extend_from_slice(&adler.to_be_bytes());

    let mut png = Vec::with_capacity(zlib_stream.len() + 128);
    png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8;
    ihdr[9] = 6;
    ihdr[10] = 0;
    ihdr[11] = 0;
    ihdr[12] = 0;
    write_png_chunk(&mut png, b"IHDR", &ihdr);
    write_png_chunk(&mut png, b"IDAT", &zlib_stream);
    write_png_chunk(&mut png, b"IEND", &[]);
    Ok(png)
}

pub fn save_frame_screenshot_png(
    input_path: impl AsRef<Path>,
    target_ms: u64,
    output_path: Option<PathBuf>,
) -> Result<PathBuf, String> {
    let in_p = input_path.as_ref();
    let meta = probe_clip(in_p)?;
    let w = meta.width.max(320);
    let h = meta.height.max(180);
    let rgba = extract_frame_rgba(in_p, target_ms, w, h)?;
    let png_bytes = encode_rgba_to_png(w, h, &rgba)?;

    let out_p = output_path.unwrap_or_else(|| {
        let parent = in_p.parent().unwrap_or_else(|| Path::new("."));
        let stem = in_p.file_stem().and_then(|s| s.to_str()).unwrap_or("clip");
        let secs = target_ms / 1000;
        let ms_rem = target_ms % 1000;
        parent.join(format!("{stem}_shot_{secs}s{ms_rem:03}.png"))
    });
    std::fs::write(&out_p, png_bytes)
        .map_err(|e| format!("failed to write screenshot PNG: {e}"))?;
    let _ = copy_file_to_clipboard(&out_p);
    Ok(out_p)
}

pub fn copy_file_to_clipboard(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err("File does not exist on disk".to_string());
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        extern "system" {
            fn OpenClipboard(h_wnd_new_owner: *mut std::ffi::c_void) -> i32;
            fn EmptyClipboard() -> i32;
            fn SetClipboardData(
                u_format: u32,
                h_mem: *mut std::ffi::c_void,
            ) -> *mut std::ffi::c_void;
            fn CloseClipboard() -> i32;
            fn GlobalAlloc(u_flags: u32, dw_bytes: usize) -> *mut std::ffi::c_void;
            fn GlobalFree(h_mem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
            fn GlobalLock(h_mem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
            fn GlobalUnlock(h_mem: *mut std::ffi::c_void) -> i32;
        }
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let clean_str = canonical.to_string_lossy();
        let norm_str = clean_str
            .strip_prefix(r"\\?\")
            .or_else(|| clean_str.strip_prefix(r"\?"))
            .unwrap_or(&clean_str);
        let wide: Vec<u16> = std::ffi::OsStr::new(norm_str)
            .encode_wide()
            .chain(std::iter::once(0u16))
            .chain(std::iter::once(0u16))
            .collect();
        let dropfiles_header_size = 20usize;
        let total_bytes = dropfiles_header_size + wide.len() * 2;
        unsafe {
            if OpenClipboard(std::ptr::null_mut()) == 0 {
                return Err("Could not open Windows Clipboard".to_string());
            }
            let _ = EmptyClipboard();
            let h_glob = GlobalAlloc(0x0042, total_bytes);
            if h_glob.is_null() {
                let _ = CloseClipboard();
                return Err("GlobalAlloc failed for clipboard".to_string());
            }
            let ptr = GlobalLock(h_glob) as *mut u8;
            if ptr.is_null() {
                let _ = GlobalFree(h_glob);
                let _ = CloseClipboard();
                return Err("GlobalLock failed for clipboard".to_string());
            }
            std::ptr::write_bytes(ptr, 0, total_bytes);
            *(ptr as *mut u32) = 20u32;
            *(ptr.add(16) as *mut i32) = 1i32;
            std::ptr::copy_nonoverlapping(
                wide.as_ptr() as *const u8,
                ptr.add(dropfiles_header_size),
                wide.len() * 2,
            );
            let _ = GlobalUnlock(h_glob);
            let set_res = SetClipboardData(15u32, h_glob);
            if set_res.is_null() {
                let _ = GlobalFree(h_glob);
                let _ = CloseClipboard();
                return Err("SetClipboardData failed".to_string());
            }
            let _ = CloseClipboard();
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Err("Clipboard file copy requires Windows".to_string())
    }
}

pub(crate) fn extract_mp4_single_keyframe_fast(
    path: &Path,
    target_ms: u64,
    dst_w: u32,
    dst_h: u32,
) -> Option<Vec<u8>> {
    let ext_is_mkv = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|e| e.eq_ignore_ascii_case("mkv"))
        .unwrap_or(false);
    if ext_is_mkv {
        if let Ok(demuxed) = crate::editor::clip::demux_clip_full(path) {
            if !demuxed.video_packets.is_empty() {
                let sw = demuxed.metadata.width.max(64);
                let sh = demuxed.metadata.height.max(64);
                let mut chosen_idx = 0usize;
                for (idx, pkt) in demuxed.video_packets.iter().enumerate() {
                    if pkt.is_keyframe {
                        if pkt.pts_ms <= target_ms {
                            chosen_idx = idx;
                        } else if chosen_idx == 0 {
                            chosen_idx = idx;
                            break;
                        } else {
                            break;
                        }
                    }
                }
                let pkt = &demuxed.video_packets[chosen_idx];
                let mut annex_b = Vec::with_capacity(pkt.data.len() + 128);
                avcc_to_annex_b(&pkt.data, true, &demuxed.sps, &demuxed.pps, &mut annex_b);
                if !annex_b.is_empty() {
                    let out_w = dst_w.max(1);
                    let out_h = dst_h.max(1);
                    let mut out_rgba = vec![0u8; (out_w as usize) * (out_h as usize) * 4];
                    if let Ok(mut dec) = OpenH264Decoder::new() {
                        if let Ok(Some(yuv)) = dec.decode(&annex_b) {
                            convert_yuv_to_rgba_scaled(&yuv, out_w, out_h, &mut out_rgba);
                            return Some(out_rgba);
                        }
                    }
                    #[cfg(windows)]
                    if let Ok(mut mft) = crate::recorder::capture::MftH264Decoder::new(
                        sw,
                        sh,
                        &demuxed.sps,
                        &demuxed.pps,
                    ) {
                        let _ = mft.push_annex_b(&annex_b, (pkt.pts_ms as i64) * 10_000);
                        mft.drain();
                        let mut got = false;
                        while mft.pull_nv12_frame(|nv12, dec_w, dec_h| {
                            if !got {
                                got = convert_nv12_to_rgba_scaled(
                                    nv12,
                                    dec_w,
                                    dec_h,
                                    sw,
                                    sh,
                                    out_w,
                                    out_h,
                                    &mut out_rgba,
                                );
                            }
                        }) {}
                        if got {
                            return Some(out_rgba);
                        }
                    }
                }
            }
        }
        return None;
    }
    let file = File::open(path).ok()?;
    let file_size = file.metadata().ok()?.len();
    if file_size < 64 {
        return None;
    }
    let reader = BufReader::with_capacity(32 * 1024, file);
    let mut mp4 = Mp4Reader::read_header(reader, file_size).ok()?;

    let mut v_track_id: Option<u32> = None;
    let mut src_w = 1920u32;
    let mut src_h = 1080u32;
    let mut v_sample_count = 0u32;
    let mut sps = Vec::new();
    let mut pps = Vec::new();

    for track in mp4.tracks().values() {
        if matches!(track.track_type(), Ok(TrackType::Video)) {
            v_track_id = Some(track.track_id());
            src_w = (track.width() as u32).max(64);
            src_h = (track.height() as u32).max(64);
            v_sample_count = track.sample_count();
            if let Ok(s) = track.sequence_parameter_set() {
                sps = s.to_vec();
            }
            if let Ok(p) = track.picture_parameter_set() {
                pps = p.to_vec();
            }
            break;
        }
    }
    let tid = v_track_id?;
    if v_sample_count == 0 {
        return None;
    }

    let mut chosen_sample: Option<mp4::Mp4Sample> = None;
    if target_ms == 0 {
        if let Ok(Some(s)) = mp4.read_sample(tid, 1) {
            if s.is_sync {
                chosen_sample = Some(s);
            }
        }
    } else {
        let dur_ms = mp4.duration().as_millis() as u64;
        let approx_idx = if dur_ms > 0 {
            (((target_ms.min(dur_ms) as u128 * v_sample_count as u128) / dur_ms as u128) as u32)
                .clamp(1, v_sample_count)
        } else {
            1u32
        };
        let search_start = approx_idx.saturating_sub(240).max(1);
        for idx in (search_start..=approx_idx).rev() {
            if let Ok(Some(s)) = mp4.read_sample(tid, idx) {
                if s.is_sync {
                    chosen_sample = Some(s);
                    break;
                }
            }
        }
    }
    if chosen_sample.is_none() {
        for idx in 1..=v_sample_count.min(240) {
            if let Ok(Some(s)) = mp4.read_sample(tid, idx) {
                if s.is_sync {
                    chosen_sample = Some(s);
                    break;
                }
            }
        }
    }
    if chosen_sample.is_none() {
        if let Ok(Some(s)) = mp4.read_sample(tid, 1) {
            chosen_sample = Some(s);
        }
    }
    let sample = chosen_sample?;
    let mut annex_b = Vec::with_capacity(sample.bytes.len() + 128);
    avcc_to_annex_b(&sample.bytes, true, &sps, &pps, &mut annex_b);
    if annex_b.is_empty() {
        return None;
    }
    let expected_len = (dst_w as usize) * (dst_h as usize) * 4;
    let mut rgba_out = vec![0u8; expected_len];

    #[cfg(windows)]
    if let Ok(mut mft_dec) =
        crate::recorder::capture::MftH264Decoder::new(src_w, src_h, &sps, &pps)
    {
        let _ = mft_dec.push_annex_b(&annex_b, 0);
        mft_dec.drain();
        let mut ok = false;
        while mft_dec.pull_nv12_frame(|nv12, dec_w, dec_h| {
            if !ok {
                ok = convert_nv12_to_rgba_scaled(
                    nv12,
                    dec_w,
                    dec_h,
                    src_w,
                    src_h,
                    dst_w,
                    dst_h,
                    &mut rgba_out,
                );
            }
        }) {}
        if ok {
            return Some(rgba_out);
        }
    }
    if let Ok(mut sw_dec) = OpenH264Decoder::new() {
        if let Ok(Some(yuv)) = sw_dec.decode(&annex_b) {
            convert_yuv_to_rgba_scaled(&yuv, dst_w, dst_h, &mut rgba_out);
            return Some(rgba_out);
        }
    }
    None
}

pub fn extract_frame_rgba(
    input_path: impl AsRef<Path>,
    target_ms: u64,
    dst_w: u32,
    dst_h: u32,
) -> Result<Vec<u8>, String> {
    let path = input_path.as_ref();
    let dst_w = dst_w.max(32);
    let dst_h = dst_h.max(18);

    if let Some(sr_rgba) = crate::editor::timeline::decode_single_frame_via_source_reader(
        path, target_ms, dst_w, dst_h,
    ) {
        return Ok(sr_rgba);
    }

    if let Some(fast_rgba) = extract_mp4_single_keyframe_fast(path, target_ms, dst_w, dst_h) {
        return Ok(fast_rgba);
    }

    if target_ms > 0 {
        if let Some(sr_zero) = crate::editor::timeline::decode_single_frame_via_source_reader(
            path, 0, dst_w, dst_h,
        ) {
            return Ok(sr_zero);
        }
        if let Some(fast_zero) = extract_mp4_single_keyframe_fast(path, 0, dst_w, dst_h) {
            return Ok(fast_zero);
        }
    }

    Err("failed to decode video frame at playhead".to_string())
}

pub fn compute_pcm_energy_f32(buf: &[(f32, f32)]) -> f64 {
    let mut sum = 0.0f64;
    for &(l, r) in buf {
        if l.is_finite() {
            sum += (l as f64) * (l as f64);
        }
        if r.is_finite() {
            sum += (r as f64) * (r as f64);
        }
    }
    sum
}

pub fn mix_isolated_stem_buffers_f32(
    stems: &[(&str, &[(f32, f32)])],
    mix: &AudioStemMixConfig,
) -> Vec<(f32, f32)> {
    let mut max_len = 0usize;
    for &(_, buf) in stems {
        if buf.len() > max_len {
            max_len = buf.len();
        }
    }
    if max_len == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(max_len);
    for idx in 0..max_len {
        let mut acc_l = 0.0f32;
        let mut acc_r = 0.0f32;
        for &(stem_id, buf) in stems {
            let (en, gain) = mix.effective_stem_gain(stem_id);
            if en && gain > 0.001 {
                if let Some(&(l, r)) = buf.get(idx) {
                    acc_l += l * gain;
                    acc_r += r * gain;
                }
            }
        }
        let lim_l = crate::audio::engine::soft_limit_sample(acc_l);
        let lim_r = crate::audio::engine::soft_limit_sample(acc_r);
        out.push((lim_l, lim_r));
    }
    out
}

pub fn mix_isolated_stem_buffers_checked_f32(
    stems: &[(&str, &[(f32, f32)], bool)],
    master_fallback: Option<&[(f32, f32)]>,
    mix: &AudioStemMixConfig,
) -> Result<(Vec<(f32, f32)>, bool), String> {
    let mut any_unusable = false;
    for &(stem_id, buf, explicit_usable) in stems {
        let energy = compute_pcm_energy_f32(buf);
        let is_mic = stem_id.eq_ignore_ascii_case("mic") || stem_id.eq_ignore_ascii_case("microphone");
        let master_has_audio = master_fallback.map_or(false, |m| compute_pcm_energy_f32(m) > 1e-5);
        let usable = explicit_usable && (!master_has_audio || energy > 1e-6 || is_mic);
        if !usable {
            any_unusable = true;
            let (en, gain) = mix.effective_stem_gain(stem_id);
            let stem_modified = !en || (gain - 1.0).abs() >= 0.01 || mix.single_solo_role().is_some();
            if stem_modified && !mix.is_unmodified_full_mix() {
                return Err(format!(
                    "Cannot export modified audio stem '{stem_id}': stem is silent or unseparated in the source recording."
                ));
            }
        }
    }
    if any_unusable {
        if let Some(master_pcm) = master_fallback {
            let (en, master_gain) = mix.master_volume();
            if !en || master_gain <= 0.001 {
                return Ok((vec![(0.0, 0.0); master_pcm.len()], true));
            }
            let scaled = master_pcm
                .iter()
                .map(|&(l, r)| {
                    (
                        crate::audio::engine::soft_limit_sample(l * master_gain),
                        crate::audio::engine::soft_limit_sample(r * master_gain),
                    )
                })
                .collect();
            return Ok((scaled, true));
        }
    }
    let usable_refs: Vec<(&str, &[(f32, f32)])> = stems
        .iter()
        .filter(|&&(_, _, u)| u)
        .map(|&(id, buf, _)| (id, buf))
        .collect();
    Ok((mix_isolated_stem_buffers_f32(&usable_refs, mix), false))
}

pub(crate) fn preserve_exported_clip_sidecar(
    input_path: &Path,
    output_path: &Path,
    kept_stems_in_mux: bool,
    unseparated_reason: Option<String>,
) {
    let mut sidecar = crate::clips::metadata::load_clip_sidecar(input_path).unwrap_or_default();
    if let Some(reason) = unseparated_reason {
        sidecar.has_separated_stems = Some(false);
        sidecar.stems.clear();
        sidecar.stem_names = vec!["Master".to_string()];
        sidecar.stem_sample_rates = vec![48_000];
        sidecar.stem_fallback_reason = Some(reason);
    } else if !kept_stems_in_mux {
        sidecar.has_separated_stems = Some(false);
        sidecar.stems.clear();
        sidecar.stem_names = vec!["Master".to_string()];
        sidecar.stem_sample_rates = vec![48_000];
    }
    let _ = crate::clips::metadata::save_clip_sidecar(output_path, &sidecar);
}

pub(crate) fn build_remixed_audio_packets(
    demuxed: &DemuxedClip,
    start_ms: u64,
    end_ms: u64,
    mix_opt: Option<&AudioStemMixConfig>,
    mute_all: bool,
) -> (Vec<Arc<CompressedPacket>>, bool) {
    match try_build_remixed_audio_packets(demuxed, start_ms, end_ms, mix_opt, mute_all) {
        Ok((pkts, keep, _)) => (pkts, keep),
        Err(err) => {
            crate::recorder::diag::log_line("AUDIO_STEMS_WARN", &format!("export remix fallback: {err}"));
            let master_pkts = &demuxed.audio_tracks_packets[0].1;
            let mut out = Vec::new();
            for p in master_pkts {
                if p.pts_ms.saturating_add(22) < start_ms {
                    continue;
                }
                if p.pts_ms > end_ms.saturating_add(40) {
                    break;
                }
                out.push(Arc::new(CompressedPacket {
                    kind: PacketKind::Audio,
                    pts_ms: p.pts_ms,
                    pts: p.pts,
                    dts: p.dts,
                    duration: p.duration,
                    is_keyframe: true,
                    data: p.data.clone(),
                    stems: None,
                }));
            }
            (out, false)
        }
    }
}

pub(crate) fn try_build_remixed_audio_packets(
    demuxed: &DemuxedClip,
    start_ms: u64,
    end_ms: u64,
    mix_opt: Option<&AudioStemMixConfig>,
    mute_all: bool,
) -> Result<(Vec<Arc<CompressedPacket>>, bool, Option<String>), String> {
    if mute_all || demuxed.audio_tracks_packets.is_empty() {
        return Ok((Vec::new(), false, None));
    }
    let has_stems = demuxed.audio_tracks_packets.len() >= 2;
    if let Some(mix) = mix_opt {
        let explicitly_muted = if !mix.stem_gains.is_empty() {
            mix.is_all_muted()
        } else if !has_stems {
            mix.is_all_muted()
        } else {
            false
        };
        if explicitly_muted {
            return Ok((Vec::new(), false, None));
        }
    }

    let sidecar_opt = crate::clips::metadata::load_clip_sidecar(&demuxed.metadata.path);
    let sidecar_unseparated = sidecar_opt
        .as_ref()
        .map_or(false, |sc| sc.is_unseparated_fallback());
    let sidecar_reason = sidecar_opt.and_then(|sc| sc.stem_fallback_reason);

    let num_tracks = demuxed.audio_tracks_packets.len();
    let keep_stems = match mix_opt {
        Some(m) => m.keep_stem_tracks_in_output && has_stems && !sidecar_unseparated,
        None => has_stems && !sidecar_unseparated,
    };

    let copy_master_window = |keep_s: bool, reason: Option<String>| -> (Vec<Arc<CompressedPacket>>, bool, Option<String>) {
        let master_pkts = &demuxed.audio_tracks_packets[0].1;
        let mut out = Vec::new();
        for p in master_pkts {
            if p.pts_ms.saturating_add(22) < start_ms {
                continue;
            }
            if p.pts_ms > end_ms.saturating_add(40) {
                break;
            }
            out.push(Arc::new(CompressedPacket {
                kind: PacketKind::Audio,
                pts_ms: p.pts_ms,
                pts: p.pts,
                dts: p.dts,
                duration: p.duration,
                is_keyframe: true,
                data: p.data.clone(),
                stems: if keep_s { p.stems.clone() } else { None },
            }));
        }
        (out, keep_s, reason)
    };

    if let Some(mix) = mix_opt {
        if mix.is_unmodified_full_mix() && !has_stems {
            return Ok(copy_master_window(false, sidecar_reason));
        }

        if has_stems {
            let (ref master_meta, ref master_pkts) = demuxed.audio_tracks_packets[0];
            let window_indices: Vec<usize> = master_pkts
                .iter()
                .enumerate()
                .filter_map(|(idx, p)| {
                    if p.pts_ms.saturating_add(22) >= start_ms
                        && p.pts_ms <= end_ms.saturating_add(40)
                    {
                        Some(idx)
                    } else {
                        None
                    }
                })
                .collect();

            if !window_indices.is_empty() {
                let master_win_pkts: Vec<Arc<CompressedPacket>> = window_indices
                    .iter()
                    .map(|&i| master_pkts[i].clone())
                    .collect();
                let master_pcm = crate::editor::timeline::decode_aac_window_to_pcm_f32(
                    &master_win_pkts,
                    Some(master_meta),
                    Some(&demuxed.metadata.path),
                    0,
                    start_ms,
                    end_ms,
                )
                .unwrap_or_default();
                let master_energy = compute_pcm_energy_f32(&master_pcm);

                struct StemEvalEntry {
                    track_idx: usize,
                    resolved_key: String,
                    label: String,
                    canon_role: Option<String>,
                    en: bool,
                    gain: f32,
                    pcm: Vec<(f32, f32)>,
                    energy: f64,
                }

                let mut eval_stems: Vec<StemEvalEntry> = Vec::with_capacity(num_tracks.saturating_sub(1));
                let mut non_mic_energy_sum = 0.0f64;
                let mut mic_energy_sum = 0.0f64;
                let mut game_energy_opt: Option<f64> = None;

                for track_idx in 1..num_tracks {
                    let (ref meta, ref pkts) = demuxed.audio_tracks_packets[track_idx];
                    let stem_ord = track_idx.saturating_sub(1);
                    let idx_key = format!("__stem_idx_{stem_ord}");
                    let sc_entry = demuxed.metadata.stems.get(stem_ord);
                    let primary_key = sc_entry
                        .map(|s| s.id.trim().to_lowercase())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| meta.label.trim().to_lowercase());
                    let label_str = sc_entry
                        .map(|s| s.display_name.as_str())
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(meta.label.as_str())
                        .to_string();
                    let label_key = label_str.trim().to_lowercase();
                    let san_key = crate::clips::sanitize_stem_id(&label_str);
                    let parsed_role = AudioTrackRole::parse_str(&primary_key)
                        .or_else(|| AudioTrackRole::parse_str(&label_key));
                    let canon_role = match parsed_role {
                        Some(AudioTrackRole::Game) => Some("game".to_string()),
                        Some(AudioTrackRole::Discord) => Some("discord".to_string()),
                        Some(AudioTrackRole::Microphone) => Some("mic".to_string()),
                        Some(AudioTrackRole::OtherApps) => Some("other".to_string()),
                        _ => None,
                    };
                    let (resolved_key, (en, gain)) = if let Some(&pair) = mix.stem_gains.get(&primary_key) {
                        (primary_key, pair)
                    } else if let Some(&pair) = mix.stem_gains.get(&label_key) {
                        (label_key, pair)
                    } else if let Some(&pair) = mix.stem_gains.get(&san_key) {
                        (san_key, pair)
                    } else if let Some((rk, pair)) = canon_role
                        .as_ref()
                        .and_then(|rk| mix.stem_gains.get(rk).map(|&p| (rk.clone(), p)))
                    {
                        (rk, pair)
                    } else if let Some(&pair) = mix.stem_gains.get(&idx_key) {
                        (idx_key, pair)
                    } else if let Some(ref rk) = canon_role {
                        let pair = mix.effective_stem_gain(rk);
                        (rk.clone(), pair)
                    } else {
                        let pair = mix.effective_stem_gain(&primary_key);
                        (primary_key, pair)
                    };

                    let win_pkts: Vec<Arc<CompressedPacket>> = pkts
                        .iter()
                        .filter(|p| {
                            p.pts_ms.saturating_add(22) >= start_ms
                                && p.pts_ms <= end_ms.saturating_add(40)
                        })
                        .cloned()
                        .collect();
                    let pcm = crate::editor::timeline::decode_aac_window_to_pcm_f32(
                        &win_pkts,
                        Some(meta),
                        Some(&demuxed.metadata.path),
                        track_idx,
                        start_ms,
                        end_ms,
                    )
                    .unwrap_or_default();
                    let energy = compute_pcm_energy_f32(&pcm);
                    if canon_role.as_deref() == Some("mic") {
                        mic_energy_sum += energy;
                    } else {
                        non_mic_energy_sum += energy;
                    }
                    if canon_role.as_deref() == Some("game") && game_energy_opt.is_none() {
                        game_energy_opt = Some(energy);
                    }
                    eval_stems.push(StemEvalEntry {
                        track_idx,
                        resolved_key,
                        label: label_str,
                        canon_role,
                        en,
                        gain,
                        pcm,
                        energy,
                    });
                }

                if let Some(ge) = game_energy_opt {
                    if ge <= 1e-6 && master_energy > 1e-5 && !sidecar_unseparated {
                        let max_samples = master_pcm.len();
                        let mut derived_game = vec![(0.0f32, 0.0f32); max_samples];
                        for idx in 0..max_samples {
                            let (ml, mr) = master_pcm[idx];
                            let mut aux_l = 0.0f32;
                            let mut aux_r = 0.0f32;
                            for st in &eval_stems {
                                if st.canon_role.as_deref() != Some("game") {
                                    if let Some(&(sl, sr)) = st.pcm.get(idx) {
                                        aux_l += sl;
                                        aux_r += sr;
                                    }
                                }
                            }
                            derived_game[idx] = (
                                (ml - aux_l).clamp(-1.0, 1.0),
                                (mr - aux_r).clamp(-1.0, 1.0),
                            );
                        }
                        let derived_e = compute_pcm_energy_f32(&derived_game);
                        if let Some(g_st) = eval_stems
                            .iter_mut()
                            .find(|s| s.canon_role.as_deref() == Some("game"))
                        {
                            g_st.pcm = derived_game;
                            g_st.energy = derived_e;
                            non_mic_energy_sum += derived_e;
                        }
                    }
                }
                let master_non_mic_energy = (master_energy - mic_energy_sum).max(0.0);
                let all_non_mic_silent =
                    master_energy > 1e-5 && non_mic_energy_sum <= 1e-6 && master_non_mic_energy > 1e-5;
                let clip_stems_unusable = sidecar_unseparated || all_non_mic_silent;

                if clip_stems_unusable {
                    let user_modified_per_app = !mix.is_unmodified_full_mix() && {
                        let mut modified_app = false;
                        for st in &eval_stems {
                            let is_unusable_track = sidecar_unseparated
                                || st.canon_role.as_deref() != Some("mic")
                                || st.energy <= 1e-6;
                            let modified = !st.en
                                || (st.gain - 1.0).abs() >= 0.01
                                || mix.single_solo_role().is_some();
                            if is_unusable_track && modified {
                                modified_app = true;
                                break;
                            }
                        }
                        modified_app
                    };
                    if user_modified_per_app {
                        let reason_detail = sidecar_reason.unwrap_or_else(|| {
                            "isolated stem tracks are digital silence while audio is baked into Master".to_string()
                        });
                        let err_msg = format!(
                            "Cannot export modified per-application audio stems: {reason_detail}."
                        );
                        crate::recorder::diag::log_line("AUDIO_STEMS_WARN", &err_msg);
                        return Err(err_msg);
                    }
                    let fallback_reason = sidecar_reason.or_else(|| {
                        Some("unseparated: isolated stems were silent; exported Master audio track".to_string())
                    });
                    crate::recorder::diag::log_line(
                        "AUDIO_STEMS_WARN",
                        &format!(
                            "export falling back to Master track for '{}' because stems are unseparated/silent and unmodified",
                            demuxed.metadata.path.display()
                        ),
                    );
                    return Ok(copy_master_window(false, fallback_reason));
                }

                let single_active_track_idx =
                    if let Some((solo_role, solo_gain)) = mix.single_solo_role() {
                        if (solo_gain - 1.0).abs() < 0.01 {
                            demuxed
                                .audio_tracks_packets
                                .iter()
                                .position(|(meta, _)| meta.role == solo_role)
                                .or_else(|| {
                                    let legacy_idx = match solo_role {
                                        AudioTrackRole::MasterMix => 0,
                                        AudioTrackRole::Game => 1,
                                        AudioTrackRole::Discord => 2,
                                        AudioTrackRole::Microphone => 3,
                                        AudioTrackRole::OtherApps => 4,
                                    };
                                    if legacy_idx < num_tracks {
                                        Some(legacy_idx)
                                    } else {
                                        None
                                    }
                                })
                        } else {
                            None
                        }
                    } else if !mix.stem_gains.is_empty() {
                        let mut active_id = None;
                        let mut active_gain = 1.0f32;
                        let mut count = 0;
                        for (id, &(en, g)) in &mix.stem_gains {
                            if en && g > 0.001 {
                                count += 1;
                                active_id = Some(id.clone());
                                active_gain = g;
                            }
                        }
                        if count == 1 && (active_gain - 1.0).abs() < 0.01 {
                            active_id.and_then(|id| {
                                demuxed.audio_tracks_packets.iter().enumerate().position(
                                    |(t_idx, (meta, _))| {
                                        let sidecar_match = t_idx > 0
                                            && demuxed
                                                .metadata
                                                .stems
                                                .get(t_idx - 1)
                                                .map(|s| s.id.eq_ignore_ascii_case(&id))
                                                .unwrap_or(false);
                                        sidecar_match
                                            || meta.label.eq_ignore_ascii_case(&id)
                                            || meta.role.short_suffix().eq_ignore_ascii_case(&id)
                                    },
                                )
                            })
                        } else {
                            None
                        }
                    } else {
                        None
                    };

                if let Some(track_idx) = single_active_track_idx {
                    if let Some(st_eval) = eval_stems.iter().find(|s| s.track_idx == track_idx) {
                        if master_energy > 1e-5 && st_eval.energy <= 1e-6 && st_eval.canon_role.as_deref() != Some("mic") {
                            return Err(format!(
                                "Cannot solo or isolate stem '{}': track is silent in source recording.",
                                st_eval.label
                            ));
                        }
                    }
                    if let Some((_, ref track_pkts)) = demuxed.audio_tracks_packets.get(track_idx) {
                        let mut out = Vec::new();
                        for (idx, p) in track_pkts.iter().enumerate() {
                            if p.pts_ms.saturating_add(22) < start_ms {
                                continue;
                            }
                            if p.pts_ms > end_ms.saturating_add(40) {
                                break;
                            }
                            let stems_clone = if keep_stems {
                                master_pkts.get(idx).and_then(|mp| mp.stems.clone())
                            } else {
                                None
                            };
                            out.push(Arc::new(CompressedPacket {
                                kind: PacketKind::Audio,
                                pts_ms: p.pts_ms,
                                pts: p.pts,
                                dts: p.dts,
                                duration: p.duration,
                                is_keyframe: true,
                                data: p.data.clone(),
                                stems: stems_clone,
                            }));
                        }
                        return Ok((out, keep_stems, None));
                    }
                }

                let mut decoded_stems: Vec<(String, Vec<(f32, f32)>)> = Vec::new();
                for st in eval_stems {
                    if st.en && st.gain > 0.001 && !st.pcm.is_empty() {
                        decoded_stems.push((st.resolved_key, st.pcm));
                    }
                }

                let stem_refs: Vec<(&str, &[(f32, f32)])> = decoded_stems
                    .iter()
                    .map(|(id, pcm)| (id.as_str(), pcm.as_slice()))
                    .collect();

                let mixed_pcm = mix_isolated_stem_buffers_f32(&stem_refs, mix);
                let mixed_energy = compute_pcm_energy_f32(&mixed_pcm);
                let (game_en, game_gain) = mix.effective_stem_gain("game");
                if game_en
                    && game_gain > 0.01
                    && game_energy_opt.unwrap_or(0.0) > 1e-5
                    && mixed_energy <= 1e-6
                {
                    return Err(
                        "Export aborted: audio remix produced a silent game track despite audible source game audio."
                            .to_string(),
                    );
                }

                if !mixed_pcm.is_empty() {
                    let encoded_packets = crate::audio::encode_pcm_f32_to_aac_packets(
                        &mixed_pcm,
                        192,
                        window_indices.len(),
                    );
                    let mut out = Vec::with_capacity(window_indices.len());
                    for (out_i, &src_idx) in window_indices.iter().enumerate() {
                        let p = &master_pkts[src_idx];
                        let encoded_bytes = encoded_packets
                            .get(out_i)
                            .cloned()
                            .unwrap_or_else(|| build_silent_aac_packet(192));
                        out.push(Arc::new(CompressedPacket {
                            kind: PacketKind::Audio,
                            pts_ms: p.pts_ms,
                            pts: p.pts,
                            dts: p.dts,
                            duration: p.duration,
                            is_keyframe: true,
                            data: encoded_bytes,
                            stems: if keep_stems { p.stems.clone() } else { None },
                        }));
                    }
                    if !out.is_empty() {
                        return Ok((out, keep_stems, None));
                    }
                }
            }
        } else {
            let (ref meta, ref master_pkts) = demuxed.audio_tracks_packets[0];
            let (vol_en, vol_gain) = mix.effective_stem_gain("volume");
            let eff_gain = if !vol_en || !mix.game_enabled {
                0.0
            } else if (vol_gain - 1.0).abs() >= 0.01 {
                vol_gain
            } else {
                mix.game_gain
            };
            if (eff_gain - 1.0).abs() >= 0.01 {
                let win_pkts: Vec<Arc<CompressedPacket>> = master_pkts
                    .iter()
                    .filter(|p| {
                        p.pts_ms.saturating_add(22) >= start_ms
                            && p.pts_ms <= end_ms.saturating_add(40)
                    })
                    .cloned()
                    .collect();
                if let Ok(pcm) = crate::editor::timeline::decode_aac_window_to_pcm_f32(
                    &win_pkts,
                    Some(meta),
                    Some(&demuxed.metadata.path),
                    0,
                    start_ms,
                    end_ms,
                ) {
                    if !pcm.is_empty() {
                        let scaled: Vec<(f32, f32)> = pcm
                            .into_iter()
                            .map(|(l, r)| {
                                (
                                    crate::audio::engine::soft_limit_sample(l * eff_gain),
                                    crate::audio::engine::soft_limit_sample(r * eff_gain),
                                )
                            })
                            .collect();
                        let encoded_packets = crate::audio::encode_pcm_f32_to_aac_packets(
                            &scaled,
                            128,
                            win_pkts.len(),
                        );
                        let mut out = Vec::with_capacity(win_pkts.len());
                        for (i, p) in win_pkts.iter().enumerate() {
                            let encoded_bytes = encoded_packets
                                .get(i)
                                .cloned()
                                .unwrap_or_else(|| build_silent_aac_packet(128));
                            out.push(Arc::new(CompressedPacket {
                                kind: PacketKind::Audio,
                                pts_ms: p.pts_ms,
                                pts: p.pts,
                                dts: p.dts,
                                duration: p.duration,
                                is_keyframe: true,
                                data: encoded_bytes,
                                stems: None,
                            }));
                        }
                        if !out.is_empty() {
                            return Ok((out, false, sidecar_reason));
                        }
                    }
                }
            }
        }
    } else if has_stems && sidecar_unseparated {
        return Ok(copy_master_window(false, sidecar_reason));
    }

    Ok(copy_master_window(keep_stems, sidecar_reason))
}

pub(crate) fn locate_ffmpeg_binary() -> Option<PathBuf> {
    None
}

pub(crate) fn try_ffmpeg_edit_job(
    _ffmpeg_bin: &Path,
    _job: &EditJob,
    _meta: &ClipMetadata,
    _dst_w: u32,
    _dst_h: u32,
    _dst_fps: u32,
    _video_kbps: u32,
    _temp_output: &Path,
) -> Result<String, String> {
    Err("native Media Foundation pipeline active".to_string())
}

pub(crate) fn avcc_to_annex_b(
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

struct AxisMap {
    spans: Vec<(usize, usize)>,
    bilinear: Vec<(usize, usize, u32, u32)>,
    downscale: bool,
}

impl AxisMap {
    fn new(offset: usize, src_len: usize, dst_len: usize) -> Self {
        let safe_src = src_len.max(1);
        let safe_dst = dst_len.max(1);
        let downscale = safe_src > safe_dst;
        if downscale {
            let mut spans = Vec::with_capacity(safe_dst);
            for d in 0..safe_dst {
                let s0 = (d * safe_src) / safe_dst;
                let s1 = (((d + 1) * safe_src + safe_dst - 1) / safe_dst).clamp(s0 + 1, safe_src);
                spans.push((offset + s0, offset + s1));
            }
            Self {
                spans,
                bilinear: Vec::new(),
                downscale: true,
            }
        } else {
            let mut bilinear = Vec::with_capacity(safe_dst);
            for d in 0..safe_dst {
                let pos_256 =
                    ((((2 * d + 1) * safe_src * 128) / safe_dst) as isize - 128).max(0) as usize;
                let i0 = (pos_256 >> 8).min(safe_src - 1);
                let i1 = (i0 + 1).min(safe_src - 1);
                let w1 = (pos_256 & 0xFF) as u32;
                let w0 = 256 - w1;
                bilinear.push((offset + i0, offset + i1, w0, w1));
            }
            Self {
                spans: Vec::new(),
                bilinear,
                downscale: false,
            }
        }
    }
}

pub(crate) fn i420_to_scaled_nv12(
    y_plane: &[u8],
    u_plane: &[u8],
    v_plane: &[u8],
    crop_x: usize,
    crop_y: usize,
    crop_w: usize,
    crop_h: usize,
    y_stride: usize,
    u_stride: usize,
    v_stride: usize,
    dst_w: usize,
    dst_h: usize,
    x_axis_y: &AxisMap,
    y_axis_y: &AxisMap,
    x_axis_uv: &AxisMap,
    y_axis_uv: &AxisMap,
    dst_nv12: &mut [u8],
) {
    let dst_uv_base = dst_w * dst_h;
    if crop_w == dst_w && crop_h == dst_h {
        for y in 0..dst_h {
            let sy = crop_y + y;
            let s_start = sy * y_stride + crop_x;
            let s_end = s_start + dst_w;
            let d_start = y * dst_w;
            if s_end <= y_plane.len() && d_start + dst_w <= dst_nv12.len() {
                dst_nv12[d_start..d_start + dst_w].copy_from_slice(&y_plane[s_start..s_end]);
            }
        }
        let crop_uv_x = crop_x / 2;
        let crop_uv_y = crop_y / 2;
        let dst_uv_w = dst_w / 2;
        let dst_uv_h = dst_h / 2;
        for y in 0..dst_uv_h {
            let u_row = (crop_uv_y + y) * u_stride + crop_uv_x;
            let v_row = (crop_uv_y + y) * v_stride + crop_uv_x;
            let d_row = dst_uv_base + y * dst_w;
            if u_row + dst_uv_w <= u_plane.len()
                && v_row + dst_uv_w <= v_plane.len()
                && d_row + dst_w <= dst_nv12.len()
            {
                let u_slice = &u_plane[u_row..u_row + dst_uv_w];
                let v_slice = &v_plane[v_row..v_row + dst_uv_w];
                let d_slice = &mut dst_nv12[d_row..d_row + dst_w];
                for i in 0..dst_uv_w {
                    d_slice[i * 2] = u_slice[i];
                    d_slice[i * 2 + 1] = v_slice[i];
                }
            }
        }
        return;
    }

    let max_y_idx = y_plane.len().saturating_sub(1);
    for dy in 0..dst_h {
        let d_row = dy * dst_w;
        if y_axis_y.downscale {
            let (sy0, sy1) = y_axis_y.spans[dy];
            let row_cnt = (sy1 - sy0) as u32;
            if x_axis_y.downscale {
                for (dx, &(sx0, sx1)) in x_axis_y.spans.iter().enumerate() {
                    let count = row_cnt * ((sx1 - sx0) as u32);
                    let mut sum = 0u32;
                    for sy in sy0..sy1 {
                        let base = sy * y_stride;
                        for sx in sx0..sx1 {
                            sum += y_plane[(base + sx).min(max_y_idx)] as u32;
                        }
                    }
                    dst_nv12[d_row + dx] = ((sum + (count >> 1)) / count) as u8;
                }
            } else {
                for (dx, &(sx0, sx1, wx0, wx1)) in x_axis_y.bilinear.iter().enumerate() {
                    let mut sum = 0u32;
                    for sy in sy0..sy1 {
                        let base = sy * y_stride;
                        let p0 = y_plane[(base + sx0).min(max_y_idx)] as u32;
                        let p1 = y_plane[(base + sx1).min(max_y_idx)] as u32;
                        sum += p0 * wx0 + p1 * wx1;
                    }
                    let denom = row_cnt * 256;
                    dst_nv12[d_row + dx] = ((sum + (denom >> 1)) / denom) as u8;
                }
            }
        } else {
            let (sy0, sy1, wy0, wy1) = y_axis_y.bilinear[dy];
            let base0 = sy0 * y_stride;
            let base1 = sy1 * y_stride;
            if x_axis_y.downscale {
                for (dx, &(sx0, sx1)) in x_axis_y.spans.iter().enumerate() {
                    let col_cnt = (sx1 - sx0) as u32;
                    let mut sum0 = 0u32;
                    let mut sum1 = 0u32;
                    for sx in sx0..sx1 {
                        sum0 += y_plane[(base0 + sx).min(max_y_idx)] as u32;
                        sum1 += y_plane[(base1 + sx).min(max_y_idx)] as u32;
                    }
                    let val = (sum0 * wy0 + sum1 * wy1 + (col_cnt * 128)) / (col_cnt * 256);
                    dst_nv12[d_row + dx] = val as u8;
                }
            } else {
                for (dx, &(sx0, sx1, wx0, wx1)) in x_axis_y.bilinear.iter().enumerate() {
                    let p00 = y_plane[(base0 + sx0).min(max_y_idx)] as u32;
                    let p01 = y_plane[(base0 + sx1).min(max_y_idx)] as u32;
                    let p10 = y_plane[(base1 + sx0).min(max_y_idx)] as u32;
                    let p11 = y_plane[(base1 + sx1).min(max_y_idx)] as u32;
                    let r0 = p00 * wx0 + p01 * wx1;
                    let r1 = p10 * wx0 + p11 * wx1;
                    let val = (r0 * wy0 + r1 * wy1 + 32768) >> 16;
                    dst_nv12[d_row + dx] = val as u8;
                }
            }
        }
    }

    let max_u_idx = u_plane.len().saturating_sub(1);
    let max_v_idx = v_plane.len().saturating_sub(1);
    let dst_uv_h = (dst_h / 2).max(1);
    for dy in 0..dst_uv_h {
        let d_row = dst_uv_base + dy * dst_w;
        if y_axis_uv.downscale {
            let (sy0, sy1) = y_axis_uv.spans[dy];
            let row_cnt = (sy1 - sy0) as u32;
            if x_axis_uv.downscale {
                for (uv_dx, &(sx0, sx1)) in x_axis_uv.spans.iter().enumerate() {
                    let count = row_cnt * ((sx1 - sx0) as u32);
                    let mut sum_u = 0u32;
                    let mut sum_v = 0u32;
                    for sy in sy0..sy1 {
                        let u_base = sy * u_stride;
                        let v_base = sy * v_stride;
                        for sx in sx0..sx1 {
                            sum_u += u_plane[(u_base + sx).min(max_u_idx)] as u32;
                            sum_v += v_plane[(v_base + sx).min(max_v_idx)] as u32;
                        }
                    }
                    let dx = uv_dx * 2;
                    dst_nv12[d_row + dx] = ((sum_u + (count >> 1)) / count) as u8;
                    dst_nv12[d_row + dx + 1] = ((sum_v + (count >> 1)) / count) as u8;
                }
            } else {
                for (uv_dx, &(sx0, sx1, wx0, wx1)) in x_axis_uv.bilinear.iter().enumerate() {
                    let mut sum_u = 0u32;
                    let mut sum_v = 0u32;
                    for sy in sy0..sy1 {
                        let u_base = sy * u_stride;
                        let v_base = sy * v_stride;
                        sum_u += (u_plane[(u_base + sx0).min(max_u_idx)] as u32) * wx0
                            + (u_plane[(u_base + sx1).min(max_u_idx)] as u32) * wx1;
                        sum_v += (v_plane[(v_base + sx0).min(max_v_idx)] as u32) * wx0
                            + (v_plane[(v_base + sx1).min(max_v_idx)] as u32) * wx1;
                    }
                    let denom = row_cnt * 256;
                    let dx = uv_dx * 2;
                    dst_nv12[d_row + dx] = ((sum_u + (denom >> 1)) / denom) as u8;
                    dst_nv12[d_row + dx + 1] = ((sum_v + (denom >> 1)) / denom) as u8;
                }
            }
        } else {
            let (sy0, sy1, wy0, wy1) = y_axis_uv.bilinear[dy];
            let u_base0 = sy0 * u_stride;
            let u_base1 = sy1 * u_stride;
            let v_base0 = sy0 * v_stride;
            let v_base1 = sy1 * v_stride;
            if x_axis_uv.downscale {
                for (uv_dx, &(sx0, sx1)) in x_axis_uv.spans.iter().enumerate() {
                    let col_cnt = (sx1 - sx0) as u32;
                    let mut sum_u0 = 0u32;
                    let mut sum_u1 = 0u32;
                    let mut sum_v0 = 0u32;
                    let mut sum_v1 = 0u32;
                    for sx in sx0..sx1 {
                        sum_u0 += u_plane[(u_base0 + sx).min(max_u_idx)] as u32;
                        sum_u1 += u_plane[(u_base1 + sx).min(max_u_idx)] as u32;
                        sum_v0 += v_plane[(v_base0 + sx).min(max_v_idx)] as u32;
                        sum_v1 += v_plane[(v_base1 + sx).min(max_v_idx)] as u32;
                    }
                    let dx = uv_dx * 2;
                    dst_nv12[d_row + dx] =
                        ((sum_u0 * wy0 + sum_u1 * wy1 + col_cnt * 128) / (col_cnt * 256)) as u8;
                    dst_nv12[d_row + dx + 1] =
                        ((sum_v0 * wy0 + sum_v1 * wy1 + col_cnt * 128) / (col_cnt * 256)) as u8;
                }
            } else {
                for (uv_dx, &(sx0, sx1, wx0, wx1)) in x_axis_uv.bilinear.iter().enumerate() {
                    let u00 = u_plane[(u_base0 + sx0).min(max_u_idx)] as u32;
                    let u01 = u_plane[(u_base0 + sx1).min(max_u_idx)] as u32;
                    let u10 = u_plane[(u_base1 + sx0).min(max_u_idx)] as u32;
                    let u11 = u_plane[(u_base1 + sx1).min(max_u_idx)] as u32;
                    let v00 = v_plane[(v_base0 + sx0).min(max_v_idx)] as u32;
                    let v01 = v_plane[(v_base0 + sx1).min(max_v_idx)] as u32;
                    let v10 = v_plane[(v_base1 + sx0).min(max_v_idx)] as u32;
                    let v11 = v_plane[(v_base1 + sx1).min(max_v_idx)] as u32;
                    let ur0 = u00 * wx0 + u01 * wx1;
                    let ur1 = u10 * wx0 + u11 * wx1;
                    let vr0 = v00 * wx0 + v01 * wx1;
                    let vr1 = v10 * wx0 + v11 * wx1;
                    let dx = uv_dx * 2;
                    dst_nv12[d_row + dx] = ((ur0 * wy0 + ur1 * wy1 + 32768) >> 16) as u8;
                    dst_nv12[d_row + dx + 1] = ((vr0 * wy0 + vr1 * wy1 + 32768) >> 16) as u8;
                }
            }
        }
    }
}

#[cfg(windows)]
fn resolve_nv12_layout(
    raw_len: usize,
    dec_w: u32,
    dec_h: u32,
    dec_stride: u32,
    active_w: u32,
    active_h: u32,
) -> (usize, usize) {
    let cand_strides = [
        dec_stride as usize,
        dec_w as usize,
        active_w as usize,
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
    for &s in &cand_strides {
        if s == 0 {
            continue;
        }
        for &h in &cand_heights {
            if h == 0 {
                continue;
            }
            if (s * h * 3) / 2 == raw_len {
                return (s, h);
            }
        }
    }
    let fallback_stride = (dec_stride.max(dec_w).max(active_w) as usize).max(2);
    let inferred_h = (raw_len * 2) / (fallback_stride * 3);
    let fallback_h = if inferred_h >= active_h as usize {
        inferred_h
    } else {
        (dec_h.max(active_h) as usize).max(2)
    };
    (fallback_stride, fallback_h)
}

#[cfg(windows)]
pub(crate) fn nv12_to_scaled_nv12(
    raw_nv12: &[u8],
    y_stride: usize,
    buf_h: usize,
    crop_x: usize,
    crop_y: usize,
    crop_w: usize,
    crop_h: usize,
    dst_w: usize,
    dst_h: usize,
    x_axis_y: &AxisMap,
    y_axis_y: &AxisMap,
    x_axis_uv: &AxisMap,
    y_axis_uv: &AxisMap,
    dst_nv12: &mut [u8],
) -> bool {
    let uv_base = y_stride * buf_h;
    if crop_w == 0 || crop_h == 0 || uv_base + y_stride * ((crop_y + crop_h) / 2) > raw_nv12.len()
    {
        return false;
    }
    let dst_uv_base = dst_w * dst_h;
    if crop_w == dst_w && crop_h == dst_h {
        for y in 0..dst_h {
            let s_start = (crop_y + y) * y_stride + crop_x;
            let d_start = y * dst_w;
            dst_nv12[d_start..d_start + dst_w].copy_from_slice(&raw_nv12[s_start..s_start + dst_w]);
        }
        let crop_uv_y = crop_y / 2;
        let dst_uv_h = dst_h / 2;
        for y in 0..dst_uv_h {
            let s_start = uv_base + (crop_uv_y + y) * y_stride + crop_x;
            let d_start = dst_uv_base + y * dst_w;
            dst_nv12[d_start..d_start + dst_w].copy_from_slice(&raw_nv12[s_start..s_start + dst_w]);
        }
        return true;
    }

    let max_y_idx = uv_base.saturating_sub(1);
    for dy in 0..dst_h {
        let d_row = dy * dst_w;
        if y_axis_y.downscale {
            let (sy0, sy1) = y_axis_y.spans[dy];
            let row_cnt = (sy1 - sy0) as u32;
            if x_axis_y.downscale {
                for (dx, &(sx0, sx1)) in x_axis_y.spans.iter().enumerate() {
                    let count = row_cnt * ((sx1 - sx0) as u32);
                    let mut sum = 0u32;
                    for sy in sy0..sy1 {
                        let base = sy * y_stride;
                        for sx in sx0..sx1 {
                            sum += raw_nv12[(base + sx).min(max_y_idx)] as u32;
                        }
                    }
                    dst_nv12[d_row + dx] = ((sum + (count >> 1)) / count) as u8;
                }
            } else {
                for (dx, &(sx0, sx1, wx0, wx1)) in x_axis_y.bilinear.iter().enumerate() {
                    let mut sum = 0u32;
                    for sy in sy0..sy1 {
                        let base = sy * y_stride;
                        let p0 = raw_nv12[(base + sx0).min(max_y_idx)] as u32;
                        let p1 = raw_nv12[(base + sx1).min(max_y_idx)] as u32;
                        sum += p0 * wx0 + p1 * wx1;
                    }
                    let denom = row_cnt * 256;
                    dst_nv12[d_row + dx] = ((sum + (denom >> 1)) / denom) as u8;
                }
            }
        } else {
            let (sy0, sy1, wy0, wy1) = y_axis_y.bilinear[dy];
            let base0 = sy0 * y_stride;
            let base1 = sy1 * y_stride;
            if x_axis_y.downscale {
                for (dx, &(sx0, sx1)) in x_axis_y.spans.iter().enumerate() {
                    let col_cnt = (sx1 - sx0) as u32;
                    let mut sum0 = 0u32;
                    let mut sum1 = 0u32;
                    for sx in sx0..sx1 {
                        sum0 += raw_nv12[(base0 + sx).min(max_y_idx)] as u32;
                        sum1 += raw_nv12[(base1 + sx).min(max_y_idx)] as u32;
                    }
                    let val = (sum0 * wy0 + sum1 * wy1 + (col_cnt * 128)) / (col_cnt * 256);
                    dst_nv12[d_row + dx] = val as u8;
                }
            } else {
                for (dx, &(sx0, sx1, wx0, wx1)) in x_axis_y.bilinear.iter().enumerate() {
                    let p00 = raw_nv12[(base0 + sx0).min(max_y_idx)] as u32;
                    let p01 = raw_nv12[(base0 + sx1).min(max_y_idx)] as u32;
                    let p10 = raw_nv12[(base1 + sx0).min(max_y_idx)] as u32;
                    let p11 = raw_nv12[(base1 + sx1).min(max_y_idx)] as u32;
                    let r0 = p00 * wx0 + p01 * wx1;
                    let r1 = p10 * wx0 + p11 * wx1;
                    let val = (r0 * wy0 + r1 * wy1 + 32768) >> 16;
                    dst_nv12[d_row + dx] = val as u8;
                }
            }
        }
    }

    let max_uv_idx = raw_nv12.len().saturating_sub(2);
    let dst_uv_h = (dst_h / 2).max(1);
    for dy in 0..dst_uv_h {
        let d_row = dst_uv_base + dy * dst_w;
        if y_axis_uv.downscale {
            let (sy0, sy1) = y_axis_uv.spans[dy];
            let row_cnt = (sy1 - sy0) as u32;
            if x_axis_uv.downscale {
                for (uv_dx, &(sx0, sx1)) in x_axis_uv.spans.iter().enumerate() {
                    let count = row_cnt * ((sx1 - sx0) as u32);
                    let mut sum_u = 0u32;
                    let mut sum_v = 0u32;
                    for sy in sy0..sy1 {
                        let base = uv_base + sy * y_stride;
                        for sx in sx0..sx1 {
                            let off = (base + sx * 2).min(max_uv_idx);
                            sum_u += raw_nv12[off] as u32;
                            sum_v += raw_nv12[off + 1] as u32;
                        }
                    }
                    let dx = uv_dx * 2;
                    dst_nv12[d_row + dx] = ((sum_u + (count >> 1)) / count) as u8;
                    dst_nv12[d_row + dx + 1] = ((sum_v + (count >> 1)) / count) as u8;
                }
            } else {
                for (uv_dx, &(sx0, sx1, wx0, wx1)) in x_axis_uv.bilinear.iter().enumerate() {
                    let mut sum_u = 0u32;
                    let mut sum_v = 0u32;
                    for sy in sy0..sy1 {
                        let base = uv_base + sy * y_stride;
                        let off0 = (base + sx0 * 2).min(max_uv_idx);
                        let off1 = (base + sx1 * 2).min(max_uv_idx);
                        sum_u += (raw_nv12[off0] as u32) * wx0 + (raw_nv12[off1] as u32) * wx1;
                        sum_v +=
                            (raw_nv12[off0 + 1] as u32) * wx0 + (raw_nv12[off1 + 1] as u32) * wx1;
                    }
                    let denom = row_cnt * 256;
                    let dx = uv_dx * 2;
                    dst_nv12[d_row + dx] = ((sum_u + (denom >> 1)) / denom) as u8;
                    dst_nv12[d_row + dx + 1] = ((sum_v + (denom >> 1)) / denom) as u8;
                }
            }
        } else {
            let (sy0, sy1, wy0, wy1) = y_axis_uv.bilinear[dy];
            let base0 = uv_base + sy0 * y_stride;
            let base1 = uv_base + sy1 * y_stride;
            if x_axis_uv.downscale {
                for (uv_dx, &(sx0, sx1)) in x_axis_uv.spans.iter().enumerate() {
                    let col_cnt = (sx1 - sx0) as u32;
                    let mut sum_u0 = 0u32;
                    let mut sum_u1 = 0u32;
                    let mut sum_v0 = 0u32;
                    let mut sum_v1 = 0u32;
                    for sx in sx0..sx1 {
                        let off0 = (base0 + sx * 2).min(max_uv_idx);
                        let off1 = (base1 + sx * 2).min(max_uv_idx);
                        sum_u0 += raw_nv12[off0] as u32;
                        sum_u1 += raw_nv12[off1] as u32;
                        sum_v0 += raw_nv12[off0 + 1] as u32;
                        sum_v1 += raw_nv12[off1 + 1] as u32;
                    }
                    let dx = uv_dx * 2;
                    dst_nv12[d_row + dx] =
                        ((sum_u0 * wy0 + sum_u1 * wy1 + col_cnt * 128) / (col_cnt * 256)) as u8;
                    dst_nv12[d_row + dx + 1] =
                        ((sum_v0 * wy0 + sum_v1 * wy1 + col_cnt * 128) / (col_cnt * 256)) as u8;
                }
            } else {
                for (uv_dx, &(sx0, sx1, wx0, wx1)) in x_axis_uv.bilinear.iter().enumerate() {
                    let off00 = (base0 + sx0 * 2).min(max_uv_idx);
                    let off01 = (base0 + sx1 * 2).min(max_uv_idx);
                    let off10 = (base1 + sx0 * 2).min(max_uv_idx);
                    let off11 = (base1 + sx1 * 2).min(max_uv_idx);
                    let u00 = raw_nv12[off00] as u32;
                    let u01 = raw_nv12[off01] as u32;
                    let u10 = raw_nv12[off10] as u32;
                    let u11 = raw_nv12[off11] as u32;
                    let v00 = raw_nv12[off00 + 1] as u32;
                    let v01 = raw_nv12[off01 + 1] as u32;
                    let v10 = raw_nv12[off10 + 1] as u32;
                    let v11 = raw_nv12[off11 + 1] as u32;
                    let ur0 = u00 * wx0 + u01 * wx1;
                    let ur1 = u10 * wx0 + u11 * wx1;
                    let vr0 = v00 * wx0 + v01 * wx1;
                    let vr1 = v10 * wx0 + v11 * wx1;
                    let dx = uv_dx * 2;
                    dst_nv12[d_row + dx] = ((ur0 * wy0 + ur1 * wy1 + 32768) >> 16) as u8;
                    dst_nv12[d_row + dx + 1] = ((vr0 * wy0 + vr1 * wy1 + 32768) >> 16) as u8;
                }
            }
        }
    }
    true
}

#[cfg(windows)]
pub(crate) fn reencode_video_native_mft(
    video_packets: &[Arc<CompressedPacket>],
    src_w: u32,
    _src_h: u32,
    sps: &[u8],
    pps: &[u8],
    start_ms: u64,
    end_ms: u64,
    dst_w: u32,
    dst_h: u32,
    dst_fps: u32,
    video_bitrate_bps: u32,
    crop_rect: Option<CropRect>,
) -> Result<(Vec<Arc<CompressedPacket>>, CodecContextInfo, String), String> {
    reencode_video_native_mft_with_mode(
        video_packets,
        src_w,
        _src_h,
        sps,
        pps,
        start_ms,
        end_ms,
        dst_w,
        dst_h,
        dst_fps,
        video_bitrate_bps,
        crop_rect,
        false,
    )
}

#[cfg(windows)]
pub(crate) fn reencode_video_native_mft_with_mode(
    video_packets: &[Arc<CompressedPacket>],
    src_w: u32,
    _src_h: u32,
    sps: &[u8],
    pps: &[u8],
    start_ms: u64,
    end_ms: u64,
    dst_w: u32,
    dst_h: u32,
    dst_fps: u32,
    video_bitrate_bps: u32,
    crop_rect: Option<CropRect>,
    force_software: bool,
) -> Result<(Vec<Arc<CompressedPacket>>, CodecContextInfo, String), String> {
    let dur_span_ms = end_ms.saturating_sub(start_ms).max(1000);
    let out_ring = RingBuffer::new_with_capacities(
        Duration::from_millis(dur_span_ms + 10_000),
        video_packets.len().max(128),
        64,
    );
    let out_codec_info: Arc<Mutex<Option<CodecContextInfo>>> = Arc::new(Mutex::new(None));

    let mut encoder = crate::recorder::capture::HardwareH264Encoder::new_offline_opt(
        dst_w,
        dst_h,
        dst_fps,
        video_bitrate_bps,
        (dst_fps * 2).max(30),
        start_ms,
        &out_codec_info,
        force_software,
    )?;

    let backend_label = format!("NativeMFT ({:?})", encoder.backend_kind);
    let (crop_x, crop_y, crop_w, crop_h) = if let Some(c) = crop_rect.filter(|c| c.is_cropped()) {
        let (cx, cy, cw, ch) = c.resolve_pixel_bounds(src_w, _src_h);
        (cx as usize, cy as usize, cw as usize, ch as usize)
    } else if dst_w < dst_h && src_w > _src_h {
        let cw = ((_src_h as u64 * dst_w as u64) / dst_h.max(1) as u64) as usize;
        let cw_even = (cw.clamp(64, src_w as usize)) & !1;
        let cx = ((src_w as usize).saturating_sub(cw_even) / 2) & !1;
        (cx, 0usize, cw_even.max(2), _src_h.max(2) as usize)
    } else {
        (0usize, 0usize, src_w.max(2) as usize, _src_h.max(2) as usize)
    };

    let frame_bytes = ((dst_w * dst_h * 3) / 2) as usize;
    let mut prev_nv12 = vec![0u8; frame_bytes];
    let mut cur_nv12 = vec![0u8; frame_bytes];
    let mut annex_b_buf = Vec::with_capacity(256 * 1024);
    let mut avcc_scratch = Vec::with_capacity(256 * 1024);

    let x_axis_y = AxisMap::new(crop_x, crop_w, dst_w as usize);
    let x_axis_uv = AxisMap::new(crop_x / 2, (crop_w / 2).max(1), (dst_w as usize / 2).max(1));
    let mut cached_eff_crop_h = 0usize;
    let mut y_axis_y_opt: Option<AxisMap> = None;
    let mut y_axis_uv_opt: Option<AxisMap> = None;

    let fps_u64 = dst_fps.max(1) as u64;
    let fps_i128 = dst_fps.max(1) as i128;
    let tick_hns = |n: u64| -> i64 {
        (((n as i128) * 10_000_000 + (fps_i128 / 2)) / fps_i128) as i64
    };
    let tick_ms = |n: u64| -> u64 { (n * 1000 + (fps_u64 / 2)) / fps_u64 };

    let pkt_abs_hns = |pkt: &CompressedPacket| -> i64 {
        let is_90k =
            (pkt.pts == 0 && pkt.pts_ms == 0) || (pkt.pts >= (pkt.pts_ms as i64) * 45 && pkt.pts > 0);
        if is_90k {
            ((pkt.pts as i128 * 1_000 + 4) / 9) as i64
        } else {
            (pkt.pts_ms as i64).saturating_mul(10_000)
        }
    };

    let start_hns: i64 = (start_ms as i64).saturating_mul(10_000);
    let end_hns: i64 = (end_ms as i64).saturating_mul(10_000);
    let end_rel_hns: i64 = end_hns.saturating_sub(start_hns).max(1);
    let preroll_window_hns: i64 = start_hns.saturating_sub(100_000);
    let mut out_n: u64 = 0;
    let mut prev_frame_rel_hns: Option<i64> = None;
    let mut decode_errors: u64 = 0;

    let mut push_decoded_frame = |frame_abs_hns: i64,
                                  prev_buf: &mut Vec<u8>,
                                  cur_buf: &mut Vec<u8>,
                                  prev_hns_opt: &mut Option<i64>,
                                  out_idx: &mut u64|
     -> Result<(), String> {
        let cur_rel_hns = frame_abs_hns - start_hns;
        if let Some(prev_hns) = *prev_hns_opt {
            if cur_rel_hns <= 0 {
                std::mem::swap(prev_buf, cur_buf);
                *prev_hns_opt = Some(cur_rel_hns);
            } else {
                while tick_hns(*out_idx) <= end_rel_hns
                    && (2 * (tick_hns(*out_idx) as i128))
                        <= (prev_hns as i128) + (cur_rel_hns as i128)
                {
                    let t_hns = tick_hns(*out_idx);
                    let dur_hns = (tick_hns(*out_idx + 1) - t_hns).max(1);
                    encoder.encode_nv12_bytes(
                        prev_buf,
                        start_ms.saturating_add(tick_ms(*out_idx)),
                        t_hns,
                        dur_hns,
                        *out_idx == 0,
                        &mut avcc_scratch,
                        &out_ring,
                        &out_codec_info,
                    )?;
                    *out_idx += 1;
                }
                std::mem::swap(prev_buf, cur_buf);
                *prev_hns_opt = Some(cur_rel_hns);
            }
        } else {
            std::mem::swap(prev_buf, cur_buf);
            *prev_hns_opt = Some(cur_rel_hns);
        }
        Ok(())
    };

    let mut used_mft_decoder = false;
    if let Ok(mut mft_dec) = crate::recorder::capture::MftH264Decoder::new(src_w, _src_h, sps, pps) {
        let mut pending_pts: std::collections::VecDeque<i64> = std::collections::VecDeque::new();
        let mut mft_encode_err: Option<String> = None;

        for pkt in video_packets {
            let cur_abs_hns = pkt_abs_hns(pkt);
            if cur_abs_hns > end_hns + 250_000 {
                break;
            }
            avcc_to_annex_b(&pkt.data, pkt.is_keyframe, sps, pps, &mut annex_b_buf);
            if annex_b_buf.is_empty() {
                continue;
            }

            if mft_dec.push_annex_b(&annex_b_buf, cur_abs_hns).is_err() {
                while mft_dec.pull_nv12_frame_with_pts(|raw_nv12, dec_w, dec_h, dec_stride, pts_hns_opt| {
                    if mft_encode_err.is_some() {
                        return;
                    }
                    let frame_abs_hns = pts_hns_opt
                        .or_else(|| pending_pts.pop_front())
                        .unwrap_or(cur_abs_hns);
                    if pts_hns_opt.is_some() {
                        let _ = pending_pts.pop_front();
                    }
                    if frame_abs_hns < preroll_window_hns {
                        return;
                    }
                    let (stride, buf_h) =
                        resolve_nv12_layout(raw_nv12.len(), dec_w, dec_h, dec_stride, src_w, _src_h);
                    let eff_crop_h = crop_h.min(buf_h.saturating_sub(crop_y)).max(2);
                    if cached_eff_crop_h != eff_crop_h
                        || y_axis_y_opt.is_none()
                        || y_axis_uv_opt.is_none()
                    {
                        cached_eff_crop_h = eff_crop_h;
                        y_axis_y_opt = Some(AxisMap::new(crop_y, eff_crop_h, dst_h as usize));
                        y_axis_uv_opt = Some(AxisMap::new(
                            crop_y / 2,
                            (eff_crop_h / 2).max(1),
                            (dst_h as usize / 2).max(1),
                        ));
                    }
                    if nv12_to_scaled_nv12(
                        raw_nv12,
                        stride,
                        buf_h,
                        crop_x,
                        crop_y,
                        crop_w,
                        eff_crop_h,
                        dst_w as usize,
                        dst_h as usize,
                        &x_axis_y,
                        y_axis_y_opt.as_ref().unwrap(),
                        &x_axis_uv,
                        y_axis_uv_opt.as_ref().unwrap(),
                        &mut cur_nv12,
                    ) {
                        used_mft_decoder = true;
                        if let Err(e) = push_decoded_frame(
                            frame_abs_hns,
                            &mut prev_nv12,
                            &mut cur_nv12,
                            &mut prev_frame_rel_hns,
                            &mut out_n,
                        ) {
                            mft_encode_err = Some(e);
                        }
                    }
                }) {}
                if let Some(e) = mft_encode_err {
                    return Err(e);
                }
                if mft_dec.push_annex_b(&annex_b_buf, cur_abs_hns).is_ok() {
                    pending_pts.push_back(cur_abs_hns);
                } else {
                    decode_errors = decode_errors.saturating_add(1);
                }
            } else {
                pending_pts.push_back(cur_abs_hns);
            }

            while mft_dec.pull_nv12_frame_with_pts(|raw_nv12, dec_w, dec_h, dec_stride, pts_hns_opt| {
                if mft_encode_err.is_some() {
                    return;
                }
                let frame_abs_hns = pts_hns_opt
                    .or_else(|| pending_pts.pop_front())
                    .unwrap_or(cur_abs_hns);
                if pts_hns_opt.is_some() {
                    let _ = pending_pts.pop_front();
                }
                if frame_abs_hns < preroll_window_hns {
                    return;
                }
                let (stride, buf_h) =
                    resolve_nv12_layout(raw_nv12.len(), dec_w, dec_h, dec_stride, src_w, _src_h);
                let eff_crop_h = crop_h.min(buf_h.saturating_sub(crop_y)).max(2);
                if cached_eff_crop_h != eff_crop_h || y_axis_y_opt.is_none() || y_axis_uv_opt.is_none()
                {
                    cached_eff_crop_h = eff_crop_h;
                    y_axis_y_opt = Some(AxisMap::new(crop_y, eff_crop_h, dst_h as usize));
                    y_axis_uv_opt = Some(AxisMap::new(
                        crop_y / 2,
                        (eff_crop_h / 2).max(1),
                        (dst_h as usize / 2).max(1),
                    ));
                }
                if nv12_to_scaled_nv12(
                    raw_nv12,
                    stride,
                    buf_h,
                    crop_x,
                    crop_y,
                    crop_w,
                    eff_crop_h,
                    dst_w as usize,
                    dst_h as usize,
                    &x_axis_y,
                    y_axis_y_opt.as_ref().unwrap(),
                    &x_axis_uv,
                    y_axis_uv_opt.as_ref().unwrap(),
                    &mut cur_nv12,
                ) {
                    used_mft_decoder = true;
                    if let Err(e) = push_decoded_frame(
                        frame_abs_hns,
                        &mut prev_nv12,
                        &mut cur_nv12,
                        &mut prev_frame_rel_hns,
                        &mut out_n,
                    ) {
                        mft_encode_err = Some(e);
                    }
                }
            }) {}
            if let Some(e) = mft_encode_err {
                return Err(e);
            }
        }

        mft_dec.drain();
        let fallback_tail_hns = pending_pts.back().copied().unwrap_or(end_hns);
        while mft_dec.pull_nv12_frame_with_pts(|raw_nv12, dec_w, dec_h, dec_stride, pts_hns_opt| {
            if mft_encode_err.is_some() {
                return;
            }
            let frame_abs_hns = pts_hns_opt
                .or_else(|| pending_pts.pop_front())
                .unwrap_or(fallback_tail_hns);
            if pts_hns_opt.is_some() {
                let _ = pending_pts.pop_front();
            }
            if frame_abs_hns < preroll_window_hns {
                return;
            }
            let (stride, buf_h) =
                resolve_nv12_layout(raw_nv12.len(), dec_w, dec_h, dec_stride, src_w, _src_h);
            let eff_crop_h = crop_h.min(buf_h.saturating_sub(crop_y)).max(2);
            if cached_eff_crop_h != eff_crop_h || y_axis_y_opt.is_none() || y_axis_uv_opt.is_none()
            {
                cached_eff_crop_h = eff_crop_h;
                y_axis_y_opt = Some(AxisMap::new(crop_y, eff_crop_h, dst_h as usize));
                y_axis_uv_opt = Some(AxisMap::new(
                    crop_y / 2,
                    (eff_crop_h / 2).max(1),
                    (dst_h as usize / 2).max(1),
                ));
            }
            if nv12_to_scaled_nv12(
                raw_nv12,
                stride,
                buf_h,
                crop_x,
                crop_y,
                crop_w,
                eff_crop_h,
                dst_w as usize,
                dst_h as usize,
                &x_axis_y,
                y_axis_y_opt.as_ref().unwrap(),
                &x_axis_uv,
                y_axis_uv_opt.as_ref().unwrap(),
                &mut cur_nv12,
            ) {
                used_mft_decoder = true;
                if let Err(e) = push_decoded_frame(
                    frame_abs_hns,
                    &mut prev_nv12,
                    &mut cur_nv12,
                    &mut prev_frame_rel_hns,
                    &mut out_n,
                ) {
                    mft_encode_err = Some(e);
                }
            }
        }) {}
        if let Some(e) = mft_encode_err {
            return Err(e);
        }
    }

    if !used_mft_decoder {
        let mut sw_dec =
            OpenH264Decoder::new().map_err(|e| format!("OpenH264 decoder init failed: {e}"))?;

        for pkt in video_packets {
            let cur_abs_hns = pkt_abs_hns(pkt);
            if cur_abs_hns > end_hns + 250_000 {
                break;
            }
            avcc_to_annex_b(&pkt.data, pkt.is_keyframe, sps, pps, &mut annex_b_buf);
            if annex_b_buf.is_empty() {
                continue;
            }
            match sw_dec.decode(&annex_b_buf) {
                Ok(Some(yuv)) => {
                    if cur_abs_hns < preroll_window_hns {
                        continue;
                    }
                    let (_, h) = yuv.dimensions();
                    let (ys, us, vs) = yuv.strides();
                    let eff_crop_h = crop_h.min(h.saturating_sub(crop_y)).max(2);
                    if cached_eff_crop_h != eff_crop_h
                        || y_axis_y_opt.is_none()
                        || y_axis_uv_opt.is_none()
                    {
                        cached_eff_crop_h = eff_crop_h;
                        y_axis_y_opt = Some(AxisMap::new(crop_y, eff_crop_h, dst_h as usize));
                        y_axis_uv_opt = Some(AxisMap::new(
                            crop_y / 2,
                            (eff_crop_h / 2).max(1),
                            (dst_h as usize / 2).max(1),
                        ));
                    }
                    i420_to_scaled_nv12(
                        yuv.y(),
                        yuv.u(),
                        yuv.v(),
                        crop_x,
                        crop_y,
                        crop_w,
                        eff_crop_h,
                        ys,
                        us,
                        vs,
                        dst_w as usize,
                        dst_h as usize,
                        &x_axis_y,
                        y_axis_y_opt.as_ref().unwrap(),
                        &x_axis_uv,
                        y_axis_uv_opt.as_ref().unwrap(),
                        &mut cur_nv12,
                    );
                    push_decoded_frame(
                        cur_abs_hns,
                        &mut prev_nv12,
                        &mut cur_nv12,
                        &mut prev_frame_rel_hns,
                        &mut out_n,
                    )?;
                }
                Ok(None) => {}
                Err(e) => {
                    decode_errors = decode_errors.saturating_add(1);
                    if decode_errors <= 5 {
                        crate::recorder::diag::log_line(
                            "EXPORT_DECODE_ERR",
                            &format!("frame decode error at {}ms: {e:?}", pkt.pts_ms),
                        );
                    }
                }
            }
        }
    }

    if let Some(prev_hns) = prev_frame_rel_hns {
        let flush_limit_hns = end_rel_hns.min(prev_hns.saturating_add(tick_hns(2)));
        while out_n == 0 || tick_hns(out_n) < flush_limit_hns {
            let t_hns = tick_hns(out_n);
            let dur_hns = (tick_hns(out_n + 1) - t_hns).max(1);
            encoder.encode_nv12_bytes(
                &prev_nv12,
                start_ms.saturating_add(tick_ms(out_n)),
                t_hns,
                dur_hns,
                out_n == 0,
                &mut avcc_scratch,
                &out_ring,
                &out_codec_info,
            )?;
            out_n += 1;
            if out_n == 1 && prev_hns >= flush_limit_hns {
                break;
            }
        }
    }

    encoder.finish_and_drain(end_ms, &mut avcc_scratch, &out_ring, &out_codec_info);
    let mft_drops = encoder.take_mft_drops();
    if mft_drops > 0 || decode_errors > 0 {
        crate::recorder::diag::log_line(
            "EXPORT_TRANSCODE_WARN",
            &format!("encoded_slots={out_n} mft_drops={mft_drops} decode_errors={decode_errors}"),
        );
    }
    let (mut v_pkts, _) = out_ring.snapshot_since(Some(0));
    if v_pkts.is_empty() && !video_packets.is_empty() {
        let base_ms = video_packets.first().map(|p| p.pts_ms).unwrap_or(start_ms);
        for (i, pkt) in video_packets.iter().enumerate() {
            if pkt.pts_ms > end_ms {
                break;
            }
            let rel_ms = pkt.pts_ms.saturating_sub(base_ms);
            let mut cloned = (**pkt).clone();
            cloned.pts_ms = rel_ms;
            cloned.pts = (rel_ms * 90) as i64;
            cloned.dts = (rel_ms * 90) as i64;
            if i == 0 {
                cloned.is_keyframe = true;
            }
            v_pkts.push(Arc::new(cloned));
        }
        let fallback_info = CodecContextInfo {
            width: dst_w,
            height: dst_h,
            fps: dst_fps,
            sps: sps.to_vec(),
            pps: pps.to_vec(),
        };
        if !v_pkts.is_empty() {
            return Ok((v_pkts, fallback_info, backend_label));
        }
    }
    if v_pkts.is_empty() {
        return Err("native video re-encode produced 0 packets".to_string());
    }
    let info = out_codec_info
        .lock()
        .map_err(|_| "codec_info lock poisoned".to_string())?
        .clone()
        .unwrap_or_else(|| CodecContextInfo {
            width: dst_w,
            height: dst_h,
            fps: dst_fps,
            sps: sps.to_vec(),
            pps: pps.to_vec(),
        });

    Ok((v_pkts, info, backend_label))
}

#[cfg(not(windows))]
pub(crate) fn reencode_video_native_mft(
    _video_packets: &[Arc<CompressedPacket>],
    _src_w: u32,
    _src_h: u32,
    _sps: &[u8],
    _pps: &[u8],
    _start_ms: u64,
    _end_ms: u64,
    _dst_w: u32,
    _dst_h: u32,
    _dst_fps: u32,
    _video_bitrate_bps: u32,
    _crop_rect: Option<CropRect>,
) -> Result<(Vec<Arc<CompressedPacket>>, CodecContextInfo, String), String> {
    Err("native MFT video re-encoding requires Windows".to_string())
}

pub fn needs_reencode(
    job: &EditJob,
    meta: &ClipMetadata,
    dst_w: u32,
    dst_h: u32,
    dst_fps: u32,
) -> (bool, bool) {
    let has_custom_crop = job.crop_rect.map(|c| c.is_cropped()).unwrap_or(false);
    let fps_changed = job.target_fps.is_some() && dst_fps.abs_diff(meta.fps) > 1;
    let need_reencode_video = job.cut_mode == CutMode::FrameExact
        || job.target_size_mb.is_some()
        || has_custom_crop
        || dst_w.abs_diff(meta.width) > 1
        || dst_h.abs_diff(meta.height) > 1
        || fps_changed;

    let need_custom_gain_mix = job
        .audio_mix
        .as_ref()
        .map(|m| !m.is_unmodified_full_mix() && !m.is_all_muted())
        .unwrap_or(false);

    (need_reencode_video, need_custom_gain_mix)
}

pub fn run_edit_job(job: EditJob) -> Result<EditResult, String> {
    run_edit_job_with_progress(job, None, None)
}

pub fn run_edit_job_with_progress(
    job: EditJob,
    cancel_flag: Option<&std::sync::atomic::AtomicBool>,
    mut progress_cb: Option<&mut dyn FnMut(ExportProgressSnapshot)>,
) -> Result<EditResult, String> {
    priority::set_low_priority();
    let started = Instant::now();
    let mut last_pct = 0.0f32;
    let check_cancelled = || -> Result<(), String> {
        if let Some(flag) = cancel_flag {
            if flag.load(std::sync::atomic::Ordering::Acquire) {
                return Err("Export cancelled by user".to_string());
            }
        }
        Ok(())
    };
    let mut emit_progress = |stage: ExportStage,
                             frac: f32,
                             done: u64,
                             total: u64,
                             out_p: Option<PathBuf>| {
        let snap = compute_export_progress_snapshot(
            stage,
            frac,
            done,
            total,
            started.elapsed().as_secs_f64(),
            last_pct,
            out_p,
        );
        last_pct = snap.percent;
        if let Some(cb) = progress_cb.as_deref_mut() {
            cb(snap);
        }
    };

    check_cancelled()?;
    emit_progress(ExportStage::Preparing, 0.1, 0, 1, None);
    let demuxed = demux_clip_full(&job.input_path)?;
    check_cancelled()?;
    emit_progress(
        ExportStage::Preparing,
        1.0,
        demuxed.video_packets.len() as u64,
        demuxed.video_packets.len().max(1) as u64,
        None,
    );
    let meta = &demuxed.metadata;
    let start_ms = job.trim_start_ms.unwrap_or(0);
    let end_ms = job
        .trim_end_ms
        .unwrap_or(meta.duration_ms.max(1))
        .max(start_ms.saturating_add(100));

    let (dst_w, dst_h) = if let Some((w, h)) = job.rescale {
        ((w.clamp(64, 7680)) & !1, (h.clamp(64, 4320)) & !1)
    } else if let Some(crop) = job.crop_rect.filter(|c| c.is_cropped()) {
        let (_, _, cw, ch) = crop.resolve_pixel_bounds(meta.width, meta.height);
        (cw, ch)
    } else {
        (meta.width, meta.height)
    };
    let dst_fps = job.target_fps.unwrap_or(meta.fps).clamp(15, 240);
    let base_v_kbps = if dst_h <= 480 {
        4000
    } else if dst_h <= 720 {
        8000
    } else if dst_h <= 1080 {
        15000
    } else {
        26000
    };
    let fps_scale_num = if dst_fps >= 120 {
        180
    } else if dst_fps >= 60 {
        135
    } else {
        100
    };
    let default_v_kbps = (base_v_kbps * fps_scale_num) / 100;
    let video_kbps = job.video_bitrate_kbps.unwrap_or(default_v_kbps).max(250);

    let out_path = job
        .output_path
        .clone()
        .unwrap_or_else(|| default_edited_output_path(&job.input_path, "edited"));

    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }

    let (need_reencode_video, need_custom_gain_mix) =
        needs_reencode(&job, meta, dst_w, dst_h, dst_fps);

    check_cancelled()?;
    emit_progress(
        ExportStage::EncodingVideo,
        0.1,
        0,
        demuxed.video_packets.len().max(1) as u64,
        None,
    );

    let _ = need_custom_gain_mix;

    let (v_slice, actual_start_ms, actual_end_ms) =
        filter_video_slice_for_trim(&demuxed.video_packets, start_ms, end_ms);

    if v_slice.is_empty() {
        return Err("no video frames found inside the requested trim window".to_string());
    }
    let v_total = v_slice.len().max(1) as u64;
    check_cancelled()?;

    let a_win_start = if need_reencode_video {
        start_ms
    } else {
        actual_start_ms
    };
    let a_win_end = if need_reencode_video {
        end_ms
    } else {
        actual_end_ms
    };

    let a_total = demuxed
        .audio_tracks_packets
        .first()
        .map(|(_, pkts)| pkts.len() as u64)
        .unwrap_or(1)
        .max(1);
    emit_progress(ExportStage::MixingAudio, 0.2, 0, a_total, None);
    let (final_a_pkts, mut keep_stems_in_mux, export_unsep_reason) = try_build_remixed_audio_packets(
        &demuxed,
        a_win_start,
        a_win_end,
        job.audio_mix.as_ref(),
        job.mute_all_audio,
    )?;
    if job.target_size_mb.is_some() {
        keep_stems_in_mux = false;
    }
    emit_progress(
        ExportStage::MixingAudio,
        1.0,
        final_a_pkts.len() as u64,
        a_total,
        None,
    );

    let (final_info, backend_label, mux_units) = if let Some(target_mb) = job.target_size_mb {
        let clamped_mb = target_mb.clamp(1.0, 500.0);
        let max_target_bytes = (clamped_mb * 1024.0 * 1024.0) as u64;
        let dur_secs = (end_ms.saturating_sub(start_ms) as f64 / 1000.0).max(0.5);
        let a_bytes: u64 = final_a_pkts.iter().map(|p| p.data.len() as u64).sum();
        let a_kbps = (((a_bytes as f64) * 8.0) / (dur_secs * 1000.0)).ceil() as u32;
        let base_video_bps = crate::recorder::formats::compute_discord_bitrate_budget(
            max_target_bytes,
            dur_secs,
            crate::recorder::formats::DISCORD_OVERHEAD_MARGIN,
            a_kbps.clamp(48, 128),
        );
        let mut scale_factor = 1.0f64;
        let mut force_sw = false;
        let mut last_info = CodecContextInfo {
            width: dst_w,
            height: dst_h,
            fps: dst_fps,
            sps: demuxed.sps.clone(),
            pps: demuxed.pps.clone(),
        };
        let mut last_backend = String::new();
        let mut last_units = 1u64;

        for _attempt in 0..4 {
            check_cancelled()?;
            let attempt_bps = ((base_video_bps as f64) * scale_factor).round().max(100_000.0) as u32;
            let (cand_w, cand_h, cand_fps, _bpp, _below) = crate::recorder::formats::choose_target_profile_bpp(
                dst_w,
                dst_h,
                dst_fps,
                attempt_bps,
            );
            #[cfg(windows)]
            let (v_pkts, enc_info, b_lbl) = reencode_video_native_mft_with_mode(
                &v_slice,
                meta.width,
                meta.height,
                &demuxed.sps,
                &demuxed.pps,
                start_ms,
                end_ms,
                cand_w,
                cand_h,
                cand_fps,
                attempt_bps,
                job.crop_rect,
                force_sw,
            )?;
            #[cfg(not(windows))]
            let (v_pkts, enc_info, b_lbl) = reencode_video_native_mft(
                &v_slice,
                meta.width,
                meta.height,
                &demuxed.sps,
                &demuxed.pps,
                start_ms,
                end_ms,
                cand_w,
                cand_h,
                cand_fps,
                attempt_bps,
                job.crop_rect,
            )?;
            let mux_cfg = RecorderConfig {
                separate_audio_tracks: false,
                ..Default::default()
            };
            last_units = (v_pkts.len() + final_a_pkts.len()).max(1) as u64;
            EncoderPipeline::mux_clip(&v_pkts, &final_a_pkts, &out_path, &mux_cfg, &enc_info)?;
            last_info = enc_info;
            last_backend = b_lbl;
            let produced = std::fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
            if produced > 0 && produced <= max_target_bytes {
                break;
            }
            if produced > max_target_bytes {
                let ratio = (max_target_bytes as f64 / produced as f64) * 0.92;
                scale_factor = (scale_factor * ratio).clamp(0.08, 0.90);
                if produced > (max_target_bytes * 13) / 10 {
                    force_sw = true;
                }
            }
        }
        emit_progress(ExportStage::EncodingVideo, 1.0, v_total, v_total, None);
        let final_sz = std::fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
        if final_sz > max_target_bytes {
            let _ = std::fs::remove_file(&out_path);
            return Err(format!(
                "Clip is too long to fit under {:.1} MB (achieved {:.1} MB). Trim the clip shorter first.",
                clamped_mb,
                final_sz as f64 / (1024.0 * 1024.0),
            ));
        }
        (last_info, last_backend, last_units)
    } else {
        let (final_v_pkts, final_info, backend_label) = if need_reencode_video {
            let res = reencode_video_native_mft(
                &v_slice,
                meta.width,
                meta.height,
                &demuxed.sps,
                &demuxed.pps,
                start_ms,
                end_ms,
                dst_w,
                dst_h,
                dst_fps,
                video_kbps * 1000,
                job.crop_rect,
            )?;
            emit_progress(ExportStage::EncodingVideo, 1.0, v_total, v_total, None);
            res
        } else {
            emit_progress(ExportStage::EncodingVideo, 1.0, v_total, v_total, None);
            let info = CodecContextInfo {
                width: meta.width,
                height: meta.height,
                fps: meta.fps,
                sps: demuxed.sps.clone(),
                pps: demuxed.pps.clone(),
            };
            (
                v_slice,
                info,
                "NativeStreamCopy (Zero-Reencode)".to_string(),
            )
        };
        check_cancelled()?;
        let mux_cfg = RecorderConfig {
            separate_audio_tracks: keep_stems_in_mux,
            ..Default::default()
        };
        let mux_units = (final_v_pkts.len() + final_a_pkts.len()).max(1) as u64;
        emit_progress(ExportStage::WritingFile, 0.2, 0, mux_units, None);
        EncoderPipeline::mux_clip(&final_v_pkts, &final_a_pkts, &out_path, &mux_cfg, &final_info)?;
        (final_info, backend_label, mux_units)
    };
    if let Err(e) = check_cancelled() {
        let _ = std::fs::remove_file(&out_path);
        return Err(e);
    }

    preserve_exported_clip_sidecar(
        &job.input_path,
        &out_path,
        keep_stems_in_mux,
        export_unsep_reason,
    );
    let output_bytes = std::fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
    let out_dur = a_win_end.saturating_sub(a_win_start);
    let tracks_written = if final_a_pkts.is_empty() {
        0
    } else if keep_stems_in_mux {
        demuxed.audio_tracks_packets.len().max(1)
    } else {
        1
    };

    emit_progress(
        ExportStage::Completed,
        1.0,
        mux_units,
        mux_units,
        Some(out_path.clone()),
    );

    Ok(EditResult {
        input_path: job.input_path,
        output_path: out_path,
        input_bytes: meta.file_size_bytes,
        output_bytes,
        duration_ms: out_dur,
        width: final_info.width,
        height: final_info.height,
        fps: final_info.fps,
        audio_tracks_written: tracks_written,
        backend: backend_label,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

pub(crate) fn build_adts_header_with_config(
    aac_frame_len: usize,
    sample_rate: u32,
    channels: u16,
) -> [u8; 7] {
    let full_len = (aac_frame_len + 7) & 0x1FFF;
    let profile_aac_lc = 1u8;
    let freq_idx: u8 = match sample_rate {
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
    };
    let chan_cfg = (channels.clamp(1, 7) as u8) & 0x07;
    let b0 = 0xFF;
    let b1 = 0xF1;
    let b2 = (profile_aac_lc << 6) | (freq_idx << 2) | (chan_cfg >> 2);
    let b3 = ((chan_cfg & 3) << 6) | ((full_len >> 11) as u8 & 0x03);
    let b4 = ((full_len >> 3) & 0xFF) as u8;
    let b5 = (((full_len & 0x07) as u8) << 5) | 0x1F;
    let b6 = 0xFC;
    [b0, b1, b2, b3, b4, b5, b6]
}

pub(crate) fn build_adts_header(aac_frame_len: usize) -> [u8; 7] {
    build_adts_header_with_config(aac_frame_len, 48_000, 2)
}

pub(crate) fn write_single_audio_m4a(
    packets: &[Arc<CompressedPacket>],
    output_path: &Path,
) -> Result<u64, String> {
    let file = File::create(output_path)
        .map_err(|e| format!("failed to create audio file '{}': {e}", output_path.display()))?;
    let buf_writer = BufWriter::with_capacity(256 * 1024, file);

    let brand_m4a = "M4A ".parse().map_err(|e| format!("{e}"))?;
    let brand_isom = "isom".parse().map_err(|e| format!("{e}"))?;
    let brand_iso2 = "iso2".parse().map_err(|e| format!("{e}"))?;
    let brand_mp41 = "mp41".parse().map_err(|e| format!("{e}"))?;

    let mp4_cfg = Mp4Config {
        major_brand: brand_isom,
        minor_version: 512,
        compatible_brands: vec![brand_m4a, brand_isom, brand_iso2, brand_mp41],
        timescale: 48_000,
    };

    let mut writer = Mp4Writer::write_start(buf_writer, &mp4_cfg)
        .map_err(|e| format!("failed to start m4a writer: {e}"))?;

    let aac_conf = AacConfig {
        bitrate: 128_000,
        profile: AudioObjectType::AacLowComplexity,
        freq_index: SampleFreqIndex::Freq48000,
        chan_conf: ChannelConfig::Stereo,
    };
    let mut track_conf = TrackConfig::from(aac_conf);
    track_conf.timescale = 48_000;
    writer
        .add_track(&track_conf)
        .map_err(|e| format!("failed to add m4a track: {e}"))?;

    let mut cur_ticks = 0u64;
    for p in packets {
        let sample = Mp4Sample {
            start_time: cur_ticks,
            duration: 1024,
            rendering_offset: 0,
            is_sync: true,
            bytes: p.data.clone(),
        };
        writer
            .write_sample(1, &sample)
            .map_err(|e| format!("failed to write m4a sample: {e}"))?;
        cur_ticks += 1024;
    }

    writer
        .write_end()
        .map_err(|e| format!("failed to finalize m4a: {e}"))?;
    let mut bw = writer.into_writer();
    let _ = bw.flush();
    drop(bw);

    let sz = std::fs::metadata(output_path).map(|m| m.len()).unwrap_or(0);
    Ok(sz)
}

pub(crate) fn write_single_audio_adts_aac(
    packets: &[Arc<CompressedPacket>],
    output_path: &Path,
) -> Result<u64, String> {
    let file = File::create(output_path)
        .map_err(|e| format!("failed to create AAC file '{}': {e}", output_path.display()))?;
    let mut bw = BufWriter::with_capacity(256 * 1024, file);
    for p in packets {
        if p.data.is_empty() {
            continue;
        }
        let hdr = build_adts_header(p.data.len());
        bw.write_all(&hdr)
            .map_err(|e| format!("failed to write ADTS header: {e}"))?;
        bw.write_all(&p.data)
            .map_err(|e| format!("failed to write AAC frame: {e}"))?;
    }
    bw.flush()
        .map_err(|e| format!("failed to flush AAC file: {e}"))?;
    drop(bw);
    let sz = std::fs::metadata(output_path).map(|m| m.len()).unwrap_or(0);
    Ok(sz)
}

pub fn export_separated_stems(
    input_path: impl AsRef<Path>,
    output_dir: Option<&Path>,
) -> Result<StemExportResult, String> {
    priority::set_low_priority();
    let started = Instant::now();
    let in_p = input_path.as_ref().to_path_buf();
    let demuxed = demux_clip_full(&in_p)?;

    if demuxed.audio_tracks_packets.is_empty() {
        return Err("clip contains no audio tracks to export".to_string());
    }

    let parent = output_dir
        .map(Path::to_path_buf)
        .or_else(|| in_p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    let _ = std::fs::create_dir_all(&parent);

    let file_stem = in_p
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip");

    let mut exported = Vec::with_capacity(demuxed.audio_tracks_packets.len());
    for (meta, pkts) in &demuxed.audio_tracks_packets {
        if pkts.is_empty() {
            continue;
        }
        let suffix = meta.role.short_suffix();
        let m4a_path = parent.join(format!("{file_stem}_{suffix}.m4a"));
        let aac_path = parent.join(format!("{file_stem}_{suffix}.aac"));

        let m4a_bytes = write_single_audio_m4a(pkts, &m4a_path)?;
        let _ = write_single_audio_adts_aac(pkts, &aac_path)?;

        exported.push(ExportedStemFile {
            role: meta.role,
            label: meta.label.clone(),
            m4a_path,
            aac_path,
            bytes: m4a_bytes,
            duration_ms: meta.duration_ms,
        });
    }

    Ok(StemExportResult {
        input_path: in_p,
        stems: exported,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

pub async fn run_edit_job_async(
    job: EditJob,
    sink: Option<EventSink>,
) -> Result<EditResult, String> {
    let in_path_str = job.input_path.to_string_lossy().to_string();
    if let Some(ref s) = sink {
        s.emit(
            "editor.job_started",
            None,
            json!({
                "input_path": in_path_str,
                "trim_start_ms": job.trim_start_ms,
                "trim_end_ms": job.trim_end_ms,
                "rescale": job.rescale,
                "target_fps": job.target_fps,
            }),
        );
    }

    let res = tokio::task::spawn_blocking(move || run_edit_job(job)).await;
    match res {
        Ok(Ok(info)) => {
            if let Some(ref s) = sink {
                s.emit(
                    "editor.job_done",
                    None,
                    serde_json::to_value(&info).unwrap_or_else(|_| json!({})),
                );
            }
            Ok(info)
        }
        Ok(Err(e)) => {
            if let Some(ref s) = sink {
                s.emit(
                    "editor.error",
                    None,
                    json!({
                        "input_path": in_path_str,
                        "message": e,
                    }),
                );
            }
            Err(e)
        }
        Err(join_err) => {
            let msg = format!("editor worker panicked: {join_err}");
            if let Some(ref s) = sink {
                s.emit(
                    "editor.error",
                    None,
                    json!({
                        "input_path": in_path_str,
                        "message": msg,
                    }),
                );
            }
            Err(msg)
        }
    }
}

pub fn handle_editor_event(event: &Event, sink: &Option<EventSink>) {
    let d = &event.data;
    let Some(path_str) = d
        .get("path")
        .or_else(|| d.get("input_path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        if let Some(ref s) = sink {
            s.emit(
                "editor.error",
                None,
                json!({ "message": "editor event missing 'path' field" }),
            );
        }
        return;
    };

    let input_path = PathBuf::from(path_str);
    let output_path = d
        .get("output_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let sink_clone = sink.clone();
    let kind = event.kind.clone();
    let data_clone = d.clone();

    tokio::spawn(async move {
        match kind.as_str() {
            "editor.probe" => {
                let res = tokio::task::spawn_blocking(move || probe_clip(input_path)).await;
                match res {
                    Ok(Ok(meta)) => {
                        if let Some(ref s) = sink_clone {
                            s.emit(
                                "editor.probe_result",
                                None,
                                serde_json::to_value(&meta).unwrap_or_else(|_| json!({})),
                            );
                        }
                    }
                    Ok(Err(e)) => {
                        if let Some(ref s) = sink_clone {
                            s.emit("editor.error", None, json!({ "message": e }));
                        }
                    }
                    Err(e) => {
                        if let Some(ref s) = sink_clone {
                            s.emit("editor.error", None, json!({ "message": format!("{e}") }));
                        }
                    }
                }
            }
            "editor.cut" | "editor.trim" => {
                let start_ms = data_clone
                    .get("start_ms")
                    .and_then(Value::as_u64)
                    .or_else(|| {
                        data_clone
                            .get("start")
                            .and_then(Value::as_str)
                            .and_then(parse_timestamp_ms)
                    })
                    .unwrap_or(0);
                let end_ms = data_clone
                    .get("end_ms")
                    .and_then(Value::as_u64)
                    .or_else(|| {
                        data_clone
                            .get("end")
                            .and_then(Value::as_str)
                            .and_then(parse_timestamp_ms)
                    });
                let exact = data_clone
                    .get("exact")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let job = EditJob {
                    input_path,
                    output_path,
                    trim_start_ms: Some(start_ms),
                    trim_end_ms: end_ms,
                    cut_mode: if exact {
                        CutMode::FrameExact
                    } else {
                        CutMode::FastKeyframeCopy
                    },
                    prefer_hardware: true,
                    ..EditJob::default()
                };
                let _ = run_edit_job_async(job, sink_clone).await;
            }
            "editor.split" => {
                let split_ms = data_clone
                    .get("at_ms")
                    .or_else(|| data_clone.get("split_at_ms"))
                    .and_then(Value::as_u64)
                    .or_else(|| {
                        data_clone
                            .get("at")
                            .and_then(Value::as_str)
                            .and_then(parse_timestamp_ms)
                    })
                    .unwrap_or(5000);
                let res = tokio::task::spawn_blocking(move || {
                    split_clip(
                        input_path,
                        split_ms,
                        CutMode::FastKeyframeCopy,
                        output_path.as_deref(),
                    )
                })
                .await;
                if let Some(ref s) = sink_clone {
                    match res {
                        Ok(Ok(info)) => s.emit(
                            "editor.split_done",
                            None,
                            serde_json::to_value(&info).unwrap_or_else(|_| json!({})),
                        ),
                        Ok(Err(e)) => s.emit("editor.error", None, json!({ "message": e })),
                        Err(e) => {
                            s.emit("editor.error", None, json!({ "message": format!("{e}") }))
                        }
                    }
                }
            }
            "editor.rescale" => {
                let preset = data_clone
                    .get("resolution")
                    .or_else(|| data_clone.get("preset"))
                    .and_then(Value::as_str)
                    .and_then(ResolutionPreset::parse_str)
                    .unwrap_or(ResolutionPreset::P720);
                let fps = data_clone
                    .get("fps")
                    .and_then(Value::as_u64)
                    .map(|v| v as u32);
                let bitrate = data_clone
                    .get("bitrate_kbps")
                    .and_then(Value::as_u64)
                    .map(|v| v as u32);
                let res = tokio::task::spawn_blocking(move || {
                    rescale_clip(input_path, preset, fps, bitrate, output_path)
                })
                .await;
                if let Some(ref s) = sink_clone {
                    match res {
                        Ok(Ok(info)) => s.emit(
                            "editor.job_done",
                            None,
                            serde_json::to_value(&info).unwrap_or_else(|_| json!({})),
                        ),
                        Ok(Err(e)) => s.emit("editor.error", None, json!({ "message": e })),
                        Err(e) => {
                            s.emit("editor.error", None, json!({ "message": format!("{e}") }))
                        }
                    }
                }
            }
            "editor.remix_audio" | "editor.separate_audio" => {
                let mix = AudioStemMixConfig {
                    game_enabled: data_clone
                        .get("game_enabled")
                        .and_then(Value::as_bool)
                        .unwrap_or(true),
                    discord_enabled: data_clone
                        .get("discord_enabled")
                        .and_then(Value::as_bool)
                        .unwrap_or(true),
                    mic_enabled: data_clone
                        .get("mic_enabled")
                        .and_then(Value::as_bool)
                        .unwrap_or(true),
                    other_enabled: data_clone
                        .get("other_enabled")
                        .and_then(Value::as_bool)
                        .unwrap_or(true),
                    game_gain: data_clone
                        .get("game_gain")
                        .and_then(Value::as_f64)
                        .unwrap_or(1.0) as f32,
                    discord_gain: data_clone
                        .get("discord_gain")
                        .and_then(Value::as_f64)
                        .unwrap_or(1.0) as f32,
                    mic_gain: data_clone
                        .get("mic_gain")
                        .and_then(Value::as_f64)
                        .unwrap_or(1.0) as f32,
                    other_gain: data_clone
                        .get("other_gain")
                        .and_then(Value::as_f64)
                        .unwrap_or(1.0) as f32,
                    keep_stem_tracks_in_output: data_clone
                        .get("keep_stems")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    stem_gains: std::collections::HashMap::new(),
                };
                let job = EditJob {
                    input_path,
                    output_path,
                    audio_mix: Some(mix),
                    prefer_hardware: true,
                    ..EditJob::default()
                };
                let _ = run_edit_job_async(job, sink_clone).await;
            }
            "editor.export_stems" => {
                let res = tokio::task::spawn_blocking(move || {
                    export_separated_stems(input_path, output_path.as_deref())
                })
                .await;
                if let Some(ref s) = sink_clone {
                    match res {
                        Ok(Ok(info)) => s.emit(
                            "editor.stems_exported",
                            None,
                            serde_json::to_value(&info).unwrap_or_else(|_| json!({})),
                        ),
                        Ok(Err(e)) => s.emit("editor.error", None, json!({ "message": e })),
                        Err(e) => {
                            s.emit("editor.error", None, json!({ "message": format!("{e}") }))
                        }
                    }
                }
            }
            _ => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recorder::config::RecorderConfig;
    use crate::recorder::encoder::{CodecContextInfo, EncoderPipeline};

    fn create_sample_multi_stem_mp4(path: &Path) {
        let mut v_pkts = Vec::new();
        for i in 0..90u64 {
            let pts_ms = i * 16;
            let is_key = i % 30 == 0;
            let nal_type: u8 = if is_key { 0x65 } else { 0x41 };
            let payload = [nal_type, 0x88, 0x84, 0x21, 0xA0];
            let mut avcc = Vec::with_capacity(9);
            avcc.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            avcc.extend_from_slice(&payload);
            v_pkts.push(Arc::new(CompressedPacket {
                kind: PacketKind::Video,
                pts_ms,
                pts: pts_ms as i64,
                dts: pts_ms as i64,
                duration: 16,
                is_keyframe: is_key,
                data: Bytes::from(avcc),
                stems: None,
            }));
        }

        let mut a_pkts = Vec::new();
        let raw_aac = Bytes::from_static(&[0x21, 0x10, 0x04, 0x60, 0x8C, 0x1C]);
        for i in 0..68u64 {
            let pts_ms = (i * 1024 * 1000) / 48_000;
            a_pkts.push(Arc::new(CompressedPacket {
                kind: PacketKind::Audio,
                pts_ms,
                pts: (i * 1024) as i64,
                dts: (i * 1024) as i64,
                duration: 1024,
                is_keyframe: true,
                data: raw_aac.clone(),
                stems: Some(Arc::new(AudioStemPackets {
                    game: raw_aac.clone(),
                    discord: raw_aac.clone(),
                    mic: raw_aac.clone(),
                    other: raw_aac.clone(),
                    dynamic_stems: Vec::new(),
                })),
            }));
        }

        let mut cfg = RecorderConfig::default();
        cfg.separate_audio_tracks = true;
        let info = CodecContextInfo {
            width: 1280,
            height: 720,
            fps: 60,
            sps: vec![
                0x67, 0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB, 0x01, 0x10, 0x00,
                0x00, 0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x83, 0x19, 0x60,
            ],
            pps: vec![0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0],
        };
        let _ = EncoderPipeline::mux_clip(&v_pkts, &a_pkts, path, &cfg, &info);
    }

    #[test]
    fn test_probe_cut_split_and_stem_isolation() {
        let dir = std::env::temp_dir().join("clotch_editor_unit_test");
        let _ = std::fs::create_dir_all(&dir);
        let src_mp4 = dir.join("source_multi.mp4");
        create_sample_multi_stem_mp4(&src_mp4);

        let meta = probe_clip(&src_mp4).unwrap();
        assert!(meta.has_separated_stems);
        assert_eq!(meta.audio_tracks.len(), 5);
        assert_eq!(meta.audio_tracks[1].role, AudioTrackRole::Game);
        assert_eq!(meta.audio_tracks[2].role, AudioTrackRole::Discord);
        assert_eq!(meta.audio_tracks[3].role, AudioTrackRole::Microphone);
        assert_eq!(meta.audio_tracks[4].role, AudioTrackRole::OtherApps);

        let cut_out = dir.join("cut_clip.mp4");
        let cut_res = cut_clip(
            &src_mp4,
            0,
            800,
            CutMode::FastKeyframeCopy,
            Some(cut_out.clone()),
        )
        .unwrap();
        assert!(cut_out.is_file());
        assert!(cut_res.output_bytes > 100);

        let split_res =
            split_clip(&src_mp4, 600, CutMode::FastKeyframeCopy, Some(&dir)).unwrap();
        assert_eq!(split_res.parts.len(), 2);

        let game_only_out = dir.join("game_only.mp4");
        let iso_res = isolate_single_stem(
            &src_mp4,
            AudioTrackRole::Game,
            Some(game_only_out.clone()),
        )
        .unwrap();
        assert_eq!(iso_res.audio_tracks_written, 1);
        let iso_meta = probe_clip(&game_only_out).unwrap();
        assert_eq!(iso_meta.audio_tracks.len(), 1);

        let stems_res = export_separated_stems(&src_mp4, Some(&dir)).unwrap();
        assert_eq!(stems_res.stems.len(), 5);

        let mut mix_job = EditJob::default();
        mix_job.cut_mode = CutMode::FastKeyframeCopy;
        mix_job.audio_mix = Some(AudioStemMixConfig::no_discord());
        let (v_re, a_re) = needs_reencode(&mix_job, &meta, meta.width, meta.height, meta.fps);
        assert!(!v_re);
        assert!(a_re);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_export_two_synthetic_tones_muting_one_removes_frequency() {
        let sample_rate = 48000.0f64;
        let num_samples = 4800;
        let mut tone_440 = Vec::with_capacity(num_samples);
        let mut tone_1000 = Vec::with_capacity(num_samples);
        for i in 0..num_samples {
            let t = (i as f64) / sample_rate;
            let s440 = (2.0 * std::f64::consts::PI * 440.0 * t).sin() as f32 * 0.25;
            let s1000 = (2.0 * std::f64::consts::PI * 1000.0 * t).sin() as f32 * 0.25;
            tone_440.push((s440, s440));
            tone_1000.push((s1000, s1000));
        }

        let mut mix_both = AudioStemMixConfig::default();
        mix_both.stem_gains.insert("game".to_string(), (true, 1.0));
        mix_both
            .stem_gains
            .insert("discord".to_string(), (true, 1.0));

        let mixed_both = mix_isolated_stem_buffers_f32(
            &[("game", &tone_440), ("discord", &tone_1000)],
            &mix_both,
        );
        let left_both: Vec<f32> = mixed_both.iter().map(|&(l, _)| l).collect();
        let mag_440_both =
            crate::audio::engine::goertzel_magnitude(&left_both, 440.0, sample_rate);
        let mag_1000_both =
            crate::audio::engine::goertzel_magnitude(&left_both, 1000.0, sample_rate);
        assert!(mag_440_both > 0.08);
        assert!(mag_1000_both > 0.08);

        let mut mix_mute_discord = AudioStemMixConfig::default();
        mix_mute_discord
            .stem_gains
            .insert("game".to_string(), (true, 1.0));
        mix_mute_discord
            .stem_gains
            .insert("discord".to_string(), (false, 0.0));

        let mixed_muted = mix_isolated_stem_buffers_f32(
            &[("game", &tone_440), ("discord", &tone_1000)],
            &mix_mute_discord,
        );
        let left_muted: Vec<f32> = mixed_muted.iter().map(|&(l, _)| l).collect();
        let mag_440_muted =
            crate::audio::engine::goertzel_magnitude(&left_muted, 440.0, sample_rate);
        let mag_1000_muted =
            crate::audio::engine::goertzel_magnitude(&left_muted, 1000.0, sample_rate);
        assert!(mag_440_muted > 0.08);
        assert!(mag_1000_muted < 0.005);
    }

    #[test]
    fn test_export_progress_monotonicity() {
        let dir = std::env::temp_dir().join("clotch_export_progress_test");
        let _ = std::fs::create_dir_all(&dir);
        let src_mp4 = dir.join("source_prog.mp4");
        create_sample_multi_stem_mp4(&src_mp4);
        let out_mp4 = dir.join("out_prog.mp4");

        let mut snapshots: Vec<ExportProgressSnapshot> = Vec::new();
        let mut cb = |snap: ExportProgressSnapshot| {
            snapshots.push(snap);
        };
        let job = EditJob {
            input_path: src_mp4.clone(),
            output_path: Some(out_mp4.clone()),
            trim_start_ms: Some(0),
            trim_end_ms: Some(900),
            cut_mode: CutMode::FastKeyframeCopy,
            ..EditJob::default()
        };
        let res = run_edit_job_with_progress(job, None, Some(&mut cb));
        assert!(res.is_ok());
        assert!(snapshots.len() >= 4);
        let mut prev_pct = 0.0f32;
        for snap in &snapshots {
            assert!(snap.percent >= prev_pct);
            assert!(snap.percent <= 100.0);
            prev_pct = snap.percent;
        }
        assert_eq!(snapshots.last().map(|s| s.stage), Some(ExportStage::Completed));
        assert_eq!(snapshots.last().map(|s| s.percent), Some(100.0));

        let cancel_flag = std::sync::atomic::AtomicBool::new(true);
        let cancel_job = EditJob {
            input_path: src_mp4,
            output_path: Some(dir.join("cancelled.mp4")),
            ..EditJob::default()
        };
        let cancel_res = run_edit_job_with_progress(cancel_job, Some(&cancel_flag), None);
        assert!(cancel_res.is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_unusable_silent_stem_falls_back_when_unmodified_and_errors_when_modified() {
        let master_tone: Vec<(f32, f32)> = (0..2048)
            .map(|i| {
                let s = ((i as f64 * 2.0 * std::f64::consts::PI * 440.0) / 48_000.0).sin() as f32 * 0.4;
                (s, s)
            })
            .collect();
        let silent_game = vec![(0.0f32, 0.0f32); 2048];
        let silent_discord = vec![(0.0f32, 0.0f32); 2048];

        let unmodified_mix = AudioStemMixConfig::default();
        let (fallback_pcm, used_fallback) = mix_isolated_stem_buffers_checked_f32(
            &[
                ("game", &silent_game, false),
                ("discord", &silent_discord, false),
            ],
            Some(&master_tone),
            &unmodified_mix,
        )
        .unwrap();
        assert!(used_fallback);
        assert!(compute_pcm_energy_f32(&fallback_pcm) > 1.0);

        let mut modified_mix = AudioStemMixConfig::default();
        modified_mix.stem_gains.insert("discord".to_string(), (false, 0.0));
        let mod_res = mix_isolated_stem_buffers_checked_f32(
            &[
                ("game", &silent_game, false),
                ("discord", &silent_discord, false),
            ],
            Some(&master_tone),
            &modified_mix,
        );
        assert!(mod_res.is_err());
    }
}