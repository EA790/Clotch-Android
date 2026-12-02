#![allow(dead_code, unused_imports, non_camel_case_types, non_snake_case)]
use super::super::{
    fill_gap, group_process_sessions, is_forbidden_stem_capture_root,
    is_known_priority_stem_app, is_process_loopback_build_supported,
    query_windows_build_number, record_stem_failure_reason, soft_limit_sample,
    AudioInputDeviceInfo, DiscoveredStemGroup, DynamicStemChunk, ProcessLoopbackError,
    GLOBAL_STEM_MEMORY_BYTES, MAX_DYNAMIC_APP_STEMS,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::{Interface, GUID};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::{
    eCapture, eCommunications, eConsole, eRender, EDataFlow, IAudioCaptureClient,
    IAudioClient, IAudioRenderClient, IAudioSessionControl, IAudioSessionControl2,
    IAudioSessionEnumerator, IAudioSessionManager2, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT,
    PROCESS_QUERY_LIMITED_INFORMATION,
};


use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SampleEncoding {
    Float32,
    Pcm16,
    Pcm24,
    Pcm32,
}

pub(crate) struct NativeMixFormat {
    pub(crate) channels: usize,
    pub(crate) sample_rate: u32,
    pub(crate) block_align: usize,
    pub(crate) encoding: SampleEncoding,
    pub(crate) channel_weights: Vec<(f32, f32)>,
}

pub(crate) struct LinearStereoResampler {
    pub(crate) src_rate: u32,
    pub(crate) dst_rate: u32,
    pub(crate) frac_pos: f64,
    pub(crate) last_frame: Option<(f32, f32)>,
}

impl LinearStereoResampler {
    pub(crate) fn new(src_rate: u32, dst_rate: u32) -> Self {
        Self {
            src_rate: src_rate.max(8_000),
            dst_rate: dst_rate.max(8_000),
            frac_pos: 0.0,
            last_frame: None,
        }
    }

    pub(crate) fn process(&mut self, input: &[(f32, f32)], out: &mut Vec<(f32, f32)>) {
        if input.is_empty() {
            return;
        }
        if self.src_rate == self.dst_rate {
            out.extend_from_slice(input);
            self.last_frame = input.last().copied();
            return;
        }

        let step = self.src_rate as f64 / self.dst_rate as f64;
        let prev = self.last_frame.unwrap_or(input[0]);

        while self.frac_pos < input.len() as f64 {
            let idx_f = self.frac_pos.floor();
            let frac = (self.frac_pos - idx_f) as f32;
            let idx = idx_f as isize;

            let (s0, s1) = if idx < 0 {
                (prev, input[0])
            } else {
                let u = idx as usize;
                let a = input[u];
                let b = if u + 1 < input.len() {
                    input[u + 1]
                } else {
                    a
                };
                (a, b)
            };

            let l = (s0.0 + (s1.0 - s0.0) * frac).clamp(-1.0, 1.0);
            let r = (s0.1 + (s1.1 - s0.1) * frac).clamp(-1.0, 1.0);
            out.push((l, r));
            self.frac_pos += step;
        }

        self.frac_pos -= input.len() as f64;
        if self.frac_pos < 0.0 {
            self.frac_pos = 0.0;
        }
        self.last_frame = input.last().copied();
    }
}

pub(crate) fn ensure_coinit() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

pub(crate) fn create_enumerator() -> Result<IMMDeviceEnumerator, String> {
    unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| format!("CoCreateInstance IMMDeviceEnumerator failed: {e}"))
    }
}

pub(crate) fn get_default_device(
    enumerator: &IMMDeviceEnumerator,
    flow: EDataFlow,
) -> Result<IMMDevice, String> {
    unsafe {
        enumerator
            .GetDefaultAudioEndpoint(flow, eConsole)
            .or_else(|_| enumerator.GetDefaultAudioEndpoint(flow, eCommunications))
            .map_err(|e| format!("GetDefaultAudioEndpoint failed: {e}"))
    }
}

pub(crate) fn speaker_bit_weight(bit: u32) -> (f32, f32) {
    match bit {
        0x0000_0001 => (1.0, 0.0),
        0x0000_0002 => (0.0, 1.0),
        0x0000_0004 => (0.70710677, 0.70710677),
        0x0000_0008 => (0.0, 0.0),
        0x0000_0010 => (0.70710677, 0.0),
        0x0000_0020 => (0.0, 0.70710677),
        0x0000_0040 => (0.85, 0.15),
        0x0000_0080 => (0.15, 0.85),
        0x0000_0100 => (0.5, 0.5),
        0x0000_0200 => (0.70710677, 0.0),
        0x0000_0400 => (0.0, 0.70710677),
        0x0000_1000 => (0.70710677, 0.0),
        0x0000_2000 => (0.5, 0.5),
        0x0000_4000 => (0.0, 0.70710677),
        _ => (0.5, 0.5),
    }
}

pub(crate) fn normalize_channel_weights(mut weights: Vec<(f32, f32)>) -> Vec<(f32, f32)> {
    if weights.len() <= 2 {
        return weights;
    }
    let sum_l: f32 = weights.iter().map(|w| w.0.abs()).sum();
    let sum_r: f32 = weights.iter().map(|w| w.1.abs()).sum();
    let max_sum = sum_l.max(sum_r);
    if max_sum > 1.0 {
        let inv = 1.0 / max_sum;
        for w in &mut weights {
            w.0 *= inv;
            w.1 *= inv;
        }
    }
    weights
}

pub(crate) fn default_channel_weights(channels: usize) -> Vec<(f32, f32)> {
    let raw = match channels {
        0 | 1 => vec![(1.0, 1.0)],
        2 => vec![(1.0, 0.0), (0.0, 1.0)],
        3 => vec![(1.0, 0.0), (0.0, 1.0), (0.70710677, 0.70710677)],
        4 => vec![
            (1.0, 0.0),
            (0.0, 1.0),
            (0.70710677, 0.0),
            (0.0, 0.70710677),
        ],
        5 => vec![
            (1.0, 0.0),
            (0.0, 1.0),
            (0.70710677, 0.70710677),
            (0.70710677, 0.0),
            (0.0, 0.70710677),
        ],
        6 => vec![
            (1.0, 0.0),
            (0.0, 1.0),
            (0.70710677, 0.70710677),
            (0.0, 0.0),
            (0.70710677, 0.0),
            (0.0, 0.70710677),
        ],
        7 => vec![
            (1.0, 0.0),
            (0.0, 1.0),
            (0.70710677, 0.70710677),
            (0.0, 0.0),
            (0.70710677, 0.0),
            (0.0, 0.70710677),
            (0.5, 0.5),
        ],
        _ => {
            let base = [
                (1.0, 0.0),
                (0.0, 1.0),
                (0.70710677, 0.70710677),
                (0.0, 0.0),
                (0.70710677, 0.0),
                (0.0, 0.70710677),
                (0.70710677, 0.0),
                (0.0, 0.70710677),
            ];
            (0..channels)
                .map(|i| {
                    if i < base.len() {
                        base[i]
                    } else if i % 2 == 0 {
                        (0.5, 0.0)
                    } else {
                        (0.0, 0.5)
                    }
                })
                .collect()
        }
    };
    normalize_channel_weights(raw)
}

pub(crate) fn build_channel_weights(channels: usize, mask: u32) -> Vec<(f32, f32)> {
    if channels <= 2 || mask == 0 {
        return default_channel_weights(channels);
    }
    let mut weights = Vec::with_capacity(channels);
    for bit_idx in 0..18u32 {
        let bit = 1u32 << bit_idx;
        if (mask & bit) != 0 {
            weights.push(speaker_bit_weight(bit));
            if weights.len() == channels {
                break;
            }
        }
    }
    if weights.len() < channels {
        let fallback = default_channel_weights(channels);
        for i in weights.len()..channels {
            weights.push(fallback[i]);
        }
    }
    normalize_channel_weights(weights)
}

pub(crate) unsafe fn parse_mix_format(wf_ptr: *const WAVEFORMATEX) -> Result<NativeMixFormat, String> {
    if wf_ptr.is_null() {
        return Err(super::super::AudioFormatError::NullPointer.to_string());
    }
    let wf = unsafe { wf_ptr.read_unaligned() };
    let total_len = 18usize.saturating_add(wf.cbSize as usize);
    let bytes = unsafe { std::slice::from_raw_parts(wf_ptr as *const u8, total_len) };
    let (kind, ch_u16, sample_rate, block_align_u16, mask) =
        super::super::parse_wave_format_bytes(bytes).map_err(|e| e.to_string())?;
    let channels = ch_u16 as usize;
    let block_align = block_align_u16 as usize;
    let encoding = match kind {
        super::super::SampleFormatKind::Pcm16 => SampleEncoding::Pcm16,
        super::super::SampleFormatKind::Pcm24 => SampleEncoding::Pcm24,
        super::super::SampleFormatKind::Pcm32 => SampleEncoding::Pcm32,
        super::super::SampleFormatKind::Float32 => SampleEncoding::Float32,
    };
    let channel_weights = build_channel_weights(channels, mask);
    Ok(NativeMixFormat {
        channels,
        sample_rate,
        block_align,
        encoding,
        channel_weights,
    })
}

pub(crate) struct SilentLoopbackKeepAlive {
    pub(crate) client: IAudioClient,
    pub(crate) render: IAudioRenderClient,
    pub(crate) buffer_frames: u32,
}

impl SilentLoopbackKeepAlive {
    pub(crate) fn new(device: &IMMDevice) -> Option<Self> {
        unsafe {
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None).ok()?;
            let wf_ptr = client.GetMixFormat().ok()?;
            let raw = wf_ptr as *const u8;
            let block_align =
                (u16::from_le_bytes([*raw.add(12), *raw.add(13)]) as usize).max(4);
            let init_ok = client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    0,
                    KEEPALIVE_BUFFER_TIME_100NS,
                    0,
                    wf_ptr,
                    None,
                )
                .is_ok();
            CoTaskMemFree(Some(wf_ptr as *const c_void));
            if !init_ok {
                return None;
            }
            let buffer_frames = client.GetBufferSize().ok()?;
            if buffer_frames == 0 {
                return None;
            }
            let render: IAudioRenderClient = client.GetService().ok()?;
            if let Ok(buf_ptr) = render.GetBuffer(buffer_frames) {
                if !buf_ptr.is_null() {
                    std::ptr::write_bytes(
                        buf_ptr,
                        0,
                        (buffer_frames as usize).saturating_mul(block_align),
                    );
                }
                let _ = render.ReleaseBuffer(buffer_frames, AUDCLNT_BUFFERFLAGS_SILENT_BITS);
            }
            client.Start().ok()?;
            Some(Self {
                client,
                render,
                buffer_frames,
            })
        }
    }

    pub(crate) fn top_up(&mut self) {
        unsafe {
            if let Ok(padding) = self.client.GetCurrentPadding() {
                let avail = self.buffer_frames.saturating_sub(padding);
                if avail >= self.buffer_frames / 2 && avail > 0 {
                    if let Ok(_buf_ptr) = self.render.GetBuffer(avail) {
                        let _ =
                            self.render.ReleaseBuffer(avail, AUDCLNT_BUFFERFLAGS_SILENT_BITS);
                    }
                }
            }
        }
    }
}

impl Drop for SilentLoopbackKeepAlive {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

pub(crate) fn open_capture_client(
    device: &IMMDevice,
    loopback: bool,
) -> Result<(IAudioClient, IAudioCaptureClient, NativeMixFormat), String> {
    unsafe {
        let base_flags = if loopback {
            AUDCLNT_STREAMFLAGS_LOOPBACK
        } else {
            0
        };

        let target_wf = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_IEEE_FLOAT_TAG,
            nChannels: 2,
            nSamplesPerSec: TARGET_SAMPLE_RATE,
            nAvgBytesPerSec: TARGET_SAMPLE_RATE * 8,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        const AUDCLNT_STREAMFLAGS_EVENTCALLBACK_BITS: u32 = 0x0004_0000;
        let autoconvert_flags = base_flags
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM_BITS
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY_BITS;
        let event_flags = if !loopback {
            autoconvert_flags | AUDCLNT_STREAMFLAGS_EVENTCALLBACK_BITS
        } else {
            autoconvert_flags
        };

        for dur_100ns in [SHARED_BUFFER_TIME_100NS, FALLBACK_BUFFER_TIME_100NS] {
            if let Ok(auto_client) = device.Activate::<IAudioClient>(CLSCTX_ALL, None) {
                let mut init_ok = auto_client
                    .Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        event_flags,
                        dur_100ns,
                        0,
                        &target_wf,
                        None,
                    )
                    .is_ok();
                if init_ok && (event_flags & AUDCLNT_STREAMFLAGS_EVENTCALLBACK_BITS) != 0 {
                    if let Ok(ev_handle) = windows::Win32::System::Threading::CreateEventW(
                        None,
                        false,
                        false,
                        None,
                    ) {
                        if auto_client.SetEventHandle(ev_handle).is_err() {
                            let _ = windows::Win32::Foundation::CloseHandle(ev_handle);
                            init_ok = false;
                        }
                    } else {
                        init_ok = false;
                    }
                }
                if !init_ok {
                    init_ok = auto_client
                        .Initialize(
                            AUDCLNT_SHAREMODE_SHARED,
                            autoconvert_flags,
                            dur_100ns,
                            0,
                            &target_wf,
                            None,
                        )
                        .is_ok();
                }
                if init_ok {
                    if let Ok(capture_client) = auto_client.GetService::<IAudioCaptureClient>() {
                        if auto_client.Start().is_ok() {
                            return Ok((
                                auto_client,
                                capture_client,
                                NativeMixFormat {
                                    channels: 2,
                                    sample_rate: TARGET_SAMPLE_RATE,
                                    block_align: 8,
                                    encoding: SampleEncoding::Float32,
                                    channel_weights: vec![(1.0, 0.0), (0.0, 1.0)],
                                },
                            ));
                        }
                    }
                }
            }
        }

        let mut audio_client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("IMMDevice::Activate failed: {e}"))?;

        let mix_ptr = audio_client
            .GetMixFormat()
            .map_err(|e| format!("IAudioClient::GetMixFormat failed: {e}"))?;

        let parsed_res = parse_mix_format(mix_ptr);

        let mut init_res = audio_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            base_flags,
            SHARED_BUFFER_TIME_100NS,
            0,
            mix_ptr,
            None,
        );
        if init_res.is_err() {
            if let Ok(fresh_client) = device.Activate::<IAudioClient>(CLSCTX_ALL, None) {
                audio_client = fresh_client;
            }
            init_res = audio_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                base_flags,
                FALLBACK_BUFFER_TIME_100NS,
                0,
                mix_ptr,
                None,
            );
        }

        CoTaskMemFree(Some(mix_ptr as *const c_void));

        init_res.map_err(|e| format!("IAudioClient::Initialize failed: {e}"))?;
        let mix_format = parsed_res?;

        let capture_client: IAudioCaptureClient = audio_client
            .GetService()
            .map_err(|e| format!("GetService IAudioCaptureClient failed: {e}"))?;

        audio_client
            .Start()
            .map_err(|e| format!("IAudioClient::Start failed: {e}"))?;

        Ok((audio_client, capture_client, mix_format))
    }
}

#[inline]
pub(crate) unsafe fn decode_channel_sample(
    frame_ptr: *const u8,
    ch: usize,
    encoding: SampleEncoding,
) -> f32 {
    match encoding {
        SampleEncoding::Float32 => {
            let p = unsafe { (frame_ptr as *const f32).add(ch) };
            let v = unsafe { p.read_unaligned() };
            if v.is_finite() {
                v
            } else {
                0.0
            }
        }
        SampleEncoding::Pcm16 => {
            let p = unsafe { (frame_ptr as *const i16).add(ch) };
            let v = unsafe { p.read_unaligned() };
            (v as f32) / 32768.0
        }
        SampleEncoding::Pcm24 => {
            let p = unsafe { frame_ptr.add(ch * 3) };
            let b0 = unsafe { *p } as i32;
            let b1 = (unsafe { *p.add(1) } as i32) << 8;
            let b2 = (unsafe { *p.add(2) } as i8 as i32) << 16;
            let val = b0 | b1 | b2;
            (val as f32) / 8_388_608.0
        }
        SampleEncoding::Pcm32 => {
            let p = unsafe { (frame_ptr as *const i32).add(ch) };
            let v = unsafe { p.read_unaligned() };
            (v as f64 / 2_147_483_648.0) as f32
        }
    }
}

pub(crate) fn read_capture(
    capture_client: &IAudioCaptureClient,
    mix_format: &NativeMixFormat,
    resampler: &mut LinearStereoResampler,
    scratch_native: &mut Vec<(f32, f32)>,
    last_qpc_100ns: &mut Option<u64>,
) -> Result<Vec<(f32, f32)>, String> {
    scratch_native.clear();
    unsafe {
        loop {
            let packet_len = match capture_client.GetNextPacketSize() {
                Ok(n) => n,
                Err(e) => {
                    return Err(format!("GetNextPacketSize failed: {e}"));
                }
            };
            if packet_len == 0 {
                break;
            }
            let mut pdata: *mut u8 = std::ptr::null_mut();
            let mut frames_available: u32 = 0;
            let mut flags: u32 = 0;
            let mut dev_pos: u64 = 0;
            let mut qpc_pos_100ns: u64 = 0;
            let hr = capture_client.GetBuffer(
                &mut pdata,
                &mut frames_available,
                &mut flags,
                Some(&mut dev_pos),
                Some(&mut qpc_pos_100ns),
            );
            if let Err(e) = hr {
                return Err(format!("GetBuffer failed: {:#010x}", e.code().0 as u32));
            }
            if frames_available == 0 {
                let _ = capture_client.ReleaseBuffer(0);
                break;
            }
            if qpc_pos_100ns > 0 {
                if let Some(prev_qpc) = *last_qpc_100ns {
                    let expected_step_100ns = ((frames_available as u64) * 10_000_000)
                        / (mix_format.sample_rate.max(8_000) as u64);
                    if (flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY_BITS) != 0
                        && qpc_pos_100ns > prev_qpc + expected_step_100ns + 150_000
                    {
                        let gap_100ns = (qpc_pos_100ns - prev_qpc).saturating_sub(expected_step_100ns);
                        let missing_native = (((gap_100ns as u128)
                            * (mix_format.sample_rate.max(8_000) as u128))
                            / 10_000_000u128)
                            .min((mix_format.sample_rate as u128) / 2)
                            as usize;
                        if missing_native > 0 {
                            scratch_native.extend(
                                std::iter::repeat((0.0f32, 0.0f32)).take(missing_native),
                            );
                        }
                    }
                }
                let pkt_dur_100ns = ((frames_available as u64) * 10_000_000)
                    / (mix_format.sample_rate.max(8_000) as u64);
                *last_qpc_100ns = Some(qpc_pos_100ns.saturating_add(pkt_dur_100ns));
            }

            let frames = frames_available as usize;
            let is_silent = (flags & AUDCLNT_BUFFERFLAGS_SILENT_BITS) != 0 || pdata.is_null();

            if is_silent {
                scratch_native.extend(std::iter::repeat((0.0f32, 0.0f32)).take(frames));
            } else {
                let ch_count = mix_format.channels;
                let stride_bytes = mix_format.block_align;
                let weights = &mix_format.channel_weights;
                let enc = mix_format.encoding;

                if ch_count == 2 && enc == SampleEncoding::Float32 && stride_bytes == 8 {
                    let slice =
                        std::slice::from_raw_parts(pdata as *const f32, frames * 2);
                    for pair in slice.chunks_exact(2) {
                        let l = if pair[0].is_finite() {
                            pair[0].clamp(-1.0, 1.0)
                        } else {
                            0.0
                        };
                        let r = if pair[1].is_finite() {
                            pair[1].clamp(-1.0, 1.0)
                        } else {
                            0.0
                        };
                        scratch_native.push((l, r));
                    }
                } else if ch_count == 1
                    && enc == SampleEncoding::Float32
                    && stride_bytes == 4
                {
                    let slice = std::slice::from_raw_parts(pdata as *const f32, frames);
                    for &m in slice {
                        let v = if m.is_finite() {
                            m.clamp(-1.0, 1.0)
                        } else {
                            0.0
                        };
                        scratch_native.push((v, v));
                    }
                } else {
                    for f_idx in 0..frames {
                        let frame_ptr = pdata.add(f_idx * stride_bytes);
                        let mut left = 0.0f32;
                        let mut right = 0.0f32;
                        for (ch, &(wl, wr)) in weights.iter().enumerate().take(ch_count) {
                            let s = decode_channel_sample(frame_ptr, ch, enc);
                            left += s * wl;
                            right += s * wr;
                        }
                        scratch_native.push((left.clamp(-1.0, 1.0), right.clamp(-1.0, 1.0)));
                    }
                }
            }

            capture_client
                .ReleaseBuffer(frames_available)
                .map_err(|e| format!("ReleaseBuffer failed: {e}"))?;
        }
    }

    let mut out_48k = Vec::with_capacity(scratch_native.len());
    resampler.process(scratch_native, &mut out_48k);
    Ok(out_48k)
}

pub struct SystemAudioCapture {
    _client: IAudioClient,
    keepalive: Option<SilentLoopbackKeepAlive>,
    capture_client: IAudioCaptureClient,
    mix_format: NativeMixFormat,
    resampler: LinearStereoResampler,
    scratch: Vec<(f32, f32)>,
    last_qpc_100ns: Option<u64>,
    device_id: String,
}

unsafe impl Send for SystemAudioCapture {}

impl Drop for SystemAudioCapture {
    fn drop(&mut self) {
        unsafe {
            let _ = self._client.Stop();
        }
    }
}

impl SystemAudioCapture {
    pub fn new() -> Result<Self, String> {
        ensure_coinit();
        let enumerator = create_enumerator()?;
        let device = get_default_device(&enumerator, eRender)?;
        let device_id = get_device_id(&device).unwrap_or_default();
        let keepalive = SilentLoopbackKeepAlive::new(&device);
        let (client, capture_client, mix_format) = open_capture_client(&device, true)?;
        let resampler =
            LinearStereoResampler::new(mix_format.sample_rate, TARGET_SAMPLE_RATE);
        Ok(Self {
            _client: client,
            keepalive,
            capture_client,
            mix_format,
            resampler,
            scratch: Vec::with_capacity(2048),
            last_qpc_100ns: None,
            device_id,
        })
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    pub fn read_frames(&mut self) -> Result<Vec<(f32, f32)>, String> {
        if let Some(ref mut ka) = self.keepalive {
            ka.top_up();
        }
        read_capture(
            &self.capture_client,
            &self.mix_format,
            &mut self.resampler,
            &mut self.scratch,
            &mut self.last_qpc_100ns,
        )
    }
}

pub struct CommsAudioCapture {
    _client: IAudioClient,
    capture_client: IAudioCaptureClient,
    mix_format: NativeMixFormat,
    resampler: LinearStereoResampler,
    scratch: Vec<(f32, f32)>,
    last_qpc_100ns: Option<u64>,
}

unsafe impl Send for CommsAudioCapture {}

impl Drop for CommsAudioCapture {
    fn drop(&mut self) {
        unsafe {
            let _ = self._client.Stop();
        }
    }
}

impl CommsAudioCapture {
    pub fn new_if_distinct() -> Option<Self> {
        ensure_coinit();
        let enumerator = create_enumerator().ok()?;
        let console_dev = unsafe {
            enumerator.GetDefaultAudioEndpoint(eRender, eConsole).ok()?
        };
        let comms_dev = unsafe {
            enumerator
                .GetDefaultAudioEndpoint(eRender, eCommunications)
                .ok()?
        };
        let console_id = get_device_id(&console_dev)?;
        let comms_id = get_device_id(&comms_dev)?;
        if !super::super::should_open_communications_endpoint(&console_id, &comms_id) {
            return None;
        }
        let (client, capture_client, mix_format) =
            open_capture_client(&comms_dev, true).ok()?;
        let resampler =
            LinearStereoResampler::new(mix_format.sample_rate, TARGET_SAMPLE_RATE);
        Some(Self {
            _client: client,
            capture_client,
            mix_format,
            resampler,
            scratch: Vec::with_capacity(2048),
            last_qpc_100ns: None,
        })
    }

    pub fn read_frames(&mut self) -> Result<Vec<(f32, f32)>, String> {
        read_capture(
            &self.capture_client,
            &self.mix_format,
            &mut self.resampler,
            &mut self.scratch,
            &mut self.last_qpc_100ns,
        )
    }
}

pub struct MicAudioCapture {
    _client: IAudioClient,
    capture_client: IAudioCaptureClient,
    mix_format: NativeMixFormat,
    resampler: LinearStereoResampler,
    scratch: Vec<(f32, f32)>,
    last_qpc_100ns: Option<u64>,
    device_id: String,
    device_name: String,
}

unsafe impl Send for MicAudioCapture {}

impl Drop for MicAudioCapture {
    fn drop(&mut self) {
        unsafe {
            let _ = self._client.Stop();
        }
    }
}

impl MicAudioCapture {
    pub fn new() -> Result<Self, String> {
        Self::new_with_device(None)
    }

    pub fn new_with_device(selector: Option<&str>) -> Result<Self, String> {
        ensure_coinit();
        let enumerator = create_enumerator()?;
        let clean_sel = selector
            .map(|s| s.trim())
            .filter(|s| {
                !s.is_empty()
                    && !s.eq_ignore_ascii_case("default")
                    && !s.eq_ignore_ascii_case("auto")
                    && !s.eq_ignore_ascii_case("system")
            });

        let mut chosen_device: Option<IMMDevice> = None;
        if let Some(sel) = clean_sel {
            let available = list_input_devices();
            let sel_lower = sel.to_lowercase();
            let matched = available
                .iter()
                .find(|d| {
                    d.id.eq_ignore_ascii_case(sel) || d.name.eq_ignore_ascii_case(sel)
                })
                .or_else(|| {
                    sel.parse::<usize>()
                        .ok()
                        .and_then(|idx| available.get(idx))
                })
                .or_else(|| {
                    available
                        .iter()
                        .find(|d| d.name.to_lowercase().contains(&sel_lower))
                });
            if let Some(info) = matched {
                chosen_device = open_device_by_id(&enumerator, &info.id).ok();
            }
        }

        let is_loopback_capture_name = |name: &str| -> bool {
            let low = name.to_lowercase();
            low.contains("stereo mix")
                || low.contains("what u hear")
                || low.contains("wave out")
                || low.contains("loopback")
                || low.contains("mixage")
                || low.contains("stereomix")
        };
        let device = match chosen_device {
            Some(d) => d,
            None => {
                let def = get_default_device(&enumerator, eCapture)?;
                let def_name = get_device_friendly_name(&def).unwrap_or_default();
                if is_loopback_capture_name(&def_name) {
                    let available = list_input_devices();
                    if let Some(real_mic) = available
                        .iter()
                        .find(|d| !is_loopback_capture_name(&d.name))
                        .and_then(|d| open_device_by_id(&enumerator, &d.id).ok())
                    {
                        real_mic
                    } else {
                        def
                    }
                } else {
                    def
                }
            }
        };
        let device_id =
            get_device_id(&device).unwrap_or_else(|| "default".to_string());
        let device_name = get_device_friendly_name(&device)
            .unwrap_or_else(|| "System Default Microphone".to_string());
        crate::recorder::diag::log_line(
            "AUDIO_MIC",
            &format!("opened mic device='{device_name}' id='{device_id}'"),
        );

        let (client, capture_client, mix_format) = open_capture_client(&device, false)?;
        let resampler =
            LinearStereoResampler::new(mix_format.sample_rate, TARGET_SAMPLE_RATE);
        Ok(Self {
            _client: client,
            capture_client,
            mix_format,
            resampler,
            scratch: Vec::with_capacity(2048),
            last_qpc_100ns: None,
            device_id,
            device_name,
        })
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub fn read_frames(&mut self) -> Result<Vec<(f32, f32)>, String> {
        read_capture(
            &self.capture_client,
            &self.mix_format,
            &mut self.resampler,
            &mut self.scratch,
            &mut self.last_qpc_100ns,
        )
    }
}
