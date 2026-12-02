//! Android screen capture and H.264 encoding.
//!
//! ## How it works
//!
//! MediaProjection mirrors the screen into whatever `Surface` it is given.
//! Here that surface belongs to a MediaCodec hardware H.264 encoder, so the
//! GPU both mirrors and encodes: no RGBA readback, no CPU colour conversion,
//! no copy of the frame through user space.
//!
//! ```text
//! screen -> MediaProjection -> VirtualDisplay -> (encoder input Surface)
//!                                                 -> MediaCodec H.264 -> ring buffer
//! ```
//!
//! Output is Annex-B (start-code prefixed) and carries SPS/PPS either as a
//! separate `CODEC_CONFIG` buffer or in-band on the first keyframe. The muxer
//! wants length-prefixed (AVCC) access units plus SPS/PPS captured separately
//! into [`CodecContextInfo`], so both are normalised here.
//!
//! ## Threading
//!
//! One thread owns everything: encoder, virtual display, projection. Codec and
//! display objects are not thread safe, and serialising them also keeps the
//! packet timestamps in order. The thread exits on cancellation or encoder
//! error and always tears the projection down, because a leaked projection
//! keeps the screen-mirroring notification alive.

#![cfg(target_os = "android")]

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use ndk::media::media_codec::{
    DequeuedInputBufferResult, DequeuedOutputBufferInfoResult, MediaCodec, MediaCodecDirection,
};
use ndk::media::media_format::MediaFormat;
use serde_json::json;

use crate::platform::android::bridge;
use crate::recorder::engine::buffer::{self, CompressedPacket, PacketKind};
use crate::recorder::engine::config::RecorderConfig;
use crate::recorder::engine::encoder::CodecContextInfo;
use crate::tracker::EventSink;

/// `AMEDIACODEC_BUFFER_FLAG_CODEC_CONFIG`.
const FLAG_CODEC_CONFIG: u32 = 2;
/// `AMEDIACODEC_BUFFER_FLAG_KEY_FRAME`.
const FLAG_KEY_FRAME: u32 = 1;

/// Encode in H.264 Baseline-ish profile: universally decodable on Android.
const MIME: &str = "video/avc";
/// How long to wait for the encoder to hand back an output buffer.
const DEQUEUE_TIMEOUT: Duration = Duration::from_millis(10);

/// Splits an Annex-B buffer into NAL units, each including its start code
/// stripped but keeping the NAL header byte.
fn annexb_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut starts: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                starts.push((i, 3));
                i += 3;
                continue;
            } else if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }
    let mut out = Vec::with_capacity(starts.len());
    for (idx, (pos, code)) in starts.iter().enumerate() {
        let begin = pos + code;
        let end = starts
            .get(idx + 1)
            .map(|(next, _)| *next)
            .unwrap_or(data.len());
        if begin < end {
            out.push(&data[begin..end]);
        }
    }
    out
}

fn nal_type(nal: &[u8]) -> u8 {
    nal.first().map(|b| b & 0x1F).unwrap_or(0)
}

/// Converts one Annex-B access unit to AVCC (4-byte big-endian lengths).
///
/// `sps`/`pps` are filled when the access unit carries them, so the muxer can
/// build its `avcC` box even if the encoder never emits a separate config
/// buffer.
fn annexb_to_avcc(data: &[u8], sps: &mut Vec<u8>, pps: &mut Vec<u8>, out: &mut Vec<u8>) {
    out.clear();
    for nal in annexb_nals(data) {
        match nal_type(nal) {
            // SPS
            7 => {
                if sps.is_empty() {
                    *sps = nal.to_vec();
                }
                continue;
            }
            // PPS
            8 => {
                if pps.is_empty() {
                    *pps = nal.to_vec();
                }
                continue;
            }
            // AUD / filler: nothing the muxer needs.
            9 | 12 => continue,
            _ => {}
        }
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
    }
}

/// Reads SPS/PPS out of a `CODEC_CONFIG` buffer, which may be Annex-B or
/// length-prefixed depending on the vendor.
fn parse_codec_config(data: &[u8], sps: &mut Vec<u8>, pps: &mut Vec<u8>) {
    let looks_annexb = data.len() > 3 && data[0] == 0 && data[1] == 0 && (data[2] == 1 || data[2] == 0);
    if looks_annexb {
        for nal in annexb_nals(data) {
            match nal_type(nal) {
                7 if sps.is_empty() => *sps = nal.to_vec(),
                8 if pps.is_empty() => *pps = nal.to_vec(),
                _ => {}
            }
        }
        return;
    }
    // Length-prefixed: 4-byte big-endian sizes.
    let mut pos = 0usize;
    while pos + 4 <= data.len() {
        let len = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        pos += 4;
        if len == 0 || pos + len > data.len() {
            break;
        }
        let nal = &data[pos..pos + len];
        match nal_type(nal) {
            7 if sps.is_empty() => *sps = nal.to_vec(),
            8 if pps.is_empty() => *pps = nal.to_vec(),
            _ => {}
        }
        pos += len;
    }
}

/// Configuration handed from `RecorderConfig` to the capture thread.
#[derive(Clone, Debug)]
pub struct VideoParams {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
}

impl VideoParams {
    /// Derives encoder settings from the recorder config.
    ///
    /// Width/height are rounded to even numbers because 4:2:0 requires it, and
    /// the hardware encoders on many phones reject odd dimensions.
    pub fn from_config(cfg: &RecorderConfig) -> Self {
        let even = |v: u32| (v.max(2) / 2) * 2;
        let fps = match cfg.fps {
            crate::recorder::engine::config::Fps::Fps30 => 30,
            crate::recorder::engine::config::Fps::Fps60 => 60,
            _ => 60,
        };
        // A phone screen is tall; record in the display's own orientation and
        // let the UI rotate. 6 Mbps at 1080p is a reasonable default that the
        // user can raise from the quality setting.
        let bitrate_bps = match cfg.quality {
            crate::recorder::engine::config::Quality::Low => 3_500_000,
            crate::recorder::engine::config::Quality::Medium => 6_000_000,
            crate::recorder::engine::config::Quality::High => 12_000_000,
            _ => 8_000_000,
        };
        Self {
            width: even(cfg.width),
            height: even(cfg.height),
            fps: fps.max(15),
            bitrate_bps,
        }
    }
}

/// Everything the capture thread needs, passed in one struct so the worker
/// function stays readable.
pub struct AndroidCaptureArgs {
    pub config: Arc<RwLock<RecorderConfig>>,
    pub buffer: buffer::RingBuffer<CompressedPacket>,
    pub codec_info: Arc<Mutex<Option<CodecContextInfo>>>,
    pub sink: Option<EventSink>,
    pub cancel: tokio_util::sync::CancellationToken,
    pub shared_capture_paused: Arc<AtomicBool>,
    pub shared_paused_qpc: Arc<AtomicI64>,
    pub captured_hwnd: Arc<AtomicUsize>,
    pub flush_signal: Arc<AtomicBool>,
    pub flush_done: Arc<AtomicBool>,
    pub video_thread_alive: Arc<AtomicBool>,
}

fn emit(sink: &Option<EventSink>, kind: &str, data: serde_json::Value) {
    if let Some(s) = sink {
        s.emit(kind, None, data);
    }
}

/// Builds an encoder configured to receive frames on its own input surface.
fn build_encoder(params: &VideoParams) -> Result<(MediaCodec, ndk::native_window::NativeWindow), String> {
    let codec = MediaCodec::from_encoder_type(MIME)
        .ok_or_else(|| "no H.264 hardware encoder on this device".to_string())?;

    let mut format = MediaFormat::new();
    format.set_str("mime", MIME);
    format.set_i32("width", params.width as i32);
    format.set_i32("height", params.height as i32);
    format.set_i32("frame-rate", params.fps as i32);
    format.set_i32("bitrate", params.bitrate_bps as i32);
    format.set_i32("i-frame-interval", 2);
    // Baseline profile keeps clips playable on older decoders and lets the
    // editor's openh264 decoder read them without high-profile tooling.
    format.set_i32("profile", 1);
    format.set_i32("level", 0x0200);
    // Repeat SPS/PPS before every keyframe so packets stay independently
    // decodable and the muxer can recover if it starts mid-stream.
    format.set_i32("prepend-sps-pps-to-idr", 1);

    codec
        .configure(&format, None, MediaCodecDirection::Encoder)
        .map_err(|e| format!("encoder configure: {e}"))?;

    let surface = codec
        .create_input_surface()
        .map_err(|e| format!("encoder input surface: {e}"))?;

    codec.start().map_err(|e| format!("encoder start: {e}"))?;
    Ok((codec, surface))
}

/// Starts the projection rendering into `surface`.
fn start_projection(surface: &ndk::native_window::NativeWindow, w: u32, h: u32) -> Result<bridge::Started, String> {
    bridge::request_screen_capture()?;
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        match bridge::poll_consent() {
            bridge::Consent::Granted(intent) => {
                let (_, _, density) = bridge::display_metrics();
                // The handle owns the display and projection; return both so
                // the caller keeps them alive for the whole recording.
                let started = bridge::start_virtual_display(&intent, surface, "clotch", w, h, density)?;
                return Ok(started);
            }
            bridge::Consent::Denied => {
                return Err("screen capture permission was declined".to_string());
            }
            bridge::Consent::Pending => {
                if Instant::now() > deadline {
                    return Err("timed out waiting for screen capture permission".to_string());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

/// Entry point for the capture thread.
pub fn run_capture(mut args: AndroidCaptureArgs) {
    let params = {
        let cfg = match args.config.read() {
            Ok(c) => c,
            Err(p) => p.into_inner(),
        };
        VideoParams::from_config(&cfg)
    };

    // Report up front: the user sees a permission dialog, so the UI should
    // know why nothing is arriving yet.
    emit(
        &args.sink,
        "recorder.status",
        json!({ "recording": false, "target": "Waiting for screen capture permission" }),
    );

    let (codec, surface) = match build_encoder(&params) {
        Ok(v) => v,
        Err(e) => {
            emit(
                &args.sink,
                "recorder.platform_unsupported",
                json!({ "reason": e, "backend": "media-codec" }),
            );
            args.video_thread_alive.store(false, Ordering::Release);
            return;
        }
    };

    let mut display = match start_projection(&surface, params.width, params.height) {
        Ok(d) => d,
        Err(e) => {
            emit(
                &args.sink,
                "recorder.platform_unsupported",
                json!({ "reason": e, "backend": "media-projection" }),
            );
            let _ = codec.stop();
            args.video_thread_alive.store(false, Ordering::Release);
            return;
        }
    };

    emit(
        &args.sink,
        "recorder.status",
        json!({ "recording": true, "target": "Screen", "resolution": [params.width, params.height] }),
    );

    let started = Instant::now();
    let mut sps: Vec<u8> = Vec::new();
    let mut pps: Vec<u8> = Vec::new();
    let mut avcc: Vec<u8> = Vec::new();
    let mut config_emitted = false;
    let mut packets: u64 = 0;
    let mut paused_at: Option<i64> = None;

    while !args.cancel.is_cancelled() {
        if args.flush_signal.load(Ordering::Relaxed) && args.flush_signal.swap(false, Ordering::AcqRel) {
            args.flush_done.store(true, Ordering::Release);
        }

        // Pausing means dropping packets, not stopping the display: tearing the
        // projection down would force a second permission prompt.
        let paused = args.shared_capture_paused.load(Ordering::Acquire);
        if paused && paused_at.is_none() {
            paused_at = Some(started.elapsed().as_millis() as i64);
        } else if !paused && paused_at.is_some() {
            // Compensate the wall clock so the next packet's timestamp does not
            // jump by the duration spent paused.
            let paused_ms = paused_at.take().unwrap_or(0);
            args.shared_paused_qpc.fetch_add(paused_ms * 1000, Ordering::AcqRel);
        }

        match codec.dequeue_output_buffer(DEQUEUE_TIMEOUT) {
            Ok(DequeuedOutputBufferInfoResult::Buffer(out)) => {
                let info = *out.info();
                let flags = info.flags();
                let size = info.size().max(0) as usize;
                let offset = info.offset().max(0) as usize;
                let raw = out.buffer();
                let data = raw.get(offset..offset + size).unwrap_or(&[]);

                let pts_us = info.presentation_time_us().max(0);
                let pts_ms = (pts_us / 1000) as u64;

                if flags & FLAG_CODEC_CONFIG != 0 {
                    parse_codec_config(data, &mut sps, &mut pps);
                    config_emitted = true;
                } else if !data.is_empty() && !paused {
                    annexb_to_avcc(data, &mut sps, &mut pps, &mut avcc);
                    if !avcc.is_empty() {
                        // Publish SPS/PPS as soon as they are known: the muxer
                        // needs them before it writes the track header.
                        if !sps.is_empty() && !pps.is_empty() {
                            if let Ok(mut guard) = args.codec_info.lock() {
                                let fresh = guard.is_none();
                                if fresh {
                                    *guard = Some(CodecContextInfo {
                                        width: params.width,
                                        height: params.height,
                                        fps: params.fps,
                                        sps: sps.clone(),
                                        pps: pps.clone(),
                                    });
                                }
                            }
                        }
                        let is_key = flags & FLAG_KEY_FRAME != 0 || nal_type_keyframe(data);
                        packets += 1;
                        let packet = Arc::new(CompressedPacket {
                            kind: PacketKind::Video,
                            pts_ms,
                            pts: pts_us * 10,
                            dts: pts_us * 10,
                            duration: (1_000_000 / params.fps.max(1) as i64) * 10,
                            is_keyframe: is_key,
                            data: buffer::alloc_pooled_bytes(&avcc),
                            stems: None,
                        });
                        // Codec info rides along with the packet so the ring
                        // buffer can describe the track before the muxer runs.
                        let ctx = args.codec_info.lock().ok().and_then(|g| g.clone());
                        args.buffer.push_video_with_codec(pts_ms, packet, ctx);
                    }
                }
                let _ = codec.release_output_buffer(out, false);
            }
            Ok(DequeuedOutputBufferInfoResult::OutputFormatChanged) => {
                // Some encoders only publish SPS/PPS here rather than in a
                // CODEC_CONFIG buffer.
                let fmt = codec.output_format();
                if sps.is_empty() {
                    if let Some(s) = fmt.buffer("csd-0") {
                        parse_codec_config(s, &mut sps, &mut pps);
                        config_emitted = true;
                    }
                }
                if pps.is_empty() {
                    if let Some(p) = fmt.buffer("csd-1") {
                        parse_codec_config(p, &mut sps, &mut pps);
                        config_emitted = true;
                    }
                }
            }
            Ok(DequeuedOutputBufferInfoResult::OutputBuffersChanged) => {}
            Ok(DequeuedOutputBufferInfoResult::TryAgainLater) => {
                // No frame produced yet; a virtual display that never produces
                // one means the projection died.
                if packets == 0 && started.elapsed() > Duration::from_secs(20) {
                    emit(
                        &args.sink,
                        "recorder.error",
                        json!({ "reason": "screen capture produced no frames" }),
                    );
                    break;
                }
            }
            Err(e) => {
                emit(
                    &args.sink,
                    "recorder.error",
                    json!({ "reason": format!("encoder stopped: {e}") }),
                );
                break;
            }
        }

        let _ = config_emitted;
    }

    // Teardown order matters: stop the mirror first so the encoder sees no more
    // frames, then stop the codec. `display` drops here, releasing the virtual
    // display and with it the projection notification.
    display.stop();
    let _ = codec.stop();
    drop(codec);
    args.captured_hwnd.store(0, Ordering::Release);
    args.video_thread_alive.store(false, Ordering::Release);
    emit(&args.sink, "recorder.status", json!({ "recording": false }));
}

/// True when the access unit starts with an IDR slice.
fn nal_type_keyframe(data: &[u8]) -> bool {
    annexb_nals(data)
        .first()
        .map(|nal| nal_type(nal) == 5)
        .unwrap_or(false)
}

