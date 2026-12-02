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

pub fn parse_timestamp_ms(raw: &str) -> Option<u64> {
    let s = raw.trim().to_lowercase();
    if s.is_empty() {
        return None;
    }
    if let Some(ms_str) = s.strip_suffix("ms") {
        let val = ms_str.trim().parse::<f64>().ok()?;
        if val >= 0.0 {
            return Some(val.round() as u64);
        }
    }
    if s.contains(':') {
        let parts: Vec<&str> = s.split(':').collect();
        if parts.len() == 2 {
            let mins = parts[0].trim().parse::<u64>().ok()?;
            let secs = parts[1].trim().parse::<f64>().ok()?;
            if secs >= 0.0 {
                return Some(mins * 60_000 + (secs * 1000.0).round() as u64);
            }
        } else if parts.len() == 3 {
            let hrs = parts[0].trim().parse::<u64>().ok()?;
            let mins = parts[1].trim().parse::<u64>().ok()?;
            let secs = parts[2].trim().parse::<f64>().ok()?;
            if secs >= 0.0 {
                return Some(hrs * 3_600_000 + mins * 60_000 + (secs * 1000.0).round() as u64);
            }
        }
    }
    let clean_sec = s
        .strip_suffix("secs")
        .or_else(|| s.strip_suffix("sec"))
        .or_else(|| s.strip_suffix('s'))
        .unwrap_or(&s)
        .trim();
    if let Ok(sec_f) = clean_sec.parse::<f64>() {
        if sec_f >= 0.0 {
            return Some((sec_f * 1000.0).round() as u64);
        }
    }
    parse_duration_secs(&s).map(|secs| secs * 1000)
}

pub fn default_edited_output_path(input_path: &Path, suffix: &str) -> PathBuf {
    let parent = input_path.parent().unwrap_or_else(|| Path::new("."));
    let stem = input_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip");
    let ext = input_path
        .extension()
        .and_then(|s| s.to_str())
        .map(|e| if e.eq_ignore_ascii_case("mkv") { "mkv" } else { "mp4" })
        .unwrap_or("mp4");
    let clean_suffix = suffix.trim_matches('_').trim();
    let label = if clean_suffix.is_empty()
        || clean_suffix.eq_ignore_ascii_case("edited")
        || clean_suffix.eq_ignore_ascii_case("edit")
    {
        "edited".to_string()
    } else {
        clean_suffix.to_string()
    };
    let first = parent.join(format!("{stem} ({label}).{ext}"));
    if !first.exists() {
        return first;
    }
    for n in 2..=9999u32 {
        let candidate = parent.join(format!("{stem} ({label} {n}).{ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    parent.join(format!("{stem} ({label} {ts}).{ext}"))
}


#[derive(Clone, Debug, PartialEq)]
pub struct RulerTick {
    pub time_secs: f64,
    pub is_major: bool,
    pub label: Option<String>,
}

pub fn format_ruler_time_label(time_secs: f64, major_step_secs: f64) -> String {
    let clamped = time_secs.max(0.0);
    let total_secs = clamped.floor() as u64;
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    if major_step_secs < 0.25 {
        let hundredths = ((clamped - (total_secs as f64)) * 100.0).round() as u64;
        if hundredths >= 100 {
            format!("{}:{:02}.00", (total_secs + 1) / 60, (total_secs + 1) % 60)
        } else {
            format!("{mins}:{secs:02}.{hundredths:02}")
        }
    } else if major_step_secs < 1.0 {
        let tenths = ((clamped - (total_secs as f64)) * 10.0).round() as u64;
        if tenths >= 10 {
            format!("{}:{:02}.0", (total_secs + 1) / 60, (total_secs + 1) % 60)
        } else {
            format!("{mins}:{secs:02}.{tenths}")
        }
    } else {
        format!("{mins}:{secs:02}")
    }
}

pub fn generate_ruler_ticks(
    view_start_secs: f64,
    view_end_secs: f64,
    pixel_width: f32,
) -> Vec<RulerTick> {
    let start = view_start_secs.max(0.0);
    let end = view_end_secs.max(start + 0.05);
    let span = (end - start).max(0.05);
    let width = pixel_width.max(60.0) as f64;
    let min_px_per_major = 68.0;
    let candidates = [
        0.1, 0.2, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0,
    ];
    let mut major_step = 300.0;
    for &cand in &candidates {
        let px = (cand / span) * width;
        if px >= min_px_per_major {
            major_step = cand;
            break;
        }
    }
    let subdivisions: u64 =
        if (major_step - 0.25).abs() < 1e-6 || (major_step - 1.0).abs() < 1e-6 {
            5
        } else if major_step >= 10.0 {
            5
        } else {
            4
        };
    let minor_step = major_step / (subdivisions as f64);
    let first_minor_idx = (start / minor_step).ceil() as u64;
    let last_minor_idx = (end / minor_step).floor() as u64;
    let mut ticks = Vec::new();
    for idx in first_minor_idx..=last_minor_idx.min(first_minor_idx + 2000) {
        let t = (idx as f64) * minor_step;
        if t < start - 1e-6 || t > end + 1e-6 {
            continue;
        }
        let is_major = idx % subdivisions == 0;
        let label = if is_major {
            Some(format_ruler_time_label(t, major_step))
        } else {
            None
        };
        ticks.push(RulerTick {
            time_secs: t,
            is_major,
            label,
        });
    }
    if ticks.iter().all(|t| !t.is_major) {
        ticks.insert(
            0,
            RulerTick {
                time_secs: start,
                is_major: true,
                label: Some(format_ruler_time_label(start, major_step)),
            },
        );
        ticks.push(RulerTick {
            time_secs: end,
            is_major: true,
            label: Some(format_ruler_time_label(end, major_step)),
        });
    }
    ticks
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TimelineSegment {
    pub start_secs: f64,
    pub end_secs: f64,
    pub deleted: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EditorProjectState {
    pub clip_path: String,
    pub duration_secs: f64,
    pub trim_start_secs: f64,
    pub trim_end_secs: f64,
    pub segments: Vec<TimelineSegment>,
    pub cut_mode: CutMode,
    pub resolution: String,
    pub fps: String,
    pub quality: String,
    pub playback_speed: f32,
    pub remove_all_audio: bool,
    pub keep_separate_tracks: bool,
    pub crop_rect: CropRect,
    pub stem_volumes: Vec<(String, bool, bool, u32)>,
}

fn editor_project_file_path(clip_path: &Path) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    clip_path.to_string_lossy().to_lowercase().hash(&mut hasher);
    let h = hasher.finish();
    let base_dir = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Clotch")
        .join("projects");
    let _ = std::fs::create_dir_all(&base_dir);
    base_dir.join(format!("clip_{h:016x}.clotchproj.json"))
}

static PROJECT_STATE_CACHE: OnceLock<Mutex<HashMap<PathBuf, Option<EditorProjectState>>>> =
    OnceLock::new();

static SAVE_WORKER_TX: OnceLock<std::sync::mpsc::Sender<(PathBuf, EditorProjectState)>> =
    OnceLock::new();

fn project_save_worker_tx() -> Option<&'static std::sync::mpsc::Sender<(PathBuf, EditorProjectState)>> {
    Some(SAVE_WORKER_TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<(PathBuf, EditorProjectState)>();
        let _ = std::thread::Builder::new()
            .name("clotch-proj-writer".to_string())
            .spawn(move || {
                let mut pending: HashMap<PathBuf, EditorProjectState> = HashMap::new();
                loop {
                    match rx.recv_timeout(Duration::from_millis(400)) {
                        Ok((p, s)) => {
                            pending.insert(p, s);
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            for (p, s) in pending.drain() {
                                let target = editor_project_file_path(&p);
                                if let Ok(json_str) = serde_json::to_string_pretty(&s) {
                                    let tmp = target.with_extension("json.tmp");
                                    if std::fs::write(&tmp, &json_str).is_ok() {
                                        let _ = std::fs::rename(&tmp, &target);
                                    }
                                }
                            }
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            });
        tx
    }))
}

pub fn save_editor_project_state(clip_path: &Path, state: &EditorProjectState) {
    let cache = PROJECT_STATE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut guard) = cache.lock() {
        if let Some(Some(ref existing)) = guard.get(clip_path) {
            if existing == state {
                return;
            }
        }
        guard.insert(clip_path.to_path_buf(), Some(state.clone()));
    }
    if let Some(tx) = project_save_worker_tx() {
        let _ = tx.send((clip_path.to_path_buf(), state.clone()));
    }
}

pub fn load_editor_project_state(clip_path: &Path) -> Option<EditorProjectState> {
    let cache = PROJECT_STATE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(cached) = guard.get(clip_path) {
            return cached.clone();
        }
    }
    let target = editor_project_file_path(clip_path);
    let parsed = if target.exists() {
        std::fs::read_to_string(target)
            .ok()
            .and_then(|raw| serde_json::from_str::<EditorProjectState>(&raw).ok())
    } else {
        None
    };
    if let Ok(mut guard) = cache.lock() {
        guard.insert(clip_path.to_path_buf(), parsed.clone());
    }
    parsed
}

pub fn delete_editor_project_state(clip_path: &Path) {
    let cache = PROJECT_STATE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut guard) = cache.lock() {
        guard.insert(clip_path.to_path_buf(), None);
    }
    let target = editor_project_file_path(clip_path);
    let _ = std::fs::remove_file(target);
}

#[derive(Clone, Debug)]
pub struct TimelineSegmentModel {
    pub duration_secs: f64,
    pub trim_start_secs: f64,
    pub trim_end_secs: f64,
    pub segments: Vec<TimelineSegment>,
    pub selected_index: Option<usize>,
    pub undo_stack: Vec<(Vec<TimelineSegment>, Option<usize>, f64, f64)>,
    pub redo_stack: Vec<(Vec<TimelineSegment>, Option<usize>, f64, f64)>,
}

impl TimelineSegmentModel {
    pub fn new(duration_secs: f64) -> Self {
        let dur = duration_secs.max(0.1);
        Self {
            duration_secs: dur,
            trim_start_secs: 0.0,
            trim_end_secs: dur,
            segments: vec![TimelineSegment {
                start_secs: 0.0,
                end_secs: dur,
                deleted: false,
            }],
            selected_index: Some(0),
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
        }
    }

    pub fn push_undo_snapshot(&mut self) {
        if self.undo_stack.len() >= 64 {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push((
            self.segments.clone(),
            self.selected_index,
            self.trim_start_secs,
            self.trim_end_secs,
        ));
        self.redo_stack.clear();
    }

    pub fn set_trim_bounds(&mut self, start_secs: f64, end_secs: f64) {
        let dur = self.duration_secs.max(0.2);
        let s = start_secs.clamp(0.0, (dur - 0.1).max(0.0));
        let e = end_secs.clamp((s + 0.1).min(dur), dur);
        self.trim_start_secs = s;
        self.trim_end_secs = e;
    }

    pub fn active_segments(&self) -> Vec<(usize, f64, f64, bool)> {
        let s_bound = self.trim_start_secs.clamp(0.0, self.duration_secs);
        let e_bound = self
            .trim_end_secs
            .clamp((s_bound + 0.08).min(self.duration_secs), self.duration_secs);
        let mut out = Vec::with_capacity(self.segments.len());
        for (idx, seg) in self.segments.iter().enumerate() {
            let cs = seg.start_secs.max(s_bound);
            let ce = seg.end_secs.min(e_bound);
            if ce > cs + 0.02 {
                out.push((idx, cs, ce, seg.deleted));
            }
        }
        out
    }

    pub fn is_deleted_at(&self, t: f64) -> bool {
        self.active_segments()
            .into_iter()
            .any(|(_, s, e, del)| del && t >= s - 0.005 && t < e - 0.005)
    }

    pub fn next_kept_time(&self, t: f64) -> Option<f64> {
        let segs = self.active_segments();
        for (_, s, e, del) in &segs {
            if !*del && t >= *s - 0.005 && t < *e - 0.005 {
                return Some(t.max(*s));
            }
            if !*del && *s >= t - 0.005 {
                return Some(*s);
            }
        }
        segs.into_iter()
            .find(|(_, _, _, del)| !*del)
            .map(|(_, s, _, _)| s)
    }

    pub fn split_at(&mut self, playhead_secs: f64) -> bool {
        let min_seg_len = 0.08;
        let Some(idx) = self.segments.iter().position(|seg| {
            playhead_secs > seg.start_secs + min_seg_len
                && playhead_secs < seg.end_secs - min_seg_len
        }) else {
            return false;
        };
        self.push_undo_snapshot();
        let orig = self.segments[idx].clone();
        self.segments[idx].end_secs = playhead_secs;
        self.segments.insert(
            idx + 1,
            TimelineSegment {
                start_secs: playhead_secs,
                end_secs: orig.end_secs,
                deleted: orig.deleted,
            },
        );
        self.selected_index = Some(idx + 1);
        true
    }

    pub fn select(&mut self, index: Option<usize>) {
        if let Some(i) = index {
            if i < self.segments.len() {
                self.selected_index = Some(i);
            }
        } else {
            self.selected_index = None;
        }
    }

    pub fn delete_selected(&mut self) -> bool {
        let Some(idx) = self.selected_index else {
            return false;
        };
        let Some(seg) = self.segments.get(idx) else {
            return false;
        };
        if seg.deleted {
            return false;
        }
        self.push_undo_snapshot();
        if let Some(s) = self.segments.get_mut(idx) {
            s.deleted = true;
        }
        true
    }

    pub fn delete_segment_at(&mut self, idx: usize) -> bool {
        let Some(seg) = self.segments.get(idx) else {
            return false;
        };
        if seg.deleted {
            return false;
        }
        self.push_undo_snapshot();
        if let Some(s) = self.segments.get_mut(idx) {
            s.deleted = true;
        }
        self.selected_index = Some(idx);
        true
    }

    pub fn restore_segment(&mut self, idx: usize) -> bool {
        let Some(seg) = self.segments.get(idx) else {
            return false;
        };
        if !seg.deleted {
            return false;
        }
        self.push_undo_snapshot();
        if let Some(s) = self.segments.get_mut(idx) {
            s.deleted = false;
        }
        self.selected_index = Some(idx);
        true
    }

    pub fn restore_selected(&mut self) -> bool {
        if let Some(idx) = self.selected_index {
            self.restore_segment(idx)
        } else {
            false
        }
    }

    pub fn undo(&mut self) -> bool {
        let Some((prev_segs, prev_sel, prev_ts, prev_te)) = self.undo_stack.pop() else {
            return false;
        };
        self.redo_stack.push((
            self.segments.clone(),
            self.selected_index,
            self.trim_start_secs,
            self.trim_end_secs,
        ));
        self.segments = prev_segs;
        self.selected_index = prev_sel;
        self.trim_start_secs = prev_ts;
        self.trim_end_secs = prev_te;
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some((next_segs, next_sel, next_ts, next_te)) = self.redo_stack.pop() else {
            return false;
        };
        self.undo_stack.push((
            self.segments.clone(),
            self.selected_index,
            self.trim_start_secs,
            self.trim_end_secs,
        ));
        self.segments = next_segs;
        self.selected_index = next_sel;
        self.trim_start_secs = next_ts;
        self.trim_end_secs = next_te;
        true
    }

    pub fn total_kept_duration_secs(&self) -> f64 {
        self.active_segments()
            .into_iter()
            .filter(|(_, s, e, del)| !*del && *e > *s)
            .map(|(_, s, e, _)| e - s)
            .sum()
    }

    pub fn has_kept_segments(&self) -> bool {
        self.total_kept_duration_secs() >= 0.08
    }

    pub fn kept_segments_ms(&self) -> Vec<(u64, u64)> {
        self.active_segments()
            .into_iter()
            .filter(|(_, s, e, del)| !*del && *e > *s + 0.08)
            .filter_map(|(_, s, e, _)| {
                let sm = (s * 1000.0).round() as u64;
                let em = (e * 1000.0).round() as u64;
                if em > sm + 80 {
                    Some((sm, em))
                } else {
                    None
                }
            })
            .collect()
    }

    pub fn program_segments(&self) -> Vec<(usize, f64, f64, f64, f64)> {
        let mut out = Vec::new();
        let mut prog_cursor = 0.0f64;
        for (idx, s, e, del) in self.active_segments() {
            if !del && e > s + 0.005 {
                let len = e - s;
                out.push((idx, prog_cursor, prog_cursor + len, s, e));
                prog_cursor += len;
            }
        }
        out
    }

    pub fn program_duration_secs(&self) -> f64 {
        let total: f64 = self
            .program_segments()
            .into_iter()
            .map(|(_, ps, pe, _, _)| pe - ps)
            .sum();
        if total > 0.005 {
            total
        } else {
            self.duration_secs.max(0.1)
        }
    }

    pub fn source_to_program_secs(&self, src_secs: f64) -> f64 {
        let prog = self.program_segments();
        if prog.is_empty() {
            return src_secs.clamp(0.0, self.duration_secs.max(0.1));
        }
        for (_, ps, pe, ss, se) in &prog {
            if src_secs < *ss {
                return *ps;
            }
            if src_secs <= *se + 0.002 {
                let offset = (src_secs - *ss).clamp(0.0, *se - *ss);
                return (*ps + offset).min(*pe);
            }
        }
        prog.last().map(|&(_, _, pe, _, _)| pe).unwrap_or(0.0)
    }

    pub fn program_to_source_secs(&self, prog_secs: f64) -> f64 {
        let prog = self.program_segments();
        if prog.is_empty() {
            return prog_secs.clamp(0.0, self.duration_secs.max(0.1));
        }
        let clamped_p = prog_secs.max(0.0);
        for (_, ps, pe, ss, se) in &prog {
            if clamped_p <= *pe + 0.001 {
                let offset = (clamped_p - *ps).clamp(0.0, *pe - *ps);
                return (*ss + offset).min(*se);
            }
        }
        prog.last().map(|&(_, _, _, _, se)| se).unwrap_or(0.0)
    }

    pub fn program_segment_at(&self, prog_secs: f64) -> Option<usize> {
        let prog = self.program_segments();
        for (idx, ps, pe, _, _) in &prog {
            if prog_secs >= *ps - 0.02 && prog_secs <= *pe + 0.02 {
                return Some(*idx);
            }
        }
        prog.last().map(|&(idx, _, _, _, _)| idx)
    }

    pub fn snap_time_to_keyframe(requested_secs: f64, keyframes_secs: &[f64]) -> f64 {
        if keyframes_secs.is_empty() {
            return requested_secs.max(0.0);
        }
        let mut best = keyframes_secs[0];
        let mut best_dist = (requested_secs - best).abs();
        for &kf in keyframes_secs.iter().skip(1) {
            let d = (requested_secs - kf).abs();
            if d < best_dist {
                best = kf;
                best_dist = d;
            }
        }
        if best_dist <= 0.25 {
            best.max(0.0)
        } else {
            requested_secs.max(0.0)
        }
    }
}

