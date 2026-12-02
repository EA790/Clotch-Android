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
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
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

pub struct CachedSeekReader<R> {
    inner: R,
    file_len: u64,
    pos: u64,
    buf: Vec<u8>,
    buf_start: u64,
    buf_len: usize,
}

impl<R> CachedSeekReader<R> {
    pub fn with_capacity(inner: R, file_len: u64, capacity: usize) -> Self {
        Self {
            inner,
            file_len,
            pos: 0,
            buf: vec![0u8; capacity.max(16 * 1024)],
            buf_start: 0,
            buf_len: 0,
        }
    }
}

impl<R: Read + Seek> Read for CachedSeekReader<R> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if out.is_empty() || self.pos >= self.file_len {
            return Ok(0);
        }
        let buf_end = self.buf_start.saturating_add(self.buf_len as u64);
        if self.pos >= self.buf_start && self.pos < buf_end {
            let off = (self.pos - self.buf_start) as usize;
            let avail = self.buf_len - off;
            let n = avail.min(out.len());
            out[..n].copy_from_slice(&self.buf[off..off + n]);
            self.pos = self.pos.saturating_add(n as u64);
            return Ok(n);
        }
        if out.len() >= self.buf.len() {
            self.inner.seek(SeekFrom::Start(self.pos))?;
            let n = self.inner.read(out)?;
            self.pos = self.pos.saturating_add(n as u64);
            return Ok(n);
        }
        self.inner.seek(SeekFrom::Start(self.pos))?;
        let mut filled = 0usize;
        while filled < self.buf.len() {
            match self.inner.read(&mut self.buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if filled > 0 => {
                    let _ = e;
                    break;
                }
                Err(e) => return Err(e),
            }
        }
        self.buf_start = self.pos;
        self.buf_len = filled;
        if filled == 0 {
            return Ok(0);
        }
        let n = filled.min(out.len());
        out[..n].copy_from_slice(&self.buf[..n]);
        self.pos = self.pos.saturating_add(n as u64);
        Ok(n)
    }
}

impl<R: Read + Seek> Seek for CachedSeekReader<R> {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        let next: i64 = match pos {
            SeekFrom::Start(p) => p as i64,
            SeekFrom::Current(rel) => (self.pos as i64).saturating_add(rel),
            SeekFrom::End(rel) => (self.file_len as i64).saturating_add(rel),
        };
        if next < 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid seek to negative position",
            ));
        }
        self.pos = next as u64;
        Ok(self.pos)
    }
}

pub use crate::core::config::AudioTrackRole;

fn default_audio_sample_rate() -> u32 {
    48_000
}

fn default_audio_channels() -> u16 {
    2
}

fn default_aac_codec_private() -> Vec<u8> {
    vec![0x11, 0x90]
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AudioTrackMetadata {
    pub track_id: u32,
    pub audio_index: usize,
    pub role: AudioTrackRole,
    pub label: String,
    pub timescale: u32,
    pub sample_count: u32,
    pub duration_ms: u64,
    pub total_bytes: u64,
    #[serde(default = "default_audio_sample_rate")]
    pub sample_rate: u32,
    #[serde(default = "default_audio_channels")]
    pub channels: u16,
    #[serde(default = "default_aac_codec_private")]
    pub codec_private: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamInventoryEntry {
    pub stream_index: usize,
    pub track_id: u32,
    pub codec: String,
    pub stream_kind: String,
    pub label: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub duration_ms: u64,
    pub packet_count: u32,
    pub total_bytes: u64,
    pub codec_private: Vec<u8>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClipMetadata {
    pub path: PathBuf,
    pub file_size_bytes: u64,
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub video_track_id: Option<u32>,
    pub video_sample_count: u32,
    pub keyframe_timestamps_ms: Vec<u64>,
    pub audio_tracks: Vec<AudioTrackMetadata>,
    pub has_separated_stems: bool,
    #[serde(default)]
    pub stems: Vec<crate::clips::metadata::ClipStemSidecarEntry>,
}

fn stem_entry_from_audio_track(
    stem_idx: usize,
    trk: &AudioTrackMetadata,
) -> crate::clips::metadata::ClipStemSidecarEntry {
    let name = trk.label.trim();
    let display_name = if name.is_empty() {
        AudioTrackRole::from_audio_index(stem_idx + 1)
            .label()
            .to_string()
    } else {
        name.to_string()
    };
    let low = display_name.to_lowercase();
    let id = if low == "game" || low == "game audio" {
        "game".to_string()
    } else if low == "discord" || low.contains("discord") {
        "discord".to_string()
    } else if !low.contains("microsoft") && (low == "mic" || low.contains("microphone")) {
        "mic".to_string()
    } else if low == "other" || low == "other apps" {
        "other".to_string()
    } else {
        low.chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect::<String>()
            .trim_matches('_')
            .to_string()
    };
    let clean_id = if id.is_empty() {
        format!("stem_{}", stem_idx + 1)
    } else {
        id
    };
    crate::clips::metadata::ClipStemSidecarEntry {
        id: clean_id.clone(),
        executable: format!("{clean_id}.exe"),
        display_name,
        icon_path: None,
    }
}

pub fn resolve_clip_stems_from_sidecar_or_tracks(
    video_path: &Path,
    has_separated_stems: bool,
    audio_tracks: &[AudioTrackMetadata],
) -> Vec<crate::clips::metadata::ClipStemSidecarEntry> {
    let container_stem_count = audio_tracks.len().saturating_sub(1);
    if !has_separated_stems && container_stem_count == 0 {
        return Vec::new();
    }
    if !audio_tracks.is_empty() && container_stem_count == 0 {
        return Vec::new();
    }

    let sidecar_opt = crate::clips::metadata::load_clip_sidecar(video_path);
    if let Some(ref sidecar) = sidecar_opt {
        if sidecar.has_separated_stems == Some(false) && container_stem_count == 0 {
            return Vec::new();
        }
    }
    let sidecar_stems = sidecar_opt
        .as_ref()
        .map(|s| s.resolved_stems())
        .unwrap_or_default();

    if container_stem_count > 0 {
        let mut used_sc = vec![false; sidecar_stems.len()];
        let mut out = Vec::with_capacity(container_stem_count);
        for (stem_idx, trk) in audio_tracks.iter().skip(1).enumerate() {
            let trk_lbl = trk.label.trim();
            let trk_lbl_low = trk_lbl.to_lowercase();
            let trk_san = crate::clips::metadata::sanitize_stem_id(trk_lbl);
            let is_generic_trk_lbl = trk_lbl.is_empty()
                || trk_lbl_low.starts_with("track ")
                || trk_lbl_low == "master"
                || trk_lbl_low == "full mix";

            let mut matched_idx: Option<usize> = None;
            if !is_generic_trk_lbl && !sidecar_stems.is_empty() {
                for (s_i, sc_entry) in sidecar_stems.iter().enumerate() {
                    if used_sc[s_i] {
                        continue;
                    }
                    let sc_id_low = sc_entry.id.trim().to_lowercase();
                    let sc_disp_low = sc_entry.display_name.trim().to_lowercase();
                    let sc_san = crate::clips::metadata::sanitize_stem_id(&sc_entry.display_name);
                    if sc_disp_low == trk_lbl_low
                        || sc_id_low == trk_lbl_low
                        || (!trk_san.is_empty() && (sc_san == trk_san || sc_id_low == trk_san))
                    {
                        matched_idx = Some(s_i);
                        break;
                    }
                }
                if matched_idx.is_none() {
                    if let Some(trk_role) = AudioTrackRole::parse_str(trk_lbl) {
                        for (s_i, sc_entry) in sidecar_stems.iter().enumerate() {
                            if used_sc[s_i] {
                                continue;
                            }
                            let sc_role = AudioTrackRole::parse_str(&sc_entry.id)
                                .or_else(|| AudioTrackRole::parse_str(&sc_entry.display_name));
                            if sc_role == Some(trk_role) {
                                matched_idx = Some(s_i);
                                break;
                            }
                        }
                    }
                }
            }

            if let Some(s_i) = matched_idx {
                used_sc[s_i] = true;
                out.push(sidecar_stems[s_i].clone());
            } else if !is_generic_trk_lbl {
                out.push(stem_entry_from_audio_track(stem_idx, trk));
            } else if stem_idx < sidecar_stems.len() && !used_sc[stem_idx] {
                used_sc[stem_idx] = true;
                out.push(sidecar_stems[stem_idx].clone());
            } else if let Some((s_i, sc_entry)) = sidecar_stems
                .iter()
                .enumerate()
                .find(|(i, _)| !used_sc[*i])
            {
                used_sc[s_i] = true;
                out.push(sc_entry.clone());
            } else {
                out.push(stem_entry_from_audio_track(stem_idx, trk));
            }
        }
        return out;
    }

    if !sidecar_stems.is_empty() {
        return sidecar_stems;
    }
    Vec::new()
}

fn extract_mp4_audio_track_names_bounded(input_path: &Path, file_size: u64) -> Vec<String> {
    let container_names = crate::recorder::formats::extract_mp4_audio_track_names(input_path);
    if container_names.iter().skip(1).any(|n| !n.trim().is_empty()) {
        return container_names;
    }
    if let Some(sc) = crate::clips::metadata::load_clip_sidecar(input_path) {
        if !sc.stem_names.is_empty() {
            return sc.stem_names;
        }
        let resolved = sc.resolved_stems();
        if !resolved.is_empty() {
            let mut names = Vec::with_capacity(resolved.len() + 1);
            names.push("Master".to_string());
            for s in resolved {
                names.push(s.display_name);
            }
            return names;
        }
    }
    if !container_names.is_empty() || file_size <= 2 * 1024 * 1024 {
        return container_names;
    }
    let Ok(mut f) = File::open(input_path) else {
        return Vec::new();
    };
    let head_len = (file_size.min(256 * 1024)) as usize;
    let mut buf = vec![0u8; head_len];
    let n = f.read(&mut buf).unwrap_or(0);
    buf.truncate(n);
    if file_size > 512 * 1024 {
        let tail_offset = file_size.saturating_sub(256 * 1024);
        if f.seek(SeekFrom::Start(tail_offset)).is_ok() {
            let mut tail = vec![0u8; 256 * 1024];
            let tn = f.read(&mut tail).unwrap_or(0);
            tail.truncate(tn);
            buf.extend_from_slice(&tail);
        }
    }
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 16 < buf.len() {
        if &buf[i..i + 4] == b"name" {
            if i >= 4 {
                let sz = u32::from_be_bytes([buf[i - 4], buf[i - 3], buf[i - 2], buf[i - 1]]) as usize;
                if (8..=128).contains(&sz) && i + sz - 4 <= buf.len() {
                    let payload = &buf[i + 4..i + sz - 4];
                    if let Ok(s) = std::str::from_utf8(payload) {
                        let clean = s.trim_matches(char::from(0)).trim();
                        if !clean.is_empty() && clean.chars().all(|c| !c.is_control()) {
                            out.push(clean.to_string());
                        }
                    }
                }
            }
        }
        i += 1;
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct CropRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Default for CropRect {
    fn default() -> Self {
        Self::full()
    }
}

impl CropRect {
    pub const fn full() -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0,
        }
    }

    pub fn is_cropped(&self) -> bool {
        self.x > 0.002 || self.y > 0.002 || self.w < 0.998 || self.h < 0.998
    }

    pub fn sanitized(self) -> Self {
        let w = self.w.clamp(0.08, 1.0);
        let h = self.h.clamp(0.08, 1.0);
        let x = self.x.clamp(0.0, (1.0 - w).max(0.0));
        let y = self.y.clamp(0.0, (1.0 - h).max(0.0));
        Self { x, y, w, h }
    }

    pub fn resolve_pixel_bounds(self, src_w: u32, src_h: u32) -> (u32, u32, u32, u32) {
        let s = self.sanitized();
        let sw = src_w.max(64);
        let sh = src_h.max(64);
        let mut cw = ((sw as f32 * s.w).round() as u32).clamp(64, sw) & !1;
        let mut ch = ((sh as f32 * s.h).round() as u32).clamp(64, sh) & !1;
        cw = cw.max(64).min(sw & !1);
        ch = ch.max(64).min(sh & !1);
        let max_x = sw.saturating_sub(cw);
        let max_y = sh.saturating_sub(ch);
        let cx = (((sw as f32 * s.x).round() as u32).min(max_x)) & !1;
        let cy = (((sh as f32 * s.y).round() as u32).min(max_y)) & !1;
        (cx, cy, cw, ch)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CutMode {
    FastKeyframeCopy,
    FrameExact,
    KeyframeSnap,
}

impl Default for CutMode {
    fn default() -> Self {
        Self::FastKeyframeCopy
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionPreset {
    Original,
    P480,
    P720,
    P900,
    P1080,
    P1440,
    Custom { width: u32, height: u32 },
}

impl ResolutionPreset {
    pub fn resolve_dimensions(self, src_w: u32, src_h: u32) -> (u32, u32) {
        let target_h = match self {
            Self::Original => return ((src_w.max(64)) & !1, (src_h.max(64)) & !1),
            Self::P480 => 480u32,
            Self::P720 => 720u32,
            Self::P900 => 900u32,
            Self::P1080 => 1080u32,
            Self::P1440 => 1440u32,
            Self::Custom { width, height } => {
                return ((width.clamp(64, 7680)) & !1, (height.clamp(64, 4320)) & !1)
            }
        };
        if src_h == 0 || src_w == 0 {
            return (1280, 720);
        }
        let scaled_w = ((src_w as u64 * target_h as u64) / src_h as u64) as u32;
        ((scaled_w.clamp(64, 7680)) & !1, (target_h.clamp(64, 4320)) & !1)
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        let clean = raw.trim().to_lowercase();
        match clean.as_str() {
            "original" | "source" | "native" | "same" => Some(Self::Original),
            "480p" | "sd" => Some(Self::P480),
            "720p" | "hd" => Some(Self::P720),
            "900p" => Some(Self::P900),
            "1080p" | "fhd" => Some(Self::P1080),
            "1440p" | "2k" | "qhd" => Some(Self::P1440),
            "9:16"
            | "9:16 vertical"
            | "vertical"
            | "shorts"
            | "tiktok"
            | "reels"
            | "youtube shorts" => Some(Self::Custom {
                width: 1080,
                height: 1920,
            }),
            "1:1" | "square" | "instagram square" => Some(Self::Custom {
                width: 1080,
                height: 1080,
            }),
            "4:5" | "instagram feed" | "social 4:5" => Some(Self::Custom {
                width: 1080,
                height: 1350,
            }),
            "16:9" | "youtube" => Some(Self::Custom {
                width: 1920,
                height: 1080,
            }),
            _ => {
                let (w, h) = parse_resolution_pair(&clean)?;
                Some(Self::Custom {
                    width: w,
                    height: h,
                })
            }
        }
    }
}


#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AspectCropPreset {
    Original,
    Ratio16x9,
    Ratio9x16,
    Ratio1x1,
    Ratio4x5,
    Custom,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CropSpec {
    pub preset: AspectCropPreset,
    pub rect: CropRect,
    pub zoom: f32,
}

impl Default for CropSpec {
    fn default() -> Self {
        Self {
            preset: AspectCropPreset::Original,
            rect: CropRect::full(),
            zoom: 1.0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputTarget {
    Quality(crate::recorder::config::Quality),
    SizeBudget { target_mb: f64, safety: f64 },
}

impl Default for OutputTarget {
    fn default() -> Self {
        Self::Quality(crate::recorder::config::Quality::High)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AudioExportSpec {
    pub tracks_selected: Vec<String>,
    pub per_track_gain: std::collections::HashMap<String, f32>,
    pub mixdown_to_single: bool,
    pub mic_included: bool,
}

impl Default for AudioExportSpec {
    fn default() -> Self {
        Self {
            tracks_selected: Vec::new(),
            per_track_gain: std::collections::HashMap::new(),
            mixdown_to_single: false,
            mic_included: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExportSpec {
    pub trim: Option<(u64, u64)>,
    pub crop: CropSpec,
    pub output: OutputTarget,
    pub audio: AudioExportSpec,
    pub container: crate::recorder::config::Container,
}

impl Default for ExportSpec {
    fn default() -> Self {
        Self {
            trim: None,
            crop: CropSpec::default(),
            output: OutputTarget::default(),
            audio: AudioExportSpec::default(),
            container: crate::recorder::config::Container::Mp4,
        }
    }
}

impl ExportSpec {
    pub fn tiktok_discord_10mb() -> Self {
        Self {
            crop: CropSpec {
                preset: AspectCropPreset::Ratio9x16,
                rect: CropRect { x: 0.3418, y: 0.0, w: 0.3164, h: 1.0 },
                zoom: 1.0,
            },
            output: OutputTarget::SizeBudget { target_mb: 10.0, safety: 0.92 },
            audio: AudioExportSpec { mixdown_to_single: true, ..Default::default() },
            ..Default::default()
        }
    }

    pub fn resolve_post_crop_dims(&self, src_w: u32, src_h: u32) -> (u32, u32) {
        if self.crop.preset == AspectCropPreset::Original && !self.crop.rect.is_cropped() {
            ((src_w.max(64)) & !1, (src_h.max(64)) & !1)
        } else {
            let (_, _, cw, ch) = self.crop.rect.resolve_pixel_bounds(src_w, src_h);
            (cw, ch)
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AudioStemMixConfig {
    pub game_enabled: bool,
    pub discord_enabled: bool,
    pub mic_enabled: bool,
    pub other_enabled: bool,
    pub game_gain: f32,
    pub discord_gain: f32,
    pub mic_gain: f32,
    pub other_gain: f32,
    pub keep_stem_tracks_in_output: bool,
    #[serde(default)]
    pub stem_gains: std::collections::HashMap<String, (bool, f32)>,
}

impl Default for AudioStemMixConfig {
    fn default() -> Self {
        Self {
            game_enabled: true,
            discord_enabled: true,
            mic_enabled: true,
            other_enabled: true,
            game_gain: 1.0,
            discord_gain: 1.0,
            mic_gain: 1.0,
            other_gain: 1.0,
            keep_stem_tracks_in_output: false,
            stem_gains: std::collections::HashMap::new(),
        }
    }
}

impl AudioStemMixConfig {
    pub fn game_only() -> Self {
        Self {
            game_enabled: true,
            discord_enabled: false,
            mic_enabled: false,
            other_enabled: false,
            ..Self::default()
        }
    }

    pub fn discord_only() -> Self {
        Self {
            game_enabled: false,
            discord_enabled: true,
            mic_enabled: false,
            other_enabled: false,
            ..Self::default()
        }
    }

    pub fn mic_only() -> Self {
        Self {
            game_enabled: false,
            discord_enabled: false,
            mic_enabled: true,
            other_enabled: false,
            ..Self::default()
        }
    }

    pub fn other_only() -> Self {
        Self {
            game_enabled: false,
            discord_enabled: false,
            mic_enabled: false,
            other_enabled: true,
            ..Self::default()
        }
    }

    pub fn no_discord() -> Self {
        Self {
            game_enabled: true,
            discord_enabled: false,
            mic_enabled: true,
            other_enabled: true,
            ..Self::default()
        }
    }

    pub fn no_mic() -> Self {
        Self {
            game_enabled: true,
            discord_enabled: true,
            mic_enabled: false,
            other_enabled: true,
            ..Self::default()
        }
    }

    pub fn no_other_apps() -> Self {
        Self {
            game_enabled: true,
            discord_enabled: true,
            mic_enabled: true,
            other_enabled: false,
            ..Self::default()
        }
    }

    pub fn mute_all() -> Self {
        Self {
            game_enabled: false,
            discord_enabled: false,
            mic_enabled: false,
            other_enabled: false,
            ..Self::default()
        }
    }

    pub fn effective_stem_gain(&self, stem_id: &str) -> (bool, f32) {
        if let Some(&(en, g)) = self.stem_gains.get(stem_id) {
            return (en, g);
        }
        let low = stem_id.trim().to_lowercase();
        if let Some(&(en, g)) = self.stem_gains.get(&low) {
            return (en, g);
        }
        for (k, &(en, g)) in &self.stem_gains {
            if k.eq_ignore_ascii_case(stem_id.trim()) {
                return (en, g);
            }
        }
        if low == "master" || low == "master mix" || low == "volume" {
            if let Some(&(en, g)) = self.stem_gains.get("volume") {
                return (en, g);
            }
            if let Some(&(en, g)) = self.stem_gains.get("master") {
                return (en, g);
            }
            return (true, 1.0);
        }
        if low.contains("game") && !low.contains("gamebar") {
            if let Some(&(en, g)) = self.stem_gains.get("game") {
                return (en, g);
            }
            (self.game_enabled, self.game_gain)
        } else if low.contains("discord") || low.contains("voice") || low.contains("comms") {
            if let Some(&(en, g)) = self.stem_gains.get("discord") {
                return (en, g);
            }
            (self.discord_enabled, self.discord_gain)
        } else if !low.contains("microsoft") && (low.contains("microphone") || low.contains("mic")) {
            if let Some(&(en, g)) = self.stem_gains.get("mic") {
                return (en, g);
            }
            (self.mic_enabled, self.mic_gain)
        } else {
            if let Some(&(en, g)) = self.stem_gains.get("other") {
                return (en, g);
            }
            (self.other_enabled, self.other_gain)
        }
    }

    pub fn is_all_muted(&self) -> bool {
        if !self.stem_gains.is_empty() {
            return self.stem_gains.values().all(|&(en, g)| !en || g <= 0.001);
        }
        (!self.game_enabled || self.game_gain <= 0.001)
            && (!self.discord_enabled || self.discord_gain <= 0.001)
            && (!self.mic_enabled || self.mic_gain <= 0.001)
            && (!self.other_enabled || self.other_gain <= 0.001)
    }

    pub fn is_unmodified_full_mix(&self) -> bool {
        if !self.stem_gains.is_empty() {
            for &(en, g) in self.stem_gains.values() {
                if !en || (g - 1.0).abs() >= 0.01 {
                    return false;
                }
            }
            return true;
        }
        self.game_enabled
            && self.discord_enabled
            && self.mic_enabled
            && self.other_enabled
            && (self.game_gain - 1.0).abs() < 0.01
            && (self.discord_gain - 1.0).abs() < 0.01
            && (self.mic_gain - 1.0).abs() < 0.01
            && (self.other_gain - 1.0).abs() < 0.01
    }

    pub fn master_volume(&self) -> (bool, f32) {
        for key in ["volume", "master", "master_mix"] {
            if let Some(&(en, g)) = self.stem_gains.get(key) {
                return (en, g.clamp(0.0, 2.0));
            }
        }
        if self.is_all_muted() {
            return (false, 0.0);
        }
        if self.stem_gains.is_empty() {
            if !self.game_enabled
                && !self.discord_enabled
                && !self.mic_enabled
                && !self.other_enabled
            {
                return (false, 0.0);
            }
            let active_gain = if self.game_enabled {
                self.game_gain
            } else if self.discord_enabled {
                self.discord_gain
            } else if self.mic_enabled {
                self.mic_gain
            } else {
                self.other_gain
            };
            return (true, active_gain.clamp(0.0, 2.0));
        }
        (true, 1.0)
    }

    pub fn touches_stems(&self, known_ids: &[String]) -> bool {
        if self.is_all_muted() {
            return false;
        }
        if !self.is_unmodified_full_mix() {
            return true;
        }
        for id in known_ids {
            let (en, g) = self.effective_stem_gain(id);
            if !en || (g - 1.0).abs() >= 0.01 {
                return true;
            }
        }
        false
    }

    pub fn single_solo_role(&self) -> Option<(AudioTrackRole, f32)> {
        if !self.stem_gains.is_empty() {
            let mut active_roles: Vec<(AudioTrackRole, f32)> = Vec::new();
            let mut active_custom_keys = 0usize;
            for (k, &(en, g)) in &self.stem_gains {
                if en && g > 0.001 {
                    if let Some(role) = AudioTrackRole::parse_str(k) {
                        if role != AudioTrackRole::MasterMix {
                            if !active_roles.iter().any(|(r, _)| *r == role) {
                                active_roles.push((role, g));
                            }
                        }
                    } else {
                        active_custom_keys += 1;
                    }
                }
            }
            if active_custom_keys <= 1 && active_roles.len() == 1 {
                return Some(active_roles[0]);
            }
            return None;
        }
        let mut active = Vec::with_capacity(4);
        if self.game_enabled && self.game_gain > 0.001 {
            active.push((AudioTrackRole::Game, self.game_gain));
        }
        if self.discord_enabled && self.discord_gain > 0.001 {
            active.push((AudioTrackRole::Discord, self.discord_gain));
        }
        if self.mic_enabled && self.mic_gain > 0.001 {
            active.push((AudioTrackRole::Microphone, self.mic_gain));
        }
        if self.other_enabled && self.other_gain > 0.001 {
            active.push((AudioTrackRole::OtherApps, self.other_gain));
        }
        if active.len() == 1 {
            Some(active[0])
        } else {
            None
        }
    }
}

#[derive(Clone)]
pub(crate) struct DemuxedClip {
    pub(crate) metadata: ClipMetadata,
    pub(crate) sps: Vec<u8>,
    pub(crate) pps: Vec<u8>,
    pub(crate) video_packets: Vec<Arc<CompressedPacket>>,
    pub(crate) audio_tracks_packets: Vec<(AudioTrackMetadata, Vec<Arc<CompressedPacket>>)>,
}

fn ebml_read_id(data: &[u8], pos: usize) -> Option<(u32, usize)> {
    let b0 = *data.get(pos)?;
    if b0 & 0x80 != 0 {
        Some((b0 as u32, 1))
    } else if b0 & 0x40 != 0 {
        let b1 = *data.get(pos + 1)?;
        Some((((b0 as u32) << 8) | (b1 as u32), 2))
    } else if b0 & 0x20 != 0 {
        let b1 = *data.get(pos + 1)?;
        let b2 = *data.get(pos + 2)?;
        Some((((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32), 3))
    } else if b0 & 0x10 != 0 {
        let b1 = *data.get(pos + 1)?;
        let b2 = *data.get(pos + 2)?;
        let b3 = *data.get(pos + 3)?;
        Some((
            ((b0 as u32) << 24) | ((b1 as u32) << 16) | ((b2 as u32) << 8) | (b3 as u32),
            4,
        ))
    } else {
        None
    }
}

fn ebml_read_size(data: &[u8], pos: usize) -> Option<(u64, usize, bool)> {
    let b0 = *data.get(pos)?;
    if b0 == 0 {
        return None;
    }
    let lz = (b0.leading_zeros() as usize).min(7);
    let len = lz + 1;
    if pos + len > data.len() {
        return None;
    }
    let mask = (1u8 << (7 - lz)) - 1;
    let mut val = (b0 & mask) as u64;
    let mut all_ones = (b0 & mask) == mask;
    for i in 1..len {
        let b = data[pos + i];
        if b != 0xFF {
            all_ones = false;
        }
        val = (val << 8) | (b as u64);
    }
    Some((val, len, all_ones))
}

fn ebml_read_uint(payload: &[u8]) -> u64 {
    let mut v = 0u64;
    for &b in payload.iter().take(8) {
        v = (v << 8) | (b as u64);
    }
    v
}

fn ebml_read_float(payload: &[u8]) -> f64 {
    if payload.len() == 4 {
        let mut arr = [0u8; 4];
        arr.copy_from_slice(payload);
        f32::from_be_bytes(arr) as f64
    } else if payload.len() == 8 {
        let mut arr = [0u8; 8];
        arr.copy_from_slice(payload);
        f64::from_be_bytes(arr)
    } else {
        0.0
    }
}

fn parse_avcc_or_annexb_codec_private(priv_bytes: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut sps = Vec::new();
    let mut pps = Vec::new();
    if priv_bytes.len() >= 8 && priv_bytes[0] == 1 {
        let num_sps = (priv_bytes[5] & 0x1F) as usize;
        let mut pos = 6usize;
        for _ in 0..num_sps {
            if pos + 2 > priv_bytes.len() {
                break;
            }
            let slen = u16::from_be_bytes([priv_bytes[pos], priv_bytes[pos + 1]]) as usize;
            pos += 2;
            if pos + slen <= priv_bytes.len() {
                if sps.is_empty() {
                    sps = priv_bytes[pos..pos + slen].to_vec();
                }
                pos += slen;
            } else {
                break;
            }
        }
        if pos < priv_bytes.len() {
            let num_pps = priv_bytes[pos] as usize;
            pos += 1;
            for _ in 0..num_pps {
                if pos + 2 > priv_bytes.len() {
                    break;
                }
                let plen = u16::from_be_bytes([priv_bytes[pos], priv_bytes[pos + 1]]) as usize;
                pos += 2;
                if pos + plen <= priv_bytes.len() {
                    if pps.is_empty() {
                        pps = priv_bytes[pos..pos + plen].to_vec();
                    }
                    pos += plen;
                } else {
                    break;
                }
            }
        }
    } else {
        extract_sps_pps_from_annexb(priv_bytes, &mut sps, &mut pps);
    }
    (sps, pps)
}

fn extract_sps_pps_from_annexb(data: &[u8], sps: &mut Vec<u8>, pps: &mut Vec<u8>) {
    let mut nal_starts = Vec::new();
    let mut i = 0usize;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                nal_starts.push((i, i + 3));
                i += 3;
                continue;
            } else if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                nal_starts.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }
    for idx in 0..nal_starts.len() {
        let payload_start = nal_starts[idx].1;
        let payload_end = if idx + 1 < nal_starts.len() {
            nal_starts[idx + 1].0
        } else {
            data.len()
        };
        if payload_start < payload_end {
            let nal = &data[payload_start..payload_end];
            let nal_type = nal[0] & 0x1F;
            if nal_type == 7 && sps.is_empty() {
                *sps = nal.to_vec();
            } else if nal_type == 8 && pps.is_empty() {
                *pps = nal.to_vec();
            }
        }
    }
}

fn normalize_h264_packet_to_avcc(raw: &[u8], sps: &mut Vec<u8>, pps: &mut Vec<u8>) -> Bytes {
    let is_annexb = (raw.len() >= 4 && raw[0] == 0 && raw[1] == 0 && raw[2] == 0 && raw[3] == 1)
        || (raw.len() >= 3 && raw[0] == 0 && raw[1] == 0 && raw[2] == 1);
    if !is_annexb {
        if sps.is_empty() || pps.is_empty() {
            let mut pos = 0usize;
            while pos + 4 <= raw.len() {
                let nlen =
                    u32::from_be_bytes([raw[pos], raw[pos + 1], raw[pos + 2], raw[pos + 3]])
                        as usize;
                pos += 4;
                if nlen == 0 || pos + nlen > raw.len() {
                    break;
                }
                let ntype = raw[pos] & 0x1F;
                if ntype == 7 && sps.is_empty() {
                    *sps = raw[pos..pos + nlen].to_vec();
                } else if ntype == 8 && pps.is_empty() {
                    *pps = raw[pos..pos + nlen].to_vec();
                }
                pos += nlen;
            }
        }
        return Bytes::copy_from_slice(raw);
    }

    if sps.is_empty() || pps.is_empty() {
        extract_sps_pps_from_annexb(raw, sps, pps);
    }

    let mut nal_starts = Vec::new();
    let mut i = 0usize;
    while i + 3 < raw.len() {
        if raw[i] == 0 && raw[i + 1] == 0 {
            if raw[i + 2] == 1 {
                nal_starts.push((i, i + 3));
                i += 3;
                continue;
            } else if i + 4 <= raw.len() && raw[i + 2] == 0 && raw[i + 3] == 1 {
                nal_starts.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }

    let mut avcc = Vec::with_capacity(raw.len() + 16);
    for idx in 0..nal_starts.len() {
        let p_start = nal_starts[idx].1;
        let p_end = if idx + 1 < nal_starts.len() {
            nal_starts[idx + 1].0
        } else {
            raw.len()
        };
        if p_start < p_end {
            let nal = &raw[p_start..p_end];
            avcc.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            avcc.extend_from_slice(nal);
        }
    }
    Bytes::from(avcc)
}

fn split_mkv_block_frames<'a>(block: &'a [u8], header_end: usize, lacing_mode: u8) -> Vec<&'a [u8]> {
    if header_end >= block.len() {
        return Vec::new();
    }
    let payload = &block[header_end..];
    if lacing_mode == 0 || payload.is_empty() {
        return vec![payload];
    }
    let frame_count = (payload[0] as usize) + 1;
    let mut pos = 1usize;
    let mut sizes: Vec<usize> = Vec::with_capacity(frame_count);

    match lacing_mode {
        1 => {
            for _ in 0..(frame_count.saturating_sub(1)) {
                let mut sz = 0usize;
                while pos < payload.len() {
                    let b = payload[pos];
                    pos += 1;
                    sz += b as usize;
                    if b < 255 {
                        break;
                    }
                }
                sizes.push(sz);
            }
        }
        2 => {
            let rem = payload.len().saturating_sub(1);
            let each = rem / frame_count.max(1);
            for _ in 0..(frame_count.saturating_sub(1)) {
                sizes.push(each);
            }
        }
        3 => {
            let mut last_sz: i64 = 0;
            for f_idx in 0..(frame_count.saturating_sub(1)) {
                let Some((val, vlen, _)) = ebml_read_size(payload, pos) else {
                    break;
                };
                pos += vlen;
                let sz = if f_idx == 0 {
                    val as i64
                } else {
                    let bias = (1i64 << (7 * vlen - 1)) - 1;
                    last_sz + ((val as i64) - bias)
                };
                last_sz = sz.max(0);
                sizes.push(last_sz as usize);
            }
        }
        _ => return vec![payload],
    }

    let mut out = Vec::with_capacity(frame_count);
    for sz in sizes {
        if pos + sz <= payload.len() {
            out.push(&payload[pos..pos + sz]);
            pos += sz;
        } else {
            break;
        }
    }
    if pos < payload.len() {
        out.push(&payload[pos..]);
    }
    out
}

fn validate_ebml_level(data: &[u8], depth: usize) -> Result<(), String> {
    if depth > 8 {
        return Ok(());
    }
    let mut pos = 0usize;
    while pos < data.len() {
        let Some((id, id_len)) = ebml_read_id(data, pos) else {
            return Err("truncated or invalid EBML element ID".to_string());
        };
        let sz_pos = pos
            .checked_add(id_len)
            .ok_or_else(|| "EBML offset overflow".to_string())?;
        let Some((sz, sz_len, is_unk)) = ebml_read_size(data, sz_pos) else {
            return Err("truncated or invalid EBML element size".to_string());
        };
        let body_start = sz_pos
            .checked_add(sz_len)
            .ok_or_else(|| "EBML body start overflow".to_string())?;
        let body_end = if !is_unk {
            let sz_usize =
                usize::try_from(sz).map_err(|_| "EBML element size exceeds usize".to_string())?;
            let end = body_start
                .checked_add(sz_usize)
                .ok_or_else(|| "EBML element size overflow".to_string())?;
            if end > data.len() {
                return Err("EBML element size exceeds remaining buffer".to_string());
            }
            end
        } else if id == 0x18538067 || id == 0x1F43B675 {
            data.len()
        } else {
            return Err("EBML non-master element has reserved unknown size".to_string());
        };
        if matches!(
            id,
            0x1A45DFA3 | 0x18538067 | 0x1549A966 | 0x1654AE6B | 0xAE | 0xE0 | 0xE1 | 0x1F43B675
        ) && body_end > body_start
        {
            validate_ebml_level(&data[body_start..body_end], depth + 1)?;
        }
        pos = body_end;
    }
    Ok(())
}

fn validate_mp4_atoms_recursive(data: &[u8], depth: usize) -> Result<(), String> {
    if depth > 8 {
        return Ok(());
    }
    let mut pos = 0usize;
    while pos < data.len() {
        let rem = data.len() - pos;
        if rem < 8 {
            return Err("truncated MP4 atom header".to_string());
        }
        let sz32 =
            u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as u64;
        let kind = &data[pos + 4..pos + 8];
        let (atom_size, hdr_len) = if sz32 == 1 {
            if rem < 16 {
                return Err("truncated 64-bit MP4 atom header".to_string());
            }
            let sz64 = u64::from_be_bytes([
                data[pos + 8],
                data[pos + 9],
                data[pos + 10],
                data[pos + 11],
                data[pos + 12],
                data[pos + 13],
                data[pos + 14],
                data[pos + 15],
            ]);
            if sz64 < 16 {
                return Err("invalid 64-bit MP4 atom size (< 16)".to_string());
            }
            (sz64, 16usize)
        } else if sz32 == 0 {
            return Err("zero-length MP4 atom prohibited".to_string());
        } else if sz32 < 8 {
            return Err("invalid MP4 atom size (< 8)".to_string());
        } else {
            (sz32, 8usize)
        };
        let atom_usize = usize::try_from(atom_size)
            .map_err(|_| "MP4 atom size exceeds address space".to_string())?;
        let next_pos = pos
            .checked_add(atom_usize)
            .ok_or_else(|| "MP4 atom offset overflow".to_string())?;
        if next_pos > data.len() {
            return Err("MP4 atom size exceeds remaining file length".to_string());
        }
        if matches!(
            kind,
            b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" | b"udta" | b"edts"
        ) && next_pos > pos + hdr_len
        {
            validate_mp4_atoms_recursive(&data[pos + hdr_len..next_pos], depth + 1)?;
        }
        pos = next_pos;
    }
    Ok(())
}

pub fn validate_ebml_or_mp4_bounds(data: &[u8]) -> Result<(), String> {
    if data.len() < 8 {
        return Err("container input truncated (< 8 bytes)".to_string());
    }
    if data.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return validate_ebml_level(data, 0);
    }
    validate_mp4_atoms_recursive(data, 0)
}

pub(crate) fn inventory_demuxed_streams(demuxed: &DemuxedClip) -> Vec<StreamInventoryEntry> {
    let mut out = Vec::new();
    let mut next_idx = 0usize;
    if let Some(vid_tid) = demuxed.metadata.video_track_id {
        let v_bytes: u64 = demuxed
            .video_packets
            .iter()
            .map(|p| p.data.len() as u64)
            .sum();
        let mut v_priv = demuxed.sps.clone();
        v_priv.extend_from_slice(&demuxed.pps);
        out.push(StreamInventoryEntry {
            stream_index: next_idx,
            track_id: vid_tid,
            codec: "H264".to_string(),
            stream_kind: "video".to_string(),
            label: "Video".to_string(),
            sample_rate: demuxed.metadata.fps,
            channels: 0,
            duration_ms: demuxed.metadata.duration_ms,
            packet_count: demuxed.video_packets.len() as u32,
            total_bytes: v_bytes,
            codec_private: v_priv,
        });
        next_idx += 1;
    }
    for (meta, pkts) in &demuxed.audio_tracks_packets {
        out.push(StreamInventoryEntry {
            stream_index: next_idx,
            track_id: meta.track_id,
            codec: "AAC".to_string(),
            stream_kind: format!("audio:{}", meta.role.short_suffix()),
            label: meta.label.clone(),
            sample_rate: meta.sample_rate,
            channels: meta.channels,
            duration_ms: meta.duration_ms,
            packet_count: pkts.len() as u32,
            total_bytes: meta.total_bytes,
            codec_private: meta.codec_private.clone(),
        });
        next_idx += 1;
    }
    out
}

pub fn inventory_clip_streams(input_path: impl AsRef<Path>) -> Result<Vec<StreamInventoryEntry>, String> {
    let demuxed = demux_clip_full(input_path.as_ref())?;
    Ok(inventory_demuxed_streams(&demuxed))
}

pub fn probe_clip_header_fast(input_path: impl AsRef<Path>) -> Result<(f64, bool), String> {
    let path = input_path.as_ref();
    let mut file = File::open(path)
        .map_err(|e| format!("failed to open clip '{}': {e}", path.display()))?;
    let file_size = file
        .metadata()
        .map_err(|e| format!("failed to read metadata '{}': {e}", path.display()))?
        .len();
    if file_size == 0 {
        return Err("clip file is empty".to_string());
    }

    let mut magic = [0u8; 4];
    if file.read_exact(&mut magic).is_ok() && magic == [0x1A, 0x45, 0xDF, 0xA3] {
        let mut head_buf = vec![0u8; (file_size.min(64 * 1024)) as usize];
        head_buf[..4].copy_from_slice(&magic);
        let n = file.read(&mut head_buf[4..]).unwrap_or(0);
        head_buf.truncate(4 + n);

        let mut tc_scale_ns: u64 = 1_000_000;
        let mut dur_scaled: f64 = 0.0;
        let mut audio_track_count = 0usize;

        let mut pos = 0usize;
        while pos < head_buf.len() {
            let Some((id, id_len)) = ebml_read_id(&head_buf, pos) else {
                break;
            };
            let Some((sz, sz_len, is_unk)) = ebml_read_size(&head_buf, pos + id_len) else {
                break;
            };
            let body_start = pos + id_len + sz_len;
            if id == 0x18538067 {
                pos = body_start;
                continue;
            }
            if id == 0x1F43B675 {
                break;
            }
            let body_end = if is_unk {
                head_buf.len()
            } else {
                (body_start + (sz as usize)).min(head_buf.len())
            };
            let body = &head_buf[body_start..body_end];
            if id == 0x1549A966 {
                let mut ip = 0usize;
                while ip < body.len() {
                    let Some((iid, ilen)) = ebml_read_id(body, ip) else {
                        break;
                    };
                    let Some((isz, islen, _)) = ebml_read_size(body, ip + ilen) else {
                        break;
                    };
                    let ib_start = ip + ilen + islen;
                    let ib_end = (ib_start + (isz as usize)).min(body.len());
                    if iid == 0x2AD7B1 {
                        tc_scale_ns = ebml_read_uint(&body[ib_start..ib_end]).max(1);
                    } else if iid == 0x4489 {
                        dur_scaled = ebml_read_float(&body[ib_start..ib_end]);
                    }
                    ip = ib_end;
                }
            } else if id == 0x1654AE6B {
                let mut tp = 0usize;
                while tp < body.len() {
                    let Some((tid, tlen)) = ebml_read_id(body, tp) else {
                        break;
                    };
                    let Some((tsz, tslen, _)) = ebml_read_size(body, tp + tlen) else {
                        break;
                    };
                    let tb_start = tp + tlen + tslen;
                    let tb_end = (tb_start + (tsz as usize)).min(body.len());
                    if tid == 0xAE {
                        let entry = &body[tb_start..tb_end];
                        let mut ep = 0usize;
                        while ep < entry.len() {
                            let Some((eid, elen)) = ebml_read_id(entry, ep) else {
                                break;
                            };
                            let Some((esz, eslen, _)) = ebml_read_size(entry, ep + elen) else {
                                break;
                            };
                            let eb_start = ep + elen + eslen;
                            let eb_end = (eb_start + (esz as usize)).min(entry.len());
                            if eid == 0x83 && ebml_read_uint(&entry[eb_start..eb_end]) == 2 {
                                audio_track_count += 1;
                            }
                            ep = eb_end;
                        }
                    }
                    tp = tb_end;
                }
            }
            pos = body_end;
        }

        let dur_ms = ((dur_scaled * (tc_scale_ns as f64)) / 1_000_000.0).round() as u64;
        let dur_secs = if dur_ms > 100 {
            dur_ms as f64 / 1000.0
        } else {
            15.0
        };
        return Ok((dur_secs.max(1.0), audio_track_count >= 2));
    }

    let file = File::open(path)
        .map_err(|e| format!("failed to reopen clip '{}': {e}", path.display()))?;
    let reader = CachedSeekReader::with_capacity(file, file_size, 128 * 1024);
    let mp4 = Mp4Reader::read_header(reader, file_size)
        .map_err(|e| format!("invalid MP4 header '{}': {e}", path.display()))?;

    let mut v_dur_ms = mp4.duration().as_millis() as u64;
    let mut audio_track_count = 0usize;
    for track in mp4.tracks().values() {
        match track.track_type() {
            Ok(TrackType::Video) => {
                let td = track.duration().as_millis() as u64;
                if td > 0 {
                    v_dur_ms = td;
                }
            }
            Ok(TrackType::Audio) => {
                audio_track_count += 1;
            }
            _ => {}
        }
    }
    let dur_secs = (v_dur_ms as f64 / 1000.0).max(1.0);
    Ok((dur_secs, audio_track_count >= 2))
}

pub(crate) fn demux_mkv_full(input_path: &Path) -> Result<DemuxedClip, String> {
    let raw_bytes = std::fs::read(input_path)
        .map_err(|e| format!("failed to read MKV file '{}': {e}", input_path.display()))?;
    let file_size = raw_bytes.len() as u64;
    if file_size < 16 {
        return Err("MKV file is too small".to_string());
    }

    let mut tc_scale_ns: u64 = 1_000_000;
    let mut duration_scaled: f64 = 0.0;
    let mut video_track_num: Option<u64> = None;
    let mut src_w: u32 = 1920;
    let mut src_h: u32 = 1080;
    let mut default_frame_ns: u64 = 0;
    let mut sps: Vec<u8> = Vec::new();
    let mut pps: Vec<u8> = Vec::new();

    struct MkvAudioTrackDef {
        track_num: u64,
        track_name: Option<String>,
        sample_rate: u32,
        channels: u16,
        codec_private: Vec<u8>,
        packets: Vec<Arc<CompressedPacket>>,
        total_bytes: u64,
    }
    let mut audio_tracks: Vec<MkvAudioTrackDef> = Vec::new();
    let mut video_packets: Vec<Arc<CompressedPacket>> = Vec::new();
    let mut keyframe_timestamps_ms: Vec<u64> = Vec::new();

    let mut pos = 0usize;
    while pos < raw_bytes.len() {
        let Some((id, id_len)) = ebml_read_id(&raw_bytes, pos) else {
            break;
        };
        let Some((sz, sz_len, is_unk)) = ebml_read_size(&raw_bytes, pos + id_len) else {
            break;
        };
        let body_start = pos + id_len + sz_len;
        if id == 0x18538067 {
            pos = body_start;
            continue;
        }
        let body_end = if is_unk {
            raw_bytes.len()
        } else {
            (body_start + (sz as usize)).min(raw_bytes.len())
        };
        let body = &raw_bytes[body_start..body_end];

        match id {
            0x1549A966 => {
                let mut ip = 0usize;
                while ip < body.len() {
                    let Some((iid, ilen)) = ebml_read_id(body, ip) else {
                        break;
                    };
                    let Some((isz, islen, _)) = ebml_read_size(body, ip + ilen) else {
                        break;
                    };
                    let ib_start = ip + ilen + islen;
                    let ib_end = (ib_start + (isz as usize)).min(body.len());
                    if iid == 0x2AD7B1 {
                        tc_scale_ns = ebml_read_uint(&body[ib_start..ib_end]).max(1);
                    } else if iid == 0x4489 {
                        duration_scaled = ebml_read_float(&body[ib_start..ib_end]);
                    }
                    ip = ib_end;
                }
            }
            0x1654AE6B => {
                let mut tp = 0usize;
                while tp < body.len() {
                    let Some((tid, tlen)) = ebml_read_id(body, tp) else {
                        break;
                    };
                    let Some((tsz, tslen, _)) = ebml_read_size(body, tp + tlen) else {
                        break;
                    };
                    let tb_start = tp + tlen + tslen;
                    let tb_end = (tb_start + (tsz as usize)).min(body.len());
                    if tid == 0xAE {
                        let entry = &body[tb_start..tb_end];
                        let mut t_num = 0u64;
                        let mut t_type = 0u64;
                        let mut codec_priv: &[u8] = &[];
                        let mut def_dur = 0u64;
                        let mut vw = 1920u32;
                        let mut vh = 1080u32;
                        let mut srate = 48_000u32;
                        let mut a_channels = 2u16;
                        let mut t_name: Option<String> = None;

                        let mut ep = 0usize;
                        while ep < entry.len() {
                            let Some((eid, elen)) = ebml_read_id(entry, ep) else {
                                break;
                            };
                            let Some((esz, eslen, _)) = ebml_read_size(entry, ep + elen) else {
                                break;
                            };
                            let eb_start = ep + elen + eslen;
                            let eb_end = (eb_start + (esz as usize)).min(entry.len());
                            let epay = &entry[eb_start..eb_end];
                            match eid {
                                0xD7 => t_num = ebml_read_uint(epay),
                                0x83 => t_type = ebml_read_uint(epay),
                                0x536E => {
                                    t_name = std::str::from_utf8(epay)
                                        .ok()
                                        .map(|s| s.trim().to_string())
                                        .filter(|s| !s.is_empty());
                                }
                                0x63A2 => codec_priv = epay,
                                0x23E383 => def_dur = ebml_read_uint(epay),
                                0xE0 => {
                                    let mut vp = 0usize;
                                    while vp < epay.len() {
                                        let Some((vid, vlen)) = ebml_read_id(epay, vp) else {
                                            break;
                                        };
                                        let Some((vsz, vslen, _)) =
                                            ebml_read_size(epay, vp + vlen)
                                        else {
                                            break;
                                        };
                                        let vb_s = vp + vlen + vslen;
                                        let vb_e = (vb_s + (vsz as usize)).min(epay.len());
                                        if vid == 0xB0 {
                                            vw = ebml_read_uint(&epay[vb_s..vb_e]).max(64) as u32;
                                        } else if vid == 0xBA {
                                            vh = ebml_read_uint(&epay[vb_s..vb_e]).max(64) as u32;
                                        }
                                        vp = vb_e;
                                    }
                                }
                                0xE1 => {
                                    let mut ap = 0usize;
                                    while ap < epay.len() {
                                        let Some((aid, alen)) = ebml_read_id(epay, ap) else {
                                            break;
                                        };
                                        let Some((asz, aslen, _)) =
                                            ebml_read_size(epay, ap + alen)
                                        else {
                                            break;
                                        };
                                        let ab_s = ap + alen + aslen;
                                        let ab_e = (ab_s + (asz as usize)).min(epay.len());
                                        if aid == 0xB5 {
                                            let f = ebml_read_float(&epay[ab_s..ab_e]);
                                            if f >= 8000.0 {
                                                srate = f.round() as u32;
                                            }
                                        } else if aid == 0x9F {
                                            let ch = ebml_read_uint(&epay[ab_s..ab_e]);
                                            if (1..=8).contains(&ch) {
                                                a_channels = ch as u16;
                                            }
                                        }
                                        ap = ab_e;
                                    }
                                }
                                _ => {}
                            }
                            ep = eb_end;
                        }

                        if t_type == 1 && video_track_num.is_none() && t_num > 0 {
                            video_track_num = Some(t_num);
                            src_w = vw;
                            src_h = vh;
                            default_frame_ns = def_dur;
                            if !codec_priv.is_empty() {
                                let (s, p) = parse_avcc_or_annexb_codec_private(codec_priv);
                                sps = s;
                                pps = p;
                            }
                        } else if t_type == 2 && t_num > 0 {
                            if let Some((asc_sr, asc_ch)) =
                                crate::audio::parse_aac_audio_specific_config(codec_priv)
                            {
                                if srate == 48_000 && asc_sr != 48_000 {
                                    srate = asc_sr;
                                }
                                if a_channels == 2 && asc_ch != 2 {
                                    a_channels = asc_ch;
                                }
                            }
                            let a_priv = if codec_priv.len() >= 2 {
                                codec_priv.to_vec()
                            } else {
                                crate::audio::build_aac_audio_specific_config(srate, a_channels)
                                    .to_vec()
                            };
                            audio_tracks.push(MkvAudioTrackDef {
                                track_num: t_num,
                                track_name: t_name,
                                sample_rate: srate,
                                channels: a_channels,
                                codec_private: a_priv,
                                packets: Vec::new(),
                                total_bytes: 0,
                            });
                        }
                    }
                    tp = tb_end;
                }
            }
            0x1F43B675 => {
                let mut cluster_tc: u64 = 0;
                let mut cp = 0usize;
                while cp < body.len() {
                    let Some((cid, clen)) = ebml_read_id(body, cp) else {
                        break;
                    };
                    let Some((csz, cslen, c_unk)) = ebml_read_size(body, cp + clen) else {
                        break;
                    };
                    let cb_start = cp + clen + cslen;
                    if c_unk && cid == 0x1F43B675 {
                        break;
                    }
                    let cb_end = if c_unk {
                        body.len()
                    } else {
                        (cb_start + (csz as usize)).min(body.len())
                    };
                    let cpay = &body[cb_start..cb_end];

                    if cid == 0xE7 {
                        cluster_tc = ebml_read_uint(cpay);
                    } else if cid == 0xA3 || cid == 0xA0 {
                        let (block_slice, is_simple, has_ref_block) = if cid == 0xA3 {
                            (Some(cpay), true, false)
                        } else {
                            let mut blk_opt: Option<&[u8]> = None;
                            let mut has_ref = false;
                            let mut bgp = 0usize;
                            while bgp < cpay.len() {
                                let Some((bid, blen)) = ebml_read_id(cpay, bgp) else {
                                    break;
                                };
                                let Some((bsz, bslen, _)) = ebml_read_size(cpay, bgp + blen) else {
                                    break;
                                };
                                let bb_s = bgp + blen + bslen;
                                let bb_e = (bb_s + (bsz as usize)).min(cpay.len());
                                if bid == 0xA1 {
                                    blk_opt = Some(&cpay[bb_s..bb_e]);
                                } else if bid == 0xFB {
                                    has_ref = true;
                                }
                                bgp = bb_e;
                            }
                            (blk_opt, false, has_ref)
                        };

                        if let Some(blk) = block_slice {
                            if let Some((t_num, vlen, _)) = ebml_read_size(blk, 0) {
                                if blk.len() >= vlen + 3 {
                                    let rel_tc =
                                        i16::from_be_bytes([blk[vlen], blk[vlen + 1]]) as i64;
                                    let flags = blk[vlen + 2];
                                    let is_kf = if is_simple {
                                        (flags & 0x80) != 0
                                    } else {
                                        !has_ref_block
                                    };
                                    let lacing = (flags >> 1) & 0x03;
                                    let abs_tc = ((cluster_tc as i64) + rel_tc).max(0) as u128;
                                    let pts_ms =
                                        ((abs_tc * (tc_scale_ns as u128)) / 1_000_000) as u64;

                                    let frames = split_mkv_block_frames(blk, vlen + 3, lacing);
                                    if Some(t_num) == video_track_num {
                                        let nom_dur_ms = if default_frame_ns > 0 {
                                            (default_frame_ns / 1_000_000).max(1) as i64
                                        } else {
                                            16
                                        };
                                        for (f_idx, f_bytes) in frames.iter().enumerate() {
                                            if f_bytes.is_empty() {
                                                continue;
                                            }
                                            let f_pts =
                                                pts_ms + (f_idx as u64) * (nom_dur_ms as u64);
                                            let avcc_bytes = normalize_h264_packet_to_avcc(
                                                f_bytes, &mut sps, &mut pps,
                                            );
                                            if is_kf && f_idx == 0 {
                                                keyframe_timestamps_ms.push(f_pts);
                                            }
                                            video_packets.push(Arc::new(CompressedPacket {
                                                kind: PacketKind::Video,
                                                pts_ms: f_pts,
                                                pts: f_pts as i64,
                                                dts: f_pts as i64,
                                                duration: nom_dur_ms,
                                                is_keyframe: is_kf && f_idx == 0,
                                                data: avcc_bytes,
                                                stems: None,
                                            }));
                                        }
                                    } else if let Some(a_def) =
                                        audio_tracks.iter_mut().find(|a| a.track_num == t_num)
                                    {
                                        for (f_idx, f_bytes) in frames.iter().enumerate() {
                                            if f_bytes.is_empty() {
                                                continue;
                                            }
                                            let clean_aac = if f_bytes.len() > 7
                                                && f_bytes[0] == 0xFF
                                                && (f_bytes[1] & 0xF0) == 0xF0
                                            {
                                                let hdr_len = if (f_bytes[1] & 0x01) == 0 {
                                                    9
                                                } else {
                                                    7
                                                };
                                                if f_bytes.len() > hdr_len {
                                                    &f_bytes[hdr_len..]
                                                } else {
                                                    *f_bytes
                                                }
                                            } else {
                                                *f_bytes
                                            };
                                            let f_pts = pts_ms + (f_idx as u64) * 21;
                                            let start_ticks = (f_pts * 48_000) / 1000;
                                            a_def.total_bytes += clean_aac.len() as u64;
                                            a_def.packets.push(Arc::new(CompressedPacket {
                                                kind: PacketKind::Audio,
                                                pts_ms: f_pts,
                                                pts: start_ticks as i64,
                                                dts: start_ticks as i64,
                                                duration: 1024,
                                                is_keyframe: true,
                                                data: Bytes::copy_from_slice(clean_aac),
                                                stems: None,
                                            }));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    cp = cb_end;
                }
            }
            _ => {}
        }
        pos = body_end;
    }

    if video_packets.is_empty() {
        return Err("MKV clip contains no readable H.264 video packets".to_string());
    }

    video_packets.sort_by_key(|p| p.pts_ms);
    for i in 0..video_packets.len() {
        if i + 1 < video_packets.len() {
            let d = video_packets[i + 1]
                .pts_ms
                .saturating_sub(video_packets[i].pts_ms)
                .clamp(1, 1000) as i64;
            if let Some(pkt) = Arc::get_mut(&mut video_packets[i]) {
                pkt.duration = d;
            }
        }
    }

    let mut v_dur_ms = ((duration_scaled * (tc_scale_ns as f64)) / 1_000_000.0).round() as u64;
    if let Some(last_v) = video_packets.last() {
        let last_end = last_v.pts_ms.saturating_add(last_v.duration.max(16) as u64);
        if v_dur_ms < last_end {
            v_dur_ms = last_end;
        }
    }

    let fps = if !video_packets.is_empty() && v_dur_ms > 0 {
        (((video_packets.len() as u64 * 1000) + (v_dur_ms / 2)) / v_dur_ms.max(1)) as u32
    } else {
        60
    }
    .clamp(15, 240);

    let mut audio_tracks_meta = Vec::with_capacity(audio_tracks.len());
    let mut audio_tracks_packets = Vec::with_capacity(audio_tracks.len());

    for (audio_idx, mut a_def) in audio_tracks.into_iter().enumerate() {
        a_def.packets.sort_by_key(|p| p.pts_ms);
        let role = AudioTrackRole::from_label_or_index(audio_idx, a_def.track_name.as_deref(), None);
        let eff_dur = a_def
            .packets
            .last()
            .map(|p| p.pts_ms + 21)
            .unwrap_or(v_dur_ms);
        let label = a_def
            .track_name
            .unwrap_or_else(|| role.label().to_string());
        let sr = a_def.sample_rate.max(8000);
        let meta = AudioTrackMetadata {
            track_id: a_def.track_num as u32,
            audio_index: audio_idx,
            role,
            label,
            timescale: sr,
            sample_count: a_def.packets.len() as u32,
            duration_ms: eff_dur,
            total_bytes: a_def.total_bytes,
            sample_rate: sr,
            channels: a_def.channels.max(1),
            codec_private: a_def.codec_private,
        };
        audio_tracks_meta.push(meta.clone());
        audio_tracks_packets.push((meta, a_def.packets));
    }

    let raw_has_stems = audio_tracks_meta.len() >= 2;
    let stems = resolve_clip_stems_from_sidecar_or_tracks(
        input_path,
        raw_has_stems,
        &audio_tracks_meta,
    );
    for (stem_idx, stem_entry) in stems.iter().enumerate() {
        let trk_idx = stem_idx + 1;
        if let Some(m) = audio_tracks_meta.get_mut(trk_idx) {
            m.role = AudioTrackRole::from_label_or_index(
                trk_idx,
                Some(&stem_entry.display_name),
                Some(&stem_entry.id),
            );
            if let Some((pm, _)) = audio_tracks_packets.get_mut(trk_idx) {
                pm.role = m.role;
            }
        }
    }
    maybe_reconcile_inverted_game_mic_tracks(&mut audio_tracks_meta, &mut audio_tracks_packets);
    let has_separated_stems = raw_has_stems && !stems.is_empty();

    if audio_tracks_packets.len() >= 2 && has_separated_stems {
        let master_len = audio_tracks_packets[0].1.len();
        let mut enriched_master = Vec::with_capacity(master_len);
        let sil_aac = build_silent_aac_packet(128);
        let role_pkt_at = |target_role: AudioTrackRole,
                           fallback_idx: usize,
                           pkt_i: usize,
                           target_pts: u64|
         -> Bytes {
            let lookup_by_pts = |pkts: &[Arc<CompressedPacket>]| -> Option<Bytes> {
                pkts.get(pkt_i)
                    .filter(|p| p.pts_ms.abs_diff(target_pts) <= 15)
                    .or_else(|| {
                        let pos = pkts.partition_point(|p| p.pts_ms + 15 < target_pts);
                        pkts.get(pos).filter(|p| p.pts_ms.abs_diff(target_pts) <= 15)
                    })
                    .map(|p| p.data.clone())
            };
            if let Some((_, pkts)) = audio_tracks_packets
                .iter()
                .skip(1)
                .find(|(m, _)| m.role == target_role)
            {
                if let Some(b) = lookup_by_pts(pkts) {
                    return b;
                }
            }
            if audio_tracks_packets.len() >= 5 {
                if let Some((_, pkts)) = audio_tracks_packets.get(fallback_idx) {
                    if let Some(b) = lookup_by_pts(pkts) {
                        return b;
                    }
                }
            }
            sil_aac.clone()
        };
        for i in 0..master_len {
            let base_pkt = &audio_tracks_packets[0].1[i];
            let target_pts = base_pkt.pts_ms;
            let game_b = role_pkt_at(AudioTrackRole::Game, 1, i, target_pts);
            let discord_b = role_pkt_at(AudioTrackRole::Discord, 2, i, target_pts);
            let mic_b = role_pkt_at(AudioTrackRole::Microphone, 3, i, target_pts);
            let other_b = role_pkt_at(AudioTrackRole::OtherApps, 4, i, target_pts);

            let mut dyn_stems = Vec::with_capacity(audio_tracks_packets.len().saturating_sub(1));
            for (stem_idx, (_, trk_pkts)) in audio_tracks_packets.iter().skip(1).enumerate() {
                let target_pts = base_pkt.pts_ms;
                let s_data = trk_pkts
                    .get(i)
                    .filter(|p| p.pts_ms.abs_diff(target_pts) <= 15)
                    .or_else(|| {
                        let pos = trk_pkts.partition_point(|p| p.pts_ms + 15 < target_pts);
                        trk_pkts.get(pos).filter(|p| p.pts_ms.abs_diff(target_pts) <= 15)
                    })
                    .map(|p| p.data.clone())
                    .unwrap_or_else(|| sil_aac.clone());
                if let Some(s_meta) = stems.get(stem_idx) {
                    dyn_stems.push(crate::recorder::buffer::DynamicEncodedStem {
                        id: s_meta.id.clone(),
                        executable: s_meta.executable.clone(),
                        display_name: s_meta.display_name.clone(),
                        icon_path: s_meta.icon_path.clone(),
                        data: s_data,
                    });
                }
            }

            enriched_master.push(Arc::new(CompressedPacket {
                kind: PacketKind::Audio,
                pts_ms: base_pkt.pts_ms,
                pts: base_pkt.pts,
                dts: base_pkt.dts,
                duration: base_pkt.duration,
                is_keyframe: true,
                data: base_pkt.data.clone(),
                stems: Some(Arc::new(AudioStemPackets {
                    game: game_b,
                    discord: discord_b,
                    mic: mic_b,
                    other: other_b,
                    dynamic_stems: dyn_stems,
                })),
            }));
        }
        audio_tracks_packets[0].1 = enriched_master;
    }

    let metadata = ClipMetadata {
        path: input_path.to_path_buf(),
        file_size_bytes: file_size,
        duration_ms: v_dur_ms,
        width: src_w,
        height: src_h,
        fps,
        video_track_id: video_track_num.map(|n| n as u32),
        video_sample_count: video_packets.len() as u32,
        keyframe_timestamps_ms,
        audio_tracks: audio_tracks_meta,
        has_separated_stems,
        stems,
    };

    Ok(DemuxedClip {
        metadata,
        sps,
        pps,
        video_packets,
        audio_tracks_packets,
    })
}

pub fn demux_mkv_for_discord(
    input_path: &Path,
) -> Result<
    (
        u32,
        u32,
        u32,
        u64,
        Vec<u8>,
        Vec<u8>,
        Vec<(u64, bool, Bytes)>,
        Vec<Arc<CompressedPacket>>,
        u64,
    ),
    String,
> {
    let demuxed = demux_mkv_full(input_path)?;
    let video_samples: Vec<(u64, bool, Bytes)> = demuxed
        .video_packets
        .iter()
        .map(|p| (p.pts_ms, p.is_keyframe, p.data.clone()))
        .collect();
    let (audio_packets, audio_total_bytes) =
        if let Some((meta, pkts)) = demuxed.audio_tracks_packets.into_iter().next() {
            (pkts, meta.total_bytes)
        } else {
            (Vec::new(), 0)
        };
    Ok((
        demuxed.metadata.width,
        demuxed.metadata.height,
        demuxed.metadata.fps,
        demuxed.metadata.duration_ms,
        demuxed.sps,
        demuxed.pps,
        video_samples,
        audio_packets,
        audio_total_bytes,
    ))
}

static DEMUX_CLIP_CACHE: std::sync::OnceLock<
    std::sync::Mutex<std::collections::VecDeque<(PathBuf, u64, u64, DemuxedClip)>>,
> = std::sync::OnceLock::new();

pub fn clear_demux_clip_cache() {
    if let Some(lock) = DEMUX_CLIP_CACHE.get() {
        if let Ok(mut g) = lock.lock() {
            g.clear();
            g.shrink_to_fit();
        }
    }
}

pub(crate) fn demux_clip_full(input_path: &Path) -> Result<DemuxedClip, String> {
    let (sz, mt) = file_size_and_mtime(input_path);
    let cache = DEMUX_CLIP_CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::VecDeque::new()));
    if sz > 0 {
        if let Ok(guard) = cache.lock() {
            for (p, c_sz, c_mt, clip) in guard.iter() {
                if p == input_path && *c_sz == sz && *c_mt == mt {
                    return Ok(clip.clone());
                }
            }
        }
    }
    let res = if let Ok(mut f) = File::open(input_path) {
        let mut magic = [0u8; 4];
        if f.read_exact(&mut magic).is_ok() && magic == [0x1A, 0x45, 0xDF, 0xA3] {
            demux_mkv_full(input_path)
        } else {
            demux_mp4_full(input_path, None)
        }
    } else {
        demux_mp4_full(input_path, None)
    }?;
    if sz > 0 && sz <= 24 * 1024 * 1024 {
        if let Ok(mut guard) = cache.lock() {
            while !guard.is_empty() {
                guard.pop_front();
            }
            guard.push_back((input_path.to_path_buf(), sz, mt, res.clone()));
        }
    }
    Ok(res)
}

fn maybe_reconcile_inverted_game_mic_tracks(
    audio_tracks_meta: &mut [AudioTrackMetadata],
    audio_tracks_packets: &mut [(AudioTrackMetadata, Vec<Arc<CompressedPacket>>)],
) {
    if audio_tracks_packets.len() < 3 {
        return;
    }
    let i_game = audio_tracks_packets
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, (m, _))| m.role == AudioTrackRole::Game)
        .map(|(i, _)| i);
    let i_mic = audio_tracks_packets
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, (m, _))| m.role == AudioTrackRole::Microphone)
        .map(|(i, _)| i);
    let (Some(ig), Some(im)) = (i_game, i_mic) else {
        return;
    };
    if ig == im {
        return;
    }

    #[cfg(windows)]
    {
        let master_pkts = &audio_tracks_packets[0].1;
        let game_pkts = &audio_tracks_packets[ig].1;
        let mic_pkts = &audio_tracks_packets[im].1;
        if !master_pkts.is_empty() && !game_pkts.is_empty() && !mic_pkts.is_empty() {
            let mid = master_pkts.len() / 3;
            let take_n = 24usize;
            let m_slice: Vec<Arc<CompressedPacket>> =
                master_pkts.iter().skip(mid).take(take_n).cloned().collect();
            let g_slice: Vec<Arc<CompressedPacket>> =
                game_pkts.iter().skip(mid).take(take_n).cloned().collect();
            let c_slice: Vec<Arc<CompressedPacket>> =
                mic_pkts.iter().skip(mid).take(take_n).cloned().collect();

            let m_pcm = crate::editor::timeline::decode_aac_packets_via_mft(&m_slice);
            let g_pcm = crate::editor::timeline::decode_aac_packets_via_mft(&g_slice);
            let c_pcm = crate::editor::timeline::decode_aac_packets_via_mft(&c_slice);

            if !m_pcm.is_empty() && (!g_pcm.is_empty() || !c_pcm.is_empty()) {
                let mut g_stereo = 0.0f64;
                let mut c_stereo = 0.0f64;
                let mut g_dot = 0.0f64;
                let mut c_dot = 0.0f64;
                let mut g_energy = 0.0f64;
                let mut c_energy = 0.0f64;
                for &(l, r) in &g_pcm {
                    let dl = l as f64;
                    let dr = r as f64;
                    g_energy += dl * dl + dr * dr;
                    g_stereo += (dl - dr) * (dl - dr);
                }
                for &(l, r) in &c_pcm {
                    let dl = l as f64;
                    let dr = r as f64;
                    c_energy += dl * dl + dr * dr;
                    c_stereo += (dl - dr) * (dl - dr);
                }
                for idx in 0..m_pcm.len().min(g_pcm.len()) {
                    g_dot += (m_pcm[idx].0 as f64) * (g_pcm[idx].0 as f64)
                        + (m_pcm[idx].1 as f64) * (g_pcm[idx].1 as f64);
                }
                for idx in 0..m_pcm.len().min(c_pcm.len()) {
                    c_dot += (m_pcm[idx].0 as f64) * (c_pcm[idx].0 as f64)
                        + (m_pcm[idx].1 as f64) * (c_pcm[idx].1 as f64);
                }
                if c_stereo > g_stereo * 2.0 && c_stereo > 1e-3 && g_stereo < 1e-6 && g_energy < 1e-6 {
                    let pkts_g = std::mem::take(&mut audio_tracks_packets[ig].1);
                    let pkts_m = std::mem::take(&mut audio_tracks_packets[im].1);
                    audio_tracks_packets[ig].1 = pkts_m;
                    audio_tracks_packets[im].1 = pkts_g;
                    let tid_g = audio_tracks_meta[ig].track_id;
                    let tid_m = audio_tracks_meta[im].track_id;
                    audio_tracks_meta[ig].track_id = tid_m;
                    audio_tracks_meta[im].track_id = tid_g;
                    audio_tracks_packets[ig].0.track_id = tid_m;
                    audio_tracks_packets[im].0.track_id = tid_g;
                }
            }
        }
    }
}

pub(crate) fn demux_mp4_full(input_path: &Path, _logical_path: Option<&Path>) -> Result<DemuxedClip, String> {
    let file = File::open(input_path)
        .map_err(|e| format!("failed to open clip '{}': {e}", input_path.display()))?;
    let file_size = file
        .metadata()
        .map_err(|e| format!("failed to read metadata '{}': {e}", input_path.display()))?
        .len();
    if file_size == 0 {
        return Err("clip file is empty (0 bytes)".to_string());
    }
    let reader = BufReader::with_capacity(64 * 1024, file);
    let mut mp4 = Mp4Reader::read_header(reader, file_size)
        .map_err(|e| format!("invalid MP4 header '{}': {e}", input_path.display()))?;

    let mut video_track_id: Option<u32> = None;
    let mut src_w = 1920u32;
    let mut src_h = 1080u32;
    let mut v_timescale = 90_000u32;
    let mut v_sample_count = 0u32;
    let mut v_dur_ms = mp4.duration().as_millis() as u64;
    let mut sps = Vec::new();
    let mut pps = Vec::new();

    let mut raw_audio_tracks: Vec<(u32, u32, u32, u64)> = Vec::new();
    let mut sorted_track_ids: Vec<u32> = mp4.tracks().keys().copied().collect();
    sorted_track_ids.sort_unstable();

    for tid in sorted_track_ids {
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
            Ok(TrackType::Audio) => {
                let ts = track.timescale().max(1);
                let sc = track.sample_count();
                let dur = track.duration().as_millis() as u64;
                raw_audio_tracks.push((track.track_id(), ts, sc, dur));
            }
            _ => {}
        }
    }

    let mut video_packets = Vec::with_capacity(v_sample_count as usize);
    let mut keyframe_timestamps_ms = Vec::new();

    if let Some(v_id) = video_track_id {
        for sample_idx in 1..=v_sample_count {
            if let Ok(Some(s)) = mp4.read_sample(v_id, sample_idx) {
                let pts_ms = (s.start_time.saturating_mul(1000)) / (v_timescale as u64);
                let dur_ms =
                    ((s.duration as u64).saturating_mul(1000) / (v_timescale as u64)).max(1);
                let ticks_90k = if v_timescale == 90_000 {
                    (s.start_time as i64).saturating_add(s.rendering_offset as i64)
                } else {
                    (((s.start_time as i128 + s.rendering_offset as i128) * 90_000)
                        / (v_timescale as i128)) as i64
                };
                if s.is_sync {
                    keyframe_timestamps_ms.push(pts_ms);
                }
                video_packets.push(Arc::new(CompressedPacket {
                    kind: PacketKind::Video,
                    pts_ms,
                    pts: ticks_90k.max(0),
                    dts: ticks_90k.max(0),
                    duration: dur_ms as i64,
                    is_keyframe: s.is_sync,
                    data: s.bytes,
                    stems: None,
                }));
            }
        }
    }

    if v_dur_ms == 0 {
        if let Some(last_v) = video_packets.last() {
            v_dur_ms = last_v.pts_ms.saturating_add(last_v.duration.max(16) as u64);
        }
    }

    let fps = if !video_packets.is_empty() && v_dur_ms > 0 {
        (((video_packets.len() as u64 * 1000) + (v_dur_ms / 2)) / v_dur_ms.max(1)) as u32
    } else {
        60
    }
    .clamp(15, 240);

    let mp4_track_names = extract_mp4_audio_track_names_bounded(input_path, file_size);
    let mut audio_tracks_meta = Vec::with_capacity(raw_audio_tracks.len());
    let mut audio_tracks_packets = Vec::with_capacity(raw_audio_tracks.len());

    for (audio_idx, (a_id, a_ts, a_sc, a_dur)) in raw_audio_tracks.into_iter().enumerate() {
        let raw_name = mp4_track_names
            .get(audio_idx)
            .cloned()
            .filter(|s| !s.is_empty());
        let role = AudioTrackRole::from_label_or_index(audio_idx, raw_name.as_deref(), None);
        let mut pkts = Vec::with_capacity(a_sc as usize);
        let mut total_bytes = 0u64;

        for sample_idx in 1..=a_sc {
            if let Ok(Some(s)) = mp4.read_sample(a_id, sample_idx) {
                let pts_ms = (s.start_time.saturating_mul(1000)) / (a_ts as u64);
                let dur_ticks = if a_ts == 48_000 {
                    s.duration as i64
                } else {
                    ((s.duration as u64 * 48_000) / a_ts as u64) as i64
                };
                total_bytes += s.bytes.len() as u64;
                pkts.push(Arc::new(CompressedPacket {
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

        let eff_dur = if a_dur > 0 {
            a_dur
        } else {
            pkts.last().map(|p| p.pts_ms + 21).unwrap_or(v_dur_ms)
        };

        let label = raw_name.unwrap_or_else(|| role.label().to_string());
        let (detected_sr, detected_ch) = mp4
            .tracks()
            .get(&a_id)
            .map(|t| {
                let s = t
                    .sample_freq_index()
                    .ok()
                    .map(|fi| fi.freq())
                    .unwrap_or(a_ts)
                    .max(8_000);
                let c = t
                    .channel_config()
                    .ok()
                    .map(|cc| match cc {
                        mp4::ChannelConfig::Mono => 1u16,
                        mp4::ChannelConfig::Stereo => 2u16,
                        mp4::ChannelConfig::Three => 3u16,
                        mp4::ChannelConfig::Four => 4u16,
                        mp4::ChannelConfig::Five => 5u16,
                        mp4::ChannelConfig::FiveOne => 6u16,
                        mp4::ChannelConfig::SevenOne => 8u16,
                    })
                    .unwrap_or(2u16);
                (s, c)
            })
            .unwrap_or((a_ts.max(8_000), 2u16));
        let a_priv =
            crate::audio::build_aac_audio_specific_config(detected_sr, detected_ch).to_vec();

        let meta = AudioTrackMetadata {
            track_id: a_id,
            audio_index: audio_idx,
            role,
            label,
            timescale: a_ts,
            sample_count: pkts.len() as u32,
            duration_ms: eff_dur,
            total_bytes,
            sample_rate: detected_sr,
            channels: detected_ch,
            codec_private: a_priv,
        };
        audio_tracks_meta.push(meta.clone());
        audio_tracks_packets.push((meta, pkts));
    }

    let raw_has_stems = audio_tracks_meta.len() >= 2;
    let stems = resolve_clip_stems_from_sidecar_or_tracks(
        _logical_path.unwrap_or(input_path),
        raw_has_stems,
        &audio_tracks_meta,
    );
    for (stem_idx, stem_entry) in stems.iter().enumerate() {
        let trk_idx = stem_idx + 1;
        if let Some(m) = audio_tracks_meta.get_mut(trk_idx) {
            m.role = AudioTrackRole::from_label_or_index(
                trk_idx,
                Some(&stem_entry.display_name),
                Some(&stem_entry.id),
            );
            if let Some((pm, _)) = audio_tracks_packets.get_mut(trk_idx) {
                pm.role = m.role;
            }
        }
    }
    maybe_reconcile_inverted_game_mic_tracks(&mut audio_tracks_meta, &mut audio_tracks_packets);
    let has_separated_stems = raw_has_stems && !stems.is_empty();

    if audio_tracks_packets.len() >= 2 && has_separated_stems {
        let master_len = audio_tracks_packets[0].1.len();
        let mut enriched_master = Vec::with_capacity(master_len);
        let sil_aac = build_silent_aac_packet(128);
        let role_pkt_at = |target_role: AudioTrackRole,
                           fallback_idx: usize,
                           pkt_i: usize,
                           target_pts: u64|
         -> Bytes {
            let lookup_by_pts = |pkts: &[Arc<CompressedPacket>]| -> Option<Bytes> {
                pkts.get(pkt_i)
                    .filter(|p| p.pts_ms.abs_diff(target_pts) <= 15)
                    .or_else(|| {
                        let pos = pkts.partition_point(|p| p.pts_ms + 15 < target_pts);
                        pkts.get(pos).filter(|p| p.pts_ms.abs_diff(target_pts) <= 15)
                    })
                    .map(|p| p.data.clone())
            };
            if let Some((_, pkts)) = audio_tracks_packets
                .iter()
                .skip(1)
                .find(|(m, _)| m.role == target_role)
            {
                if let Some(b) = lookup_by_pts(pkts) {
                    return b;
                }
            }
            if audio_tracks_packets.len() >= 5 {
                if let Some((_, pkts)) = audio_tracks_packets.get(fallback_idx) {
                    if let Some(b) = lookup_by_pts(pkts) {
                        return b;
                    }
                }
            }
            sil_aac.clone()
        };
        for i in 0..master_len {
            let base_pkt = &audio_tracks_packets[0].1[i];
            let target_pts = base_pkt.pts_ms;
            let game_b = role_pkt_at(AudioTrackRole::Game, 1, i, target_pts);
            let discord_b = role_pkt_at(AudioTrackRole::Discord, 2, i, target_pts);
            let mic_b = role_pkt_at(AudioTrackRole::Microphone, 3, i, target_pts);
            let other_b = role_pkt_at(AudioTrackRole::OtherApps, 4, i, target_pts);

            let mut dyn_stems = Vec::with_capacity(audio_tracks_packets.len().saturating_sub(1));
            for (stem_idx, (_, trk_pkts)) in audio_tracks_packets.iter().skip(1).enumerate() {
                let target_pts = base_pkt.pts_ms;
                let s_data = trk_pkts
                    .get(i)
                    .filter(|p| p.pts_ms.abs_diff(target_pts) <= 15)
                    .or_else(|| {
                        let pos = trk_pkts.partition_point(|p| p.pts_ms + 15 < target_pts);
                        trk_pkts.get(pos).filter(|p| p.pts_ms.abs_diff(target_pts) <= 15)
                    })
                    .map(|p| p.data.clone())
                    .unwrap_or_else(|| sil_aac.clone());
                if let Some(s_meta) = stems.get(stem_idx) {
                    dyn_stems.push(crate::recorder::buffer::DynamicEncodedStem {
                        id: s_meta.id.clone(),
                        executable: s_meta.executable.clone(),
                        display_name: s_meta.display_name.clone(),
                        icon_path: s_meta.icon_path.clone(),
                        data: s_data,
                    });
                }
            }

            enriched_master.push(Arc::new(CompressedPacket {
                kind: PacketKind::Audio,
                pts_ms: base_pkt.pts_ms,
                pts: base_pkt.pts,
                dts: base_pkt.dts,
                duration: base_pkt.duration,
                is_keyframe: true,
                data: base_pkt.data.clone(),
                stems: Some(Arc::new(AudioStemPackets {
                    game: game_b,
                    discord: discord_b,
                    mic: mic_b,
                    other: other_b,
                    dynamic_stems: dyn_stems,
                })),
            }));
        }
        audio_tracks_packets[0].1 = enriched_master;
    }

    let metadata = ClipMetadata {
        path: input_path.to_path_buf(),
        file_size_bytes: file_size,
        duration_ms: v_dur_ms,
        width: src_w,
        height: src_h,
        fps,
        video_track_id,
        video_sample_count: video_packets.len() as u32,
        keyframe_timestamps_ms,
        audio_tracks: audio_tracks_meta,
        has_separated_stems,
        stems,
    };

    Ok(DemuxedClip {
        metadata,
        sps,
        pps,
        video_packets,
        audio_tracks_packets,
    })
}

static CLIP_METADATA_CACHE: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, (u64, u64, ClipMetadata)>>,
> = std::sync::OnceLock::new();

static LAST_PROBE_BYTES_READ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn last_probe_bytes_read() -> u64 {
    LAST_PROBE_BYTES_READ.load(std::sync::atomic::Ordering::Acquire)
}

fn file_size_and_mtime(p: &Path) -> (u64, u64) {
    let Ok(m) = std::fs::metadata(p) else {
        return (0, 0);
    };
    let sz = m.len();
    let mt = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    (sz, mt)
}

pub fn probe_clip(input_path: impl AsRef<Path>) -> Result<ClipMetadata, String> {
    probe_clip_lightweight(input_path)
}

pub fn probe_clip_lightweight(input_path: impl AsRef<Path>) -> Result<ClipMetadata, String> {
    let p = input_path.as_ref();
    let (file_size_bytes, mtime_secs) = file_size_and_mtime(p);
    if file_size_bytes == 0 {
        return Err("clip file is empty or does not exist".to_string());
    }
    let meta_cache =
        CLIP_METADATA_CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    if let Ok(guard) = meta_cache.lock() {
        if let Some((c_sz, c_mt, ref cached_meta)) = guard.get(p) {
            if *c_sz == file_size_bytes && *c_mt == mtime_secs {
                LAST_PROBE_BYTES_READ.store(0, std::sync::atomic::Ordering::Release);
                return Ok(cached_meta.clone());
            }
        }
    }

    if let Some(sc) = crate::clips::load_clip_sidecar(p) {
        if let (Some(w), Some(h), Some(fps), Some(dur)) = (
            sc.video_width,
            sc.video_height,
            sc.video_fps,
            sc.duration_secs,
        ) {
            if w > 0 && h > 0 && dur > 0.1 {
                let sc_stems = sc.resolved_stems();
                let need_container_names = !(sc.has_separated_stems == Some(false) && sc_stems.is_empty())
                    && !(sc.has_separated_stems == Some(true)
                        && !sc_stems.is_empty()
                        && sc.stem_names.len() > sc_stems.len());
                let container_names = if need_container_names {
                    crate::recorder::formats::extract_mp4_audio_track_names(p)
                } else {
                    Vec::new()
                };
                let has_container_stem_names =
                    container_names.iter().skip(1).any(|n| !n.trim().is_empty());
                let dur_ms = (dur * 1000.0).round() as u64;
                let stem_count = if has_container_stem_names {
                    container_names.len().saturating_sub(1)
                } else {
                    sc_stems.len()
                };
                let mut audio_tracks = Vec::with_capacity(stem_count + 1);
                audio_tracks.push(AudioTrackMetadata {
                    track_id: 2,
                    audio_index: 0,
                    role: AudioTrackRole::MasterMix,
                    label: "Master".to_string(),
                    timescale: 48_000,
                    sample_count: ((dur_ms * 48) / 1024).max(1) as u32,
                    duration_ms: dur_ms,
                    total_bytes: 0,
                    sample_rate: 48_000,
                    channels: 2,
                    codec_private: crate::audio::build_aac_audio_specific_config(48_000, 2)
                        .to_vec(),
                });
                if has_container_stem_names {
                    for (idx, raw_name) in container_names.iter().skip(1).enumerate() {
                        let trk_idx = idx + 1;
                        let clean_lbl = if raw_name.trim().is_empty() {
                            sc_stems
                                .get(idx)
                                .map(|s| s.display_name.clone())
                                .unwrap_or_else(|| format!("Track {trk_idx}"))
                        } else {
                            raw_name.trim().to_string()
                        };
                        let role = AudioTrackRole::from_label_or_index(
                            trk_idx,
                            Some(&clean_lbl),
                            None,
                        );
                        audio_tracks.push(AudioTrackMetadata {
                            track_id: (trk_idx + 2) as u32,
                            audio_index: trk_idx,
                            role,
                            label: clean_lbl,
                            timescale: 48_000,
                            sample_count: ((dur_ms * 48) / 1024).max(1) as u32,
                            duration_ms: dur_ms,
                            total_bytes: 0,
                            sample_rate: 48_000,
                            channels: 2,
                            codec_private: crate::audio::build_aac_audio_specific_config(48_000, 2)
                                .to_vec(),
                        });
                    }
                } else {
                    for (idx, s) in sc_stems.iter().enumerate() {
                        let trk_idx = idx + 1;
                        let role = AudioTrackRole::from_label_or_index(
                            trk_idx,
                            Some(&s.display_name),
                            Some(&s.id),
                        );
                        audio_tracks.push(AudioTrackMetadata {
                            track_id: (trk_idx + 2) as u32,
                            audio_index: trk_idx,
                            role,
                            label: s.display_name.clone(),
                            timescale: 48_000,
                            sample_count: ((dur_ms * 48) / 1024).max(1) as u32,
                            duration_ms: dur_ms,
                            total_bytes: 0,
                            sample_rate: 48_000,
                            channels: 2,
                            codec_private: crate::audio::build_aac_audio_specific_config(48_000, 2)
                                .to_vec(),
                        });
                    }
                }
                let raw_has_stems = audio_tracks.len() >= 2 || !sc_stems.is_empty();
                let stems = resolve_clip_stems_from_sidecar_or_tracks(
                    p,
                    raw_has_stems,
                    &audio_tracks,
                );
                let has_separated_stems = !stems.is_empty();
                for (idx, s) in stems.iter().enumerate() {
                    if let Some(m) = audio_tracks.get_mut(idx + 1) {
                        m.label = s.display_name.clone();
                        m.role = AudioTrackRole::from_label_or_index(
                            idx + 1,
                            Some(&s.display_name),
                            Some(&s.id),
                        );
                    }
                }
                let kf_ms = if !sc.keyframe_timestamps_ms.is_empty() {
                    sc.keyframe_timestamps_ms
                } else if let Ok(probed) = probe_clip_lightweight_internal(p) {
                    if !probed.keyframe_timestamps_ms.is_empty() {
                        probed.keyframe_timestamps_ms
                    } else {
                        let mut v = Vec::new();
                        let mut t = 0u64;
                        while t <= dur_ms {
                            v.push(t);
                            t += 1000;
                        }
                        v
                    }
                } else {
                    let mut v = Vec::new();
                    let mut t = 0u64;
                    while t <= dur_ms {
                        v.push(t);
                        t += 1000;
                    }
                    v
                };
                let built = ClipMetadata {
                    path: p.to_path_buf(),
                    file_size_bytes,
                    duration_ms: dur_ms,
                    width: w,
                    height: h,
                    fps: fps.max(15),
                    video_track_id: Some(1),
                    video_sample_count: ((dur_ms * (fps.max(15) as u64)) / 1000).max(1) as u32,
                    keyframe_timestamps_ms: kf_ms,
                    audio_tracks,
                    has_separated_stems,
                    stems,
                };
                if let Ok(mut guard) = meta_cache.lock() {
                    if guard.len() >= 128 {
                        guard.clear();
                    }
                    guard.insert(
                        p.to_path_buf(),
                        (file_size_bytes, mtime_secs, built.clone()),
                    );
                }
                LAST_PROBE_BYTES_READ.store(512, std::sync::atomic::Ordering::Release);
                return Ok(built);
            }
        }
    }

    if let Ok(meta) = probe_clip_lightweight_internal(p) {
        if let Ok(mut guard) = meta_cache.lock() {
            if guard.len() >= 128 {
                guard.clear();
            }
            guard.insert(p.to_path_buf(), (file_size_bytes, mtime_secs, meta.clone()));
        }
        return Ok(meta);
    }

    let est_dur_ms = (file_size_bytes / 2_000).clamp(1_000, 3_600_000);
    let mut kf = Vec::new();
    let mut t = 0u64;
    while t <= est_dur_ms {
        kf.push(t);
        t += 2000;
    }
    Ok(ClipMetadata {
        path: p.to_path_buf(),
        file_size_bytes,
        duration_ms: est_dur_ms,
        width: 1920,
        height: 1080,
        fps: 60,
        video_track_id: Some(1),
        video_sample_count: ((est_dur_ms * 60) / 1000).max(1) as u32,
        keyframe_timestamps_ms: kf,
        audio_tracks: vec![AudioTrackMetadata {
            track_id: 2,
            audio_index: 0,
            role: AudioTrackRole::MasterMix,
            label: "Master".to_string(),
            timescale: 48_000,
            sample_count: ((est_dur_ms * 48) / 1024).max(1) as u32,
            duration_ms: est_dur_ms,
            total_bytes: 0,
            sample_rate: 48_000,
            channels: 2,
            codec_private: crate::audio::build_aac_audio_specific_config(48_000, 2).to_vec(),
        }],
        has_separated_stems: false,
        stems: Vec::new(),
    })
}

fn probe_clip_lightweight_internal(input_path: &Path) -> Result<ClipMetadata, String> {
    let mut file = File::open(input_path)
        .map_err(|e| format!("failed to open clip '{}': {e}", input_path.display()))?;
    let file_size = file
        .metadata()
        .map_err(|e| format!("failed to read metadata '{}': {e}", input_path.display()))?
        .len();
    if file_size == 0 {
        return Err("clip file is empty (0 bytes)".to_string());
    }

    let mut magic = [0u8; 4];
    if file.read_exact(&mut magic).is_ok() && magic == [0x1A, 0x45, 0xDF, 0xA3] {
        let mut head_buf = vec![0u8; (file_size.min(64 * 1024)) as usize];
        head_buf[..4].copy_from_slice(&magic);
        let n = file.read(&mut head_buf[4..]).unwrap_or(0);
        head_buf.truncate(4 + n);

        let mut tc_scale_ns: u64 = 1_000_000;
        let mut dur_scaled: f64 = 0.0;
        let mut video_track_num: Option<u32> = None;
        let mut src_w: u32 = 1920;
        let mut src_h: u32 = 1080;
        let mut def_frame_ns: u64 = 0;
        let mut audio_tracks_meta: Vec<AudioTrackMetadata> = Vec::new();

        let mut pos = 0usize;
        while pos < head_buf.len() {
            let Some((id, id_len)) = ebml_read_id(&head_buf, pos) else {
                break;
            };
            let Some((sz, sz_len, is_unk)) = ebml_read_size(&head_buf, pos + id_len) else {
                break;
            };
            let body_start = pos + id_len + sz_len;
            if id == 0x18538067 {
                pos = body_start;
                continue;
            }
            if id == 0x1F43B675 {
                break;
            }
            let body_end = if is_unk {
                head_buf.len()
            } else {
                (body_start + (sz as usize)).min(head_buf.len())
            };
            let body = &head_buf[body_start..body_end];
            if id == 0x1549A966 {
                let mut ip = 0usize;
                while ip < body.len() {
                    let Some((iid, ilen)) = ebml_read_id(body, ip) else {
                        break;
                    };
                    let Some((isz, islen, _)) = ebml_read_size(body, ip + ilen) else {
                        break;
                    };
                    let ib_s = ip + ilen + islen;
                    let ib_e = (ib_s + (isz as usize)).min(body.len());
                    if iid == 0x2AD7B1 {
                        tc_scale_ns = ebml_read_uint(&body[ib_s..ib_e]).max(1);
                    } else if iid == 0x4489 {
                        dur_scaled = ebml_read_float(&body[ib_s..ib_e]);
                    }
                    ip = ib_e;
                }
            } else if id == 0x1654AE6B {
                let mut tp = 0usize;
                while tp < body.len() {
                    let Some((tid, tlen)) = ebml_read_id(body, tp) else {
                        break;
                    };
                    let Some((tsz, tslen, _)) = ebml_read_size(body, tp + tlen) else {
                        break;
                    };
                    let tb_s = tp + tlen + tslen;
                    let tb_e = (tb_s + (tsz as usize)).min(body.len());
                    if tid == 0xAE {
                        let entry = &body[tb_s..tb_e];
                        let mut t_num = 0u64;
                        let mut t_type = 0u64;
                        let mut codec_priv: &[u8] = &[];
                        let mut def_dur = 0u64;
                        let mut vw = 1920u32;
                        let mut vh = 1080u32;
                        let mut srate = 48_000u32;
                        let mut a_channels = 2u16;
                        let mut t_name: Option<String> = None;
                        let mut ep = 0usize;
                        while ep < entry.len() {
                            let Some((eid, elen)) = ebml_read_id(entry, ep) else {
                                break;
                            };
                            let Some((esz, eslen, _)) = ebml_read_size(entry, ep + elen) else {
                                break;
                            };
                            let eb_s = ep + elen + eslen;
                            let eb_e = (eb_s + (esz as usize)).min(entry.len());
                            let epay = &entry[eb_s..eb_e];
                            match eid {
                                0xD7 => t_num = ebml_read_uint(epay),
                                0x83 => t_type = ebml_read_uint(epay),
                                0x536E => {
                                    t_name = std::str::from_utf8(epay)
                                        .ok()
                                        .map(|s| s.trim().to_string())
                                        .filter(|s| !s.is_empty());
                                }
                                0x63A2 => codec_priv = epay,
                                0x23E383 => def_dur = ebml_read_uint(epay),
                                0xE0 => {
                                    let mut vp = 0usize;
                                    while vp < epay.len() {
                                        let Some((vid, vlen)) = ebml_read_id(epay, vp) else {
                                            break;
                                        };
                                        let Some((vsz, vslen, _)) =
                                            ebml_read_size(epay, vp + vlen)
                                        else {
                                            break;
                                        };
                                        let vb_s = vp + vlen + vslen;
                                        let vb_e = (vb_s + (vsz as usize)).min(epay.len());
                                        if vid == 0xB0 {
                                            vw = ebml_read_uint(&epay[vb_s..vb_e]).max(64) as u32;
                                        } else if vid == 0xBA {
                                            vh = ebml_read_uint(&epay[vb_s..vb_e]).max(64) as u32;
                                        }
                                        vp = vb_e;
                                    }
                                }
                                0xE1 => {
                                    let mut ap = 0usize;
                                    while ap < epay.len() {
                                        let Some((aid, alen)) = ebml_read_id(epay, ap) else {
                                            break;
                                        };
                                        let Some((asz, aslen, _)) =
                                            ebml_read_size(epay, ap + alen)
                                        else {
                                            break;
                                        };
                                        let ab_s = ap + alen + aslen;
                                        let ab_e = (ab_s + (asz as usize)).min(epay.len());
                                        if aid == 0xB5 {
                                            let f = ebml_read_float(&epay[ab_s..ab_e]);
                                            if f >= 8000.0 {
                                                srate = f.round() as u32;
                                            }
                                        } else if aid == 0x9F {
                                            let ch = ebml_read_uint(&epay[ab_s..ab_e]);
                                            if (1..=8).contains(&ch) {
                                                a_channels = ch as u16;
                                            }
                                        }
                                        ap = ab_e;
                                    }
                                }
                                _ => {}
                            }
                            ep = eb_e;
                        }
                        if t_type == 1 && video_track_num.is_none() && t_num > 0 {
                            video_track_num = Some(t_num as u32);
                            src_w = vw;
                            src_h = vh;
                            def_frame_ns = def_dur;
                        } else if t_type == 2 && t_num > 0 {
                            let a_idx = audio_tracks_meta.len();
                            let role =
                                AudioTrackRole::from_label_or_index(a_idx, t_name.as_deref(), None);
                            let label = t_name.unwrap_or_else(|| role.label().to_string());
                            let a_priv = if codec_priv.len() >= 2 {
                                codec_priv.to_vec()
                            } else {
                                crate::audio::build_aac_audio_specific_config(srate, a_channels)
                                    .to_vec()
                            };
                            audio_tracks_meta.push(AudioTrackMetadata {
                                track_id: t_num as u32,
                                audio_index: a_idx,
                                role,
                                label,
                                timescale: srate,
                                sample_count: 0,
                                duration_ms: 0,
                                total_bytes: 0,
                                sample_rate: srate,
                                channels: a_channels,
                                codec_private: a_priv,
                            });
                        }
                    }
                    tp = tb_e;
                }
            }
            pos = body_end;
        }

        let v_dur_ms =
            (((dur_scaled * (tc_scale_ns as f64)) / 1_000_000.0).round() as u64).max(1000);
        let fps = if def_frame_ns > 0 {
            ((1_000_000_000u64 + (def_frame_ns / 2)) / def_frame_ns).clamp(15, 240) as u32
        } else {
            60
        };
        let v_sample_count = ((v_dur_ms * (fps as u64)) / 1000).max(1) as u32;
        for m in &mut audio_tracks_meta {
            m.duration_ms = v_dur_ms;
            m.sample_count = ((v_dur_ms * 48) / 1024).max(1) as u32;
        }
        let mut kf_ms = Vec::new();
        let mut t_ms = 0u64;
        while t_ms <= v_dur_ms {
            kf_ms.push(t_ms);
            t_ms += 2000;
        }
        let raw_has_stems = audio_tracks_meta.len() >= 2;
        let stems = resolve_clip_stems_from_sidecar_or_tracks(
            input_path,
            raw_has_stems,
            &audio_tracks_meta,
        );
        let has_separated_stems = raw_has_stems && !stems.is_empty();
        return Ok(ClipMetadata {
            path: input_path.to_path_buf(),
            file_size_bytes: file_size,
            duration_ms: v_dur_ms,
            width: src_w,
            height: src_h,
            fps,
            video_track_id: video_track_num.or(Some(1)),
            video_sample_count: v_sample_count,
            keyframe_timestamps_ms: kf_ms,
            audio_tracks: audio_tracks_meta,
            has_separated_stems,
            stems,
        });
    }

    let file = File::open(input_path)
        .map_err(|e| format!("failed to reopen clip '{}': {e}", input_path.display()))?;
    let reader = CachedSeekReader::with_capacity(file, file_size, 128 * 1024);
    let mp4 = Mp4Reader::read_header(reader, file_size)
        .map_err(|e| format!("invalid MP4 header '{}': {e}", input_path.display()))?;

    let mut video_track_id: Option<u32> = None;
    let mut src_w = 1920u32;
    let mut src_h = 1080u32;
    let mut v_sample_count = 0u32;
    let mut v_dur_ms = mp4.duration().as_millis() as u64;
    let mut raw_audio_tracks: Vec<(u32, u32, u32, u64, u32, u16)> = Vec::new();
    let mut sorted_track_ids: Vec<u32> = mp4.tracks().keys().copied().collect();
    sorted_track_ids.sort_unstable();

    for tid in sorted_track_ids {
        let Some(track) = mp4.tracks().get(&tid) else {
            continue;
        };
        match track.track_type() {
            Ok(TrackType::Video) if video_track_id.is_none() => {
                video_track_id = Some(track.track_id());
                src_w = (track.width() as u32).max(64);
                src_h = (track.height() as u32).max(64);
                v_sample_count = track.sample_count();
                let td = track.duration().as_millis() as u64;
                if td > 0 {
                    v_dur_ms = td;
                }
            }
            Ok(TrackType::Audio) => {
                let ts = track.timescale().max(1);
                let sc = track.sample_count();
                let dur = track.duration().as_millis() as u64;
                let det_sr = track
                    .sample_freq_index()
                    .ok()
                    .map(|fi| fi.freq())
                    .unwrap_or(ts)
                    .max(8_000);
                let det_ch = track
                    .channel_config()
                    .ok()
                    .map(|cc| match cc {
                        mp4::ChannelConfig::Mono => 1u16,
                        mp4::ChannelConfig::Stereo => 2u16,
                        mp4::ChannelConfig::Three => 3u16,
                        mp4::ChannelConfig::Four => 4u16,
                        mp4::ChannelConfig::Five => 5u16,
                        mp4::ChannelConfig::FiveOne => 6u16,
                        mp4::ChannelConfig::SevenOne => 8u16,
                    })
                    .unwrap_or(2u16);
                raw_audio_tracks.push((track.track_id(), ts, sc, dur, det_sr, det_ch));
            }
            _ => {}
        }
    }

    let v_dur_ms = v_dur_ms.max(500);
    let fps = if v_sample_count > 0 && v_dur_ms > 0 {
        (((v_sample_count as u64 * 1000) + (v_dur_ms / 2)) / v_dur_ms.max(1)) as u32
    } else {
        60
    }
    .clamp(15, 240);

    let mp4_track_names = extract_mp4_audio_track_names_bounded(input_path, file_size);
    let mut audio_tracks_meta = Vec::with_capacity(raw_audio_tracks.len());
    for (audio_idx, (a_id, a_ts, a_sc, a_dur, det_sr, det_ch)) in
        raw_audio_tracks.into_iter().enumerate()
    {
        let raw_name = mp4_track_names
            .get(audio_idx)
            .cloned()
            .filter(|s| !s.is_empty());
        let role = AudioTrackRole::from_label_or_index(audio_idx, raw_name.as_deref(), None);
        let label = raw_name.unwrap_or_else(|| role.label().to_string());
        let a_priv = crate::audio::build_aac_audio_specific_config(det_sr, det_ch).to_vec();
        audio_tracks_meta.push(AudioTrackMetadata {
            track_id: a_id,
            audio_index: audio_idx,
            role,
            label,
            timescale: a_ts,
            sample_count: a_sc,
            duration_ms: if a_dur > 0 { a_dur } else { v_dur_ms },
            total_bytes: (a_sc as u64) * 340,
            sample_rate: det_sr,
            channels: det_ch,
            codec_private: a_priv,
        });
    }

    let raw_has_stems = audio_tracks_meta.len() >= 2;
    let stems = resolve_clip_stems_from_sidecar_or_tracks(
        input_path,
        raw_has_stems,
        &audio_tracks_meta,
    );
    for (stem_idx, stem_entry) in stems.iter().enumerate() {
        let trk_idx = stem_idx + 1;
        if let Some(m) = audio_tracks_meta.get_mut(trk_idx) {
            m.role = AudioTrackRole::from_label_or_index(
                trk_idx,
                Some(&stem_entry.display_name),
                Some(&stem_entry.id),
            );
        }
    }
    let has_separated_stems = raw_has_stems && !stems.is_empty();
    let mut keyframe_timestamps_ms = Vec::new();
    let mut t_ms = 0u64;
    while t_ms <= v_dur_ms {
        keyframe_timestamps_ms.push(t_ms);
        t_ms += 2000;
    }

    LAST_PROBE_BYTES_READ.store(
        file_size.min(64 * 1024),
        std::sync::atomic::Ordering::Release,
    );
    Ok(ClipMetadata {
        path: input_path.to_path_buf(),
        file_size_bytes: file_size,
        duration_ms: v_dur_ms,
        width: src_w,
        height: src_h,
        fps,
        video_track_id,
        video_sample_count: v_sample_count.max(1),
        keyframe_timestamps_ms,
        audio_tracks: audio_tracks_meta,
        has_separated_stems,
        stems,
    })
}

#[derive(Serialize, Deserialize)]
struct CachedWaveformEnvelope {
    keyframes_secs: Vec<f64>,
    master_waveform: Vec<f32>,
    stem_waveforms: std::collections::HashMap<String, Vec<f32>>,
}

pub fn extract_waveforms_lightweight(
    input_path: &Path,
    num_bins: usize,
) -> Result<(Vec<f64>, Vec<f32>, std::collections::HashMap<String, Vec<f32>>), String> {
    let bins = num_bins.clamp(16, 256);
    let (_, mtime_secs) = file_size_and_mtime(input_path);
    let cid = crate::clips::compute_stable_clip_id(input_path);
    let wf_cache_path = crate::clips::resolve_waveforms_cache_dir()
        .join(format!("{cid:016x}_{mtime_secs}_{bins}.json"));
    if wf_cache_path.exists() {
        if let Ok(raw) = std::fs::read_to_string(&wf_cache_path) {
            if let Ok(cached) = serde_json::from_str::<CachedWaveformEnvelope>(&raw) {
                if cached.master_waveform.len() == bins {
                    return Ok((
                        cached.keyframes_secs,
                        cached.master_waveform,
                        cached.stem_waveforms,
                    ));
                }
            }
        }
    }

    let meta = probe_clip_lightweight(input_path)?;
    let keyframes_secs: Vec<f64> = meta
        .keyframe_timestamps_ms
        .iter()
        .map(|&ms| ms as f64 / 1000.0)
        .collect();

    let master_waveform = if let Some(peaks) =
        crate::editor::timeline::decode_waveform_peaks_fast(input_path, 0, bins)
    {
        peaks
    } else if let Some(pcm) =
        crate::editor::timeline::decode_audio_track_fast_for_waveform(input_path, 0)
    {
        crate::editor::timeline::compute_waveform_peaks_from_pcm(&pcm, bins)
    } else {
        vec![0.18f32; bins]
    };
    let stem_waveforms = std::collections::HashMap::new();
    let env = CachedWaveformEnvelope {
        keyframes_secs: keyframes_secs.clone(),
        master_waveform: master_waveform.clone(),
        stem_waveforms: stem_waveforms.clone(),
    };
    if let Ok(json_str) = serde_json::to_string(&env) {
        let _ = std::fs::write(&wf_cache_path, json_str);
    }

    Ok((keyframes_secs, master_waveform, stem_waveforms))
}

pub(crate) fn filter_video_slice_for_trim(
    video_packets: &[Arc<CompressedPacket>],
    start_ms: u64,
    end_ms: u64,
) -> (Vec<Arc<CompressedPacket>>, u64, u64) {
    if video_packets.is_empty() {
        return (Vec::new(), start_ms, end_ms);
    }
    let first_key_idx = video_packets
        .iter()
        .rposition(|p| p.pts_ms <= start_ms && p.is_keyframe)
        .or_else(|| {
            video_packets
                .iter()
                .position(|p| p.pts_ms >= start_ms && p.is_keyframe)
        })
        .unwrap_or(0);

    let mut out = Vec::new();
    for pkt in video_packets.iter().skip(first_key_idx) {
        if pkt.pts_ms > end_ms {
            break;
        }
        out.push(Arc::clone(pkt));
    }

    let actual_start = out.first().map(|p| p.pts_ms).unwrap_or(start_ms);
    let actual_end = out
        .last()
        .map(|p| p.pts_ms.saturating_add(p.duration.max(16) as u64))
        .unwrap_or(end_ms);
    (out, actual_start, actual_end)
}

pub fn cut_clip(
    input_path: impl AsRef<Path>,
    start_ms: u64,
    end_ms: u64,
    mode: CutMode,
    output_path: Option<PathBuf>,
) -> Result<EditResult, String> {
    let in_p = input_path.as_ref().to_path_buf();
    let out_p = output_path.or_else(|| Some(default_edited_output_path(&in_p, "cut")));
    run_edit_job(EditJob {
        input_path: in_p,
        output_path: out_p,
        trim_start_ms: Some(start_ms),
        trim_end_ms: Some(end_ms),
        cut_mode: mode,
        prefer_hardware: true,
        ..EditJob::default()
    })
}

pub fn split_clip(
    input_path: impl AsRef<Path>,
    split_at_ms: u64,
    mode: CutMode,
    output_dir: Option<&Path>,
) -> Result<SplitResult, String> {
    split_multi_clip(input_path, &[split_at_ms], mode, output_dir)
}

pub fn split_multi_clip(
    input_path: impl AsRef<Path>,
    split_points_ms: &[u64],
    mode: CutMode,
    output_dir: Option<&Path>,
) -> Result<SplitResult, String> {
    let started = Instant::now();
    let in_p = input_path.as_ref().to_path_buf();
    let meta = probe_clip(&in_p)?;
    if meta.duration_ms < 200 {
        return Err("clip is too short to split".to_string());
    }

    let mut sorted_pts: Vec<u64> = split_points_ms
        .iter()
        .copied()
        .filter(|&t| t > 100 && t + 100 < meta.duration_ms)
        .collect();
    sorted_pts.sort_unstable();
    sorted_pts.dedup();

    if sorted_pts.is_empty() {
        return Err(format!(
            "split timestamp must be between 100ms and {}ms",
            meta.duration_ms.saturating_sub(100)
        ));
    }

    let parent = output_dir
        .map(Path::to_path_buf)
        .or_else(|| in_p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    let _ = std::fs::create_dir_all(&parent);
    let stem = in_p
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip");

    let mut boundaries = Vec::with_capacity(sorted_pts.len() + 2);
    boundaries.push(0u64);
    boundaries.extend(sorted_pts);
    boundaries.push(meta.duration_ms);

    let mut parts = Vec::with_capacity(boundaries.len() - 1);
    for idx in 0..(boundaries.len() - 1) {
        let seg_start = boundaries[idx];
        let seg_end = boundaries[idx + 1];
        let ext = in_p
            .extension()
            .and_then(|s| s.to_str())
            .map(|e| if e.eq_ignore_ascii_case("mkv") { "mkv" } else { "mp4" })
            .unwrap_or("mp4");
        let part_path = parent.join(format!("{stem}_part{}.{ext}", idx + 1));
        let res = cut_clip(&in_p, seg_start, seg_end, mode, Some(part_path))?;
        parts.push(res);
    }

    Ok(SplitResult {
        input_path: in_p,
        parts,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

pub fn remove_middle_segment(
    input_path: impl AsRef<Path>,
    remove_start_ms: u64,
    remove_end_ms: u64,
    output_path: Option<PathBuf>,
) -> Result<EditResult, String> {
    priority::set_low_priority();
    let started = Instant::now();
    let in_p = input_path.as_ref().to_path_buf();
    let demuxed = demux_clip_full(&in_p)?;
    let meta = &demuxed.metadata;

    if remove_start_ms >= remove_end_ms || remove_end_ms >= meta.duration_ms {
        return Err("invalid middle segment bounds to remove".to_string());
    }

    let gap_removed_ms = remove_end_ms.saturating_sub(remove_start_ms);
    let (v_part1, _, _) =
        filter_video_slice_for_trim(&demuxed.video_packets, 0, remove_start_ms);
    let (v_part2_raw, actual_p2_start, _) =
        filter_video_slice_for_trim(&demuxed.video_packets, remove_end_ms, meta.duration_ms);

    let shift_ms = actual_p2_start
        .saturating_sub(remove_start_ms)
        .max(gap_removed_ms);
    let mut joined_v = Vec::with_capacity(v_part1.len() + v_part2_raw.len());
    joined_v.extend(v_part1);
    let shift_90k = (shift_ms as i64).saturating_mul(90);
    for p in v_part2_raw {
        let shifted_pts = p.pts_ms.saturating_sub(shift_ms);
        let shifted_90k = if p.pts > p.pts_ms as i64 {
            p.pts.saturating_sub(shift_90k).max(0)
        } else {
            (shifted_pts as i64).saturating_mul(90)
        };
        joined_v.push(Arc::new(CompressedPacket {
            kind: PacketKind::Video,
            pts_ms: shifted_pts,
            pts: shifted_90k,
            dts: shifted_90k,
            duration: p.duration,
            is_keyframe: p.is_keyframe,
            data: p.data.clone(),
            stems: None,
        }));
    }

    let keep_stems_cfg = AudioStemMixConfig {
        keep_stem_tracks_in_output: meta.has_separated_stems,
        ..AudioStemMixConfig::default()
    };
    let (a_part1, keep_stems_1) =
        build_remixed_audio_packets(&demuxed, 0, remove_start_ms, Some(&keep_stems_cfg), false);
    let (a_part2_raw, _) = build_remixed_audio_packets(
        &demuxed,
        actual_p2_start,
        meta.duration_ms,
        Some(&keep_stems_cfg),
        false,
    );

    let shift_48k = (shift_ms as i64).saturating_mul(48);
    let mut joined_a = Vec::with_capacity(a_part1.len() + a_part2_raw.len());
    joined_a.extend(a_part1);
    for p in a_part2_raw {
        let shifted_pts = p.pts_ms.saturating_sub(shift_ms);
        let shifted_48k = if p.pts > p.pts_ms as i64 {
            p.pts.saturating_sub(shift_48k).max(0)
        } else {
            (shifted_pts as i64).saturating_mul(48)
        };
        joined_a.push(Arc::new(CompressedPacket {
            kind: PacketKind::Audio,
            pts_ms: shifted_pts,
            pts: shifted_48k,
            dts: shifted_48k,
            duration: p.duration,
            is_keyframe: true,
            data: p.data.clone(),
            stems: p.stems.clone(),
        }));
    }

    let out_p = output_path.unwrap_or_else(|| default_edited_output_path(&in_p, "spliced"));
    let info = CodecContextInfo {
        width: meta.width,
        height: meta.height,
        fps: meta.fps,
        sps: demuxed.sps,
        pps: demuxed.pps,
    };
    let cfg = RecorderConfig {
        separate_audio_tracks: keep_stems_1,
        ..Default::default()
    };
    EncoderPipeline::mux_clip(&joined_v, &joined_a, &out_p, &cfg, &info)?;

    let out_bytes = std::fs::metadata(&out_p).map(|m| m.len()).unwrap_or(0);
    Ok(EditResult {
        input_path: in_p,
        output_path: out_p,
        input_bytes: meta.file_size_bytes,
        output_bytes: out_bytes,
        duration_ms: meta.duration_ms.saturating_sub(shift_ms),
        width: meta.width,
        height: meta.height,
        fps: meta.fps,
        audio_tracks_written: if joined_a.is_empty() { 0 } else { 1 },
        backend: "NativeSplice (Zero-Reencode)".to_string(),
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

pub fn splice_kept_segments(
    input_path: impl AsRef<Path>,
    segments_ms: &[(u64, u64)],
    template_job: &EditJob,
    output_path: Option<PathBuf>,
) -> Result<EditResult, String> {
    splice_kept_segments_with_progress(
        input_path,
        segments_ms,
        template_job,
        output_path,
        None,
        None,
    )
}

pub fn splice_kept_segments_with_progress(
    input_path: impl AsRef<Path>,
    segments_ms: &[(u64, u64)],
    template_job: &EditJob,
    output_path: Option<PathBuf>,
    cancel_flag: Option<&std::sync::atomic::AtomicBool>,
    mut progress_cb: Option<&mut dyn FnMut(ExportProgressSnapshot)>,
) -> Result<EditResult, String> {
    priority::set_low_priority();
    let started = Instant::now();
    let in_p = input_path.as_ref().to_path_buf();
    let valid_segs: Vec<(u64, u64)> = segments_ms
        .iter()
        .copied()
        .filter(|&(s, e)| e > s.saturating_add(80))
        .collect();
    if valid_segs.is_empty() {
        return Err("No active video segments left to save (all parts were deleted).".to_string());
    }
    let out_p = output_path
        .or_else(|| template_job.output_path.clone())
        .unwrap_or_else(|| default_edited_output_path(&in_p, "edited"));

    if valid_segs.len() == 1 {
        let mut single_job = template_job.clone();
        single_job.input_path = in_p;
        single_job.output_path = Some(out_p);
        single_job.trim_start_ms = Some(valid_segs[0].0);
        single_job.trim_end_ms = Some(valid_segs[0].1);
        return run_edit_job_with_progress(single_job, cancel_flag, progress_cb);
    }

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
                             out_file: Option<PathBuf>| {
        let snap = compute_export_progress_snapshot(
            stage,
            frac,
            done,
            total,
            started.elapsed().as_secs_f64(),
            last_pct,
            out_file,
        );
        last_pct = snap.percent;
        if let Some(cb) = progress_cb.as_deref_mut() {
            cb(snap);
        }
    };

    check_cancelled()?;
    emit_progress(
        ExportStage::Preparing,
        0.2,
        0,
        valid_segs.len() as u64,
        None,
    );
    let demuxed = demux_clip_full(&in_p)?;
    check_cancelled()?;
    emit_progress(
        ExportStage::Preparing,
        1.0,
        valid_segs.len() as u64,
        valid_segs.len() as u64,
        None,
    );
    let meta = &demuxed.metadata;
    let mut joined_v: Vec<Arc<CompressedPacket>> = Vec::new();
    let mut joined_a: Vec<Arc<CompressedPacket>> = Vec::new();
    let mut running_timeline_ms = 0u64;
    let mut keep_stems_any = false;
    let total_segs = valid_segs.len().max(1);

    for (seg_idx, &(seg_start, seg_end)) in valid_segs.iter().enumerate() {
        check_cancelled()?;
        emit_progress(
            ExportStage::EncodingVideo,
            (seg_idx as f32) / (total_segs as f32),
            seg_idx as u64,
            total_segs as u64,
            None,
        );
        let (v_slice, actual_start, actual_end) =
            filter_video_slice_for_trim(&demuxed.video_packets, seg_start, seg_end);
        if v_slice.is_empty() {
            continue;
        }
        let seg_span_ms = actual_end.saturating_sub(actual_start).max(16);
        for p in v_slice {
            let rel_ms = p.pts_ms.saturating_sub(actual_start);
            let new_pts_ms = running_timeline_ms.saturating_add(rel_ms);
            let new_90k = (new_pts_ms as i64).saturating_mul(90);
            joined_v.push(Arc::new(CompressedPacket {
                kind: PacketKind::Video,
                pts_ms: new_pts_ms,
                pts: new_90k,
                dts: new_90k,
                duration: p.duration,
                is_keyframe: p.is_keyframe,
                data: p.data.clone(),
                stems: None,
            }));
        }

        emit_progress(
            ExportStage::MixingAudio,
            ((seg_idx + 1) as f32) / (total_segs as f32),
            (seg_idx + 1) as u64,
            total_segs as u64,
            None,
        );
        let (a_slice, ks, seg_unsep_reason) = try_build_remixed_audio_packets(
            &demuxed,
            actual_start,
            actual_end,
            template_job.audio_mix.as_ref(),
            template_job.mute_all_audio,
        )?;
        if ks {
            keep_stems_any = true;
        }
        if seg_unsep_reason.is_some() {
            keep_stems_any = false;
        }
        for p in a_slice {
            let rel_ms = p.pts_ms.saturating_sub(actual_start);
            let new_pts_ms = running_timeline_ms.saturating_add(rel_ms);
            let new_48k = (new_pts_ms as i64).saturating_mul(48);
            joined_a.push(Arc::new(CompressedPacket {
                kind: PacketKind::Audio,
                pts_ms: new_pts_ms,
                pts: new_48k,
                dts: new_48k,
                duration: p.duration,
                is_keyframe: true,
                data: p.data.clone(),
                stems: p.stems.clone(),
            }));
        }
        running_timeline_ms = running_timeline_ms.saturating_add(seg_span_ms);
    }

    if joined_v.is_empty() {
        return Err("No readable video frames found in the selected segments.".to_string());
    }

    let needs_post_reencode = template_job.rescale.is_some()
        || template_job.crop_rect.map(|c| c.is_cropped()).unwrap_or(false)
        || template_job.target_fps.is_some()
        || template_job.video_bitrate_kbps.is_some();

    let mux_target = if needs_post_reencode {
        out_p.with_extension("splice_stage_tmp.mp4")
    } else {
        out_p.clone()
    };

    check_cancelled()?;
    emit_progress(
        ExportStage::WritingFile,
        0.3,
        0,
        (joined_v.len() + joined_a.len()).max(1) as u64,
        None,
    );
    let info = CodecContextInfo {
        width: meta.width,
        height: meta.height,
        fps: meta.fps,
        sps: demuxed.sps,
        pps: demuxed.pps,
    };
    let cfg = RecorderConfig {
        separate_audio_tracks: keep_stems_any,
        ..Default::default()
    };
    EncoderPipeline::mux_clip(&joined_v, &joined_a, &mux_target, &cfg, &info)?;
    if let Err(e) = check_cancelled() {
        let _ = std::fs::remove_file(&mux_target);
        return Err(e);
    }

    if needs_post_reencode {
        let mut post_job = template_job.clone();
        post_job.input_path = mux_target.clone();
        post_job.output_path = Some(out_p);
        post_job.trim_start_ms = None;
        post_job.trim_end_ms = None;
        let res = run_edit_job_with_progress(post_job, cancel_flag, progress_cb);
        let _ = std::fs::remove_file(&mux_target);
        return res;
    }

    preserve_exported_clip_sidecar(&in_p, &out_p, keep_stems_any, None);
    let out_bytes = std::fs::metadata(&out_p).map(|m| m.len()).unwrap_or(0);
    emit_progress(
        ExportStage::Completed,
        1.0,
        (joined_v.len() + joined_a.len()).max(1) as u64,
        (joined_v.len() + joined_a.len()).max(1) as u64,
        Some(out_p.clone()),
    );
    Ok(EditResult {
        input_path: in_p,
        output_path: out_p,
        input_bytes: meta.file_size_bytes,
        output_bytes: out_bytes,
        duration_ms: running_timeline_ms,
        width: meta.width,
        height: meta.height,
        fps: meta.fps,
        audio_tracks_written: if joined_a.is_empty() {
            0
        } else if keep_stems_any {
            demuxed.audio_tracks_packets.len().max(1)
        } else {
            1
        },
        backend: "NativeMultiSplice (Zero-Reencode)".to_string(),
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

pub fn rescale_clip(
    input_path: impl AsRef<Path>,
    preset: ResolutionPreset,
    target_fps: Option<u32>,
    video_bitrate_kbps: Option<u32>,
    output_path: Option<PathBuf>,
) -> Result<EditResult, String> {
    let in_p = input_path.as_ref().to_path_buf();
    let meta = probe_clip(&in_p)?;
    let (dst_w, dst_h) = preset.resolve_dimensions(meta.width, meta.height);
    let suffix = format!("{dst_w}x{dst_h}");
    let out_p = output_path.or_else(|| Some(default_edited_output_path(&in_p, &suffix)));

    run_edit_job(EditJob {
        input_path: in_p,
        output_path: out_p,
        rescale: Some((dst_w, dst_h)),
        target_fps,
        video_bitrate_kbps,
        prefer_hardware: true,
        ..EditJob::default()
    })
}

pub fn remix_clip_audio(
    input_path: impl AsRef<Path>,
    mix_config: AudioStemMixConfig,
    output_path: Option<PathBuf>,
) -> Result<EditResult, String> {
    let in_p = input_path.as_ref().to_path_buf();
    let suffix = if mix_config.is_all_muted() {
        "muted"
    } else if let Some((role, _)) = mix_config.single_solo_role() {
        role.short_suffix()
    } else if !mix_config.discord_enabled {
        "no_discord"
    } else if !mix_config.mic_enabled {
        "no_mic"
    } else if !mix_config.other_enabled {
        "no_other"
    } else {
        "remixed"
    };
    let out_p = output_path.or_else(|| Some(default_edited_output_path(&in_p, suffix)));

    run_edit_job(EditJob {
        input_path: in_p,
        output_path: out_p,
        audio_mix: Some(mix_config),
        prefer_hardware: true,
        ..EditJob::default()
    })
}

pub fn isolate_single_stem(
    input_path: impl AsRef<Path>,
    role: AudioTrackRole,
    output_path: Option<PathBuf>,
) -> Result<EditResult, String> {
    let mix = match role {
        AudioTrackRole::MasterMix => AudioStemMixConfig::default(),
        AudioTrackRole::Game => AudioStemMixConfig::game_only(),
        AudioTrackRole::Discord => AudioStemMixConfig::discord_only(),
        AudioTrackRole::Microphone => AudioStemMixConfig::mic_only(),
        AudioTrackRole::OtherApps => AudioStemMixConfig::other_only(),
    };
    remix_clip_audio(input_path, mix, output_path)
}

#[cfg(test)]
mod parser_bounds_tests {
    use super::*;

    #[test]
    fn test_ebml_and_mp4_parsers_reject_truncated_zero_and_overflow_inputs() {
        let cases: &[(&[u8], &str)] = &[
            (&[0x00, 0x00, 0x00], "truncated < 8"),
            (
                &[0x00, 0x00, 0x00, 0x00, b'f', b't', b'y', b'p'],
                "zero-length MP4 atom",
            ),
            (
                &[0x00, 0x00, 0x00, 0x04, b'f', b't', b'y', b'p'],
                "undersized MP4 atom < 8",
            ),
            (
                &[0x00, 0x00, 0x01, 0x00, b'f', b't', b'y', b'p', 0, 0, 0, 0],
                "MP4 atom larger than buffer",
            ),
            (
                &[
                    0x00, 0x00, 0x00, 0x01, b'm', b'd', b'a', b't', 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
                    0xFF, 0xFF, 0xFF,
                ],
                "64-bit MP4 overflow",
            ),
            (
                &[0x1A, 0x45, 0xDF, 0xA3, 0x8F, 0x01, 0x02, 0x03],
                "truncated EBML element payload",
            ),
        ];
        for (payload, label) in cases {
            assert!(
                validate_ebml_or_mp4_bounds(payload).is_err(),
                "expected error for malformed case: {label}"
            );
        }
        let valid_mp4 = [
            0x00, 0x00, 0x00, 0x10, b'f', b't', b'y', b'p', b'i', b's', b'o', b'm', 0x00, 0x00,
            0x02, 0x00,
        ];
        assert!(validate_ebml_or_mp4_bounds(&valid_mp4).is_ok());
    }

    #[test]
    fn test_cached_seek_reader_hits_window_across_seeks() {
        use std::cell::Cell;
        use std::io::{Cursor, SeekFrom};
        use std::rc::Rc;

        struct CountingReader {
            inner: Cursor<Vec<u8>>,
            reads: Rc<Cell<usize>>,
        }

        impl Read for CountingReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.reads.set(self.reads.get() + 1);
                self.inner.read(buf)
            }
        }

        impl Seek for CountingReader {
            fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
                self.inner.seek(pos)
            }
        }

        let data: Vec<u8> = (0..64 * 1024usize).map(|i| (i % 251) as u8).collect();
        let reads = Rc::new(Cell::new(0));
        let counting = CountingReader {
            inner: Cursor::new(data.clone()),
            reads: Rc::clone(&reads),
        };
        let mut cached = CachedSeekReader::with_capacity(counting, data.len() as u64, 16 * 1024);

        let mut buf = [0u8; 64];
        cached.seek(SeekFrom::Start(120)).unwrap();
        cached.read_exact(&mut buf).unwrap();
        assert_eq!(&buf[..], &data[120..184]);
        let reads_after_first = reads.get();
        assert_eq!(reads_after_first, 1);

        cached.seek(SeekFrom::Start(4096)).unwrap();
        cached.read_exact(&mut buf).unwrap();
        assert_eq!(&buf[..], &data[4096..4160]);
        cached.seek(SeekFrom::Current(-128)).unwrap();
        cached.read_exact(&mut buf).unwrap();
        assert_eq!(&buf[..], &data[4032..4096]);
        cached.seek(SeekFrom::Start(200)).unwrap();
        cached.read_exact(&mut buf).unwrap();
        assert_eq!(&buf[..], &data[200..264]);
        assert_eq!(reads.get(), reads_after_first);

        cached.seek(SeekFrom::End(-64)).unwrap();
        cached.read_exact(&mut buf).unwrap();
        assert_eq!(&buf[..], &data[data.len() - 64..]);
        assert!(reads.get() >= reads_after_first + 1);
    }
}