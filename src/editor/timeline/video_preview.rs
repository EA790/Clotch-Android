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
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use crate::audio::build_silent_aac_packet;
use crate::recorder::buffer::{AudioStemPackets, CompressedPacket, PacketKind, RingBuffer};
use crate::recorder::config::{parse_duration_secs, parse_resolution_pair, RecorderConfig};
use crate::recorder::encoder::{CodecContextInfo, EncoderPipeline};
use crate::recorder::priority;
use crate::tracker::{Event, EventSink};
use super::*;

use std::cell::RefCell;

thread_local! {
    static VIDEO_PREVIEW_CONV_SCRATCH: RefCell<(Vec<u8>, fast_image_resize::Resizer)> =
        RefCell::new((Vec::new(), fast_image_resize::Resizer::new()));
}

fn trim_conv_scratch() {
    VIDEO_PREVIEW_CONV_SCRATCH.with(|cell| {
        if let Ok(mut state) = cell.try_borrow_mut() {
            state.0.clear();
            state.0.shrink_to_fit();
        }
    });
}

fn simd_resize_rgba_in_place(src_rgba: &mut [u8], sw: usize, sh: usize, dst_rgba: &mut [u8], dw: usize, dh: usize, resizer: &mut fast_image_resize::Resizer) -> bool {
    let Ok(src_img) = fast_image_resize::images::Image::from_slice_u8(
        sw as u32,
        sh as u32,
        src_rgba,
        fast_image_resize::PixelType::U8x4,
    ) else {
        return false;
    };
    let Ok(mut dst_img) = fast_image_resize::images::Image::from_slice_u8(
        dw as u32,
        dh as u32,
        dst_rgba,
        fast_image_resize::PixelType::U8x4,
    ) else {
        return false;
    };
    let filter = if dw < sw || dh < sh {
        fast_image_resize::FilterType::Box
    } else {
        fast_image_resize::FilterType::Bilinear
    };
    let mut opts = fast_image_resize::ResizeOptions::new()
        .resize_alg(fast_image_resize::ResizeAlg::Convolution(filter));
    opts.mul_div_alpha = false;
    resizer.resize(&src_img, &mut dst_img, Some(&opts)).is_ok()
}

pub(crate) fn convert_nv12_to_rgba_scaled(
    nv12: &[u8],
    dec_w: u32,
    dec_h: u32,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    rgba_out: &mut [u8],
) -> bool {
    let sw = src_w.max(2) as usize;
    let sh = src_h.max(2) as usize;
    let dw = dst_w.max(1) as usize;
    let dh = dst_h.max(1) as usize;
    if rgba_out.len() < dw * dh * 4 {
        return false;
    }
    let uv_h = sh / 2;
    let mut stride = dec_w.max(src_w).max(2) as usize;
    if nv12.len() < stride * (sh + uv_h) && nv12.len() >= sw * (sh + uv_h) {
        stride = sw;
    }
    let total_rows = nv12.len() / stride.max(1);
    if total_rows < sh + uv_h {
        return false;
    }
    let aligned_from_len = (total_rows * 2) / 3;
    let dec_h_usize = dec_h.max(src_h).max(2) as usize;
    let slice_h = if aligned_from_len >= sh && aligned_from_len * 3 / 2 <= total_rows {
        aligned_from_len
    } else if total_rows >= dec_h_usize + uv_h {
        dec_h_usize
    } else {
        total_rows.saturating_sub(uv_h).max(sh)
    };
    let y_plane_len = stride * slice_h;
    if nv12.len() < y_plane_len + stride * uv_h {
        return false;
    }
    let y_plane = &nv12[..y_plane_len];
    let uv_plane = &nv12[y_plane_len..];

    let simd_ok = if sw % 2 == 0
        && sh % 2 == 0
        && y_plane.len() >= stride * (sh - 1) + sw
        && uv_plane.len() >= stride * (uv_h.saturating_sub(1)) + sw
    {
        let bi = yuv::YuvBiPlanarImage {
            y_plane,
            y_stride: stride as u32,
            uv_plane,
            uv_stride: stride as u32,
            width: sw as u32,
            height: sh as u32,
        };
        if dw == sw && dh == sh {
            yuv::yuv_nv12_to_rgba(
                &bi,
                &mut rgba_out[..dw * dh * 4],
                (dw * 4) as u32,
                yuv::YuvRange::Limited,
                yuv::YuvStandardMatrix::Bt709,
                yuv::YuvConversionMode::Balanced,
            )
            .is_ok()
        } else {
            VIDEO_PREVIEW_CONV_SCRATCH.with(|cell| {
                let Ok(mut state) = cell.try_borrow_mut() else {
                    return false;
                };
                let (ref mut scratch, ref mut resizer) = *state;
                let full_len = sw * sh * 4;
                if scratch.len() < full_len {
                    scratch.resize(full_len, 0);
                }
                if yuv::yuv_nv12_to_rgba(
                    &bi,
                    &mut scratch[..full_len],
                    (sw * 4) as u32,
                    yuv::YuvRange::Limited,
                    yuv::YuvStandardMatrix::Bt709,
                    yuv::YuvConversionMode::Balanced,
                )
                .is_ok()
                {
                    simd_resize_rgba_in_place(
                        &mut scratch[..full_len],
                        sw,
                        sh,
                        &mut rgba_out[..dw * dh * 4],
                        dw,
                        dh,
                        resizer,
                    )
                } else {
                    false
                }
            })
        }
    } else {
        false
    };
    if simd_ok {
        return true;
    }

    let sw_max = sw.saturating_sub(1);
    let sh_max = sh.saturating_sub(1);
    let uv_w_max = (sw / 2).saturating_sub(1);
    let uv_h_max = (sh / 2).saturating_sub(1);
    let x_lut: Vec<(usize, usize)> = (0..dw)
        .map(|dx| {
            let sx = ((dx * sw) / dw).min(sw_max);
            let uv_idx = ((sx / 2).min(uv_w_max)) * 2;
            (sx, uv_idx)
        })
        .collect();

    for dy in 0..dh {
        let sy = ((dy * sh) / dh).min(sh_max);
        let sy_uv = (sy / 2).min(uv_h_max);
        let y_row = &y_plane[sy * stride..sy * stride + sw];
        let uv_row = &uv_plane[sy_uv * stride..sy_uv * stride + sw];
        let out_row = &mut rgba_out[(dy * dw * 4)..((dy + 1) * dw * 4)];

        for (dx, &(sx, uv_idx)) in x_lut.iter().enumerate() {
            let y_val = y_row[sx] as i32;
            let u_val = uv_row[uv_idx] as i32;
            let v_val = uv_row[uv_idx + 1] as i32;
            let c = (y_val - 16).max(0) * 298;
            let d = u_val - 128;
            let e = v_val - 128;
            let p = dx * 4;
            out_row[p] = ((c + 459 * e + 128) >> 8).clamp(0, 255) as u8;
            out_row[p + 1] = ((c - 55 * d - 136 * e + 128) >> 8).clamp(0, 255) as u8;
            out_row[p + 2] = ((c + 541 * d + 128) >> 8).clamp(0, 255) as u8;
            out_row[p + 3] = 255;
        }
    }
    true
}

pub(crate) fn convert_yuv_to_rgba_scaled(
    yuv: &openh264::decoder::DecodedYUV<'_>,
    dst_w: u32,
    dst_h: u32,
    rgba_out: &mut [u8],
) {
    let (src_w, src_h) = yuv.dimensions();
    let (ys, us, vs) = yuv.strides();
    let y_plane = yuv.y();
    let u_plane = yuv.u();
    let v_plane = yuv.v();
    let dw = dst_w.max(1) as usize;
    let dh = dst_h.max(1) as usize;
    if rgba_out.len() < dw * dh * 4 || src_w == 0 || src_h == 0 {
        return;
    }
    if src_w % 2 == 0 && src_h % 2 == 0 {
        let pl = yuv::YuvPlanarImage {
            y_plane,
            y_stride: ys as u32,
            u_plane,
            u_stride: us as u32,
            v_plane,
            v_stride: vs as u32,
            width: src_w as u32,
            height: src_h as u32,
        };
        let simd_ok = if dw == src_w && dh == src_h {
            yuv::yuv420_to_rgba(
                &pl,
                &mut rgba_out[..dw * dh * 4],
                (dw * 4) as u32,
                yuv::YuvRange::Limited,
                yuv::YuvStandardMatrix::Bt709,
            )
            .is_ok()
        } else {
            VIDEO_PREVIEW_CONV_SCRATCH.with(|cell| {
                let Ok(mut state) = cell.try_borrow_mut() else {
                    return false;
                };
                let (ref mut scratch, ref mut resizer) = *state;
                let full_len = src_w * src_h * 4;
                if scratch.len() < full_len {
                    scratch.resize(full_len, 0);
                }
                if yuv::yuv420_to_rgba(
                    &pl,
                    &mut scratch[..full_len],
                    (src_w * 4) as u32,
                    yuv::YuvRange::Limited,
                    yuv::YuvStandardMatrix::Bt709,
                )
                .is_ok()
                {
                    simd_resize_rgba_in_place(
                        &mut scratch[..full_len],
                        src_w,
                        src_h,
                        &mut rgba_out[..dw * dh * 4],
                        dw,
                        dh,
                        resizer,
                    )
                } else {
                    false
                }
            })
        };
        if simd_ok {
            return;
        }
    }
    let sw_max = src_w.saturating_sub(1);
    let sh_max = src_h.saturating_sub(1);
    let uv_w_max = (src_w / 2).saturating_sub(1);
    let uv_h_max = (src_h / 2).saturating_sub(1);
    let x_lut: Vec<(usize, usize)> = (0..dw)
        .map(|dx| {
            let sx = ((dx * src_w) / dw).min(sw_max);
            (sx, (sx / 2).min(uv_w_max))
        })
        .collect();

    for dy in 0..dh {
        let sy = ((dy * src_h) / dh).min(sh_max);
        let sy_uv = (sy / 2).min(uv_h_max);
        let y_row = sy * ys;
        let u_row_off = sy_uv * us;
        let v_row_off = sy_uv * vs;
        let out_row = &mut rgba_out[(dy * dw * 4)..((dy + 1) * dw * 4)];
        for (dx, &(sx, sx_uv)) in x_lut.iter().enumerate() {
            let y_val = y_plane.get(y_row + sx).copied().unwrap_or(16) as i32;
            let u_val = u_plane.get(u_row_off + sx_uv).copied().unwrap_or(128) as i32;
            let v_val = v_plane.get(v_row_off + sx_uv).copied().unwrap_or(128) as i32;
            let c = (y_val - 16).max(0) * 298;
            let d = u_val - 128;
            let e = v_val - 128;
            let p = dx * 4;
            out_row[p] = ((c + 459 * e + 128) >> 8).clamp(0, 255) as u8;
            out_row[p + 1] = ((c - 55 * d - 136 * e + 128) >> 8).clamp(0, 255) as u8;
            out_row[p + 2] = ((c + 541 * d + 128) >> 8).clamp(0, 255) as u8;
            out_row[p + 3] = 255;
        }
    }
}


#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewStageTimings {
    pub open_ms: u64,
    pub probe_ms: u64,
    pub index_ms: u64,
    pub decoder_init_ms: u64,
    pub first_decode_ms: u64,
    pub first_upload_ms: u64,
}

const VIDEO_RING_CAP: usize = 2;
const FRAME_POOL_CAP: usize = 3;

pub struct PooledFrame {
    bytes: Vec<u8>,
    pool: Option<Weak<Mutex<Vec<Vec<u8>>>>>,
}

impl PooledFrame {
    pub fn from_vec(bytes: Vec<u8>) -> Self {
        Self { bytes, pool: None }
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.bytes
    }
}

impl std::ops::Deref for PooledFrame {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}

impl Drop for PooledFrame {
    fn drop(&mut self) {
        let Some(ref weak) = self.pool else {
            return;
        };
        let Some(pool_arc) = weak.upgrade() else {
            return;
        };
        let buf = std::mem::take(&mut self.bytes);
        if buf.capacity() == 0 {
            return;
        }
        if let Ok(mut pool) = pool_arc.lock() {
            if pool.len() < FRAME_POOL_CAP {
                pool.push(buf);
            }
        };
    }
}

#[derive(Clone)]
struct RingVideoFrame {
    pts_us: u64,
    frame_seq: u64,
    width: u32,
    height: u32,
    generation: u64,
    rgba: Arc<PooledFrame>,
}

struct VideoStreamerShared {
    queue: VecDeque<RingVideoFrame>,
    frame_pool: Arc<Mutex<Vec<Vec<u8>>>>,
    latest_presented: Option<RingVideoFrame>,
    target_dst_w: u32,
    target_dst_h: u32,
    seek_target_us: Option<u64>,
    seek_in_progress: bool,
    last_completed_seek_us: Option<u64>,
    generation: u64,
    next_frame_seq: u64,
    is_playing: bool,
    trim_on_pause: bool,
    eof: bool,
}

fn cap_preview_dims(src_w: u32, src_h: u32, req_w: u32, req_h: u32, playing: bool) -> (u32, u32) {
    let sw = src_w.max(32);
    let sh = src_h.max(18);
    let mut w = req_w.clamp(32, sw.max(32));
    let mut h = req_h.clamp(18, sh.max(18));
    if playing {
        let max_w = 1280u32;
        let max_h = 720u32;
        if w > max_w || h > max_h {
            let s = (max_w as f32 / w as f32).min(max_h as f32 / h as f32);
            w = ((w as f32 * s).round() as u32).clamp(32, max_w);
            h = ((h as f32 * s).round() as u32).clamp(18, max_h);
        }
    } else {
        w = w.min(3840);
        h = h.min(2160);
    }
    ((w & !1).max(32), (h & !1).max(18))
}

fn take_pooled_buf(pool_arc: &Arc<Mutex<Vec<Vec<u8>>>>, len: usize) -> Vec<u8> {
    if let Ok(mut pool) = pool_arc.lock() {
        if let Some(idx) = pool.iter().position(|b| b.capacity() >= len) {
            let mut buf = pool.swap_remove(idx);
            if buf.capacity() > len.saturating_mul(2) {
                buf.truncate(len);
                buf.shrink_to(len);
            }
            buf.resize(len, 0);
            return buf;
        }
        if let Some(mut buf) = pool.pop() {
            buf.resize(len, 0);
            return buf;
        }
    }
    vec![0u8; len]
}

fn return_pooled_buf(pool_arc: &Arc<Mutex<Vec<Vec<u8>>>>, buf: Vec<u8>) {
    if buf.capacity() == 0 {
        return;
    }
    if let Ok(mut pool) = pool_arc.lock() {
        if pool.len() < FRAME_POOL_CAP {
            pool.push(buf);
        }
    }
}

fn drain_video_queue_to(st: &mut VideoStreamerShared, max_len: usize) {
    while st.queue.len() > max_len {
        let _ = st.queue.pop_front();
    }
}

pub struct PreviewClock {
    anchor_media_us: AtomicU64,
    anchor_wall_us: AtomicU64,
    rate_x100: AtomicU32,
    playing: AtomicBool,
}

impl PreviewClock {
    pub fn new(playing: bool) -> Self {
        Self {
            anchor_media_us: AtomicU64::new(0),
            anchor_wall_us: AtomicU64::new(mono_now_us()),
            rate_x100: AtomicU32::new(100),
            playing: AtomicBool::new(playing),
        }
    }

    pub fn now_us(&self) -> u64 {
        let m = self.anchor_media_us.load(Ordering::Acquire);
        if !self.playing.load(Ordering::Acquire) {
            return m;
        }
        let dt = mono_now_us().saturating_sub(self.anchor_wall_us.load(Ordering::Acquire));
        let r = self.rate_x100.load(Ordering::Acquire).clamp(25, 400) as u64;
        m.saturating_add((dt * r) / 100)
    }

    pub fn now_ms(&self) -> u64 {
        (self.now_us() + 500) / 1000
    }

    fn reanchor(&self, media_us: u64) {
        self.anchor_media_us.store(media_us, Ordering::Release);
        self.anchor_wall_us.store(mono_now_us(), Ordering::Release);
    }

    pub fn seek_us(&self, us: u64) {
        self.reanchor(us);
    }

    pub fn is_playing(&self) -> bool {
        self.playing.load(Ordering::Acquire)
    }

    pub fn set_playing(&self, p: bool, pos_us: Option<u64>) {
        let cur = pos_us.unwrap_or_else(|| self.now_us());
        self.reanchor(cur);
        self.playing.store(p, Ordering::Release);
    }

    pub fn set_rate(&self, r: f32) {
        let cur = self.now_us();
        self.reanchor(cur);
        self.rate_x100.store(
            (r.clamp(0.25, 4.0) * 100.0).round() as u32,
            Ordering::Release,
        );
    }
}

pub struct VideoPreviewSession {
    input_path: PathBuf,
    metadata: ClipMetadata,
    shared: Arc<(Mutex<VideoStreamerShared>, Condvar)>,
    stop_flag: Arc<AtomicBool>,
    worker_handle: Option<std::thread::JoinHandle<()>>,
    is_playing_flag: Arc<AtomicBool>,
    counted_active: AtomicBool,
    master_clock: Arc<PreviewClock>,
    cached_pts_ms: u64,
    cached_w: u32,
    cached_h: u32,
    has_recorded_first_frame: bool,
    open_instant: Instant,
    audio_player: Option<PreviewAudioPlayer>,
    stage_timings: PreviewStageTimings,
}

impl VideoPreviewSession {
    pub fn open_video_only(input_path: impl AsRef<Path>) -> Result<Self, String> {
        Self::open_internal(input_path, false)
    }

    pub fn open(input_path: impl AsRef<Path>) -> Result<Self, String> {
        Self::open_internal(input_path, true)
    }

    fn open_internal(input_path: impl AsRef<Path>, spawn_audio: bool) -> Result<Self, String> {
        mark_playback_io_activity();
        let t_open = Instant::now();
        let in_p = input_path.as_ref().to_path_buf();
        let t_probe = Instant::now();
        let metadata = probe_clip_lightweight(&in_p)?;
        let probe_ms = t_probe.elapsed().as_millis() as u64;

        let t_dec_init = Instant::now();
        let sw = metadata.width.max(32) as f32;
        let sh = metadata.height.max(18) as f32;
        let init_scale = (960.0 / sw).min(540.0 / sh).min(1.0);
        let init_w = (((sw * init_scale).round() as u32).clamp(32, 960)) & !1;
        let init_h = (((sh * init_scale).round() as u32).clamp(18, 540)) & !1;
        let frame_pool = Arc::new(Mutex::new(Vec::with_capacity(FRAME_POOL_CAP)));

        let shared = Arc::new((
            Mutex::new(VideoStreamerShared {
                queue: VecDeque::with_capacity(VIDEO_RING_CAP),
                frame_pool,
                latest_presented: None,
                target_dst_w: init_w,
                target_dst_h: init_h,
                seek_target_us: Some(0),
                seek_in_progress: true,
                last_completed_seek_us: None,
                generation: 1,
                next_frame_seq: 0,
                is_playing: true,
                trim_on_pause: false,
                eof: false,
            }),
            Condvar::new(),
        ));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let is_playing_flag = Arc::new(AtomicBool::new(true));
        let master_clock = Arc::new(PreviewClock::new(true));
        ACTIVE_PLAYING_SESSIONS.fetch_add(1, Ordering::AcqRel);

        let w_path = in_p.clone();
        let w_meta = metadata.clone();
        let w_shared = Arc::clone(&shared);
        let w_stop = Arc::clone(&stop_flag);
        let w_clock = Arc::clone(&master_clock);
        let worker_handle = std::thread::Builder::new()
            .name("clip-dec".into())
            .spawn(move || {
                run_video_streamer_thread(w_path, w_meta, w_shared, w_stop, w_clock);
            })
            .ok();

        let decoder_init_ms = t_dec_init.elapsed().as_millis() as u64;
        let audio_player = if spawn_audio {
            PreviewAudioPlayer::spawn_from_metadata(in_p.clone(), metadata.audio_tracks.clone())
        } else {
            None
        };
        let open_ms = t_open.elapsed().as_millis() as u64;

        Ok(Self {
            input_path: in_p,
            metadata,
            shared,
            stop_flag,
            worker_handle,
            is_playing_flag,
            counted_active: AtomicBool::new(true),
            master_clock,
            cached_pts_ms: 0,
            cached_w: init_w,
            cached_h: init_h,
            has_recorded_first_frame: false,
            open_instant: t_open,
            audio_player,
            stage_timings: PreviewStageTimings {
                open_ms,
                probe_ms,
                index_ms: 0,
                decoder_init_ms,
                first_decode_ms: 0,
                first_upload_ms: 0,
            },
        })
    }

    pub fn start_audio_if_needed(&mut self) {
        if self.audio_player.is_none() {
            if let Some(ap) = PreviewAudioPlayer::spawn_from_metadata(
                self.input_path.clone(),
                self.metadata.audio_tracks.clone(),
            ) {
                let playing = self.is_playing_flag.load(Ordering::Acquire);
                let cur_ms = self.master_clock.now_ms().max(self.cached_pts_ms);
                ap.set_playing(playing, Some(cur_ms));
                self.audio_player = Some(ap);
            }
        }
    }

    pub fn record_first_frame_timing(&mut self, first_decode_ms: u64, total_ms: u64) {
        self.stage_timings.first_decode_ms = first_decode_ms;
        let _ = total_ms;
    }

    pub fn stage_timings(&self) -> PreviewStageTimings {
        self.stage_timings
    }

    pub fn metadata(&self) -> &ClipMetadata {
        &self.metadata
    }

    pub fn audio_clock_ms(&self) -> Option<u64> {
        if let Some(ref ap) = self.audio_player {
            let clk = ap.current_clock_ms();
            if ap.is_playing() && ap.last_error().is_none() && clk > 0 {
                return Some(clk);
            }
        }
        if self.is_playing_flag.load(Ordering::Acquire) {
            Some(self.master_clock.now_ms().min(self.metadata.duration_ms))
        } else {
            None
        }
    }

    pub fn audio_drift_ms(&self) -> Option<i64> {
        let ap = self.audio_player.as_ref()?;
        if !ap.is_playing() || ap.last_error().is_some() {
            return None;
        }
        let a_ms = ap.current_clock_ms() as i64;
        let v_ms = self.master_clock.now_ms() as i64;
        Some(a_ms - v_ms)
    }

    pub fn audio_decode_error(&self) -> Option<String> {
        self.audio_player
            .as_ref()
            .and_then(|ap| ap.last_error())
            .or_else(|| query_preview_audio_state(&self.input_path).and_then(|s| s.last_error))
    }

    pub fn set_preview_audio_mix(&self, mix: AudioStemMixConfig) {
        if let Some(ref ap) = self.audio_player {
            ap.set_mix(mix);
        }
    }

    pub fn set_preview_playing(&self, playing: bool, position_ms: Option<u64>) {
        mark_playback_io_activity();
        self.is_playing_flag.store(playing, Ordering::Release);
        if playing {
            if !self.counted_active.swap(true, Ordering::AcqRel) {
                ACTIVE_PLAYING_SESSIONS.fetch_add(1, Ordering::AcqRel);
            }
        } else if self.counted_active.swap(false, Ordering::AcqRel) {
            let _ =
                ACTIVE_PLAYING_SESSIONS.fetch_update(Ordering::AcqRel, Ordering::Acquire, |v| {
                    Some(v.saturating_sub(1))
                });
        }
        self.master_clock
            .set_playing(playing, position_ms.map(|m| m.saturating_mul(1000)));
        {
            let (lock, cvar) = &*self.shared;
            if let Ok(mut st) = lock.lock() {
                st.is_playing = playing;
                if let Some(pos_ms) = position_ms {
                    let cur_pts_ms = st
                        .latest_presented
                        .as_ref()
                        .map(|f| (f.pts_us + 500) / 1000)
                        .unwrap_or(0);
                    if cur_pts_ms.abs_diff(pos_ms) > 120 {
                        st.generation = st.generation.wrapping_add(1);
                        st.seek_target_us = Some(pos_ms.saturating_mul(1000));
                        st.seek_in_progress = true;
                        st.last_completed_seek_us = None;
                        drain_video_queue_to(&mut st, 0);
                        st.eof = false;
                    }
                }
                if !playing {
                    st.queue.clear();
                    st.trim_on_pause = true;
                    let cache_b = st.latest_presented.as_ref().map_or(0, |f| f.rgba.len());
                    record_decoded_frame_cache_bytes(cache_b);
                } else {
                    st.trim_on_pause = false;
                }
            }
            cvar.notify_all();
        }
        if let Some(ref ap) = self.audio_player {
            ap.set_playing(playing, position_ms);
        }
    }

    pub fn seek_preview_audio(&self, target_ms: u64) {
        mark_playback_io_activity();
        let clamped_ms = target_ms.min(self.metadata.duration_ms);
        self.master_clock.seek_us(clamped_ms.saturating_mul(1000));
        {
            let (lock, cvar) = &*self.shared;
            if let Ok(mut st) = lock.lock() {
                st.generation = st.generation.wrapping_add(1);
                st.seek_target_us = Some(clamped_ms.saturating_mul(1000));
                st.seek_in_progress = true;
                st.last_completed_seek_us = None;
                st.queue.clear();
                st.eof = false;
            }
            cvar.notify_all();
        }
        if let Some(ref ap) = self.audio_player {
            ap.seek_to_ms(clamped_ms);
        }
    }

    pub fn set_preview_playback_rate(&self, rate: f32) {
        self.master_clock.set_rate(rate);
        if let Some(ref ap) = self.audio_player {
            ap.set_playback_rate(rate);
        }
    }

    pub fn decode_frame_seq_with_dims(
        &mut self,
        target_ms: u64,
        dst_w: u32,
        dst_h: u32,
    ) -> Result<Option<(u64, u64, u32, u32, Arc<PooledFrame>)>, String> {
        let is_playing = self.master_clock.is_playing();
        if is_playing {
            mark_playback_io_activity();
        }
        let (dst_w, dst_h) = cap_preview_dims(
            self.metadata.width,
            self.metadata.height,
            dst_w,
            dst_h,
            is_playing,
        );

        let target_clock_us = target_ms.saturating_mul(1000);
        let clock_us = if is_playing {
            if let Some(ref ap) = self.audio_player {
                if ap.is_playing() && ap.last_error().is_none() {
                    let aud_us = ap.current_clock_us();
                    if aud_us > 0 {
                        let mc_us = self.master_clock.now_us();
                        if aud_us.abs_diff(mc_us) > 25_000 {
                            self.master_clock.seek_us(aud_us);
                        }
                        aud_us
                    } else {
                        self.master_clock.now_us()
                    }
                } else {
                    self.master_clock.now_us()
                }
            } else {
                self.master_clock.now_us()
            }
        } else {
            self.master_clock.seek_us(target_clock_us);
            target_clock_us
        };

        let nom_frame_us = (1_000_000u64 / (self.metadata.fps.max(15) as u64)).max(4_166);

        let (lock, cvar) = &*self.shared;
        let mut st = match lock.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };

        if st.target_dst_w != dst_w || st.target_dst_h != dst_h {
            st.target_dst_w = dst_w;
            st.target_dst_h = dst_h;
            cvar.notify_all();
        }

        let cur_presented_us = st
            .latest_presented
            .as_ref()
            .map(|f| f.pts_us)
            .unwrap_or(0);
        let back_pts_us = st.queue.back().map(|f| f.pts_us).unwrap_or(cur_presented_us);

        let needs_seek = if !st.is_playing {
            !st.seek_in_progress
                && st.seek_target_us.is_none()
                && st.last_completed_seek_us != Some(clock_us)
                && clock_us.abs_diff(cur_presented_us) > 40_000
        } else {
            !st.seek_in_progress
                && st.seek_target_us.is_none()
                && st.latest_presented.is_some()
                && (clock_us + 120_000 < cur_presented_us
                    || clock_us > back_pts_us + 1_800_000)
        };

        if needs_seek {
            mark_playback_io_activity();
            st.generation = st.generation.wrapping_add(1);
            st.seek_target_us = Some(clock_us);
            st.seek_in_progress = true;
            drain_video_queue_to(&mut st, 0);
            st.eof = false;
            cvar.notify_all();
        }

        if !self.has_recorded_first_frame && st.queue.is_empty() && st.latest_presented.is_none() {
            let wait_started = Instant::now();
            while st.queue.is_empty()
                && st.latest_presented.is_none()
                && !st.eof
                && wait_started.elapsed() < Duration::from_millis(250)
            {
                let (guard, _) = match cvar.wait_timeout(st, Duration::from_millis(20)) {
                    Ok(res) => res,
                    Err(p) => p.into_inner(),
                };
                st = guard;
            }
        } else if st.queue.is_empty() && !st.eof && (is_playing || st.seek_target_us.is_some()) {
            let (guard, _) = match cvar.wait_timeout(st, Duration::from_millis(8)) {
                Ok(res) => res,
                Err(p) => p.into_inner(),
            };
            st = guard;
        }

        let mut updated_frame = false;
        if is_playing {
            while let Some(front_pts) = st.queue.front().map(|f| f.pts_us) {
                if front_pts <= clock_us.saturating_add(nom_frame_us)
                    || st.latest_presented.is_none()
                {
                    if let Some(next_f) = st.queue.pop_front() {
                        st.latest_presented = Some(next_f);
                        updated_frame = true;
                    } else {
                        break;
                    }
                } else {
                    break;
                }
            }
        } else {
            while let Some(next_f) = st.queue.pop_front() {
                st.latest_presented = Some(next_f);
                updated_frame = true;
            }
        }

        if updated_frame {
            cvar.notify_all();
        }

        if let Some(ref presented) = st.latest_presented {
            let pts_ms = (presented.pts_us + 500) / 1000;
            let frame_seq = presented.frame_seq;
            let actual_w = presented.width;
            let actual_h = presented.height;
            let actual_len = (actual_w as usize).saturating_mul(actual_h as usize).saturating_mul(4);
            if actual_w == 0 || actual_h == 0 || presented.rgba.len() != actual_len {
                drop(st);
                return Ok(None);
            }
            self.cached_pts_ms = pts_ms;
            self.cached_w = actual_w;
            self.cached_h = actual_h;
            let out_bytes = Arc::clone(&presented.rgba);
            drop(st);
            if !self.has_recorded_first_frame {
                self.has_recorded_first_frame = true;
                let elapsed = self.open_instant.elapsed().as_millis() as u64;
                self.record_first_frame_timing(elapsed, elapsed);
            }
            record_decoded_frame_cache_bytes(self.decoded_frame_cache_bytes());
            return Ok(Some((pts_ms, frame_seq, actual_w, actual_h, out_bytes)));
        }

        drop(st);
        Ok(None)
    }

    pub fn decode_frame_rgba_shared_with_dims(
        &mut self,
        target_ms: u64,
        dst_w: u32,
        dst_h: u32,
    ) -> Result<Option<(u64, u32, u32, Arc<Vec<u8>>)>, String> {
        match self.decode_frame_seq_with_dims(target_ms, dst_w, dst_h)? {
            Some((pts_ms, _, w, h, frame)) => Ok(Some((pts_ms, w, h, Arc::new(frame.as_slice().to_vec())))),
            None => Ok(None),
        }
    }

    pub fn decode_frame_rgba_shared(
        &mut self,
        target_ms: u64,
        dst_w: u32,
        dst_h: u32,
    ) -> Result<(u64, Arc<Vec<u8>>), String> {
        match self.decode_frame_seq_with_dims(target_ms, dst_w, dst_h)? {
            Some((pts_ms, _, _, _, frame)) => Ok((pts_ms, Arc::new(frame.as_slice().to_vec()))),
            None => Err("buffering".to_string()),
        }
    }

    pub fn decode_frame_rgba(
        &mut self,
        target_ms: u64,
        dst_w: u32,
        dst_h: u32,
    ) -> Result<(u64, Vec<u8>), String> {
        let (pts_ms, _, _, _, frame) = self
            .decode_frame_seq_with_dims(target_ms, dst_w, dst_h)?
            .ok_or_else(|| "buffering".to_string())?;
        Ok((pts_ms, frame.as_slice().to_vec()))
    }

    pub fn preview_audio_clock_ms(&self) -> Option<u64> {
        if !self.is_playing_flag.load(Ordering::Acquire) {
            return None;
        }
        let us = self.master_clock.now_us();
        Some((us + 500) / 1000)
    }

    pub fn decoded_frame_cache_bytes(&self) -> usize {
        let (lock, _) = &*self.shared;
        lock.lock()
            .map(|st| {
                let q_bytes: usize = st.queue.iter().map(|f| f.rgba.len()).sum();
                let l_bytes = st.latest_presented.as_ref().map_or(0, |f| f.rgba.len());
                let p_bytes: usize = st
                    .frame_pool
                    .lock()
                    .map(|p| p.iter().map(|v| v.capacity()).sum())
                    .unwrap_or(0);
                q_bytes + l_bytes + p_bytes
            })
            .unwrap_or(0)
    }
}

impl Drop for VideoPreviewSession {
    fn drop(&mut self) {
        self.is_playing_flag.store(false, Ordering::Release);
        if self.counted_active.swap(false, Ordering::AcqRel) {
            let _ =
                ACTIVE_PLAYING_SESSIONS.fetch_update(Ordering::AcqRel, Ordering::Acquire, |v| {
                    Some(v.saturating_sub(1))
                });
        }
        self.stop_flag.store(true, Ordering::Release);
        {
            let (lock, cvar) = &*self.shared;
            if let Ok(mut st) = lock.lock() {
                st.is_playing = false;
                st.seek_target_us = None;
                st.queue.clear();
                st.latest_presented = None;
                if let Ok(mut pool) = st.frame_pool.lock() {
                    pool.clear();
                    pool.shrink_to_fit();
                }
            }
            cvar.notify_all();
        }
        if let Some(h) = self.worker_handle.take() {
            let _ = h.join();
        }
        if let Some(ap) = self.audio_player.take() {
            ap.stop_nonblocking();
            drop(ap);
        }
        trim_conv_scratch();
        record_decoded_frame_cache_bytes(0);
    }
}

struct SequentialMp4FallbackDecoder {
    reader: Option<Mp4Reader<crate::editor::clip::CachedSeekReader<File>>>,
    demuxed_packets: Option<Vec<Arc<crate::recorder::buffer::CompressedPacket>>>,
    track_id: u32,
    src_w: u32,
    src_h: u32,
    timescale: u32,
    dur_us: u64,
    sample_count: u32,
    current_sample_idx: u32,
    stts: Vec<(u32, u32)>,
    stss: Option<Vec<u32>>,
    sps: Vec<u8>,
    pps: Vec<u8>,
    pts_queue: VecDeque<u64>,
    last_pushed_pts_us: u64,
    needs_sps_pps: bool,
    #[cfg(windows)]
    mft_dec: Option<crate::recorder::capture::MftH264Decoder>,
    sw_dec: Option<OpenH264Decoder>,
    annex_b_scratch: Vec<u8>,
    pub eof: bool,
}

impl SequentialMp4FallbackDecoder {
    fn open_mp4_fast(path: &Path) -> Option<Self> {
        let mut file = File::open(path).ok()?;
        let file_size = file.metadata().ok()?.len();
        if file_size < 64 {
            return None;
        }
        let mut magic = [0u8; 4];
        if std::io::Read::read_exact(&mut file, &mut magic).is_err()
            || magic == [0x1A, 0x45, 0xDF, 0xA3]
        {
            return None;
        }
        if std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(0)).is_err() {
            return None;
        }
        let reader = crate::editor::clip::CachedSeekReader::with_capacity(
            file,
            file_size,
            256 * 1024,
        );
        let mp4 = Mp4Reader::read_header(reader, file_size).ok()?;
        let dur_us = mp4.duration().as_micros().min(u64::MAX as u128) as u64;
        let mut track_info = None;
        for track in mp4.tracks().values() {
            if matches!(track.track_type(), Ok(TrackType::Video)) {
                if !matches!(track.media_type(), Ok(mp4::MediaType::H264)) {
                    return None;
                }
                let sample_count = track.sample_count();
                if sample_count == 0 {
                    return None;
                }
                let src_w = (track.width() as u32).max(64);
                let src_h = (track.height() as u32).max(64);
                let timescale = track.timescale().max(1);
                let sps = track
                    .sequence_parameter_set()
                    .ok()
                    .map(|s| s.to_vec())
                    .unwrap_or_default();
                let pps = track
                    .picture_parameter_set()
                    .ok()
                    .map(|p| p.to_vec())
                    .unwrap_or_default();
                let stts = track
                    .trak
                    .mdia
                    .minf
                    .stbl
                    .stts
                    .entries
                    .iter()
                    .map(|e| (e.sample_count, e.sample_delta))
                    .collect();
                let stss = track
                    .trak
                    .mdia
                    .minf
                    .stbl
                    .stss
                    .as_ref()
                    .map(|s| s.entries.clone());
                track_info = Some((
                    track.track_id(),
                    src_w,
                    src_h,
                    timescale,
                    sample_count,
                    sps,
                    pps,
                    stts,
                    stss,
                ));
                break;
            }
        }
        let (tid, src_w, src_h, timescale, sample_count, sps, pps, stts, stss) = track_info?;
        #[cfg(windows)]
        let mft_dec = crate::recorder::capture::MftH264Decoder::new_gpu_dxva(
            src_w, src_h, &sps, &pps,
        )
        .ok();
        #[cfg(windows)]
        let sw_dec = if mft_dec.is_none() {
            OpenH264Decoder::new().ok()
        } else {
            None
        };
        #[cfg(not(windows))]
        let sw_dec = OpenH264Decoder::new().ok();
        Some(Self {
            reader: Some(mp4),
            demuxed_packets: None,
            track_id: tid,
            src_w,
            src_h,
            timescale,
            dur_us,
            sample_count,
            current_sample_idx: 1,
            stts,
            stss,
            sps,
            pps,
            pts_queue: VecDeque::with_capacity(32),
            last_pushed_pts_us: 0,
            needs_sps_pps: true,
            #[cfg(windows)]
            mft_dec,
            sw_dec,
            annex_b_scratch: Vec::with_capacity(128 * 1024),
            eof: false,
        })
    }

    fn open(path: &Path) -> Option<Self> {
        if let Some(fast) = Self::open_mp4_fast(path) {
            return Some(fast);
        }

        let demuxed = crate::editor::clip::demux_clip_full(path).ok()?;
        if demuxed.video_packets.is_empty() {
            return None;
        }
        let src_w = demuxed.metadata.width.max(64);
        let src_h = demuxed.metadata.height.max(64);
        let sample_count = demuxed.video_packets.len() as u32;
        let sps = demuxed.sps;
        let pps = demuxed.pps;
        #[cfg(windows)]
        let mft_dec =
            crate::recorder::capture::MftH264Decoder::new_gpu_dxva(src_w, src_h, &sps, &pps).ok();
        #[cfg(windows)]
        let sw_dec = if mft_dec.is_none() {
            OpenH264Decoder::new().ok()
        } else {
            None
        };
        #[cfg(not(windows))]
        let sw_dec = OpenH264Decoder::new().ok();
        Some(Self {
            reader: None,
            demuxed_packets: Some(demuxed.video_packets),
            track_id: 1,
            src_w,
            src_h,
            timescale: 1_000,
            dur_us: demuxed.metadata.duration_ms.saturating_mul(1_000),
            sample_count,
            current_sample_idx: 1,
            stts: Vec::new(),
            stss: None,
            sps,
            pps,
            pts_queue: VecDeque::with_capacity(32),
            last_pushed_pts_us: 0,
            needs_sps_pps: true,
            #[cfg(windows)]
            mft_dec,
            sw_dec,
            annex_b_scratch: Vec::with_capacity(128 * 1024),
            eof: false,
        })
    }

    fn approx_sample_for_us(&self, target_us: u64) -> u32 {
        if !self.stts.is_empty() && self.timescale > 0 {
            let target_ticks = ((target_us as u128) * (self.timescale as u128)) / 1_000_000u128;
            let mut cur_ticks = 0u128;
            let mut cur_sample = 1u32;
            for &(cnt, delta) in &self.stts {
                let d = delta as u128;
                let run_ticks = (cnt as u128) * d;
                if cur_ticks + run_ticks > target_ticks && d > 0 {
                    let offset = ((target_ticks - cur_ticks) / d) as u32;
                    return (cur_sample + offset).clamp(1, self.sample_count);
                }
                cur_ticks += run_ticks;
                cur_sample = cur_sample.saturating_add(cnt);
            }
            return self.sample_count.max(1);
        }
        if self.dur_us > 0 {
            (((target_us.min(self.dur_us) as u128) * (self.sample_count as u128))
                / (self.dur_us as u128))
                .clamp(1, self.sample_count as u128) as u32
        } else {
            1
        }
    }

    fn trim_surfaces(&mut self) {
        self.pts_queue.shrink_to(32);
        self.annex_b_scratch.shrink_to(64 * 1024);
        #[cfg(windows)]
        if let Some(ref mut mft) = self.mft_dec {
            mft.trim_surfaces();
        }
    }

    fn seek_to_us(&mut self, target_us: u64) {
        self.eof = false;
        self.pts_queue.clear();
        self.needs_sps_pps = true;
        #[cfg(windows)]
        if let Some(ref mut mft) = self.mft_dec {
            mft.flush();
        }
        if target_us == 0 || self.sample_count <= 1 {
            self.current_sample_idx = 1;
            return;
        }
        if let Some(ref pkts) = self.demuxed_packets {
            let target_ms = target_us / 1_000;
            let mut sync_idx = 1u32;
            for (i, pkt) in pkts.iter().enumerate() {
                if pkt.is_keyframe && pkt.pts_ms <= target_ms {
                    sync_idx = (i as u32) + 1;
                }
                if pkt.pts_ms > target_ms {
                    break;
                }
            }
            self.current_sample_idx = sync_idx;
            return;
        }
        let approx = self.approx_sample_for_us(target_us);
        if let Some(ref stss) = self.stss {
            if !stss.is_empty() {
                let sync_idx = match stss.binary_search(&approx) {
                    Ok(pos) => stss[pos],
                    Err(0) => stss[0],
                    Err(pos) => stss[pos - 1],
                }
                .clamp(1, self.sample_count);
                self.current_sample_idx = sync_idx;
                return;
            }
        }
        let Some(ref mut mp4) = self.reader else {
            self.current_sample_idx = 1;
            return;
        };
        let search_start = approx.saturating_sub(240).max(1);
        let mut sync_idx = 1u32;
        for idx in (search_start..=approx).rev() {
            if let Ok(Some(s)) = mp4.read_sample(self.track_id, idx) {
                if s.is_sync {
                    sync_idx = idx;
                    break;
                }
            }
        }
        self.current_sample_idx = sync_idx;
    }

    #[cfg(windows)]
    fn pull_mft_until_due(
        mft: &mut crate::recorder::capture::MftH264Decoder,
        pts_queue: &mut VecDeque<u64>,
        fallback_pts_us: u64,
        min_pts_us: u64,
        allow_below_min: bool,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
        out_rgba: &mut [u8],
    ) -> (Option<u64>, Option<u64>) {
        let mut last_converted_pts = None;
        loop {
            let queued_pts = pts_queue.front().copied();
            let skip = !allow_below_min
                && min_pts_us > 0
                && queued_pts.is_some_and(|p| p + 4_000 < min_pts_us);
            let Some(pts_hns_opt) = mft.pull_frame_rgba_scaled(
                skip,
                src_w,
                src_h,
                dst_w,
                dst_h,
                out_rgba,
                |nv12, dw, dh, stride, dst| {
                    convert_nv12_to_rgba_scaled(
                        nv12,
                        stride.max(dw),
                        dh,
                        src_w,
                        src_h,
                        dst_w,
                        dst_h,
                        dst,
                    )
                },
            ) else {
                break;
            };
            let popped = pts_queue.pop_front();
            let out_pts = pts_hns_opt
                .map(|h| (h.max(0) as u64) / 10)
                .or(popped)
                .unwrap_or(fallback_pts_us);
            if !skip {
                last_converted_pts = Some(out_pts);
                if allow_below_min || min_pts_us == 0 || out_pts + 4_000 >= min_pts_us {
                    return (Some(out_pts), last_converted_pts);
                }
            }
        }
        (None, last_converted_pts)
    }

    fn read_next_frame_us(
        &mut self,
        dst_w: u32,
        dst_h: u32,
        out_rgba: &mut Vec<u8>,
    ) -> Option<u64> {
        self.read_next_frame_skip_until_us(0, dst_w, dst_h, out_rgba)
    }

    fn read_next_frame_skip_until_us(
        &mut self,
        min_pts_us: u64,
        dst_w: u32,
        dst_h: u32,
        out_rgba: &mut Vec<u8>,
    ) -> Option<u64> {
        if self.eof {
            return None;
        }
        let expected_len = (dst_w.max(1) as usize) * (dst_h.max(1) as usize) * 4;
        if out_rgba.len() != expected_len {
            out_rgba.resize(expected_len, 0);
        }
        let sw = self.src_w;
        let sh = self.src_h;
        let mut last_any_pts: Option<u64> = None;

        #[cfg(windows)]
        if let Some(ref mut mft) = self.mft_dec {
            let (ready, fallback) = Self::pull_mft_until_due(
                mft,
                &mut self.pts_queue,
                self.last_pushed_pts_us,
                min_pts_us,
                false,
                sw,
                sh,
                dst_w,
                dst_h,
                out_rgba,
            );
            if let Some(p) = ready {
                return Some(p);
            }
            if fallback.is_some() {
                last_any_pts = fallback;
            }
        }

        let t_start = Instant::now();
        // Bound catch-up decoding budget to 100ms instead of blocking up to 1500ms.
        let budget = Duration::from_millis(100);
        for iter_idx in 0..240u32 {
            // Yield periodically during GOP catch-up to avoid saturating the core.
            if iter_idx > 0 && iter_idx % 16 == 0 {
                std::thread::yield_now();
            }
            if self.current_sample_idx > self.sample_count {
                #[cfg(windows)]
                if let Some(ref mut mft) = self.mft_dec {
                    mft.drain();
                    let (ready, fallback) = Self::pull_mft_until_due(
                        mft,
                        &mut self.pts_queue,
                        self.last_pushed_pts_us,
                        min_pts_us,
                        true,
                        sw,
                        sh,
                        dst_w,
                        dst_h,
                        out_rgba,
                    );
                    if let Some(p) = ready.or(fallback).or(last_any_pts) {
                        self.eof = true;
                        return Some(p);
                    }
                }
                self.eof = true;
                return last_any_pts;
            }
            let idx = self.current_sample_idx;
            self.current_sample_idx += 1;

            let (pts_us, is_sync) = if let Some(ref pkts) = self.demuxed_packets {
                let Some(pkt) = pkts.get((idx - 1) as usize) else {
                    continue;
                };
                super::export::avcc_to_annex_b(
                    &pkt.data,
                    pkt.is_keyframe || idx == 1 || self.needs_sps_pps,
                    &self.sps,
                    &self.pps,
                    &mut self.annex_b_scratch,
                );
                (pkt.pts_ms.saturating_mul(1_000), pkt.is_keyframe || idx == 1)
            } else if let Some(ref mut mp4) = self.reader {
                let Ok(Some(sample)) = mp4.read_sample(self.track_id, idx) else {
                    continue;
                };
                let disp_ticks =
                    (sample.start_time as i128 + sample.rendering_offset as i128).max(0) as u64;
                let pts_us = (disp_ticks.saturating_mul(1_000_000)) / (self.timescale as u64);
                super::export::avcc_to_annex_b(
                    &sample.bytes,
                    sample.is_sync || idx == 1 || self.needs_sps_pps,
                    &self.sps,
                    &self.pps,
                    &mut self.annex_b_scratch,
                );
                (pts_us, sample.is_sync || idx == 1)
            } else {
                continue;
            };
            let _ = is_sync;

            if self.annex_b_scratch.is_empty() {
                continue;
            }
            self.needs_sps_pps = false;
            self.last_pushed_pts_us = pts_us;

            #[cfg(windows)]
            if let Some(ref mut mft) = self.mft_dec {
                let pos = self.pts_queue.binary_search(&pts_us).unwrap_or_else(|e| e);
                self.pts_queue.insert(pos, pts_us);
                if mft
                    .push_annex_b(&self.annex_b_scratch, (pts_us as i64) * 10)
                    .is_err()
                {
                    let (ready, fallback) = Self::pull_mft_until_due(
                        mft,
                        &mut self.pts_queue,
                        self.last_pushed_pts_us,
                        min_pts_us,
                        false,
                        sw,
                        sh,
                        dst_w,
                        dst_h,
                        out_rgba,
                    );
                    let _ = mft.push_annex_b(&self.annex_b_scratch, (pts_us as i64) * 10);
                    if let Some(p) = ready {
                        return Some(p);
                    }
                    if fallback.is_some() {
                        last_any_pts = fallback;
                    }
                }
                let (ready, fallback) = Self::pull_mft_until_due(
                    mft,
                    &mut self.pts_queue,
                    self.last_pushed_pts_us,
                    min_pts_us,
                    false,
                    sw,
                    sh,
                    dst_w,
                    dst_h,
                    out_rgba,
                );
                if let Some(p) = ready {
                    return Some(p);
                }
                if fallback.is_some() {
                    last_any_pts = fallback;
                }
                if t_start.elapsed() >= budget && last_any_pts.is_some() {
                    return last_any_pts;
                }
                continue;
            }
            if let Some(ref mut sw_dec) = self.sw_dec {
                if let Ok(Some(yuv)) = sw_dec.decode(&self.annex_b_scratch) {
                    if min_pts_us == 0
                        || pts_us + 4_000 >= min_pts_us
                        || t_start.elapsed() >= budget
                    {
                        convert_yuv_to_rgba_scaled(&yuv, dst_w, dst_h, out_rgba);
                        return Some(pts_us);
                    }
                    last_any_pts = Some(pts_us);
                }
            }
        }
        #[cfg(windows)]
        if let Some(ref mut mft) = self.mft_dec {
            if self.current_sample_idx > self.sample_count {
                mft.drain();
            }
            let (ready, fallback) = Self::pull_mft_until_due(
                mft,
                &mut self.pts_queue,
                self.last_pushed_pts_us,
                min_pts_us,
                true,
                sw,
                sh,
                dst_w,
                dst_h,
                out_rgba,
            );
            if let Some(p) = ready.or(fallback).or(last_any_pts) {
                if self.current_sample_idx > self.sample_count {
                    self.eof = true;
                }
                return Some(p);
            }
        }
        if self.current_sample_idx > self.sample_count {
            self.eof = true;
        }
        last_any_pts
    }
}

fn run_video_streamer_thread(
    input_path: PathBuf,
    metadata: ClipMetadata,
    shared: Arc<(Mutex<VideoStreamerShared>, Condvar)>,
    stop_flag: Arc<AtomicBool>,
    master_clock: Arc<PreviewClock>,
) {
    crate::recorder::priority::set_video_priority();
    crate::recorder::priority::opt_out_of_throttling();
    let mut fallback_reader = SequentialMp4FallbackDecoder::open_mp4_fast(&input_path);
    #[cfg(windows)]
    let mut mf_reader = if fallback_reader.is_none() {
        mf_source_reader::MfVideoSourceReader::open(&input_path)
            .or_else(|| mf_source_reader::MfVideoSourceReader::open_software(&input_path))
    } else {
        None
    };
    #[cfg(windows)]
    let mut mf_seek_failures = 0u32;
    #[cfg(windows)]
    let mut using_sw_mf = false;
    #[cfg(windows)]
    let mut sw_success_streak = 0u32;
    let mut last_decoded_pts_us = 0u64;

    if fallback_reader.is_none() {
        #[cfg(windows)]
        let has_mf = mf_reader.is_some();
        #[cfg(not(windows))]
        let has_mf = false;
        if !has_mf {
            fallback_reader = SequentialMp4FallbackDecoder::open(&input_path);
        }
    }

    let src_w = metadata.width.max(32);
    let src_h = metadata.height.max(18);
    let nom_frame_us = (1_000_000u64 / (metadata.fps.max(15) as u64)).max(4_166);

    let frame_pool = {
        let (lock, _) = &*shared;
        match lock.lock() {
            Ok(st) => Arc::clone(&st.frame_pool),
            Err(p) => Arc::clone(&p.into_inner().frame_pool),
        }
    };

    while !stop_flag.load(Ordering::Acquire) {
        let mut did_pause_trim = false;
        let (seek_req, dst_w, dst_h, gen, should_decode, is_playing) = {
            let (lock, cvar) = &*shared;
            let mut st = match lock.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            loop {
                if stop_flag.load(Ordering::Acquire) {
                    return;
                }
                if st.trim_on_pause && !st.is_playing {
                    st.trim_on_pause = false;
                    did_pause_trim = true;
                    break;
                }
                let max_q = if st.is_playing {
                    VIDEO_RING_CAP
                } else if st.latest_presented.is_none() {
                    1
                } else {
                    0
                };
                if st.seek_target_us.is_some() {
                    break;
                }
                if st.queue.len() < max_q && !st.eof {
                    if !st.is_playing {
                        break;
                    }
                    let clock_us = master_clock.now_us();
                    let next_due_us = st
                        .queue
                        .back()
                        .map(|f| f.pts_us)
                        .unwrap_or(last_decoded_pts_us)
                        .saturating_add(nom_frame_us);
                    let max_lead_us = nom_frame_us.max(16_667);
                    if next_due_us <= clock_us.saturating_add(max_lead_us) {
                        break;
                    }
                    let wait_us = next_due_us
                        .saturating_sub(clock_us.saturating_add(max_lead_us))
                        .clamp(1_000, 33_000);
                    st = match cvar.wait_timeout(st, Duration::from_micros(wait_us)) {
                        Ok((g, _)) => g,
                        Err(p) => p.into_inner().0,
                    };
                    continue;
                }
                st = match cvar.wait(st) {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
            }
            if did_pause_trim {
                (None, 0, 0, 0, false, false)
            } else {
                let max_q = if st.is_playing {
                    VIDEO_RING_CAP
                } else if st.latest_presented.is_none() {
                    1
                } else {
                    0
                };
                let seek_opt = st.seek_target_us.take();
                if seek_opt.is_some() {
                    st.seek_in_progress = true;
                }
                let (w, h) = cap_preview_dims(src_w, src_h, st.target_dst_w, st.target_dst_h, st.is_playing);
                let g = st.generation;
                let can_dec = st.queue.len() < max_q && !st.eof;
                (seek_opt, w, h, g, can_dec, st.is_playing)
            }
        };
        if did_pause_trim {
            if let Some(ref mut fb) = fallback_reader {
                fb.trim_surfaces();
            }
            #[cfg(windows)]
            if let Some(ref mut mr) = mf_reader {
                mr.trim_surfaces();
            }
            trim_conv_scratch();
            continue;
        }

        let buf_len = (dst_w as usize) * (dst_h as usize) * 4;

        if let Some(target_us) = seek_req {
            mark_playback_io_activity();
            let mut rgba = take_pooled_buf(&frame_pool, buf_len);
            let mut got_pts_us: Option<u64> = None;

            if let Some(ref mut fb) = fallback_reader {
                fb.seek_to_us(target_us);
                if let Some(first_us) =
                    fb.read_next_frame_skip_until_us(target_us, dst_w, dst_h, &mut rgba)
                {
                    got_pts_us = Some(first_us);
                }
            }

            #[cfg(windows)]
            if got_pts_us.is_none() {
                if mf_reader.is_none() {
                    mf_reader = mf_source_reader::MfVideoSourceReader::open(&input_path)
                        .or_else(|| {
                            mf_source_reader::MfVideoSourceReader::open_software(&input_path)
                        });
                }
                if let Some(ref mut reader) = mf_reader {
                    reader.seek_to_us(target_us);
                    if let Some(found_us) = reader.read_next_frame_skip_until_us(
                        target_us, src_w, src_h, dst_w, dst_h, &mut rgba,
                    ) {
                        got_pts_us = Some(found_us);
                        mf_seek_failures = 0;
                    } else {
                        mf_seek_failures += 1;
                        if mf_seek_failures >= 3 && !using_sw_mf {
                            if let Some(mut sw_reader) =
                                mf_source_reader::MfVideoSourceReader::open_software(&input_path)
                            {
                                sw_reader.seek_to_us(target_us);
                                if let Some(found_us) = sw_reader.read_next_frame_skip_until_us(
                                    target_us, src_w, src_h, dst_w, dst_h, &mut rgba,
                                ) {
                                    got_pts_us = Some(found_us);
                                    mf_reader = Some(sw_reader);
                                    using_sw_mf = true;
                                    sw_success_streak = 0;
                                    mf_seek_failures = 0;
                                }
                            }
                        }
                    }
                }
            }

            if got_pts_us.is_none() {
                if let Some(fast) = super::export::extract_mp4_single_keyframe_fast(
                    &input_path,
                    (target_us + 500) / 1000,
                    dst_w,
                    dst_h,
                ) {
                    if fast.len() == rgba.len() {
                        rgba.copy_from_slice(&fast);
                    } else {
                        return_pooled_buf(&frame_pool, rgba);
                        rgba = fast;
                    }
                    got_pts_us = Some(target_us);
                }
            }

            if let Some(pts) = got_pts_us {
                last_decoded_pts_us = pts;
            }

            let (lock, cvar) = &*shared;
            if let Ok(mut st) = lock.lock() {
                if st.seek_target_us.is_none() {
                    st.seek_in_progress = false;
                }
                if st.generation == gen {
                    st.last_completed_seek_us = Some(target_us);
                    if let Some(pts_us) = got_pts_us {
                        st.next_frame_seq = st.next_frame_seq.wrapping_add(1).max(1);
                        let frame_seq = st.next_frame_seq;
                        let shared_rgba = Arc::new(PooledFrame {
                            bytes: rgba,
                            pool: Some(Arc::downgrade(&frame_pool)),
                        });
                        let frame = RingVideoFrame {
                            pts_us,
                            frame_seq,
                            width: dst_w,
                            height: dst_h,
                            generation: gen,
                            rgba: shared_rgba,
                        };
                        drain_video_queue_to(&mut st, VIDEO_RING_CAP.saturating_sub(1));
                        st.latest_presented = Some(frame.clone());
                        st.queue.push_back(frame);
                    } else {
                        st.eof = true;
                        return_pooled_buf(&frame_pool, rgba);
                    }
                } else {
                    return_pooled_buf(&frame_pool, rgba);
                }
            } else {
                return_pooled_buf(&frame_pool, rgba);
            }
            cvar.notify_all();
            continue;
        }

        if should_decode {
            let mut rgba = take_pooled_buf(&frame_pool, buf_len);
            let mut decoded_pts_us: Option<u64> = None;
            let mut reached_eof = false;

            let display_step_us = if metadata.fps >= 100 {
                (1_000_000u64 / (metadata.fps as u64)).saturating_mul(2).saturating_sub(1_500)
            } else {
                0u64
            };
            let min_pts_us = if is_playing {
                let target = master_clock.now_us();
                let min_due_us = if display_step_us > 0 && last_decoded_pts_us > 0 {
                    last_decoded_pts_us.saturating_add(display_step_us)
                } else {
                    0
                };
                let catchup_us = if last_decoded_pts_us + nom_frame_us * 2 < target {
                    target.saturating_sub(nom_frame_us)
                } else {
                    0
                };
                min_due_us.max(catchup_us)
            } else {
                0
            };

            if let Some(ref mut fb) = fallback_reader {
                if let Some(pts_us) =
                    fb.read_next_frame_skip_until_us(min_pts_us, dst_w, dst_h, &mut rgba)
                {
                    decoded_pts_us = Some(pts_us);
                } else {
                    reached_eof = fb.eof;
                }
            }

            #[cfg(windows)]
            if decoded_pts_us.is_none() && !reached_eof {
                if mf_reader.is_none() {
                    mf_reader = mf_source_reader::MfVideoSourceReader::open(&input_path)
                        .or_else(|| {
                            mf_source_reader::MfVideoSourceReader::open_software(&input_path)
                        });
                }
                if let Some(ref mut reader) = mf_reader {
                    if let Some(pts_us) = reader.read_next_frame_skip_until_us(
                        min_pts_us, src_w, src_h, dst_w, dst_h, &mut rgba,
                    ) {
                        decoded_pts_us = Some(pts_us);
                        if using_sw_mf {
                            sw_success_streak = sw_success_streak.saturating_add(1);
                        }
                    } else {
                        reached_eof = reader.eof;
                    }
                } else {
                    reached_eof = true;
                }
            }

            if let Some(pts) = decoded_pts_us {
                last_decoded_pts_us = pts;
                if is_playing {
                    let target = master_clock.now_us();
                    if pts + nom_frame_us * 3 < target {
                        return_pooled_buf(&frame_pool, rgba);
                        std::thread::yield_now();
                        continue;
                    }
                }
            }

            let (lock, cvar) = &*shared;
            if let Ok(mut st) = lock.lock() {
                if st.generation == gen && st.seek_target_us.is_none() {
                    if let Some(pts_us) = decoded_pts_us {
                        st.next_frame_seq = st.next_frame_seq.wrapping_add(1).max(1);
                        let frame_seq = st.next_frame_seq;
                        let shared_rgba = Arc::new(PooledFrame {
                            bytes: rgba,
                            pool: Some(Arc::downgrade(&frame_pool)),
                        });
                        let frame = RingVideoFrame {
                            pts_us,
                            frame_seq,
                            width: dst_w,
                            height: dst_h,
                            generation: gen,
                            rgba: shared_rgba,
                        };
                        drain_video_queue_to(&mut st, VIDEO_RING_CAP.saturating_sub(1));
                        if st.latest_presented.is_none() {
                            st.latest_presented = Some(frame.clone());
                        }
                        st.queue.push_back(frame);
                    } else {
                        if reached_eof {
                            st.eof = true;
                        }
                        return_pooled_buf(&frame_pool, rgba);
                    }
                } else {
                    return_pooled_buf(&frame_pool, rgba);
                }
            } else {
                return_pooled_buf(&frame_pool, rgba);
            }
            cvar.notify_all();
        }
    }
}

static DECODED_FRAME_CACHE_BYTES: AtomicUsize = AtomicUsize::new(0);

pub fn record_decoded_frame_cache_bytes(bytes: usize) {
    DECODED_FRAME_CACHE_BYTES.store(bytes, Ordering::Release);
}

pub fn current_decoded_frame_cache_bytes() -> usize {
    DECODED_FRAME_CACHE_BYTES.load(Ordering::Acquire)
}

#[derive(Clone, Copy, Debug, Default)]
pub struct VideoPlaybackMetricsSnapshot {
    pub presented_pulls: u64,
    pub queue_empty_misses: u64,
    pub max_present_gap_us: u64,
    pub p95_present_gap_us: u64,
}

#[cfg(test)]
mod bench_tests {
    use super::*;

    #[test]
    #[ignore = "benchmark"]
    fn bench_video_preview_playback_metrics() {
        let mut path = PathBuf::from(r"D:\clotch_trailer_v3.mp4");
        if !path.is_file() {
            path = PathBuf::from(r"C:\Users\eyuri\clotch_trailer_v3.mp4");
        }
        assert!(path.is_file(), "sample mp4 required for video benchmark");

        let stop_load = Arc::new(AtomicBool::new(false));
        let mut workers = Vec::new();
        for idx in 0..4 {
            let sl = Arc::clone(&stop_load);
            workers.push(
                std::thread::Builder::new()
                    .name(format!("clotch-bench-cpu-{idx}"))
                    .spawn(move || {
                        let mut x = 1u64;
                        while !sl.load(Ordering::Relaxed) {
                            x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                            std::hint::black_box(x);
                        }
                    })
                    .unwrap(),
            );
        }

        let mut sess = VideoPreviewSession::open_video_only(&path).expect("open video");
        let meta = sess.metadata().clone();
        let jump_thresh_ms = ((1000 / meta.fps.clamp(15, 120)) * 2 + 8) as u64;
        sess.set_preview_playing(true, Some(0));
        let timer = crate::recorder::priority::TimerPeriodGuard::new(1);
        let hrt = crate::recorder::priority::HighResWaitableTimer::new();
        let start = Instant::now();
        let mut prev_pull = Instant::now();
        let mut gaps_us = Vec::with_capacity(120);
        let mut empty_misses = 0u64;
        let mut pts_jumps = 0u64;
        let mut last_pts_ms = 0u64;
        while start.elapsed() < Duration::from_millis(1600) {
            let target_ms = start.elapsed().as_millis() as u64;
            match sess.decode_frame_rgba_shared_with_dims(target_ms, 768, 432) {
                Ok(Some((pts_ms, _, _, _))) => {
                    let gap = prev_pull.elapsed().as_micros() as u64;
                    prev_pull = Instant::now();
                    if !gaps_us.is_empty() {
                        gaps_us.push(gap);
                    } else {
                        gaps_us.push(gap);
                    }
                    if pts_ms > last_pts_ms + jump_thresh_ms {
                        pts_jumps += 1;
                    }
                    last_pts_ms = pts_ms;
                }
                _ => {
                    empty_misses += 1;
                }
            }
            if let Some(ref tmr) = hrt {
                tmr.sleep_us(16_000);
            } else {
                std::thread::sleep(Duration::from_millis(16));
            }
        }
        drop(timer);
        drop(sess);
        stop_load.store(true, Ordering::Release);
        for w in workers {
            let _ = w.join();
        }
        let steady = if gaps_us.len() > 2 { &gaps_us[1..] } else { &gaps_us[..] };
        let mut sorted = steady.to_vec();
        sorted.sort_unstable();
        let p95 = sorted
            .get((sorted.len() * 95) / 100)
            .copied()
            .unwrap_or(0);
        let max_g = sorted.last().copied().unwrap_or(0);
        println!(
            "VIDEO_METRICS ({}x{}@{}fps): pulls={} empty_misses={} pts_jumps={} p95_steady_gap_us={} max_steady_gap_us={} first_frame_us={}",
            meta.width,
            meta.height,
            meta.fps,
            gaps_us.len(),
            empty_misses,
            pts_jumps,
            p95,
            max_g,
            gaps_us.first().copied().unwrap_or(0)
        );
        assert!(!gaps_us.is_empty());
    }
}

