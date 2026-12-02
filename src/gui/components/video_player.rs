#![allow(dead_code, unused_imports)]
use crate::clips::ClipItem;
use crossbeam_channel::Sender;
use eframe::egui::TextureHandle;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use crate::editor::{AudioStemMixConfig, CropRect, CutMode, ResolutionPreset, VideoPreviewSession};
use crate::gui::theme::ThemeColors;
use crate::gui::UiAsyncMessage;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrimActionMode {
    Keep,
    Remove,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CropPresetMode {
    None,
    Vertical9x16,
    Square1x1,
    Social4x5,
    Landscape16x9,
    CustomFree,
}

impl CropPresetMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "Original",
            Self::Vertical9x16 => "9:16 TikTok / Reels / Shorts",
            Self::Square1x1 => "1:1 Instagram Square",
            Self::Social4x5 => "4:5 Instagram Feed",
            Self::Landscape16x9 => "16:9 YouTube",
            Self::CustomFree => "Free Crop",
        }
    }

    pub fn aspect_ratio(self) -> Option<f32> {
        match self {
            Self::None | Self::CustomFree => None,
            Self::Vertical9x16 => Some(9.0 / 16.0),
            Self::Square1x1 => Some(1.0),
            Self::Social4x5 => Some(4.0 / 5.0),
            Self::Landscape16x9 => Some(16.0 / 9.0),
        }
    }

    pub fn default_rect_for_source(self, src_w: u32, src_h: u32) -> CropRect {
        let Some(target_ar) = self.aspect_ratio() else {
            return CropRect::full();
        };
        let sw = src_w.max(1) as f32;
        let sh = src_h.max(1) as f32;
        let src_ar = sw / sh;
        if (src_ar - target_ar).abs() < 0.01 {
            return CropRect::full();
        }
        if target_ar < src_ar {
            let norm_w = (target_ar / src_ar).clamp(0.1, 1.0);
            CropRect {
                x: (1.0 - norm_w) * 0.5,
                y: 0.0,
                w: norm_w,
                h: 1.0,
            }
        } else {
            let norm_h = (src_ar / target_ar).clamp(0.1, 1.0);
            CropRect {
                x: 0.0,
                y: (1.0 - norm_h) * 0.5,
                w: 1.0,
                h: norm_h,
            }
        }
    }
}

pub enum PreviewWorkerCmd {
    DecodeAt {
        target_ms: u64,
        width: u32,
        height: u32,
    },
    SetPlayState {
        is_playing: bool,
        position_ms: Option<u64>,
    },
    SeekAudio {
        target_ms: u64,
    },
    UpdateAudioMix(AudioStemMixConfig),
    SetPlaybackRate(f32),
    Shutdown,
}

#[derive(Clone)]
pub struct CachedTlTile {
    pub tex_id: eframe::egui::TextureId,
    pub rect: eframe::egui::Rect,
    pub u_max: f32,
    pub sep_x: Option<f32>,
}

#[derive(Clone)]
pub struct CachedTlSeg {
    pub seg_idx: usize,
    pub rect: eframe::egui::Rect,
    pub tiles: Vec<CachedTlTile>,
}

#[derive(Clone, Default)]
pub struct CachedInspectorData {
    pub clip_id: u64,
    pub source_fps: u32,
    pub source_w: u32,
    pub source_h: u32,
    pub has_separate_stems: bool,
    pub stem_len: usize,
    pub favorite: bool,
    pub shaped_title: String,
    pub sub_header: String,
    pub is_desktop: bool,
    pub kpis: [(String, String); 4],
    pub match_rows: Vec<(String, String)>,
    pub player_rows: Vec<(String, String)>,
    pub event_rows: Vec<(f64, String, String, String)>,
    pub file_rows: [(String, String); 4],
}

#[derive(Clone, Debug)]
pub struct AudioStemTrackState {
    pub id: String,
    pub label: String,
    pub executable: String,
    pub icon_path: Option<String>,
    pub enabled: bool,
    pub solo: bool,
    pub volume_pct: u32,
    pub usable: bool,
}

#[derive(Clone)]
pub struct EditorViewState {
    pub clip_id: u64,
    pub source_width: u32,
    pub source_height: u32,
    pub source_fps: u32,
    pub trim_start_secs: f64,
    pub trim_end_secs: f64,
    pub playhead_secs: f64,
    pub dragging_handle: Option<&'static str>,
    pub trim_mode: TrimActionMode,
    pub cut_mode: CutMode,
    pub splits_secs: Vec<f64>,
    pub keyframes_secs: Vec<f64>,
    pub resolution: String,
    pub fps: String,
    pub quality: String,
    pub playback_speed: f32,
    pub remove_all_audio: bool,
    pub keep_separate_tracks: bool,
    pub stems: Vec<AudioStemTrackState>,
    pub crop_preset: CropPresetMode,
    pub crop_rect: CropRect,
    pub dragging_crop_handle: Option<&'static str>,
    pub crop_drag_origin: Option<(f32, f32, CropRect)>,
    pub more_menu_open: bool,
    pub busy: bool,
    pub status_line: String,
    pub cancel_flag: Option<Arc<AtomicBool>>,
    pub last_preview_req_ms: Option<u64>,
    pub pending_preview_ms: Option<(u64, Instant)>,
    pub preview_texture: Option<(u64, TextureHandle)>,
    pub preview_img: Option<Arc<eframe::egui::ColorImage>>,
    pub last_uploaded_pts: Option<u64>,
    pub cached_inspector: Option<Arc<CachedInspectorData>>,
    pub cached_stage_time_key: (u64, u64),
    pub cached_stage_time_text: String,
    pub cached_trim_labels_key: (u64, u64, u64),
    pub cached_trim_labels: [String; 3],
    pub preview_frame_inflight: Arc<AtomicBool>,
    pub session_cancel: Arc<AtomicBool>,
    pub deferred_assets_requested: bool,
    pub stem_icon_attempted: HashSet<String>,
    pub is_playing: bool,
    pub is_buffering: bool,
    pub last_play_tick: Option<Instant>,
    pub fullscreen_preview: bool,
    pub dragging_split_idx: Option<usize>,
    pub selected_segment_idx: Option<usize>,
    pub deleted_segments: HashSet<usize>,
    pub preview_worker_tx: Option<Sender<PreviewWorkerCmd>>,
    pub segment_model: crate::editor::TimelineSegmentModel,
    pub zoom_factor: f64,
    pub view_start_secs: f64,
    pub filmstrip_slots: Vec<Option<(f64, TextureHandle)>>,
    pub master_waveform: Vec<f32>,
    pub stem_waveforms: HashMap<String, Vec<f32>>,
    pub selected_stem_id: Option<String>,
    pub stem_icon_textures: HashMap<String, TextureHandle>,
    pub export_progress: Option<crate::editor::ExportProgressSnapshot>,
    pub export_completed_path: Option<PathBuf>,
    pub clip_path: PathBuf,
    pub audio_decode_error: Option<String>,
    pub unseparated_audio: bool,
    pub unseparated_reason: Option<String>,
    pub inspect_mode: bool,
    pub file_size_mb: f64,
    pub vp: (u32, u32),
    pub cached_title_id: u64,
    pub cached_title: String,
    pub cached_est_mb_key: (u64, u32),
    pub cached_est_mb: String,
    pub cached_warn_key: Option<String>,
    pub cached_warn_text: String,
    pub cached_tl_key: (u64, u64, u64, u64, u64, usize),
    pub cached_tl_segs: Vec<CachedTlSeg>,
}

impl EditorViewState {
    pub fn from_clip(clip: &ClipItem, keyframes_secs: Vec<f64>) -> Self {
        let dur = clip.duration_secs.max(1.0);
        let file_size_mb = std::fs::metadata(&clip.file_path)
            .map(|m| (m.len() as f64) / (1024.0 * 1024.0))
            .unwrap_or(0.0);
        Self {
            clip_id: clip.id,
            source_width: 1920,
            source_height: 1080,
            source_fps: 60,
            trim_start_secs: 0.0,
            trim_end_secs: dur,
            playhead_secs: 0.0,
            dragging_handle: None,
            trim_mode: TrimActionMode::Keep,
            cut_mode: CutMode::FastKeyframeCopy,
            splits_secs: Vec::new(),
            keyframes_secs,
            resolution: "Original".to_string(),
            fps: "Original".to_string(),
            quality: "High".to_string(),
            playback_speed: 1.0,
            remove_all_audio: false,
            keep_separate_tracks: clip.has_separate_stems,
            stems: {
                let dynamic_stems = if !clip.has_separate_stems {
                    Vec::new()
                } else if !clip.stems.is_empty() {
                    clip.stems.clone()
                } else if !clip.stem_names.is_empty() {
                    clip.stem_names
                        .iter()
                        .enumerate()
                        .filter(|(i, name)| {
                            *i > 0
                                && !name.eq_ignore_ascii_case("Master")
                                && !name.eq_ignore_ascii_case("Full Mix")
                        })
                        .map(|(_, name)| {
                            let id = crate::clips::sanitize_stem_id(name);
                            crate::clips::ClipStemSidecarEntry {
                                id: id.clone(),
                                executable: format!("{id}.exe"),
                                display_name: name.clone(),
                                icon_path: None,
                            }
                        })
                        .collect()
                } else {
                    crate::editor::probe_clip_lightweight(&clip.file_path)
                        .ok()
                        .map(|m| m.stems)
                        .unwrap_or_default()
                };
                if clip.has_separate_stems && clip.stem_fallback_reason.is_none() && !dynamic_stems.is_empty() {
                    dynamic_stems
                        .into_iter()
                        .map(|s| AudioStemTrackState {
                            id: s.id,
                            label: s.display_name,
                            executable: s.executable,
                            icon_path: s.icon_path,
                            enabled: true,
                            solo: false,
                            volume_pct: 100,
                            usable: true,
                        })
                        .collect()
                } else {
                    vec![AudioStemTrackState {
                        id: "volume".to_string(),
                        label: "Volume".to_string(),
                        executable: String::new(),
                        icon_path: None,
                        enabled: true,
                        solo: false,
                        volume_pct: 100,
                        usable: true,
                    }]
                }
            },
            crop_preset: CropPresetMode::None,
            crop_rect: CropRect::full(),
            dragging_crop_handle: None,
            crop_drag_origin: None,
            more_menu_open: false,
            busy: false,
            status_line: clip
                .stem_fallback_reason
                .as_ref()
                .map(|r| format!("Audio note: {r}"))
                .unwrap_or_default(),
            cancel_flag: None,
            last_preview_req_ms: None,
            pending_preview_ms: Some((0, Instant::now())),
            preview_texture: None,
            preview_img: None,
            last_uploaded_pts: None,
            cached_inspector: None,
            cached_stage_time_key: (u64::MAX, u64::MAX),
            cached_stage_time_text: String::new(),
            cached_trim_labels_key: (u64::MAX, u64::MAX, u64::MAX),
            cached_trim_labels: [String::new(), String::new(), String::new()],
            preview_frame_inflight: Arc::new(AtomicBool::new(false)),
            session_cancel: Arc::new(AtomicBool::new(false)),
            deferred_assets_requested: false,
            stem_icon_attempted: HashSet::new(),
            is_playing: true,
            is_buffering: false,
            last_play_tick: Some(Instant::now()),
            fullscreen_preview: false,
            dragging_split_idx: None,
            selected_segment_idx: Some(0),
            deleted_segments: HashSet::new(),
            preview_worker_tx: None,
            segment_model: crate::editor::TimelineSegmentModel::new(dur),
            zoom_factor: 1.0,
            view_start_secs: 0.0,
            filmstrip_slots: vec![None; 6],
            master_waveform: Vec::new(),
            stem_waveforms: HashMap::new(),
            selected_stem_id: None,
            stem_icon_textures: HashMap::new(),
            export_progress: None,
            export_completed_path: None,
            clip_path: clip.file_path.clone(),
            audio_decode_error: None,
            unseparated_audio: !clip.has_separate_stems || clip.stem_fallback_reason.is_some(),
            unseparated_reason: clip.stem_fallback_reason.clone(),
            inspect_mode: false,
            file_size_mb,
            vp: (0, 0),
            cached_title_id: u64::MAX,
            cached_title: String::new(),
            cached_est_mb_key: (u64::MAX, 0),
            cached_est_mb: String::new(),
            cached_warn_key: None,
            cached_warn_text: String::new(),
            cached_tl_key: (0, 0, 0, 0, 0, 0),
            cached_tl_segs: Vec::new(),
        }
    }

    pub fn target_vp(&self) -> (u32, u32) {
        let sw = self.source_width.max(320);
        let sh = self.source_height.max(180);
        let (max_w, max_h) = if self.fullscreen_preview && !self.inspect_mode {
            (1280u32, 720u32)
        } else {
            (960u32, 540u32)
        };
        if self.vp.0 >= 120 && self.vp.1 >= 90 {
            return (
                self.vp.0.min(sw).min(max_w).max(64) & !1,
                self.vp.1.min(sh).min(max_h).max(64) & !1,
            );
        }
        if (sw as f64) > (max_w as f64) || (sh as f64) > (max_h as f64) {
            let scale = (max_w as f64 / sw as f64).min(max_h as f64 / sh as f64);
            (
                (((sw as f64 * scale).round() as u32).max(320)) & !1,
                (((sh as f64 * scale).round() as u32).max(180)) & !1,
            )
        } else {
            (sw & !1, sh & !1)
        }
    }

    pub fn update_vp_from_rect(&mut self, w_pt: f32, h_pt: f32, ppp: f32) {
        let sw = self.source_width.max(64);
        let sh = self.source_height.max(64);
        let (max_w, max_h) = if self.fullscreen_preview && !self.inspect_mode {
            (1280.0f32, 720.0f32)
        } else {
            (960.0f32, 540.0f32)
        };
        let raw_w = (w_pt * ppp).max(1.0);
        let raw_h = (h_pt * ppp).max(1.0);
        let scale = (max_w / raw_w).min(max_h / raw_h).min(1.0);
        let vw = (((raw_w * scale).round() as u32).min(sw).max(120)) & !1;
        let vh = (((raw_h * scale).round() as u32).min(sh).max(90)) & !1;
        self.vp = (vw, vh);
    }

    pub fn apply_loaded_project_state(&mut self, proj: crate::editor::EditorProjectState) {
        if !proj.segments.is_empty() {
            self.segment_model.segments = proj.segments;
        }
        self.segment_model
            .set_trim_bounds(proj.trim_start_secs, proj.trim_end_secs);
        self.cut_mode = proj.cut_mode;
        self.resolution = proj.resolution;
        self.fps = proj.fps;
        self.quality = proj.quality;
        self.playback_speed = proj.playback_speed.clamp(0.25, 2.0);
        self.remove_all_audio = proj.remove_all_audio;
        self.keep_separate_tracks = proj.keep_separate_tracks;
        if proj.crop_rect.is_cropped() {
            self.crop_rect = proj.crop_rect.sanitized();
            self.crop_preset = CropPresetMode::CustomFree;
        }
        for (sid, en, solo, vol) in proj.stem_volumes {
            if let Some(st) = self.stems.iter_mut().find(|s| s.id == sid) {
                st.enabled = en;
                st.solo = solo;
                st.volume_pct = vol.clamp(0, 200);
            }
        }
        self.sync_from_segment_model();
        if self.playhead_secs < self.trim_start_secs || self.playhead_secs > self.trim_end_secs {
            self.playhead_secs = self.trim_start_secs;
        }
        if self.segment_model.is_deleted_at(self.playhead_secs) {
            if let Some(next_t) = self.segment_model.next_kept_time(self.playhead_secs) {
                self.playhead_secs = next_t;
            }
        }
        let mix = self.build_audio_mix_config(self.stems.len() > 1);
        if let Some(ref tx) = self.preview_worker_tx {
            let _ = tx.try_send(crate::gui::PreviewWorkerCmd::UpdateAudioMix(mix));
        }
    }

    pub fn persist_project_state(&self) {
        let proj = crate::editor::EditorProjectState {
            clip_path: self.clip_path.to_string_lossy().to_string(),
            duration_secs: self.segment_model.duration_secs,
            trim_start_secs: self.trim_start_secs,
            trim_end_secs: self.trim_end_secs,
            segments: self.segment_model.segments.clone(),
            cut_mode: self.cut_mode,
            resolution: self.resolution.clone(),
            fps: self.fps.clone(),
            quality: self.quality.clone(),
            playback_speed: self.playback_speed,
            remove_all_audio: self.remove_all_audio,
            keep_separate_tracks: self.keep_separate_tracks,
            crop_rect: self.crop_rect,
            stem_volumes: self
                .stems
                .iter()
                .map(|s| (s.id.clone(), s.enabled, s.solo, s.volume_pct))
                .collect(),
        };
        crate::editor::save_editor_project_state(&self.clip_path, &proj);
    }

    pub fn reset_project_edits(&mut self, duration: f64) {
        let dur = duration.max(1.0);
        self.segment_model = crate::editor::TimelineSegmentModel::new(dur);
        self.sync_from_segment_model();
        self.playhead_secs = 0.0;
        self.crop_preset = CropPresetMode::None;
        self.crop_rect = CropRect::full();
        self.remove_all_audio = false;
        for st in &mut self.stems {
            st.enabled = true;
            st.solo = false;
            st.volume_pct = 100;
        }
        crate::editor::delete_editor_project_state(&self.clip_path);
    }

    pub fn visible_window(&self, duration: f64) -> (f64, f64) {
        let dur = duration.max(0.5);
        let z = self.zoom_factor.clamp(1.0, 16.0);
        let span = (dur / z).clamp(0.5, dur);
        let start = self.view_start_secs.clamp(0.0, (dur - span).max(0.0));
        (start, (start + span).min(dur))
    }

    pub fn zoom_around(&mut self, anchor_secs: f64, multiplier: f64, duration: f64) {
        let dur = duration.max(0.5);
        let (old_start, old_end) = self.visible_window(dur);
        let old_span = (old_end - old_start).max(0.05);
        let rel = ((anchor_secs - old_start) / old_span).clamp(0.0, 1.0);
        self.zoom_factor = (self.zoom_factor * multiplier).clamp(1.0, 16.0);
        let new_span = (dur / self.zoom_factor).clamp(0.5, dur);
        let new_start = (anchor_secs - rel * new_span).clamp(0.0, (dur - new_span).max(0.0));
        self.view_start_secs = new_start;
    }

    pub fn pan_by_secs(&mut self, delta_secs: f64, duration: f64) {
        let dur = duration.max(0.5);
        let span = (dur / self.zoom_factor.clamp(1.0, 16.0)).clamp(0.5, dur);
        self.view_start_secs =
            (self.view_start_secs + delta_secs).clamp(0.0, (dur - span).max(0.0));
    }

    pub fn sync_from_segment_model(&mut self) {
        self.trim_start_secs = self.segment_model.trim_start_secs;
        self.trim_end_secs = self.segment_model.trim_end_secs;
        self.selected_segment_idx = self.segment_model.selected_index;
        self.splits_secs.clear();
        self.deleted_segments.clear();
        for (idx, seg) in self.segment_model.segments.iter().enumerate() {
            if idx > 0 {
                self.splits_secs.push(seg.start_secs);
            }
            if seg.deleted {
                self.deleted_segments.insert(idx);
            }
        }
    }

    pub fn set_trim_start(&mut self, new_start_secs: f64, duration: f64) {
        let dur = duration.max(0.5);
        self.segment_model.duration_secs = dur;
        let clamped = new_start_secs.clamp(0.0, (self.trim_end_secs - 0.2).max(0.0));
        self.segment_model
            .set_trim_bounds(clamped, self.trim_end_secs);
        self.sync_from_segment_model();
    }

    pub fn set_trim_end(&mut self, new_end_secs: f64, duration: f64) {
        let dur = duration.max(0.5);
        self.segment_model.duration_secs = dur;
        let clamped = new_end_secs.clamp((self.trim_start_secs + 0.2).min(dur), dur);
        self.segment_model
            .set_trim_bounds(self.trim_start_secs, clamped);
        self.sync_from_segment_model();
    }

    pub fn undo_segment_edit(&mut self) -> bool {
        if self.segment_model.undo() {
            self.sync_from_segment_model();
            true
        } else {
            false
        }
    }

    pub fn redo_segment_edit(&mut self) -> bool {
        if self.segment_model.redo() {
            self.sync_from_segment_model();
            true
        } else {
            false
        }
    }

    pub fn delete_selected_segment(&mut self) -> bool {
        self.segment_model.select(self.selected_segment_idx);
        if self.segment_model.delete_selected() {
            self.sync_from_segment_model();
            true
        } else {
            false
        }
    }

    pub fn restore_selected_segment(&mut self) -> bool {
        if let Some(idx) = self.selected_segment_idx {
            if self.segment_model.restore_segment(idx) {
                self.sync_from_segment_model();
                return true;
            }
        }
        false
    }

    pub fn total_kept_duration_secs(&self, duration: f64) -> f64 {
        let segs = self.compute_segments(duration);
        segs.iter()
            .filter(|(_, s, e, del)| !*del && *e > *s)
            .map(|(_, s, e, _)| *e - *s)
            .sum()
    }

    pub fn apply_crop_preset(&mut self, preset: CropPresetMode) {
        self.crop_preset = preset;
        match preset {
            CropPresetMode::None => {
                self.crop_rect = CropRect::full();
                if self.resolution == "9:16 Vertical" {
                    self.resolution = "Original".to_string();
                }
            }
            CropPresetMode::CustomFree => {
                if !self.crop_rect.is_cropped() {
                    self.crop_rect = CropRect {
                        x: 0.10,
                        y: 0.10,
                        w: 0.80,
                        h: 0.80,
                    };
                }
            }
            CropPresetMode::Landscape16x9 => {
                let target_ar = 16.0 / 9.0;
                let sw = self.source_width.max(1) as f32;
                let sh = self.source_height.max(1) as f32;
                let src_ar = sw / sh;
                if (src_ar - target_ar).abs() < 0.02 {
                    self.crop_rect = CropRect {
                        x: 0.05,
                        y: 0.05,
                        w: 0.90,
                        h: 0.90,
                    };
                } else {
                    self.crop_rect =
                        preset.default_rect_for_source(self.source_width, self.source_height);
                }
            }
            other => {
                self.crop_rect =
                    other.default_rect_for_source(self.source_width, self.source_height);
            }
        }
    }

    pub fn active_crop_option(&self) -> Option<CropRect> {
        if self.crop_preset != CropPresetMode::None && self.crop_rect.is_cropped() {
            Some(self.crop_rect.sanitized())
        } else {
            None
        }
    }

    pub fn compute_segments(&self, _duration: f64) -> Vec<(usize, f64, f64, bool)> {
        self.segment_model.active_segments()
    }

    pub fn kept_segments_ms(&self, _duration: f64) -> Vec<(u64, u64)> {
        self.segment_model.kept_segments_ms()
    }

    pub fn split_at_time(&mut self, raw_t: f64, duration: f64) -> bool {
        let t = raw_t.clamp(0.0, duration);
        let s0 = self.trim_start_secs;
        let e0 = self.trim_end_secs;
        if t <= s0 + 0.08 || t >= e0 - 0.08 {
            return false;
        }
        if self.segment_model.split_at(t) {
            self.sync_from_segment_model();
            return true;
        }
        false
    }

    pub fn piece_here(&self, dur: f64) -> Option<usize> {
        let segs = self.compute_segments(dur);
        let t = self.playhead_secs;
        segs.iter()
            .find(|(_, s, e, del)| !*del && t >= *s && t < *e)
            .or_else(|| {
                segs.iter()
                    .find(|(_, s, e, del)| !*del && t >= *s - 0.02 && t <= *e + 0.02)
            })
            .map(|(i, _, _, _)| *i)
    }

    pub fn chop_here(&mut self, dur: f64) -> bool {
        self.split_at_time(self.playhead_secs, dur)
    }

    pub fn yeet_piece(&mut self, dur: f64) -> bool {
        let kept = self
            .compute_segments(dur)
            .iter()
            .filter(|(_, _, _, d)| !*d)
            .count();
        if kept <= 1 {
            return false;
        }
        let Some(idx) = self.piece_here(dur) else {
            return false;
        };
        self.selected_segment_idx = Some(idx);
        if !self.delete_selected_segment() {
            return false;
        }
        if let Some(nt) = self.segment_model.next_kept_time(self.playhead_secs) {
            self.playhead_secs = nt;
        } else {
            let after = self.compute_segments(dur);
            if let Some((_, _, e, _)) = after.iter().rev().find(|(_, _, _, d)| !*d) {
                self.playhead_secs = (*e - 0.05).max(self.trim_start_secs);
            }
        }
        true
    }

    pub fn snap_to_keyframe(&self, t: f64, duration: f64) -> f64 {
        let clamped = t.clamp(0.0, duration);
        if self.cut_mode == CutMode::FrameExact || self.keyframes_secs.is_empty() {
            return (clamped * 1000.0).round() / 1000.0;
        }
        let mut best = self.keyframes_secs[0];
        let mut best_dist = (clamped - best).abs();
        for &kf in &self.keyframes_secs {
            let d = (clamped - kf).abs();
            if d < best_dist {
                best = kf;
                best_dist = d;
            }
        }
        if best_dist <= 0.22 {
            best.clamp(0.0, duration)
        } else {
            (clamped * 1000.0).round() / 1000.0
        }
    }

    pub fn sync_preview_audio_state(&mut self) -> Option<String> {
        if let Some(rt) = crate::editor::query_preview_audio_state(&self.clip_path) {
            if rt.unseparated_fallback {
                self.unseparated_audio = true;
                if rt.unseparated_reason.is_some() {
                    self.unseparated_reason = rt.unseparated_reason.clone();
                }
                for st in &mut self.stems {
                    if !st.id.eq_ignore_ascii_case("volume") && !st.id.eq_ignore_ascii_case("master") {
                        if rt.unusable_stem_ids.is_empty()
                            || rt.unusable_stem_ids.iter().any(|u| u.eq_ignore_ascii_case(&st.id))
                        {
                            st.usable = false;
                        }
                    }
                }
                if let Some(ref reason) = self.unseparated_reason {
                    if self.status_line.is_empty() || self.status_line == "Ready" {
                        self.status_line = format!("Audio note: {reason}");
                    }
                }
            }
            if let Some(ref err) = rt.last_error {
                self.audio_decode_error = Some(err.clone());
                if self.status_line.is_empty() || self.status_line == "Ready" {
                    self.status_line = format!("Audio error: {err}");
                }
            }
        }
        self.audio_decode_error.clone()
    }

    pub fn build_audio_mix_config(&self, clip_has_stems: bool) -> AudioStemMixConfig {
        if self.remove_all_audio {
            return AudioStemMixConfig::mute_all();
        }
        let any_solo = self.stems.iter().any(|s| s.solo);
        let has_multi_stems = clip_has_stems
            && !self.unseparated_audio
            && self.stems.iter().any(|s| s.usable && !s.id.eq_ignore_ascii_case("volume"))
            && !(self.stems.len() == 1 && self.stems[0].id.eq_ignore_ascii_case("volume"));
        let mut cfg = AudioStemMixConfig {
            game_enabled: !has_multi_stems,
            game_gain: 1.0,
            discord_enabled: !has_multi_stems,
            discord_gain: 1.0,
            mic_enabled: !has_multi_stems,
            mic_gain: 1.0,
            other_enabled: !has_multi_stems,
            other_gain: 1.0,
            keep_stem_tracks_in_output: clip_has_stems && self.keep_separate_tracks,
            stem_gains: HashMap::new(),
        };
        for (idx, st) in self.stems.iter().enumerate() {
            let active = if any_solo { st.solo } else { st.enabled };
            let gain = (st.volume_pct as f32 / 100.0).clamp(0.0, 2.0);
            cfg.stem_gains
                .insert(format!("__stem_idx_{idx}"), (active, gain));
            cfg.stem_gains.insert(st.id.clone(), (active, gain));
            let id_low = st.id.trim().to_lowercase();
            if !id_low.is_empty() {
                cfg.stem_gains.insert(id_low.clone(), (active, gain));
            }
            let label_low = st.label.trim().to_lowercase();
            if !label_low.is_empty() && label_low != "volume" {
                cfg.stem_gains.insert(label_low.clone(), (active, gain));
                let san = crate::clips::sanitize_stem_id(&st.label);
                if !san.is_empty() {
                    cfg.stem_gains.insert(san, (active, gain));
                }
            }
            let parsed_role = crate::editor::AudioTrackRole::parse_str(&st.id)
                .or_else(|| crate::editor::AudioTrackRole::parse_str(&st.label));
            if id_low == "volume" || !has_multi_stems {
                cfg.game_enabled = active;
                cfg.game_gain = gain;
                cfg.discord_enabled = active;
                cfg.discord_gain = gain;
                cfg.mic_enabled = active;
                cfg.mic_gain = gain;
                cfg.other_enabled = active;
                cfg.other_gain = gain;
                cfg.stem_gains.insert("volume".to_string(), (active, gain));
            } else if parsed_role == Some(crate::editor::AudioTrackRole::Microphone) {
                cfg.mic_enabled = active;
                cfg.mic_gain = gain;
                cfg.stem_gains.insert("mic".to_string(), (active, gain));
                cfg.stem_gains
                    .insert("microphone".to_string(), (active, gain));
            } else if parsed_role == Some(crate::editor::AudioTrackRole::Discord) {
                cfg.discord_enabled = active;
                cfg.discord_gain = gain;
                cfg.stem_gains.insert("discord".to_string(), (active, gain));
            } else if parsed_role == Some(crate::editor::AudioTrackRole::Game)
                || (idx == 0
                    && parsed_role.is_none()
                    && !id_low.contains("discord")
                    && !id_low.contains("mic")
                    && !id_low.contains("other"))
            {
                cfg.game_enabled = active;
                cfg.game_gain = gain;
                cfg.stem_gains.insert("game".to_string(), (active, gain));
            } else {
                cfg.other_enabled = active;
                cfg.other_gain = gain;
                cfg.stem_gains
                    .entry("other".to_string())
                    .or_insert((active, gain));
            }
        }
        cfg
    }
}

pub struct EditorBusyResetGuard {
    pub(crate) tx: Sender<UiAsyncMessage>,
    pub(crate) ctx: eframe::egui::Context,
    pub(crate) completed_cleanly: bool,
}

impl Drop for EditorBusyResetGuard {
    fn drop(&mut self) {
        if !self.completed_cleanly {
            let _ = self.tx.send(UiAsyncMessage::EditorJobFinished {
                message: "Edit failed or was interrupted.".to_string(),
                reveal_path: None,
            });
            crate::gui::request_single_repaint(&self.ctx);
        }
    }
}