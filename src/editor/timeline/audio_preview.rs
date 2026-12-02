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

#[derive(Clone, Debug, Default)]
pub struct PreviewAudioRuntimeStatus {
    pub clock_ms: u64,
    pub is_playing: bool,
    pub last_error: Option<String>,
    pub unseparated_fallback: bool,
    pub unseparated_reason: Option<String>,
    pub unusable_stem_ids: Vec<String>,
}

fn preview_audio_status_registry() -> &'static Mutex<HashMap<PathBuf, PreviewAudioRuntimeStatus>> {
    static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, PreviewAudioRuntimeStatus>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn record_preview_audio_state(
    clip_path: &Path,
    clock_ms: u64,
    is_playing: bool,
    last_error: Option<String>,
) {
    if let Ok(mut map) = preview_audio_status_registry().lock() {
        let entry = map.entry(clip_path.to_path_buf()).or_default();
        entry.clock_ms = clock_ms;
        entry.is_playing = is_playing;
        if last_error.is_some() {
            entry.last_error = last_error;
        }
    }
}

pub fn record_preview_stem_calibration_state(
    clip_path: &Path,
    unseparated_fallback: bool,
    unseparated_reason: Option<String>,
    unusable_stem_ids: Vec<String>,
) {
    if let Ok(mut map) = preview_audio_status_registry().lock() {
        let entry = map.entry(clip_path.to_path_buf()).or_default();
        entry.unseparated_fallback = unseparated_fallback;
        entry.unseparated_reason = unseparated_reason;
        entry.unusable_stem_ids = unusable_stem_ids;
    }
}

pub fn clear_preview_audio_error(clip_path: &Path) {
    if let Ok(mut map) = preview_audio_status_registry().lock() {
        if let Some(entry) = map.get_mut(clip_path) {
            entry.last_error = None;
        }
    }
}

pub fn query_preview_audio_state(clip_path: &Path) -> Option<PreviewAudioRuntimeStatus> {
    let map = preview_audio_status_registry().lock().ok()?;
    map.get(clip_path).cloned()
}

pub fn log_playback_sync_tick(
    clip_name: &str,
    playhead_ms: u64,
    frame_pts_ms: u64,
    is_buffering: bool,
) {
    let _ = (clip_name, playhead_ms, frame_pts_ms, is_buffering);
}

fn is_unity_master_mix(mix: &AudioStemMixConfig) -> bool {
    mix.game_enabled
        && mix.discord_enabled
        && mix.mic_enabled
        && mix.other_enabled
        && (mix.game_gain - 1.0).abs() < 0.005
        && (mix.discord_gain - 1.0).abs() < 0.005
        && (mix.mic_gain - 1.0).abs() < 0.005
        && (mix.other_gain - 1.0).abs() < 0.005
        && mix
            .stem_gains
            .values()
            .all(|&(en, g)| en && (g - 1.0).abs() < 0.005)
}

pub struct PreviewAudioPlayer {
    input_path: PathBuf,
    active_mix: Arc<Mutex<AudioStemMixConfig>>,
    target_seek_ms: Arc<AtomicU64>,
    audio_clock_us: Arc<AtomicU64>,
    clock_anchor_mono_us: Arc<AtomicU64>,
    playback_rate_x100: Arc<AtomicU32>,
    playing_flag: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    wake_signal: Arc<(Mutex<u64>, Condvar)>,
    last_error: Arc<Mutex<Option<String>>>,
    thread_handle: Option<std::thread::JoinHandle<()>>,
}

pub type AudioPreviewPlayer = PreviewAudioPlayer;

impl PreviewAudioPlayer {
    fn notify_wake(&self) {
        let (lock, cvar) = &*self.wake_signal;
        if let Ok(mut seq) = lock.lock() {
            *seq = seq.wrapping_add(1);
        }
        cvar.notify_all();
    }

    pub fn spawn_from_metadata(
        input_path: PathBuf,
        tracks_meta: Vec<AudioTrackMetadata>,
    ) -> Option<Self> {
        let tracks = tracks_meta.into_iter().map(|m| (m, Vec::new())).collect();
        Self::spawn(input_path, tracks)
    }

    pub fn stop_nonblocking(&self) {
        self.playing_flag.store(false, Ordering::Release);
        self.stop_flag.store(true, Ordering::Release);
        self.notify_wake();
    }

    pub fn spawn(
        input_path: PathBuf,
        audio_tracks: Vec<(AudioTrackMetadata, Vec<Arc<CompressedPacket>>)>,
    ) -> Option<Self> {
        let active_mix = Arc::new(Mutex::new(AudioStemMixConfig::default()));
        let target_seek_ms = Arc::new(AtomicU64::new(0));
        let audio_clock_us = Arc::new(AtomicU64::new(0));
        let clock_anchor_mono_us = Arc::new(AtomicU64::new(mono_now_us()));
        let playback_rate_x100 = Arc::new(AtomicU32::new(100));
        let playing_flag = Arc::new(AtomicBool::new(true));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let wake_signal = Arc::new((Mutex::new(0u64), Condvar::new()));
        let last_error = Arc::new(Mutex::new(None));

        clear_preview_audio_error(&input_path);
        record_preview_audio_state(&input_path, 0, true, None);

        #[cfg(windows)]
        let handle = {
            let path_c = input_path.clone();
            let mix_c = active_mix.clone();
            let seek_c = target_seek_ms.clone();
            let clock_c = audio_clock_us.clone();
            let anchor_c = clock_anchor_mono_us.clone();
            let rate_c = playback_rate_x100.clone();
            let play_c = playing_flag.clone();
            let stop_c = stop_flag.clone();
            let wake_c = wake_signal.clone();
            let err_c = last_error.clone();
            std::thread::Builder::new()
                .name("clip-aud".into())
                .spawn(move || {
                    run_preview_audio_thread_v2(
                        path_c,
                        audio_tracks,
                        mix_c,
                        seek_c,
                        clock_c,
                        anchor_c,
                        rate_c,
                        play_c,
                        stop_c,
                        wake_c,
                        err_c,
                    );
                })
                .ok()
        };
        #[cfg(not(windows))]
        let handle = {
            let _ = audio_tracks;
            None
        };

        Some(Self {
            input_path,
            active_mix,
            target_seek_ms,
            audio_clock_us,
            clock_anchor_mono_us,
            playback_rate_x100,
            playing_flag,
            stop_flag,
            wake_signal,
            last_error,
            thread_handle: handle,
        })
    }

    pub fn notify_video_playhead(&self, target_ms: u64) {
        if self.is_playing() {
            let cur_clock = self.current_clock_ms();
            if cur_clock.abs_diff(target_ms) > 1200 {
                self.seek_to_ms(target_ms);
            }
        }
    }

    pub fn current_clock_us(&self) -> u64 {
        let base_us = self.audio_clock_us.load(Ordering::Acquire);
        if !self.is_playing() {
            return base_us;
        }
        let anchor_mono = self.clock_anchor_mono_us.load(Ordering::Acquire);
        let now_mono = mono_now_us();
        let elapsed_us = now_mono.saturating_sub(anchor_mono);
        let rate_x100 = self.playback_rate_x100.load(Ordering::Acquire).max(25) as u64;
        base_us.saturating_add((elapsed_us * rate_x100) / 100)
    }

    pub fn current_clock_ms(&self) -> u64 {
        (self.current_clock_us() + 500) / 1000
    }

    pub fn is_playing(&self) -> bool {
        self.playing_flag.load(Ordering::Acquire)
    }

    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock().ok().and_then(|g| g.clone())
    }

    pub fn seek_to_ms(&self, target_ms: u64) {
        mark_playback_io_activity();
        self.audio_clock_us
            .store(target_ms.saturating_mul(1000), Ordering::Release);
        self.clock_anchor_mono_us
            .store(mono_now_us(), Ordering::Release);
        self.target_seek_ms
            .store(target_ms | (1u64 << 62), Ordering::Release);
        record_preview_audio_state(&self.input_path, target_ms, self.is_playing(), None);
        self.notify_wake();
    }

    pub fn set_mix(&self, mix: AudioStemMixConfig) {
        if let Ok(mut g) = self.active_mix.lock() {
            *g = mix;
        }
        self.notify_wake();
    }

    pub fn set_playback_rate(&self, rate: f32) {
        let r = (rate.clamp(0.25, 2.0) * 100.0).round() as u32;
        self.playback_rate_x100.store(r, Ordering::Release);
    }

    pub fn set_playing(&self, playing: bool, position_ms: Option<u64>) {
        mark_playback_io_activity();
        self.clock_anchor_mono_us
            .store(mono_now_us(), Ordering::Release);
        if let Some(ms) = position_ms {
            let cur_ms = self.current_clock_ms();
            if cur_ms.abs_diff(ms) > 250 || !self.is_playing() {
                self.audio_clock_us
                    .store(ms.saturating_mul(1000), Ordering::Release);
                self.target_seek_ms
                    .store(ms | (1u64 << 62), Ordering::Release);
            }
        }
        self.playing_flag.store(playing, Ordering::Release);
        let clk = position_ms.unwrap_or_else(|| self.current_clock_ms());
        record_preview_audio_state(&self.input_path, clk, playing, None);
        self.notify_wake();
    }
}

impl Drop for PreviewAudioPlayer {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        self.playing_flag.store(false, Ordering::Release);
        self.notify_wake();
        let _ = self.thread_handle.take();
    }
}

#[cfg(windows)]
fn try_decode_aac_mft_with_subtype(
    packets: &[Arc<CompressedPacket>],
    use_adts: bool,
    prefer_heaac_subtype: bool,
    sample_rate: u32,
    channels: u16,
    asc_override: Option<&[u8]>,
) -> Vec<(f32, f32)> {
    use std::mem::ManuallyDrop;
    use windows::core::GUID;
    use windows::Win32::Media::MediaFoundation::{
        IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform, MFCreateMediaType,
        MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Audio, MFT_MESSAGE_COMMAND_DRAIN,
        MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
        MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
        MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
        MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS,
        MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_MT_USER_DATA,
    };
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

    const CLSID_CMS_AAC_DEC_MFT: GUID = GUID::from_u128(0x32d186a7_218f_4c75_8876_dd77273a8999);
    const MF_AUDIO_FORMAT_AAC_GUID: GUID = GUID::from_u128(0x00001610_0000_0010_8000_00aa00389b71);
    const MEDIASUBTYPE_RAW_AAC1_GUID: GUID =
        GUID::from_u128(0x000000ff_0000_0010_8000_00aa00389b71);
    const MF_AUDIO_FORMAT_FLOAT_GUID: GUID =
        GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
    const MF_AUDIO_FORMAT_PCM_GUID: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
    const MF_MT_AAC_PAYLOAD_TYPE_GUID: GUID =
        GUID::from_u128(0xbfbab799_c9df_4c10_8935_07228f43a8ef);
    const MF_MT_AAC_PROFILE_LEVEL_GUID: GUID =
        GUID::from_u128(0x7632f0e6_9538_4d61_acda_ea29c8c14456);

    let _ = crate::recorder::ensure_mf_initialized();
    let mut pcm_out = Vec::with_capacity(packets.len() * 1024);
    let in_sr = sample_rate.max(8_000);
    let in_ch = channels.clamp(1, 8);
    let default_asc = crate::audio::build_aac_audio_specific_config(in_sr, in_ch);
    let asc_bytes: &[u8] = match asc_override {
        Some(s) if s.len() >= 2 => s,
        _ => &default_asc,
    };
    unsafe {
        let Ok(mft) =
            CoCreateInstance::<_, IMFTransform>(&CLSID_CMS_AAC_DEC_MFT, None, CLSCTX_INPROC_SERVER)
        else {
            return pcm_out;
        };
        let Ok(in_type) = MFCreateMediaType() else {
            return pcm_out;
        };
        let _ = in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio);
        let _ = in_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, in_sr);
        let _ = in_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, in_ch as u32);
        let _ = in_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16);
        let _ = in_type.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 1);
        if use_adts {
            let _ = in_type.SetGUID(&MF_MT_SUBTYPE, &MF_AUDIO_FORMAT_AAC_GUID);
            let _ = in_type.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE_GUID, 1);
            let _ = in_type.SetUINT32(&MF_MT_AAC_PROFILE_LEVEL_GUID, 0x29);
            let user_data =
                crate::audio::build_heaac_waveinfo_user_data(in_sr, in_ch, true, Some(asc_bytes));
            let _ = in_type.SetBlob(&MF_MT_USER_DATA, &user_data);
            if mft.SetInputType(0, &in_type, 0).is_err() {
                return pcm_out;
            }
        } else if prefer_heaac_subtype {
            let _ = in_type.SetGUID(&MF_MT_SUBTYPE, &MF_AUDIO_FORMAT_AAC_GUID);
            let _ = in_type.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE_GUID, 0);
            let _ = in_type.SetUINT32(&MF_MT_AAC_PROFILE_LEVEL_GUID, 0x29);
            let user_data =
                crate::audio::build_heaac_waveinfo_user_data(in_sr, in_ch, false, Some(asc_bytes));
            let _ = in_type.SetBlob(&MF_MT_USER_DATA, &user_data);
            if mft.SetInputType(0, &in_type, 0).is_err() {
                return pcm_out;
            }
        } else {
            let _ = in_type.SetGUID(&MF_MT_SUBTYPE, &MEDIASUBTYPE_RAW_AAC1_GUID);
            let _ = in_type.SetBlob(&MF_MT_USER_DATA, asc_bytes);
            if mft.SetInputType(0, &in_type, 0).is_err() {
                return pcm_out;
            }
        }

        let select_out_type = |mft_ref: &IMFTransform| -> Option<(bool, usize, u32)> {
            for desired_sub in [MF_AUDIO_FORMAT_FLOAT_GUID, MF_AUDIO_FORMAT_PCM_GUID] {
                for idx in 0..32 {
                    let Ok(avail) = mft_ref.GetOutputAvailableType(0, idx) else {
                        break;
                    };
                    if avail.GetGUID(&MF_MT_SUBTYPE) == Ok(desired_sub) {
                        let ch = avail
                            .GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)
                            .unwrap_or(in_ch as u32)
                            .max(1) as usize;
                        let sr = avail
                            .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
                            .unwrap_or(in_sr)
                            .max(8_000);
                        if ch == (in_ch as usize)
                            && sr == in_sr
                            && mft_ref.SetOutputType(0, &avail, 0).is_ok()
                        {
                            return Some((desired_sub == MF_AUDIO_FORMAT_PCM_GUID, ch, sr));
                        }
                    }
                }
                for idx in 0..32 {
                    let Ok(avail) = mft_ref.GetOutputAvailableType(0, idx) else {
                        break;
                    };
                    if avail.GetGUID(&MF_MT_SUBTYPE) == Ok(desired_sub) {
                        let ch = avail
                            .GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)
                            .unwrap_or(2)
                            .max(1) as usize;
                        let sr = avail
                            .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
                            .unwrap_or(48_000)
                            .max(8_000);
                        if mft_ref.SetOutputType(0, &avail, 0).is_ok() {
                            return Some((desired_sub == MF_AUDIO_FORMAT_PCM_GUID, ch, sr));
                        }
                    }
                }
            }
            if let Ok(out_type) = MFCreateMediaType() {
                let _ = out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio);
                let _ = out_type.SetGUID(&MF_MT_SUBTYPE, &MF_AUDIO_FORMAT_FLOAT_GUID);
                let _ = out_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000);
                let _ = out_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2);
                let _ = out_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 32);
                let _ = out_type.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 8);
                if mft_ref.SetOutputType(0, &out_type, 0).is_ok() {
                    return Some((false, 2, 48_000));
                }
            }
            None
        };

        let Some((mut is_pcm16, mut out_channels, mut out_sr)) = select_out_type(&mft) else {
            return pcm_out;
        };
        let _ = mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
        let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        let stream_info = mft.GetOutputStreamInfo(0).ok();
        let mft_provides_samples = stream_info
            .as_ref()
            .map(|info| (info.dwFlags & 0x300) != 0)
            .unwrap_or(false);
        let alloc_size = stream_info
            .as_ref()
            .map(|info| info.cbSize.max(65536))
            .unwrap_or(65536);
        let Ok(out_sample) = MFCreateSample() else {
            return pcm_out;
        };
        let Ok(out_buf) = MFCreateMemoryBuffer(alloc_size) else {
            return pcm_out;
        };
        let _ = out_sample.AddBuffer(&out_buf);

        let drain_mft_output = |mft_ref: &IMFTransform,
                                is_pcm16_flag: &mut bool,
                                channels_cnt: &mut usize,
                                sample_rate_val: &mut u32,
                                pcm_dst: &mut Vec<(f32, f32)>| {
            loop {
                let sample_param = if mft_provides_samples {
                    ManuallyDrop::new(None)
                } else {
                    let _ = out_buf.SetCurrentLength(0);
                    let _ = out_sample.RemoveAllBuffers();
                    let _ = out_sample.AddBuffer(&out_buf);
                    ManuallyDrop::new(Some(out_sample.clone()))
                };
                let mut out_data = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: sample_param,
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                let hr = mft_ref.ProcessOutput(0, &mut out_data, &mut status);
                let _ = ManuallyDrop::take(&mut out_data[0].pEvents);
                let prod = ManuallyDrop::take(&mut out_data[0].pSample);
                match hr {
                    Ok(()) => {
                        if let Some(s) = prod {
                            if let Ok(mb) = s.ConvertToContiguousBuffer() {
                                let mut rptr: *mut u8 = std::ptr::null_mut();
                                let mut clen = 0u32;
                                if mb.Lock(&mut rptr, None, Some(&mut clen)).is_ok() {
                                    let ch = (*channels_cnt).max(1);
                                    let mut raw_chunk = Vec::new();
                                    if !rptr.is_null() && clen > 0 {
                                        if *is_pcm16_flag {
                                            let i_slice = std::slice::from_raw_parts(
                                                rptr as *const i16,
                                                (clen as usize) / 2,
                                            );
                                            for frame in i_slice.chunks_exact(ch) {
                                                let l =
                                                    (frame[0] as f32 / 32768.0).clamp(-1.0, 1.0);
                                                let r = if ch >= 2 {
                                                    (frame[1] as f32 / 32768.0).clamp(-1.0, 1.0)
                                                } else {
                                                    l
                                                };
                                                raw_chunk.push((l, r));
                                            }
                                        } else {
                                            let f_slice = std::slice::from_raw_parts(
                                                rptr as *const f32,
                                                (clen as usize) / 4,
                                            );
                                            for frame in f_slice.chunks_exact(ch) {
                                                let l = if frame[0].is_finite() {
                                                    frame[0].clamp(-1.0, 1.0)
                                                } else {
                                                    0.0
                                                };
                                                let r = if ch >= 2 {
                                                    if frame[1].is_finite() {
                                                        frame[1].clamp(-1.0, 1.0)
                                                    } else {
                                                        0.0
                                                    }
                                                } else {
                                                    l
                                                };
                                                raw_chunk.push((l, r));
                                            }
                                        }
                                    }
                                    let _ = mb.Unlock();
                                    if !raw_chunk.is_empty() {
                                        if *sample_rate_val == 48_000 || *sample_rate_val == 0 {
                                            pcm_dst.extend_from_slice(&raw_chunk);
                                        } else {
                                            let ratio = (*sample_rate_val as f64) / 48_000.0;
                                            let out_len =
                                                ((raw_chunk.len() as f64) / ratio).round() as usize;
                                            for o_i in 0..out_len {
                                                let src_pos = (o_i as f64) * ratio;
                                                let idx0 = (src_pos.floor() as usize)
                                                    .min(raw_chunk.len() - 1);
                                                let idx1 = (idx0 + 1).min(raw_chunk.len() - 1);
                                                let frac = (src_pos - (idx0 as f64)) as f32;
                                                let (l0, r0) = raw_chunk[idx0];
                                                let (l1, r1) = raw_chunk[idx1];
                                                pcm_dst.push((
                                                    l0 + (l1 - l0) * frac,
                                                    r0 + (r1 - r0) * frac,
                                                ));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        if let Some((new_pcm16, new_ch, new_sr)) = select_out_type(mft_ref) {
                            *is_pcm16_flag = new_pcm16;
                            *channels_cnt = new_ch;
                            *sample_rate_val = new_sr;
                            continue;
                        }
                        break;
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                    Err(_) => break,
                }
            }
        };

        for (pkt_idx, pkt) in packets.iter().enumerate() {
            if pkt.data.is_empty() {
                continue;
            }
            let has_adts =
                pkt.data.len() > 7 && pkt.data[0] == 0xFF && (pkt.data[1] & 0xF0) == 0xF0;
            let payload_len = if use_adts && !has_adts {
                pkt.data.len() + 7
            } else {
                pkt.data.len()
            };
            let Ok(in_s) = MFCreateSample() else {
                continue;
            };
            let Ok(in_b) = MFCreateMemoryBuffer(payload_len as u32) else {
                continue;
            };
            let mut ptr: *mut u8 = std::ptr::null_mut();
            if in_b.Lock(&mut ptr, None, None).is_ok() {
                if !ptr.is_null() {
                    if use_adts && !has_adts {
                        let hdr = build_adts_header_with_config(pkt.data.len(), in_sr, in_ch);
                        std::ptr::copy_nonoverlapping(hdr.as_ptr(), ptr, 7);
                        std::ptr::copy_nonoverlapping(
                            pkt.data.as_ptr(),
                            ptr.add(7),
                            pkt.data.len(),
                        );
                    } else {
                        std::ptr::copy_nonoverlapping(pkt.data.as_ptr(), ptr, pkt.data.len());
                    }
                    let _ = in_b.SetCurrentLength(payload_len as u32);
                }
                let _ = in_b.Unlock();
            }
            let _ = in_s.AddBuffer(&in_b);
            let sample_hns = ((pkt_idx as i64) * 1024 * 10_000_000) / (in_sr as i64);
            let _ = in_s.SetSampleTime(sample_hns);
            let _ = in_s.SetSampleDuration((1024 * 10_000_000) / (in_sr as i64));
            if mft.ProcessInput(0, &in_s, 0).is_err() {
                drain_mft_output(
                    &mft,
                    &mut is_pcm16,
                    &mut out_channels,
                    &mut out_sr,
                    &mut pcm_out,
                );
                let _ = mft.ProcessInput(0, &in_s, 0);
            }
            drain_mft_output(
                &mft,
                &mut is_pcm16,
                &mut out_channels,
                &mut out_sr,
                &mut pcm_out,
            );
        }
        let _ = mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        drain_mft_output(
            &mft,
            &mut is_pcm16,
            &mut out_channels,
            &mut out_sr,
            &mut pcm_out,
        );
    }
    pcm_out
}

#[cfg(windows)]
pub(crate) fn try_decode_aac_mft_mode(
    packets: &[Arc<CompressedPacket>],
    use_adts: bool,
) -> Vec<(f32, f32)> {
    if use_adts {
        try_decode_aac_mft_with_subtype(packets, true, false, 48_000, 2, None)
    } else {
        let raw_aac = try_decode_aac_mft_with_subtype(packets, false, false, 48_000, 2, None);
        if !raw_aac.is_empty() {
            return raw_aac;
        }
        try_decode_aac_mft_with_subtype(packets, false, true, 48_000, 2, None)
    }
}

#[cfg(windows)]
pub(crate) fn decode_aac_packets_via_mft_with_config(
    packets: &[Arc<CompressedPacket>],
    sample_rate: u32,
    channels: u16,
    codec_private: Option<&[u8]>,
) -> Vec<(f32, f32)> {
    if packets.is_empty() {
        return Vec::new();
    }
    let pcm_raw = try_decode_aac_mft_with_subtype(
        packets,
        false,
        false,
        sample_rate,
        channels,
        codec_private,
    );
    if !pcm_raw.is_empty() {
        return pcm_raw;
    }
    let pcm_heaac = try_decode_aac_mft_with_subtype(
        packets,
        false,
        true,
        sample_rate,
        channels,
        codec_private,
    );
    if !pcm_heaac.is_empty() {
        return pcm_heaac;
    }
    try_decode_aac_mft_with_subtype(packets, true, false, sample_rate, channels, codec_private)
}

#[cfg(windows)]
pub(crate) fn decode_aac_packets_via_mft(packets: &[Arc<CompressedPacket>]) -> Vec<(f32, f32)> {
    decode_aac_packets_via_mft_with_config(packets, 48_000, 2, None)
}

pub(crate) fn decode_aac_packets_from_session_cache(
    packets: &[Arc<CompressedPacket>],
) -> Vec<(f32, f32)> {
    let mut out = Vec::with_capacity(packets.len() * 1024);
    let mut matched_any = false;
    let sil_aac = crate::audio::build_silent_aac_packet(128);
    for pkt in packets {
        if let Some(frame_pcm) = crate::audio::lookup_encoded_aac_frame_pcm(&pkt.data) {
            matched_any = true;
            out.extend_from_slice(&frame_pcm);
        } else if pkt.data == sil_aac {
            out.resize(out.len() + 1024, (0.0, 0.0));
        }
    }
    if matched_any {
        out
    } else {
        Vec::new()
    }
}


pub fn decode_single_frame_via_source_reader(
    path: &Path,
    target_ms: u64,
    dst_w: u32,
    dst_h: u32,
) -> Option<Vec<u8>> {
    #[cfg(windows)]
    {
        let mut out_rgba = vec![0u8; (dst_w as usize) * (dst_h as usize) * 4];
        if let Some(mut reader) = mf_source_reader::MfVideoSourceReader::open(path) {
            let sw = reader.dec_w.max(64);
            let sh = reader.dec_h.max(64);
            if reader
                .decode_keyframe_thumbnail_rgba(target_ms, sw, sh, dst_w, dst_h, &mut out_rgba)
                .is_some()
            {
                return Some(out_rgba);
            }
        }
        let mut sw_reader = mf_source_reader::MfVideoSourceReader::open_software(path)?;
        let sw = sw_reader.dec_w.max(64);
        let sh = sw_reader.dec_h.max(64);
        sw_reader.decode_keyframe_thumbnail_rgba(target_ms, sw, sh, dst_w, dst_h, &mut out_rgba)?;
        Some(out_rgba)
    }
    #[cfg(not(windows))]
    {
        let _ = (path, target_ms, dst_w, dst_h);
        None
    }
}

pub fn decode_waveform_peaks_fast(
    path: &Path,
    track_ordinal: usize,
    num_bins: usize,
) -> Option<Vec<f32>> {
    #[cfg(windows)]
    {
        if let Some(peaks) =
            mf_source_reader::decode_audio_peaks_via_mp4_mft(path, track_ordinal, num_bins)
        {
            return Some(peaks);
        }
    }
    None
}

pub fn decode_audio_track_fast_for_waveform(
    path: &Path,
    track_ordinal: usize,
) -> Option<Vec<(f32, f32)>> {
    #[cfg(windows)]
    {
        mf_source_reader::decode_audio_via_source_reader(path, track_ordinal)
    }
    #[cfg(not(windows))]
    {
        let _ = (path, track_ordinal);
        None
    }
}

pub fn decode_aac_window_to_pcm_f32(
    packets: &[Arc<CompressedPacket>],
    meta: Option<&AudioTrackMetadata>,
    input_path: Option<&Path>,
    track_index: usize,
    start_ms: u64,
    end_ms: u64,
) -> Result<Vec<(f32, f32)>, String> {
    if packets.is_empty() {
        return Ok(Vec::new());
    }
    #[cfg(windows)]
    {
        let (sr, ch, priv_opt) = match meta {
            Some(m) => (
                m.sample_rate.max(8_000),
                m.channels.max(1),
                if m.codec_private.len() >= 2 {
                    Some(m.codec_private.as_slice())
                } else {
                    None
                },
            ),
            None => (48_000, 2, None),
        };
        let mft_pcm = decode_aac_packets_via_mft_with_config(packets, sr, ch, priv_opt);
        if !mft_pcm.is_empty() {
            return Ok(mft_pcm);
        }
        if let Some(p) = input_path {
            if let Some(mut sr_reader) = mf_source_reader::MfAudioStreamReader::open(p, track_index)
            {
                if start_ms > 0 {
                    sr_reader.seek_to_ms(start_ms);
                }
                let needed_samples =
                    ((end_ms.saturating_sub(start_ms).max(100) as usize) * 48) + 4800;
                let mut win_pcm = Vec::with_capacity(needed_samples);
                while !sr_reader.eof && win_pcm.len() < needed_samples {
                    if !sr_reader.read_packets(32, &mut win_pcm) {
                        break;
                    }
                }
                if !win_pcm.is_empty() {
                    return Ok(win_pcm);
                }
            }
        }
    }
    let cached_pcm = decode_aac_packets_from_session_cache(packets);
    if !cached_pcm.is_empty() {
        return Ok(cached_pcm);
    }
    let _ = (meta, input_path, start_ms, end_ms);
    Err(format!(
        "Audio track {} window [{}..{}ms] failed to decode ({} AAC packets)",
        track_index,
        start_ms,
        end_ms,
        packets.len()
    ))
}

pub fn decode_aac_track_to_pcm_f32(
    packets: &[Arc<CompressedPacket>],
    meta: Option<&AudioTrackMetadata>,
    input_path: Option<&Path>,
    track_index: usize,
) -> Result<Vec<(f32, f32)>, String> {
    if packets.is_empty() {
        return Ok(Vec::new());
    }
    #[cfg(windows)]
    {
        if let Some(p) = input_path {
            if let Some(sr_pcm) = mf_source_reader::decode_audio_via_source_reader(p, track_index) {
                if !sr_pcm.is_empty() {
                    return Ok(sr_pcm);
                }
            }
        }
        let (sr, ch, priv_opt) = match meta {
            Some(m) => (
                m.sample_rate.max(8_000),
                m.channels.max(1),
                if m.codec_private.len() >= 2 {
                    Some(m.codec_private.as_slice())
                } else {
                    None
                },
            ),
            None => (48_000, 2, None),
        };
        let mft_pcm = decode_aac_packets_via_mft_with_config(packets, sr, ch, priv_opt);
        if !mft_pcm.is_empty() {
            return Ok(mft_pcm);
        }
    }
    let cached_pcm = decode_aac_packets_from_session_cache(packets);
    if !cached_pcm.is_empty() {
        return Ok(cached_pcm);
    }
    let _ = input_path;
    Err(format!(
        "Audio track {} failed to decode ({} AAC packets)",
        track_index,
        packets.len()
    ))
}

pub(crate) fn decode_audio_via_ffmpeg_fallback(
    _input_path: &Path,
    _track_index: usize,
) -> Vec<(f32, f32)> {
    Vec::new()
}

#[cfg(windows)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum WasapiOutSampleKind {
    Float32,
    Pcm16,
    Pcm24,
    Pcm32,
}

#[cfg(windows)]
#[derive(Default)]
#[derive(Clone)]
struct PcmBuf {
    start_abs: usize,
    pcm: Vec<(f32, f32)>,
    eof: bool,
}

#[cfg(windows)]
impl PcmBuf {
    #[inline]
    fn get_abs(&self, abs: usize) -> (f32, f32) {
        if abs < self.start_abs {
            return (0.0, 0.0);
        }
        self.pcm
            .get(abs - self.start_abs)
            .copied()
            .unwrap_or((0.0, 0.0))
    }

    #[inline]
    fn end_abs(&self) -> usize {
        self.start_abs + self.pcm.len()
    }

    fn trim_before(&mut self, abs: usize) {
        let n = abs.saturating_sub(self.start_abs).min(self.pcm.len());
        if n > 0 {
            self.pcm.drain(0..n);
            self.start_abs += n;
        }
    }

    fn reset_at(&mut self, abs: usize, eof: bool) {
        self.pcm.clear();
        self.start_abs = abs;
        self.eof = eof;
    }
}

#[cfg(windows)]
struct StreamingStemTrack {
    track_ordinal: usize,
    index_key: String,
    primary_key: String,
    sanitized_label_key: String,
    canonical_role_key: Option<String>,
    label_key: String,
    reader: Option<mf_source_reader::MfAudioStreamReader>,
    buf: PcmBuf,
    needs_resync: bool,
    derive_from_master: bool,
    usable: bool,
    energy_sum: f64,
}

#[cfg(windows)]
fn calibrate_stem_streams_against_master(
    input_path: &Path,
    audio_tracks: &[(AudioTrackMetadata, Vec<Arc<CompressedPacket>>)],
    master_reader: &mut Option<mf_source_reader::MfAudioStreamReader>,
    vec_stems: &mut [StreamingStemTrack],
) -> (bool, Option<String>, Vec<String>) {
    if vec_stems.is_empty() {
        return (false, None, Vec::new());
    }
    let sidecar_opt = crate::clips::metadata::load_clip_sidecar(input_path);
    let sidecar_unseparated = sidecar_opt
        .as_ref()
        .map_or(false, |sc| sc.is_unseparated_fallback());
    let sidecar_fallback_msg = sidecar_opt
        .as_ref()
        .and_then(|sc| sc.stem_fallback_reason.clone());
    let sidecar_proves_clean_single_stem_master = sidecar_opt.as_ref().map_or(false, |sc| {
        sc.has_separated_stems == Some(true)
            && sc.stem_fallback_reason.is_none()
            && sc
                .stems
                .iter()
                .filter(|s| !matches!(s.id.as_str(), "mic" | "microphone" | "unseparated"))
                .count()
                == 1
            && vec_stems
                .iter()
                .filter(|s| s.canonical_role_key.as_deref() != Some("mic"))
                .count()
                == 1
    });

    let i_game = vec_stems
        .iter()
        .position(|s| s.canonical_role_key.as_deref() == Some("game"))
        .or_else(|| {
            vec_stems.iter().position(|s| {
                !matches!(s.canonical_role_key.as_deref(), Some("discord") | Some("mic"))
            })
        });
    let i_mic = vec_stems
        .iter()
        .position(|s| s.canonical_role_key.as_deref() == Some("mic"));

    let dur_ms = audio_tracks
        .first()
        .map(|(m, _)| m.duration_ms)
        .unwrap_or(0)
        .max(3_000);
    let checkpoints = [0u64, dur_ms / 3, (dur_ms * 2) / 3];

    let mut master_energy = 0.0f64;
    let mut stem_energy = vec![0.0f64; vec_stems.len()];
    let mut stem_stereo = vec![0.0f64; vec_stems.len()];
    let mut stem_dot_master = vec![0.0f64; vec_stems.len()];
    let mut stem_residual = vec![0.0f64; vec_stems.len()];
    let mut non_mic_residual_against_master = 0.0f64;

    let mut m_tmp = Vec::with_capacity(16_384);
    let mut s_tmps: Vec<Vec<(f32, f32)>> = (0..vec_stems.len())
        .map(|_| Vec::with_capacity(16_384))
        .collect();

    for &cp_ms in &checkpoints {
        m_tmp.clear();
        if let Some(ref mut mr) = master_reader {
            mr.seek_to_ms(cp_ms);
            mr.read_packets(8, &mut m_tmp);
        }
        for (k, st) in vec_stems.iter_mut().enumerate() {
            s_tmps[k].clear();
            if let Some(ref mut r) = st.reader {
                r.seek_to_ms(cp_ms);
                r.read_packets(8, &mut s_tmps[k]);
            }
        }
        for &(ml, mr_s) in &m_tmp {
            master_energy += (ml as f64) * (ml as f64) + (mr_s as f64) * (mr_s as f64);
        }
        for k in 0..vec_stems.len() {
            let s_slice = &s_tmps[k];
            for &(sl, sr) in s_slice {
                let dl = sl as f64;
                let dr = sr as f64;
                stem_energy[k] += dl * dl + dr * dr;
                let diff = dl - dr;
                stem_stereo[k] += diff * diff;
            }
            let overlap = m_tmp.len().min(s_slice.len());
            for idx in 0..overlap {
                let (ml, mr_s) = m_tmp[idx];
                let (sl, sr) = s_slice[idx];
                let dml = ml as f64;
                let dmr = mr_s as f64;
                let dsl = sl as f64;
                let dsr = sr as f64;
                stem_dot_master[k] += dml * dsl + dmr * dsr;
                let rl = dml - dsl;
                let rr = dmr - dsr;
                stem_residual[k] += rl * rl + rr * rr;
            }
        }
        for (idx, &(ml, mr_s)) in m_tmp.iter().enumerate() {
            let mut sum_l = 0.0f64;
            let mut sum_r = 0.0f64;
            for k in 0..vec_stems.len() {
                if let Some(&(sl, sr)) = s_tmps[k].get(idx) {
                    sum_l += sl as f64;
                    sum_r += sr as f64;
                }
            }
            let rl = (ml as f64) - sum_l;
            let rr = (mr_s as f64) - sum_r;
            non_mic_residual_against_master += rl * rl + rr * rr;
        }
    }



    for (k, st) in vec_stems.iter_mut().enumerate() {
        st.energy_sum = stem_energy[k];
        st.derive_from_master = false;
    }

    if let Some(ref mut mr) = master_reader {
        mr.seek_to_ms(0);
    }
    for st in vec_stems.iter_mut() {
        let ord = st.track_ordinal;
        if let Some(ref mut r) = st.reader {
            r.seek_to_ms(0);
        } else {
            st.reader = mf_source_reader::MfAudioStreamReader::open(input_path, ord);
        }
    }

    if sidecar_unseparated {
        let mut unusable_ids = Vec::with_capacity(vec_stems.len());
        for st in vec_stems.iter_mut() {
            st.usable = false;
            unusable_ids.push(st.primary_key.clone());
        }
        let reason = sidecar_fallback_msg.unwrap_or_else(|| {
            "unseparated: clip audio stems were not isolated during recording; playing Master mix"
                .to_string()
        });
        crate::recorder::diag::log_line(
            "AUDIO_STEMS_WARN",
            &format!(
                "preview fallback to Master for '{}': {reason}",
                input_path.display()
            ),
        );
        return (false, Some(reason), unusable_ids);
    }

    let mut non_mic_energy_total = 0.0f64;
    for (k, st) in vec_stems.iter().enumerate() {
        if st.canonical_role_key.as_deref() != Some("mic") {
            non_mic_energy_total += stem_energy[k];
        }
    }
    let mic_energy = i_mic.map(|im| stem_energy[im]).unwrap_or(0.0);
    let master_non_mic_approx = (master_energy - mic_energy).max(0.0);

    if master_energy > 1e-5 && non_mic_energy_total <= 1e-6 && master_non_mic_approx > 1e-5 {
        let mut unusable_ids = Vec::new();
        for st in vec_stems.iter_mut() {
            if st.canonical_role_key.as_deref() != Some("mic") {
                st.usable = false;
                unusable_ids.push(st.primary_key.clone());
            } else {
                st.usable = st.energy_sum > 1e-6;
            }
        }
        let reason = "unseparated: all non-microphone stem tracks are digital silence while Master is audible; playing Master mix".to_string();
        crate::recorder::diag::log_line(
            "AUDIO_STEMS_WARN",
            &format!(
                "silent non-mic stems detected in '{}' (master_energy={master_energy:.6}, non_mic_energy={non_mic_energy_total:.8}); falling back to Master",
                input_path.display()
            ),
        );
        return (false, Some(reason), unusable_ids);
    }

    let sidecar_confirmed_separated = sidecar_opt.as_ref().map_or(false, |sc| {
        sc.has_separated_stems == Some(true) && sc.stem_fallback_reason.is_none()
    });
    if let Some(ig) = i_game {
        if stem_energy[ig] <= 1e-6
            && master_energy > 1e-3
            && non_mic_residual_against_master > master_energy * 0.35
            && !(sidecar_confirmed_separated && non_mic_energy_total > 1e-6)
        {
            if sidecar_proves_clean_single_stem_master {
                vec_stems[ig].derive_from_master = true;
                vec_stems[ig].usable = true;
            } else {
                vec_stems[ig].usable = false;
                let unusable_ids = vec![vec_stems[ig].primary_key.clone()];
                let reason = "unseparated: Game stem track is silent while Master contains unseparated audio; playing Master mix".to_string();
                return (false, Some(reason), unusable_ids);
            }
        }
    }

    for st in vec_stems.iter_mut() {
        st.usable = true;
    }
    (true, None, Vec::new())
}

#[cfg(windows)]
impl StreamingStemTrack {
    fn resolve_gain(&self, mix_cfg: &AudioStemMixConfig) -> (bool, f32) {
        if !self.primary_key.is_empty() {
            if let Some(&(en, g)) = mix_cfg.stem_gains.get(&self.primary_key) {
                return (en, g);
            }
        }
        if !self.label_key.is_empty() {
            if let Some(&(en, g)) = mix_cfg.stem_gains.get(&self.label_key) {
                return (en, g);
            }
        }
        if !self.sanitized_label_key.is_empty() {
            if let Some(&(en, g)) = mix_cfg.stem_gains.get(&self.sanitized_label_key) {
                return (en, g);
            }
        }
        if let Some(ref rk) = self.canonical_role_key {
            if let Some(&(en, g)) = mix_cfg.stem_gains.get(rk) {
                return (en, g);
            }
        }
        if let Some(&(en, g)) = mix_cfg.stem_gains.get(&self.index_key) {
            return (en, g);
        }
        (true, 1.0)
    }
}

#[cfg(windows)]
pub(crate) fn run_preview_audio_thread(
    input_path: PathBuf,
    audio_tracks: Vec<(AudioTrackMetadata, Vec<Arc<CompressedPacket>>)>,
    active_mix: Arc<Mutex<AudioStemMixConfig>>,
    target_seek_ms: Arc<AtomicU64>,
    audio_clock_ms: Arc<AtomicU64>,
    playback_rate_x100: Arc<AtomicU32>,
    playing_flag: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    last_error: Arc<Mutex<Option<String>>>,
) {
    let anchor = Arc::new(AtomicU64::new(mono_now_us()));
    run_preview_audio_thread_v2(
        input_path,
        audio_tracks,
        active_mix,
        target_seek_ms,
        audio_clock_ms,
        anchor,
        playback_rate_x100,
        playing_flag,
        stop_flag,
        Arc::new((Mutex::new(0), Condvar::new())),
        last_error,
    );
}

#[cfg(windows)]
fn run_preview_audio_thread_v2(
    input_path: PathBuf,
    audio_tracks: Vec<(AudioTrackMetadata, Vec<Arc<CompressedPacket>>)>,
    active_mix: Arc<Mutex<AudioStemMixConfig>>,
    target_seek_ms: Arc<AtomicU64>,
    audio_clock_us: Arc<AtomicU64>,
    clock_anchor_mono_us: Arc<AtomicU64>,
    playback_rate_x100: Arc<AtomicU32>,
    playing_flag: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    wake_signal: Arc<(Mutex<u64>, Condvar)>,
    last_error: Arc<Mutex<Option<String>>>,
) {
    use windows::Win32::Media::Audio::{
        eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator,
        MMDeviceEnumerator, AUDCLNT_SHAREMODE_SHARED, WAVEFORMATEX,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
        COINIT_MULTITHREADED,
    };

    priority::set_audio_priority();
    let coinit_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };

    let has_stems = audio_tracks.len() >= 2;

    let report_error = |msg: String| {
        if let Ok(mut g) = last_error.lock() {
            *g = Some(msg.clone());
        }
        let clk_ms = (audio_clock_us.load(Ordering::Acquire) + 500) / 1000;
        let pl = playing_flag.load(Ordering::Acquire);
        record_preview_audio_state(&input_path, clk_ms, pl, Some(msg));
    };

    (|| unsafe {
        let Ok(enumerator) =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            report_error(
                "Audio preview unavailable: failed to create WASAPI device enumerator".to_string(),
            );
            return;
        };
        let Ok(device) = enumerator.GetDefaultAudioEndpoint(eRender, eConsole) else {
            report_error(
                "Audio preview unavailable: no active Windows audio output device".to_string(),
            );
            return;
        };
        let Ok(mut client) = device.Activate::<IAudioClient>(CLSCTX_ALL, None) else {
            report_error("Audio preview unavailable: failed to activate IAudioClient".to_string());
            return;
        };

        let mut out_sample_rate = 48_000u32;
        let mut out_channels = 2usize;
        let mut out_sample_kind = WasapiOutSampleKind::Float32;
        let mut initialized = false;

        const LOW_LATENCY_BUFFER_HNS: i64 = 2_500_000;

        let wf_desired = WAVEFORMATEX {
            wFormatTag: 3,
            nChannels: 2,
            nSamplesPerSec: 48_000,
            nAvgBytesPerSec: 48_000 * 8,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 0,
        };

        if client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                0x8000_0000 | 0x0800_0000,
                LOW_LATENCY_BUFFER_HNS,
                0,
                &wf_desired,
                None,
            )
            .is_ok()
        {
            out_sample_rate = 48_000;
            out_channels = 2;
            out_sample_kind = WasapiOutSampleKind::Float32;
            initialized = true;
        }

        if !initialized {
            if let Ok(fresh_client) = device.Activate::<IAudioClient>(CLSCTX_ALL, None) {
                client = fresh_client;
            }
            if let Ok(mix_ptr) = client.GetMixFormat() {
                if !mix_ptr.is_null() {
                    let mix_wf = std::ptr::read_unaligned(mix_ptr);
                    let cand_sr = mix_wf.nSamplesPerSec.max(8_000);
                    let cand_ch = mix_wf.nChannels.max(1) as usize;
                    let total_wf_len = 18usize + (mix_wf.cbSize as usize);
                    let wf_bytes = std::slice::from_raw_parts(mix_ptr as *const u8, total_wf_len);
                    let cand_kind = match crate::audio::engine::parse_wave_format_bytes(wf_bytes) {
                        Ok((crate::audio::engine::SampleFormatKind::Pcm16, _, _, _, _)) => {
                            WasapiOutSampleKind::Pcm16
                        }
                        Ok((crate::audio::engine::SampleFormatKind::Pcm24, _, _, _, _)) => {
                            WasapiOutSampleKind::Pcm24
                        }
                        Ok((crate::audio::engine::SampleFormatKind::Pcm32, _, _, _, _)) => {
                            WasapiOutSampleKind::Pcm32
                        }
                        _ => WasapiOutSampleKind::Float32,
                    };
                    if client
                        .Initialize(
                            AUDCLNT_SHAREMODE_SHARED,
                            0,
                            LOW_LATENCY_BUFFER_HNS,
                            0,
                            mix_ptr,
                            None,
                        )
                        .is_ok()
                    {
                        out_sample_rate = cand_sr;
                        out_channels = cand_ch;
                        out_sample_kind = cand_kind;
                        initialized = true;
                    }
                    CoTaskMemFree(Some(mix_ptr as *const std::ffi::c_void));
                }
            }
        }

        if !initialized {
            report_error("Audio preview unavailable: WASAPI Initialize failed".to_string());
            return;
        }
        let Ok(buf_frames) = client.GetBufferSize() else {
            return;
        };
        let Ok(render) = client.GetService::<IAudioRenderClient>() else {
            return;
        };

        let mut was_playing = false;
        let mut abs_cursor: f64 = 0.0;
        let mut last_wake_instant: Option<Instant> = None;
        let mut last_state_report = Instant::now() - Duration::from_secs(1);
        let resample_ratio = 48_000.0 / (out_sample_rate as f64);

        #[derive(Clone)]
        struct SharedStemPcm {
            index_key: String,
            primary_key: String,
            sanitized_label_key: String,
            canonical_role_key: Option<String>,
            label_key: String,
            buf: PcmBuf,
            derive_from_master: bool,
            usable: bool,
        }

        impl SharedStemPcm {
            fn resolve_gain(&self, mix_cfg: &AudioStemMixConfig) -> (bool, f32) {
                for key in [
                    &self.primary_key,
                    &self.label_key,
                    &self.sanitized_label_key,
                ] {
                    if !key.is_empty() {
                        if let Some(&v) = mix_cfg.stem_gains.get(key) {
                            return v;
                        }
                    }
                }
                if let Some(ref rk) = self.canonical_role_key {
                    if let Some(&v) = mix_cfg.stem_gains.get(rk) {
                        return v;
                    }
                }
                mix_cfg
                    .stem_gains
                    .get(&self.index_key)
                    .copied()
                    .unwrap_or((true, 1.0))
            }
        }

        struct AudioDecodeShared {
            master_buf: PcmBuf,
            stem_bufs: Vec<SharedStemPcm>,
            stem_streams_usable: bool,
            mix_cfg: AudioStemMixConfig,
            // Monotonic counter bumped whenever mix_cfg changes to avoid per-loop HashMap clones.
            mix_gen: u64,
            cur_play_abs: usize,
            pending_seek: Option<(u64, u64)>,
            completed_seek_seq: u64,
            decoder_stop: bool,
            is_playing: bool,
        }

        let init_mix = active_mix.lock().map(|g| g.clone()).unwrap_or_default();
        let decode_shared = Arc::new((
            Mutex::new(AudioDecodeShared {
                master_buf: PcmBuf {
                    start_abs: 0,
                    pcm: Vec::with_capacity(48_000 * 4),
                    eof: false,
                },
                stem_bufs: Vec::new(),
                stem_streams_usable: false,
                mix_cfg: init_mix,
                mix_gen: 1,
                cur_play_abs: 0,
                pending_seek: None,
                completed_seek_seq: 0,
                decoder_stop: false,
                is_playing: playing_flag.load(Ordering::Acquire),
            }),
            Condvar::new(),
        ));

        let sidecar_stems = if has_stems {
            let metas: Vec<AudioTrackMetadata> =
                audio_tracks.iter().map(|(m, _)| m.clone()).collect();
            resolve_clip_stems_from_sidecar_or_tracks(&input_path, true, &metas)
        } else {
            Vec::new()
        };
        let sidecar_unsep = crate::clips::metadata::load_clip_sidecar(&input_path)
            .and_then(|s| s.stem_fallback_reason);
        record_preview_stem_calibration_state(
            &input_path,
            sidecar_unsep.is_some(),
            sidecar_unsep,
            Vec::new(),
        );

        let dec_shared_c = Arc::clone(&decode_shared);
        let dec_path = input_path.clone();
        let dec_tracks = audio_tracks.clone();
        let dec_sidecar_stems = sidecar_stems.clone();
        let dec_handle = std::thread::Builder::new()
            .name("clip-aud-dec".into())
            .spawn(move || {
                crate::recorder::priority::set_audio_priority();
                let dec_coinit = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };

                let mut stream_reader_opt = mf_source_reader::MfAudioStreamReader::open(&dec_path, 0);
                let mut local_master_buf = PcmBuf {
                    start_abs: 0,
                    pcm: Vec::with_capacity(48_000 * 4),
                    eof: stream_reader_opt.is_none(),
                };
                let mut local_stems: Option<Vec<StreamingStemTrack>> = None;
                let mut stem_init_attempted = false;
                let mut stem_streams_usable = false;
                let has_stems_local = dec_tracks.len() >= 2;

                let publish_master_delta = |src: &PcmBuf,
                                            published_end: &mut usize,
                                            g: &mut AudioDecodeShared| {
                    if src.start_abs != g.master_buf.start_abs || *published_end < src.start_abs {
                        g.master_buf.start_abs = src.start_abs;
                        g.master_buf.pcm.clear();
                        *published_end = src.start_abs;
                    }
                    let src_end = src.end_abs();
                    if src_end > *published_end {
                        let start_off = (*published_end).saturating_sub(src.start_abs);
                        if start_off < src.pcm.len() {
                            g.master_buf.pcm.extend_from_slice(&src.pcm[start_off..]);
                        }
                        *published_end = src_end;
                    }
                    g.master_buf.eof = src.eof;
                };
                let publish_stems_delta = |stems: &[StreamingStemTrack],
                                           published_ends: &mut Vec<usize>,
                                           g: &mut AudioDecodeShared| {
                    if g.stem_bufs.len() != stems.len() {
                        published_ends.clear();
                        published_ends.resize(stems.len(), 0);
                        g.stem_bufs = stems
                            .iter()
                            .map(|st| SharedStemPcm {
                                index_key: st.index_key.clone(),
                                primary_key: st.primary_key.clone(),
                                sanitized_label_key: st.sanitized_label_key.clone(),
                                canonical_role_key: st.canonical_role_key.clone(),
                                label_key: st.label_key.clone(),
                                buf: PcmBuf {
                                    start_abs: st.buf.start_abs,
                                    pcm: st.buf.pcm.clone(),
                                    eof: st.buf.eof,
                                },
                                derive_from_master: st.derive_from_master,
                                usable: st.usable,
                            })
                            .collect();
                        for (idx, st) in stems.iter().enumerate() {
                            published_ends[idx] = st.buf.end_abs();
                        }
                        return;
                    }
                    for (idx, st) in stems.iter().enumerate() {
                        let dst = &mut g.stem_bufs[idx];
                        dst.derive_from_master = st.derive_from_master;
                        dst.usable = st.usable;
                        if st.buf.start_abs != dst.buf.start_abs || published_ends[idx] < st.buf.start_abs {
                            dst.buf.start_abs = st.buf.start_abs;
                            dst.buf.pcm.clear();
                            published_ends[idx] = st.buf.start_abs;
                        }
                        let st_end = st.buf.end_abs();
                        if st_end > published_ends[idx] {
                            let start_off = published_ends[idx].saturating_sub(st.buf.start_abs);
                            if start_off < st.buf.pcm.len() {
                                dst.buf.pcm.extend_from_slice(&st.buf.pcm[start_off..]);
                            }
                            published_ends[idx] = st_end;
                        }
                        dst.buf.eof = st.buf.eof;
                    }
                };
                let mut published_master_end = 0usize;
                let mut published_stem_ends: Vec<usize> = Vec::new();

                let init_stems_once = |seek_to_abs: Option<usize>,
                                       master_r: &mut Option<mf_source_reader::MfAudioStreamReader>|
                 -> (bool, Option<Vec<StreamingStemTrack>>) {
                    let mut vec_stems = Vec::with_capacity(dec_tracks.len().saturating_sub(1));
                    for (t_idx, (meta, _)) in dec_tracks.iter().enumerate().skip(1) {
                        let stem_idx = t_idx.saturating_sub(1);
                        let sc_entry = dec_sidecar_stems.get(stem_idx);
                        let primary_key = sc_entry
                            .map(|s| s.id.trim().to_lowercase())
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| meta.label.trim().to_lowercase());
                        let label_str = sc_entry
                            .map(|s| s.display_name.as_str())
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or(meta.label.as_str());
                        let label_key = label_str.trim().to_lowercase();
                        let sanitized_label_key = crate::clips::sanitize_stem_id(label_str);
                        let parsed_role = AudioTrackRole::parse_str(&primary_key)
                            .or_else(|| AudioTrackRole::parse_str(&label_key));
                        let canonical_role_key = match parsed_role {
                            Some(AudioTrackRole::Game) => Some("game".to_string()),
                            Some(AudioTrackRole::Discord) => Some("discord".to_string()),
                            Some(AudioTrackRole::Microphone) => Some("mic".to_string()),
                            Some(AudioTrackRole::OtherApps) => Some("other".to_string()),
                            _ => None,
                        };
                        let reader = mf_source_reader::MfAudioStreamReader::open(&dec_path, t_idx);
                        let buf = PcmBuf {
                            start_abs: 0,
                            pcm: Vec::with_capacity(48_000 * 3),
                            eof: reader.is_none(),
                        };
                        vec_stems.push(StreamingStemTrack {
                            track_ordinal: t_idx,
                            index_key: format!("__stem_idx_{stem_idx}"),
                            primary_key,
                            sanitized_label_key,
                            canonical_role_key,
                            label_key,
                            reader,
                            buf,
                            needs_resync: false,
                            derive_from_master: false,
                            usable: true,
                            energy_sum: 0.0,
                        });
                    }
                    let (calibrated_usable, unsep_reason, unusable_ids) =
                        calibrate_stem_streams_against_master(
                            &dec_path,
                            &dec_tracks,
                            master_r,
                            &mut vec_stems,
                        );
                    let start_sample = seek_to_abs.unwrap_or(0);
                    let seek_ms = ((start_sample as u64) * 1000) / 48_000;
                    let mut any_decoded = false;
                    for st in vec_stems.iter_mut() {
                        st.buf.reset_at(start_sample, st.reader.is_none());
                        if let Some(ref mut r) = st.reader {
                            if seek_ms > 0 {
                                r.seek_to_ms(seek_ms);
                            }
                            for _ in 0..8 {
                                r.read_packets(6, &mut st.buf.pcm);
                                if st.buf.pcm.len() >= 12_000 || r.eof {
                                    break;
                                }
                            }
                            if !st.buf.pcm.is_empty() {
                                any_decoded = true;
                            }
                            if r.eof {
                                st.buf.eof = true;
                            }
                        }
                    }
                    let usable = calibrated_usable && any_decoded;
                    let final_unsep_reason = if usable {
                        None
                    } else {
                        unsep_reason.or_else(|| {
                            Some("unseparated: stem audio tracks failed initial decode; playing Master mix".to_string())
                        })
                    };
                    record_preview_stem_calibration_state(
                        &dec_path,
                        !usable,
                        final_unsep_reason,
                        unusable_ids,
                    );
                    (usable, Some(vec_stems))
                };

                let mut cached_mix_cfg = dec_shared_c
                    .0
                    .lock()
                    .map(|g| g.mix_cfg.clone())
                    .unwrap_or_default();
                let mut cached_mix_gen: u64 = 1;
                let mut decode_stalled = false;

                {
                    let init_unity = is_unity_master_mix(&cached_mix_cfg);
                    if has_stems_local && !init_unity {
                        stem_init_attempted = true;
                        let (usable, streams_opt) = init_stems_once(None, &mut stream_reader_opt);
                        stem_streams_usable = usable;
                        local_stems = streams_opt;
                    }
                }

                if let Some(ref mut sr) = stream_reader_opt {
                    for _ in 0..8 {
                        sr.read_packets(6, &mut local_master_buf.pcm);
                        if local_master_buf.pcm.len() >= 24_000 || sr.eof {
                            break;
                        }
                    }
                    if sr.eof {
                        local_master_buf.eof = true;
                    }
                }

                loop {
                    let (cur_abs, seek_opt, should_stop, is_playing_dec) = {
                        let (lock, cvar) = &*dec_shared_c;
                        let mut g = match lock.lock() {
                            Ok(x) => x,
                            Err(p) => p.into_inner(),
                        };
                        if g.cur_play_abs > 24_000 {
                            let keep_from = g.cur_play_abs - 12_000;
                            g.master_buf.trim_before(keep_from);
                            for dst in g.stem_bufs.iter_mut() {
                                dst.buf.trim_before(keep_from);
                            }
                        }
                        publish_master_delta(&local_master_buf, &mut published_master_end, &mut g);
                        g.stem_streams_usable = stem_streams_usable;
                        if let Some(ref stems_v) = local_stems {
                            publish_stems_delta(stems_v, &mut published_stem_ends, &mut g);
                        }
                        // Only clone mix_cfg HashMap when mix_gen changes instead of on every loop tick.
                        if g.mix_gen != cached_mix_gen {
                            cached_mix_cfg = g.mix_cfg.clone();
                            cached_mix_gen = g.mix_gen;
                        }
                        if g.pending_seek.is_none() && !g.decoder_stop {
                            let any_derived_sleep = local_stems
                                .as_ref()
                                .map_or(false, |v| v.iter().any(|s| s.derive_from_master));
                            let any_unusable_sleep = local_stems
                                .as_ref()
                                .map_or(false, |v| v.iter().any(|s| !s.usable));
                            let use_stems_sleep = stem_streams_usable && !any_unusable_sleep;
                            let need_master = !use_stems_sleep || any_derived_sleep || any_unusable_sleep;
                            // Fix spinlock: only check master buffer fill when master stream is actually needed.
                            let need_more_master = need_master
                                && !local_master_buf.eof
                                && local_master_buf.end_abs() < g.cur_play_abs.saturating_add(48_000);
                            let need_more_stem = use_stems_sleep
                                && local_stems.as_ref().is_some_and(|v| {
                                    v.iter().any(|s| {
                                        let (en, gain) = s.resolve_gain(&cached_mix_cfg);
                                        en && gain > 0.001
                                            && !s.buf.eof
                                            && s.buf.end_abs() < g.cur_play_abs.saturating_add(48_000)
                                    })
                                });
                            // Sleep via wait_timeout when paused with ready buffers or when no data is needed.
                            if (!need_more_master && !need_more_stem) || (!g.is_playing && decode_stalled) {
                                let wait_ms = if g.is_playing { 16 } else { 200 };
                                let (ng, _) = match cvar.wait_timeout(g, Duration::from_millis(wait_ms)) {
                                    Ok(res) => res,
                                    Err(p) => p.into_inner(),
                                };
                                g = ng;
                                decode_stalled = false;
                                if g.mix_gen != cached_mix_gen {
                                    cached_mix_cfg = g.mix_cfg.clone();
                                    cached_mix_gen = g.mix_gen;
                                }
                            }
                        }
                        (
                            g.cur_play_abs,
                            g.pending_seek.take(),
                            g.decoder_stop,
                            g.is_playing,
                        )
                    };
                    let mix_cfg = &cached_mix_cfg;
                    let _ = is_playing_dec;
                    if should_stop {
                        break;
                    }

                    if let Some((seek_seq, req_ms)) = seek_opt {
                        let desired_sample = (req_ms as usize).saturating_mul(48);
                        local_master_buf.reset_at(desired_sample, stream_reader_opt.is_none());
                        if let Some(ref mut sr) = stream_reader_opt {
                            sr.seek_to_ms(req_ms);
                            for _ in 0..8 {
                                let was_empty = local_master_buf.pcm.is_empty();
                                sr.read_packets(6, &mut local_master_buf.pcm);
                                if was_empty {
                                    if let Some(first_abs) = sr.last_pts_sample_48k {
                                        if first_abs.abs_diff(local_master_buf.start_abs) <= 96_000 {
                                            local_master_buf.start_abs = first_abs;
                                        }
                                    }
                                }
                                if local_master_buf.pcm.len() >= 12_000 || sr.eof {
                                    break;
                                }
                            }
                            if sr.eof {
                                local_master_buf.eof = true;
                            }
                        }
                        if let Some(ref mut stems_vec) = local_stems {
                            for st in stems_vec.iter_mut() {
                                st.buf.reset_at(desired_sample, st.reader.is_none());
                                st.needs_resync = false;
                                if let Some(ref mut r) = st.reader {
                                    r.seek_to_ms(req_ms);
                                    for _ in 0..8 {
                                        let was_empty = st.buf.pcm.is_empty();
                                        r.read_packets(6, &mut st.buf.pcm);
                                        if was_empty {
                                            if let Some(first_abs) = r.last_pts_sample_48k {
                                                if first_abs.abs_diff(st.buf.start_abs) <= 96_000 {
                                                    st.buf.start_abs = first_abs;
                                                }
                                            }
                                        }
                                        if st.buf.pcm.len() >= 12_000 || r.eof {
                                            break;
                                        }
                                    }
                                    if r.eof {
                                        st.buf.eof = true;
                                    }
                                }
                            }
                        }
                        if let Ok(mut g) = dec_shared_c.0.lock() {
                            g.master_buf.pcm.clear();
                            g.master_buf.start_abs = local_master_buf.start_abs;
                            published_master_end = local_master_buf.start_abs;
                            publish_master_delta(&local_master_buf, &mut published_master_end, &mut g);
                            if let Some(ref stems_v) = local_stems {
                                for dst in g.stem_bufs.iter_mut() {
                                    dst.buf.pcm.clear();
                                }
                                published_stem_ends.fill(desired_sample);
                                publish_stems_delta(stems_v, &mut published_stem_ends, &mut g);
                            }
                            g.completed_seek_seq = seek_seq;
                            dec_shared_c.1.notify_all();
                        }
                        continue;
                    }

                    if has_stems_local && !stem_init_attempted && !is_unity_master_mix(mix_cfg) {
                        stem_init_attempted = true;
                        let (usable, streams_opt) = init_stems_once(Some(cur_abs), &mut stream_reader_opt);
                        stem_streams_usable = usable;
                        local_stems = streams_opt;
                        if cur_abs > 0 {
                            if let Some(ref mut sr) = stream_reader_opt {
                                local_master_buf.reset_at(cur_abs, false);
                                sr.seek_to_ms(((cur_abs as u64) * 1000) / 48_000);
                            }
                        }
                    }

                    if cur_abs > 24_000 {
                        let keep_from = cur_abs - 12_000;
                        local_master_buf.trim_before(keep_from);
                        if let Some(ref mut vec_stems) = local_stems {
                            for st in vec_stems.iter_mut() {
                                st.buf.trim_before(keep_from);
                            }
                        }
                    }

                    let lookahead_abs = cur_abs.saturating_add(48_000);
                    let any_derived = local_stems
                        .as_ref()
                        .map_or(false, |v| v.iter().any(|s| s.derive_from_master));
                    let any_unusable = local_stems
                        .as_ref()
                        .map_or(false, |v| v.iter().any(|s| !s.usable));
                    let use_stems = stem_streams_usable && !any_unusable;
                    let need_master = !use_stems || any_derived || any_unusable;
                    let mut attempted_read = false;
                    let mut made_progress = false;

                    if need_master {
                        if cur_abs < local_master_buf.start_abs
                            || cur_abs > local_master_buf.end_abs().saturating_add(96_000)
                        {
                            if let Some(ref mut sr) = stream_reader_opt {
                                let seek_ms = ((cur_abs as u64) * 1000) / 48_000;
                                local_master_buf.reset_at(cur_abs, false);
                                sr.seek_to_ms(seek_ms);
                            }
                        }
                        if !local_master_buf.eof && local_master_buf.end_abs() < lookahead_abs {
                            if let Some(ref mut sr) = stream_reader_opt {
                                attempted_read = true;
                                for _ in 0..8 {
                                    let was_empty = local_master_buf.pcm.is_empty();
                                    let appended = sr.read_packets(6, &mut local_master_buf.pcm);
                                    if appended {
                                        made_progress = true;
                                    }
                                    if was_empty {
                                        if let Some(first_abs) = sr.last_pts_sample_48k {
                                            if first_abs.abs_diff(local_master_buf.start_abs) <= 96_000 {
                                                local_master_buf.start_abs = first_abs;
                                            }
                                        }
                                    }
                                    if sr.eof {
                                        local_master_buf.eof = true;
                                        break;
                                    }
                                    if !appended || local_master_buf.end_abs() >= lookahead_abs {
                                        break;
                                    }
                                }
                            } else {
                                local_master_buf.eof = true;
                            }
                        }
                    }

                    if use_stems {
                        if let Some(ref mut vec_stems) = local_stems {
                            for st in vec_stems.iter_mut() {
                                let (en, gain) = st.resolve_gain(mix_cfg);
                                if (!en || gain <= 0.001) && !any_derived {
                                    st.needs_resync = true;
                                    continue;
                                }
                                if st.needs_resync {
                                    st.needs_resync = false;
                                    if cur_abs < st.buf.start_abs
                                        || cur_abs > st.buf.end_abs().saturating_add(96_000)
                                    {
                                        let seek_ms = ((cur_abs as u64) * 1000) / 48_000;
                                        st.buf.reset_at(cur_abs, st.reader.is_none());
                                        if let Some(ref mut r) = st.reader {
                                            r.seek_to_ms(seek_ms);
                                        }
                                    }
                                }
                                if !st.buf.eof && st.buf.end_abs() < lookahead_abs {
                                    if let Some(ref mut r) = st.reader {
                                        attempted_read = true;
                                        for _ in 0..8 {
                                            let was_empty = st.buf.pcm.is_empty();
                                            let appended = r.read_packets(6, &mut st.buf.pcm);
                                            if appended {
                                                made_progress = true;
                                            }
                                            if was_empty {
                                                if let Some(first_abs) = r.last_pts_sample_48k {
                                                    if first_abs.abs_diff(st.buf.start_abs) <= 96_000 {
                                                        st.buf.start_abs = first_abs;
                                                    }
                                                }
                                            }
                                            if r.eof {
                                                st.buf.eof = true;
                                                break;
                                            }
                                            if !appended || st.buf.end_abs() >= lookahead_abs {
                                                break;
                                            }
                                        }
                                    } else {
                                        st.buf.eof = true;
                                    }
                                }
                            }
                        }
                    }
                    decode_stalled = attempted_read && !made_progress;
                }

                drop(stream_reader_opt);
                local_master_buf.pcm.clear();
                local_master_buf.pcm.shrink_to_fit();
                if let Some(mut stems_v) = local_stems.take() {
                    for s in stems_v.iter_mut() {
                        s.reader = None;
                        s.buf.pcm.clear();
                        s.buf.pcm.shrink_to_fit();
                    }
                }
                if let Ok(mut g) = dec_shared_c.0.lock() {
                    g.master_buf.pcm.clear();
                    g.master_buf.pcm.shrink_to_fit();
                    for dst in g.stem_bufs.iter_mut() {
                        dst.buf.pcm.clear();
                        dst.buf.pcm.shrink_to_fit();
                    }
                }

                if dec_coinit {
                    CoUninitialize();
                }
            })
            .ok();

        let high_res_timer = crate::recorder::priority::HighResWaitableTimer::new();
        let mut _active_timer_guard: Option<crate::recorder::priority::TimerPeriodGuard> = None;
        let mut seek_seq_counter = 0u64;
        let target_cushion_frames = (((out_sample_rate as usize) * 140) / 1000)
            .clamp(960, buf_frames.max(960) as usize);

        while !stop_flag.load(Ordering::Acquire) {
            let is_playing = playing_flag.load(Ordering::Acquire);
            let user_rate = (playback_rate_x100.load(Ordering::Acquire) as f64 / 100.0)
                .clamp(0.25, 2.0);
            let step_per_out_frame = user_rate * resample_ratio;

            let raw_req = target_seek_ms.load(Ordering::Acquire);
            let force_seek = (raw_req & (1u64 << 62)) != 0;
            let req_ms = raw_req & !(1u64 << 62);
            if force_seek {
                let _ = target_seek_ms.compare_exchange(
                    raw_req,
                    req_ms,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                );
                let desired_sample = (req_ms as usize).saturating_mul(48);
                abs_cursor = desired_sample as f64;
                seek_seq_counter = seek_seq_counter.wrapping_add(1);
                {
                    let (lock, cvar) = &*decode_shared;
                    if let Ok(mut g) = lock.lock() {
                        g.cur_play_abs = desired_sample;
                        g.pending_seek = Some((seek_seq_counter, req_ms));
                        cvar.notify_all();
                        let wait_start = Instant::now();
                        while g.completed_seek_seq < seek_seq_counter
                            && wait_start.elapsed() < Duration::from_millis(80)
                        {
                            let (ng, _) = match cvar.wait_timeout(g, Duration::from_millis(12)) {
                                Ok(res) => res,
                                Err(p) => p.into_inner(),
                            };
                            g = ng;
                        }
                    }
                }
                audio_clock_us.store(req_ms.saturating_mul(1000), Ordering::Release);
                clock_anchor_mono_us.store(mono_now_us(), Ordering::Release);
                record_preview_audio_state(&input_path, req_ms, is_playing, None);
                if was_playing {
                    let _ = client.Stop();
                    let _ = client.Reset();
                    was_playing = false;
                } else {
                    let _ = client.Reset();
                }
            }

            if !is_playing {
                _active_timer_guard = None;
                last_wake_instant = None;
                if was_playing {
                    let _ = client.Stop();
                    let _ = client.Reset();
                    was_playing = false;
                }
                if let Ok(mut g) = decode_shared.0.lock() {
                    g.is_playing = false;
                }
                let (w_lock, w_cvar) = &*wake_signal;
                if let Ok(guard) = w_lock.lock() {
                    if !stop_flag.load(Ordering::Acquire)
                        && !playing_flag.load(Ordering::Acquire)
                        && (target_seek_ms.load(Ordering::Acquire) & (1u64 << 62)) == 0
                    {
                        let _ = w_cvar.wait_timeout(guard, Duration::from_millis(250));
                    }
                }
                continue;
            }

            if _active_timer_guard.is_none() {
                _active_timer_guard = Some(crate::recorder::priority::TimerPeriodGuard::new(1));
            }
            let wake_now = Instant::now();
            if let Some(prev) = last_wake_instant.replace(wake_now) {
                let gap_us = wake_now.saturating_duration_since(prev).as_micros() as u64;
                let _ = AUDIO_METRIC_MAX_WAKE_GAP_US.fetch_max(gap_us, Ordering::AcqRel);
            }

            let mix_cfg = active_mix.lock().map(|g| g.clone()).unwrap_or_default();
            let cur_abs = abs_cursor as usize;

            let (padding_res, avail_to_write) = match client.GetCurrentPadding() {
                Ok(pad) => {
                    let avail = buf_frames.saturating_sub(pad) as usize;
                    let deficit = target_cushion_frames.saturating_sub(pad as usize);
                    (Ok(pad), avail.min(deficit))
                }
                Err(e) => (Err(e), 0),
            };

            let render_t0 = Instant::now();
            let (all_done, avail_end, wrote_frames) = {
                let (lock, cvar) = &*decode_shared;
                let mut g = match lock.lock() {
                    Ok(x) => x,
                    Err(p) => p.into_inner(),
                };
                let was_dec_playing = g.is_playing;
                g.cur_play_abs = cur_abs;
                g.is_playing = true;
                let stem_gains_changed = g.mix_cfg.stem_gains.len() != mix_cfg.stem_gains.len()
                    || g.mix_cfg.stem_gains.iter().any(|(k, &(en, gn))| {
                        mix_cfg
                            .stem_gains
                            .get(k)
                            .map_or(true, |&(en2, gn2)| en != en2 || (gn - gn2).abs() > 0.005)
                    });
                let mix_changed = stem_gains_changed
                    || g.mix_cfg.game_enabled != mix_cfg.game_enabled
                    || g.mix_cfg.discord_enabled != mix_cfg.discord_enabled
                    || g.mix_cfg.mic_enabled != mix_cfg.mic_enabled
                    || g.mix_cfg.other_enabled != mix_cfg.other_enabled
                    || (g.mix_cfg.game_gain - mix_cfg.game_gain).abs() > 0.005
                    || (g.mix_cfg.discord_gain - mix_cfg.discord_gain).abs() > 0.005
                    || (g.mix_cfg.mic_gain - mix_cfg.mic_gain).abs() > 0.005
                    || (g.mix_cfg.other_gain - mix_cfg.other_gain).abs() > 0.005;
                if mix_changed {
                    g.mix_cfg = mix_cfg.clone();
                    g.mix_gen = g.mix_gen.wrapping_add(1);
                }
                if mix_changed || !was_dec_playing {
                    cvar.notify_all();
                }

                let any_derived_from_master = g.stem_bufs.iter().any(|s| s.derive_from_master);
                let any_unusable_stem = g.stem_bufs.iter().any(|s| !s.usable);
                let use_stems = g.stem_streams_usable && !any_unusable_stem && !g.stem_bufs.is_empty();

                let (done, avail_e) = if use_stems {
                    let mut done = true;
                    let mut max_end = g.master_buf.end_abs();
                    let mut any_enabled = false;
                    for st in &g.stem_bufs {
                        let (en, gain) = st.resolve_gain(&mix_cfg);
                        if en && gain > 0.001 {
                            any_enabled = true;
                            if !st.buf.eof || (st.derive_from_master && !g.master_buf.eof) {
                                done = false;
                            }
                            max_end = max_end.max(st.buf.end_abs());
                        } else {
                            max_end = max_end.max(st.buf.end_abs());
                        }
                    }
                    if !any_enabled {
                        (false, cur_abs.saturating_add(48_000))
                    } else {
                        (done, max_end)
                    }
                } else {
                    (g.master_buf.eof, g.master_buf.end_abs())
                };

                if avail_e < cur_abs.saturating_add(12_000) && !done {
                    cvar.notify_all();
                }

                let mut wrote_cnt = 0usize;
                if let Ok(padding) = padding_res {
                    AUDIO_METRIC_RENDER_TICKS.fetch_add(1, Ordering::Relaxed);
                    let cushion_ms = ((padding as u64) * 1000) / (out_sample_rate.max(1) as u64);
                    if was_playing && cur_abs < avail_e {
                        let _ = AUDIO_METRIC_MIN_CUSHION_MS.fetch_min(cushion_ms, Ordering::AcqRel);
                        if padding == 0 {
                            AUDIO_METRIC_UNDERRUNS.fetch_add(1, Ordering::Relaxed);
                        } else if cushion_ms < 20 {
                            AUDIO_METRIC_LOW_CUSHION.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    if avail_to_write > 0 && !(done && cur_abs >= avail_e) {
                        let has_ready_samples = cur_abs < avail_e || mix_cfg.is_all_muted();
                        if let Ok(buf_ptr) = render.GetBuffer(avail_to_write as u32) {
                            for i in 0..avail_to_write {
                                let abs_idx =
                                    (abs_cursor + (i as f64) * step_per_out_frame) as usize;
                                let (l, r) = if !has_ready_samples || mix_cfg.is_all_muted() {
                                    (0.0f32, 0.0f32)
                                } else if use_stems {
                                    let mut acc_l = 0.0f32;
                                    let mut acc_r = 0.0f32;
                                    let mut non_derived_raw_l = 0.0f32;
                                    let mut non_derived_raw_r = 0.0f32;
                                    if any_derived_from_master {
                                        for entry in &g.stem_bufs {
                                            if !entry.derive_from_master {
                                                let (sl, sr) = entry.buf.get_abs(abs_idx);
                                                non_derived_raw_l += sl;
                                                non_derived_raw_r += sr;
                                            }
                                        }
                                    }
                                    for entry in &g.stem_bufs {
                                        let (en, gain) = entry.resolve_gain(&mix_cfg);
                                        if en && gain > 0.001 {
                                            let (sl, sr) = if entry.derive_from_master {
                                                let (ml, mr_s) = g.master_buf.get_abs(abs_idx);
                                                (ml - non_derived_raw_l, mr_s - non_derived_raw_r)
                                            } else {
                                                entry.buf.get_abs(abs_idx)
                                            };
                                            acc_l += sl * gain;
                                            acc_r += sr * gain;
                                        }
                                    }
                                    (acc_l.clamp(-1.0, 1.0), acc_r.clamp(-1.0, 1.0))
                                } else {
                                    let (en, single_gain) = mix_cfg.master_volume();
                                    if !en || single_gain <= 0.001 {
                                        (0.0f32, 0.0f32)
                                    } else {
                                        let s = g.master_buf.get_abs(abs_idx);
                                        (
                                            (s.0 * single_gain).clamp(-1.0, 1.0),
                                            (s.1 * single_gain).clamp(-1.0, 1.0),
                                        )
                                    }
                                };
                                match out_sample_kind {
                                    WasapiOutSampleKind::Pcm16 => {
                                        let out_s = std::slice::from_raw_parts_mut(
                                            buf_ptr as *mut i16,
                                            avail_to_write * out_channels,
                                        );
                                        let base = i * out_channels;
                                        out_s[base] = (l * 32767.0) as i16;
                                        if out_channels >= 2 {
                                            out_s[base + 1] = (r * 32767.0) as i16;
                                            for c_idx in 2..out_channels {
                                                out_s[base + c_idx] = 0;
                                            }
                                        }
                                    }
                                    WasapiOutSampleKind::Pcm24 => {
                                        let bytes_per_frame = out_channels * 3;
                                        let out_b = std::slice::from_raw_parts_mut(
                                            buf_ptr,
                                            avail_to_write * bytes_per_frame,
                                        );
                                        let base = i * bytes_per_frame;
                                        let li = (l * 8_388_607.0).round() as i32;
                                        let lb = li.to_le_bytes();
                                        out_b[base] = lb[0];
                                        out_b[base + 1] = lb[1];
                                        out_b[base + 2] = lb[2];
                                        if out_channels >= 2 {
                                            let ri = (r * 8_388_607.0).round() as i32;
                                            let rb = ri.to_le_bytes();
                                            out_b[base + 3] = rb[0];
                                            out_b[base + 4] = rb[1];
                                            out_b[base + 5] = rb[2];
                                            for b_idx in 6..bytes_per_frame {
                                                out_b[base + b_idx] = 0;
                                            }
                                        }
                                    }
                                    WasapiOutSampleKind::Pcm32 => {
                                        let out_s = std::slice::from_raw_parts_mut(
                                            buf_ptr as *mut i32,
                                            avail_to_write * out_channels,
                                        );
                                        let base = i * out_channels;
                                        out_s[base] = ((l as f64) * 2_147_483_647.0).round() as i32;
                                        if out_channels >= 2 {
                                            out_s[base + 1] =
                                                ((r as f64) * 2_147_483_647.0).round() as i32;
                                            for c_idx in 2..out_channels {
                                                out_s[base + c_idx] = 0;
                                            }
                                        }
                                    }
                                    WasapiOutSampleKind::Float32 => {
                                        let out_s = std::slice::from_raw_parts_mut(
                                            buf_ptr as *mut f32,
                                            avail_to_write * out_channels,
                                        );
                                        let base = i * out_channels;
                                        out_s[base] = l;
                                        if out_channels >= 2 {
                                            out_s[base + 1] = r;
                                            for c_idx in 2..out_channels {
                                                out_s[base + c_idx] = 0.0;
                                            }
                                        }
                                    }
                                }
                            }
                            let _ = render.ReleaseBuffer(avail_to_write as u32, 0);
                            if has_ready_samples {
                                abs_cursor += (avail_to_write as f64) * step_per_out_frame;
                            }
                            wrote_cnt = avail_to_write;
                        }
                    }
                }
                (done, avail_e, wrote_cnt)
            };

            let render_lock_us = render_t0.elapsed().as_micros() as u64;
            if render_lock_us > 0 {
                let _ = AUDIO_METRIC_MAX_DECODE_STALL_US.fetch_max(render_lock_us, Ordering::AcqRel);
            }

            if all_done && avail_end == 0 {
                if was_playing {
                    let _ = client.Stop();
                    let _ = client.Reset();
                    was_playing = false;
                }
                report_error("Clip has no decodable audio stream".to_string());
                playing_flag.store(false, Ordering::Release);
                break;
            }

            if all_done && cur_abs >= avail_end {
                if was_playing {
                    let _ = client.Stop();
                    let _ = client.Reset();
                    was_playing = false;
                }
                playing_flag.store(false, Ordering::Release);
                record_preview_audio_state(&input_path, (cur_abs as u64) / 48, false, None);
                if let Some(ref tmr) = high_res_timer {
                    tmr.sleep_us(20_000);
                } else {
                    std::thread::sleep(Duration::from_millis(20));
                }
                continue;
            }

            if let Ok(padding) = padding_res {
                let buffered_out_frames = (padding as usize).saturating_add(wrote_frames);
                let audible_sample_fp =
                    (abs_cursor - (buffered_out_frames as f64) * step_per_out_frame).max(0.0);
                let now_clock_us = ((audible_sample_fp * 1_000_000.0) / 48_000.0) as u64;
                audio_clock_us.store(now_clock_us, Ordering::Release);
                clock_anchor_mono_us.store(mono_now_us(), Ordering::Release);
                if last_state_report.elapsed() >= Duration::from_millis(50) {
                    last_state_report = Instant::now();
                    record_preview_audio_state(
                        &input_path,
                        (now_clock_us + 500) / 1000,
                        true,
                        None,
                    );
                }
            }

            if !was_playing {
                let _ = client.Start();
                was_playing = true;
            }
            if let Some(ref tmr) = high_res_timer {
                tmr.sleep_us(5_000);
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        if was_playing {
            let _ = client.Stop();
        }
        if let Ok(mut g) = decode_shared.0.lock() {
            g.decoder_stop = true;
        }
        decode_shared.1.notify_all();
        if let Some(h) = dec_handle {
            let _ = h.join();
        }
    })();
    if coinit_ok {
        unsafe {
            CoUninitialize();
        }
    }
}

pub(crate) const RING_QUEUE_CAPACITY: usize = 6;
pub(crate) const MIN_BUFFER_FRAMES_FOR_START: usize = 2;

#[derive(Clone, Copy, Debug, Default)]
pub struct AudioPlaybackMetricsSnapshot {
    pub render_ticks: u64,
    pub underruns: u64,
    pub low_cushion_ticks: u64,
    pub min_cushion_ms: u64,
    pub max_wake_gap_us: u64,
    pub max_decode_stall_us: u64,
}

static AUDIO_METRIC_RENDER_TICKS: AtomicU64 = AtomicU64::new(0);
static AUDIO_METRIC_UNDERRUNS: AtomicU64 = AtomicU64::new(0);
static AUDIO_METRIC_LOW_CUSHION: AtomicU64 = AtomicU64::new(0);
static AUDIO_METRIC_MIN_CUSHION_MS: AtomicU64 = AtomicU64::new(u64::MAX);
static AUDIO_METRIC_MAX_WAKE_GAP_US: AtomicU64 = AtomicU64::new(0);
static AUDIO_METRIC_MAX_DECODE_STALL_US: AtomicU64 = AtomicU64::new(0);

pub fn reset_audio_playback_metrics() {
    AUDIO_METRIC_RENDER_TICKS.store(0, Ordering::Release);
    AUDIO_METRIC_UNDERRUNS.store(0, Ordering::Release);
    AUDIO_METRIC_LOW_CUSHION.store(0, Ordering::Release);
    AUDIO_METRIC_MIN_CUSHION_MS.store(u64::MAX, Ordering::Release);
    AUDIO_METRIC_MAX_WAKE_GAP_US.store(0, Ordering::Release);
    AUDIO_METRIC_MAX_DECODE_STALL_US.store(0, Ordering::Release);
}

pub fn audio_playback_metrics_snapshot() -> AudioPlaybackMetricsSnapshot {
    let min_ms = AUDIO_METRIC_MIN_CUSHION_MS.load(Ordering::Acquire);
    AudioPlaybackMetricsSnapshot {
        render_ticks: AUDIO_METRIC_RENDER_TICKS.load(Ordering::Acquire),
        underruns: AUDIO_METRIC_UNDERRUNS.load(Ordering::Acquire),
        low_cushion_ticks: AUDIO_METRIC_LOW_CUSHION.load(Ordering::Acquire),
        min_cushion_ms: if min_ms == u64::MAX { 0 } else { min_ms },
        max_wake_gap_us: AUDIO_METRIC_MAX_WAKE_GAP_US.load(Ordering::Acquire),
        max_decode_stall_us: AUDIO_METRIC_MAX_DECODE_STALL_US.load(Ordering::Acquire),
    }
}

#[cfg(test)]
mod bench_tests {
    use super::*;

    #[test]
    fn test_audio_preview_low_latency_buffer_constants() {
        assert_eq!(RING_QUEUE_CAPACITY, 6);
        assert_eq!(MIN_BUFFER_FRAMES_FOR_START, 2);
        #[cfg(windows)]
        {
            let mut buf = PcmBuf {
                start_abs: 100,
                pcm: vec![(0.25, -0.25); 480],
                eof: false,
            };
            assert_eq!(buf.end_abs(), 580);
            assert_eq!(buf.get_abs(99), (0.0, 0.0));
            assert_eq!(buf.get_abs(100), (0.25, -0.25));
            buf.trim_before(200);
            assert_eq!(buf.start_abs, 200);
            assert_eq!(buf.end_abs(), 580);
        }
    }

    #[test]
    #[ignore = "benchmark"]
    fn bench_audio_preview_playback_metrics() {
        let mut path = PathBuf::from(r"D:\clotch_trailer_v3.mp4");
        if !path.is_file() {
            path = PathBuf::from(r"C:\Users\eyuri\clotch_trailer_v3.mp4");
        }
        assert!(path.is_file(), "sample mp4 required for audio benchmark");
        let meta = crate::editor::probe_clip_lightweight(&path).expect("probe clip");
        let tracks: Vec<_> = meta
            .audio_tracks
            .into_iter()
            .map(|t| (t, Vec::new()))
            .collect();

        let stop_load = Arc::new(AtomicBool::new(false));
        let mut workers = Vec::new();
        for idx in 0..4 {
            let sl = Arc::clone(&stop_load);
            workers.push(
                std::thread::Builder::new()
                    .name(format!("clotch-bench-audio-{idx}"))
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

        reset_audio_playback_metrics();
        let player = PreviewAudioPlayer::spawn(path, tracks).expect("spawn player");
        player.set_playing(true, Some(0));
        std::thread::sleep(Duration::from_millis(1800));
        let snap = audio_playback_metrics_snapshot();
        player.stop_nonblocking();
        drop(player);
        stop_load.store(true, Ordering::Release);
        for w in workers {
            let _ = w.join();
        }
        println!(
            "AUDIO_METRICS: ticks={} underruns={} low_cushion_ticks={} min_cushion_ms={} max_wake_gap_us={} max_decode_stall_us={}",
            snap.render_ticks,
            snap.underruns,
            snap.low_cushion_ticks,
            snap.min_cushion_ms,
            snap.max_wake_gap_us,
            snap.max_decode_stall_us
        );
        assert!(snap.render_ticks > 0);
    }
}

