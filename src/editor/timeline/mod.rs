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

static MONO_BOOT: OnceLock<Instant> = OnceLock::new();
pub(crate) static LAST_PLAYBACK_IO_ACTIVE_US: AtomicU64 = AtomicU64::new(0);
pub(crate) static ACTIVE_PLAYING_SESSIONS: AtomicUsize = AtomicUsize::new(0);

#[inline]
pub(crate) fn mono_now_us() -> u64 {
    let base = MONO_BOOT.get_or_init(Instant::now);
    base.elapsed().as_micros() as u64
}

#[inline]
pub(crate) fn mark_playback_io_activity() {
    LAST_PLAYBACK_IO_ACTIVE_US.store(mono_now_us(), Ordering::Release);
}

#[inline]
pub(crate) fn is_playback_io_preempting_background() -> bool {
    if ACTIVE_PLAYING_SESSIONS.load(Ordering::Acquire) > 0 {
        return true;
    }
    let last_us = LAST_PLAYBACK_IO_ACTIVE_US.load(Ordering::Acquire);
    if last_us == 0 {
        return false;
    }
    mono_now_us().saturating_sub(last_us) < 450_000
}

pub(crate) fn yield_to_active_playback(cancel_flag: &AtomicBool, stop_flag: &AtomicBool) {
    let mut waited_ms = 0u32;
    while is_playback_io_preempting_background() && waited_ms < 2500 {
        if cancel_flag.load(Ordering::Acquire) || stop_flag.load(Ordering::Acquire) {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
        waited_ms += 25;
    }
}

pub(crate) fn yield_briefly_during_playback_prime(cancel_flag: &AtomicBool, stop_flag: &AtomicBool) {
    let mut waited_ms = 0u32;
    while is_playback_io_preempting_background() && waited_ms < 120 {
        if cancel_flag.load(Ordering::Acquire) || stop_flag.load(Ordering::Acquire) {
            return;
        }
        std::thread::sleep(Duration::from_millis(15));
        waited_ms += 15;
    }
}


#[cfg(windows)]
mod mf_source_reader;


pub mod model;
pub mod audio_preview;
pub mod video_preview;
pub mod asset_workers;

pub use model::*;
pub use audio_preview::*;
pub use video_preview::*;
pub use asset_workers::*;

#[cfg(test)]
mod timeline_tests {
    use super::*;
    #[test]
    fn test_segment_model_split_select_delete_restore_undo_redo() {
        let mut model = TimelineSegmentModel::new(30.0);
        assert_eq!(model.segments.len(), 1);
        assert_eq!(model.total_kept_duration_secs(), 30.0);
        assert!(model.has_kept_segments());
        assert!(model.split_at(10.0));
        assert_eq!(model.segments.len(), 2);
        assert_eq!(model.selected_index, Some(1));
        assert!((model.segments[0].end_secs - 10.0).abs() < 1e-6);
        assert!((model.segments[1].start_secs - 10.0).abs() < 1e-6);
        assert!(model.split_at(22.0));
        assert_eq!(model.segments.len(), 3);
        assert_eq!(model.selected_index, Some(2));
        model.select(Some(1));
        assert!(model.delete_selected());
        assert!(model.segments[1].deleted);
        assert!((model.total_kept_duration_secs() - 18.0).abs() < 1e-6);
        assert_eq!(model.kept_segments_ms(), vec![(0, 10_000), (22_000, 30_000)]);
        assert!(model.restore_segment(1));
        assert!(!model.segments[1].deleted);
        assert!((model.total_kept_duration_secs() - 30.0).abs() < 1e-6);
        assert!(model.undo());
        assert!(model.segments[1].deleted);
        assert!((model.total_kept_duration_secs() - 18.0).abs() < 1e-6);
        assert!(model.redo());
        assert!(!model.segments[1].deleted);
        assert!((model.total_kept_duration_secs() - 30.0).abs() < 1e-6);
        for i in 0..model.segments.len() {
            model.delete_segment_at(i);
        }
        assert!(!model.has_kept_segments());
        assert_eq!(model.total_kept_duration_secs(), 0.0);
    }

    #[test]
    fn test_ruler_tick_generator_across_zoom_levels() {
        let ticks_wide = generate_ruler_ticks(0.0, 60.0, 600.0);
        assert!(!ticks_wide.is_empty());
        let major_wide: Vec<&RulerTick> = ticks_wide.iter().filter(|t| t.is_major).collect();
        assert!(major_wide.len() >= 4);
        assert_eq!(major_wide[0].label.as_deref(), Some("0:00"));
        let ticks_med = generate_ruler_ticks(0.0, 15.0, 600.0);
        let major_med: Vec<&RulerTick> = ticks_med.iter().filter(|t| t.is_major).collect();
        assert!(major_med.len() >= 5);
        assert!(major_med
            .iter()
            .any(|t| t.label.as_deref() == Some("0:02") || t.label.as_deref() == Some("0:05")));
        let ticks_zoomed = generate_ruler_ticks(2.0, 4.0, 800.0);
        let major_zoomed: Vec<&RulerTick> = ticks_zoomed.iter().filter(|t| t.is_major).collect();
        assert!(major_zoomed.len() >= 4);
        assert!(major_zoomed
            .iter()
            .any(|t| t.label.as_deref().map_or(false, |l| l.contains('.'))));
    }
}
