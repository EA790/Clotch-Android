use crate::recorder::engine::buffer::{
    alloc_pooled_bytes, CompressedPacket, PacketKind, RingBuffer,
};
use crate::recorder::engine::encoder::{split_annex_b, CodecContextInfo};
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};
use windows::core::{Interface, GUID};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Asynchronous, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    ID3D11Query, ID3D11Resource, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_QUERY_DESC,
    D3D11_QUERY_EVENT, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter1, IDXGIDevice};
use windows::Win32::Media::MediaFoundation::{
    ICodecAPI, IMFActivate, IMFAttributes, IMFDXGIDeviceManager, IMFMediaBuffer,
    IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform, MFCreateAttributes,
    MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFTEnumEx, MFMediaType_Video, MFNominalRange_16_235,
    MFSampleExtension_CleanPoint, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG,
    MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_FLAG_SYNCMFT, MFT_ENUM_FLAG_TRANSCODE_ONLY, MFT_ENUM_HARDWARE_URL_Attribute,
    MFT_ENUM_HARDWARE_VENDOR_ID_Attribute, MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MF_EVENT_FLAG_NO_WAIT,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_AVG_BITRATE,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MAX_KEYFRAME_SPACING, MF_MT_MPEG2_PROFILE, MF_MT_MPEG_SEQUENCE_HEADER,
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK,
};
use windows::Win32::System::Com::CoTaskMemFree;

use super::{DxgiDuplicator, GpuColorConverter};

pub(crate) const VENDOR_NVIDIA: u32 = 0x10DE;
pub(crate) const VENDOR_AMD: u32 = 0x1002;
pub(crate) const VENDOR_INTEL: u32 = 0x8086;

const GPU_SURFACE_POOL_LEN: usize = 6;
const CPU_INPUT_POOL_LEN: usize = 4;

pub(crate) const CODECAPI_AV_LOW_LATENCY_MODE: GUID =
    GUID::from_u128(0x9c27891a_ed7a_40e1_88e8_b22727a024ee);
const CODECAPI_AV_ENC_COMMON_LOW_LATENCY: GUID =
    GUID::from_u128(0x9d3ecd55_89e8_490a_970a_0c9548d5a56e);
const CODECAPI_AV_ENC_COMMON_REALTIME: GUID =
    GUID::from_u128(0x143a0ff6_a131_43da_b81e_98fbb8ec378e);
const CODECAPI_AV_ENC_MPV_DEFAULT_B_PICTURE_COUNT: GUID =
    GUID::from_u128(0x8d390aac_dc5c_4200_b57f_814d04babab2);
const CODECAPI_AV_ENC_MPV_GOP_SIZE: GUID =
    GUID::from_u128(0x95f31b26_95a4_41aa_9303_246a7fc6eef1);
const CODECAPI_AV_ENC_COMMON_RATE_CONTROL_MODE: GUID =
    GUID::from_u128(0x1c0608e9_370c_4710_8a58_cb6181c4d423);
const CODECAPI_AV_ENC_COMMON_MEAN_BIT_RATE: GUID =
    GUID::from_u128(0xf7222374_2144_4815_b550_a37f8e12ee52);
const CODECAPI_AV_ENC_COMMON_MAX_BIT_RATE: GUID =
    GUID::from_u128(0x9651eae4_39b9_4ebf_85ef_d7f444ec7465);
const CODECAPI_AV_ENC_VIDEO_FORCE_KEY_FRAME: GUID =
    GUID::from_u128(0x398c1b98_8353_475a_9ef2_8f265d260345);
const CODECAPI_AV_ENC_COMMON_QUALITY_VS_SPEED: GUID =
    GUID::from_u128(0x98332df8_03cd_476b_89fa_3f9e442dec9f);
const MF_MT_MPEG2_LEVEL_GUID: GUID =
    GUID::from_u128(0x96f66574_11c5_4015_8666_bff516436da7);
const MF_MT_VIDEO_NOMINAL_RANGE_GUID: GUID =
    GUID::from_u128(0xc21b8ee5_b956_4071_8daf_325edf5cab11);
const MFT_ENUM_ADAPTER_LUID_GUID: GUID =
    GUID::from_u128(0x1d39518c_e220_4da8_a07f_ba172552d6b1);
const MF_SA_D3D11_AWARE_GUID: GUID =
    GUID::from_u128(0x206b4fc8_fcf9_4c51_afe3_9764369e33a0);

#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryW(lp_lib_file_name: *const u16) -> *mut c_void;
    fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *const c_void;
    fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
}

type MftEnum2Fn = unsafe extern "system" fn(
    GUID,
    u32,
    *const MFT_REGISTER_TYPE_INFO,
    *const MFT_REGISTER_TYPE_INFO,
    *mut c_void,
    *mut *mut Option<IMFActivate>,
    *mut u32,
) -> i32;

static MF_ENUM2_FN: OnceLock<Option<MftEnum2Fn>> = OnceLock::new();

fn load_mft_enum2() -> Option<MftEnum2Fn> {
    *MF_ENUM2_FN.get_or_init(|| unsafe {
        let name: [u16; 11] = [
            b'm' as u16,
            b'f' as u16,
            b'p' as u16,
            b'l' as u16,
            b'a' as u16,
            b't' as u16,
            b'.' as u16,
            b'd' as u16,
            b'l' as u16,
            b'l' as u16,
            0,
        ];
        let lib = LoadLibraryW(name.as_ptr());
        if lib.is_null() {
            return None;
        }
        let proc = GetProcAddress(lib, b"MFTEnum2\0".as_ptr());
        if proc.is_null() {
            let _ = FreeLibrary(lib);
            return None;
        }
        Some(std::mem::transmute::<*const c_void, MftEnum2Fn>(proc))
    })
}

pub(crate) unsafe fn set_offline_quality_mft(mft: &IMFTransform) {
    if let Ok(attrs) = mft.GetAttributes() {
        let _ = attrs.SetUINT32(&CODECAPI_AV_LOW_LATENCY_MODE, 0);
        let _ = attrs.SetUINT32(&CODECAPI_AV_ENC_COMMON_LOW_LATENCY, 0);
        let _ = attrs.SetUINT32(&CODECAPI_AV_ENC_COMMON_REALTIME, 0);
        let _ = attrs.SetUINT32(&CODECAPI_AV_ENC_MPV_DEFAULT_B_PICTURE_COUNT, 0);
        let _ = attrs.SetUINT32(&CODECAPI_AV_ENC_COMMON_QUALITY_VS_SPEED, 75);
    }
    if let Ok(codec_api) = mft.cast::<ICodecAPI>() {
        let v_false = windows::core::VARIANT::from(false);
        let v_zero = windows::core::VARIANT::from(0u32);
        let v_qvs = windows::core::VARIANT::from(75u32);
        let _ = codec_api
            .SetValue(&CODECAPI_AV_LOW_LATENCY_MODE, &v_false)
            .or_else(|_| codec_api.SetValue(&CODECAPI_AV_LOW_LATENCY_MODE, &v_zero));
        let _ = codec_api
            .SetValue(&CODECAPI_AV_ENC_COMMON_LOW_LATENCY, &v_false)
            .or_else(|_| codec_api.SetValue(&CODECAPI_AV_ENC_COMMON_LOW_LATENCY, &v_zero));
        let _ = codec_api
            .SetValue(&CODECAPI_AV_ENC_COMMON_REALTIME, &v_false)
            .or_else(|_| codec_api.SetValue(&CODECAPI_AV_ENC_COMMON_REALTIME, &v_zero));
        let _ = codec_api.SetValue(&CODECAPI_AV_ENC_MPV_DEFAULT_B_PICTURE_COUNT, &v_zero);
        let _ = codec_api.SetValue(&CODECAPI_AV_ENC_COMMON_QUALITY_VS_SPEED, &v_qvs);
    }
}

pub(crate) unsafe fn set_low_latency_mft(mft: &IMFTransform) {
    if let Ok(attrs) = mft.GetAttributes() {
        let _ = attrs.SetUINT32(&CODECAPI_AV_LOW_LATENCY_MODE, 1);
        let _ = attrs.SetUINT32(&CODECAPI_AV_ENC_COMMON_LOW_LATENCY, 1);
        let _ = attrs.SetUINT32(&CODECAPI_AV_ENC_COMMON_REALTIME, 1);
        let _ = attrs.SetUINT32(&CODECAPI_AV_ENC_MPV_DEFAULT_B_PICTURE_COUNT, 0);
        let _ = attrs.SetUINT32(&CODECAPI_AV_ENC_COMMON_QUALITY_VS_SPEED, 15);
    }
    if let Ok(codec_api) = mft.cast::<ICodecAPI>() {
        let v_true = windows::core::VARIANT::from(true);
        let v_one = windows::core::VARIANT::from(1u32);
        let v_zero = windows::core::VARIANT::from(0u32);
        let v_qvs = windows::core::VARIANT::from(15u32);
        let _ = codec_api
            .SetValue(&CODECAPI_AV_LOW_LATENCY_MODE, &v_true)
            .or_else(|_| codec_api.SetValue(&CODECAPI_AV_LOW_LATENCY_MODE, &v_one));
        let _ = codec_api
            .SetValue(&CODECAPI_AV_ENC_COMMON_LOW_LATENCY, &v_true)
            .or_else(|_| codec_api.SetValue(&CODECAPI_AV_ENC_COMMON_LOW_LATENCY, &v_one));
        let _ = codec_api
            .SetValue(&CODECAPI_AV_ENC_COMMON_REALTIME, &v_true)
            .or_else(|_| codec_api.SetValue(&CODECAPI_AV_ENC_COMMON_REALTIME, &v_one));
        let _ = codec_api.SetValue(&CODECAPI_AV_ENC_MPV_DEFAULT_B_PICTURE_COUNT, &v_zero);
        let _ = codec_api.SetValue(&CODECAPI_AV_ENC_COMMON_QUALITY_VS_SPEED, &v_qvs);
    }
}

unsafe fn configure_codec_api_rate_and_gop(
    mft: &IMFTransform,
    gop_frames: u32,
    bitrate_bps: u32,
) {
    if let Ok(codec_api) = mft.cast::<ICodecAPI>() {
        let v_gop = windows::core::VARIANT::from(gop_frames.max(1));
        let v_zero = windows::core::VARIANT::from(0u32);
        let v_cbr = windows::core::VARIANT::from(0u32);
        let v_mean = windows::core::VARIANT::from(bitrate_bps);
        let peak_bps = bitrate_bps.saturating_mul(5) / 4;
        let v_max = windows::core::VARIANT::from(peak_bps.max(bitrate_bps));
        let _ = codec_api.SetValue(&CODECAPI_AV_ENC_MPV_DEFAULT_B_PICTURE_COUNT, &v_zero);
        let _ = codec_api.SetValue(&CODECAPI_AV_ENC_MPV_GOP_SIZE, &v_gop);
        let _ = codec_api.SetValue(&CODECAPI_AV_ENC_COMMON_RATE_CONTROL_MODE, &v_cbr);
        let _ = codec_api.SetValue(&CODECAPI_AV_ENC_COMMON_MEAN_BIT_RATE, &v_mean);
        let _ = codec_api.SetValue(&CODECAPI_AV_ENC_COMMON_MAX_BIT_RATE, &v_max);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncoderBackendKind {
    NvencD3d11,
    AmfMft,
    QuickSyncMft,
    SoftwareMft,
}

fn ordered_hw_backends(vendor_id: u32) -> [EncoderBackendKind; 3] {
    match vendor_id {
        VENDOR_NVIDIA => [
            EncoderBackendKind::NvencD3d11,
            EncoderBackendKind::AmfMft,
            EncoderBackendKind::QuickSyncMft,
        ],
        VENDOR_AMD => [
            EncoderBackendKind::AmfMft,
            EncoderBackendKind::NvencD3d11,
            EncoderBackendKind::QuickSyncMft,
        ],
        VENDOR_INTEL => [
            EncoderBackendKind::QuickSyncMft,
            EncoderBackendKind::NvencD3d11,
            EncoderBackendKind::AmfMft,
        ],
        _ => [
            EncoderBackendKind::NvencD3d11,
            EncoderBackendKind::AmfMft,
            EncoderBackendKind::QuickSyncMft,
        ],
    }
}

fn backend_matches_vendor(kind: EncoderBackendKind, vendor_id: u32) -> bool {
    match kind {
        EncoderBackendKind::NvencD3d11 => vendor_id == VENDOR_NVIDIA,
        EncoderBackendKind::AmfMft => vendor_id == VENDOR_AMD,
        EncoderBackendKind::QuickSyncMft => vendor_id == VENDOR_INTEL,
        EncoderBackendKind::SoftwareMft => false,
    }
}

fn attr_lower(activate: &IMFActivate, key: &GUID) -> Option<String> {
    let mut buf = [0u16; 256];
    let mut len = 0u32;
    unsafe {
        if activate.GetString(key, &mut buf, Some(&mut len)).is_ok() {
            let n = (len as usize).min(buf.len());
            return Some(String::from_utf16_lossy(&buf[..n]).to_ascii_lowercase());
        }
    }
    None
}

fn detect_hw_kind(activate: &IMFActivate) -> Option<EncoderBackendKind> {
    let fields = [
        attr_lower(activate, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute),
        attr_lower(activate, &MFT_ENUM_HARDWARE_URL_Attribute),
        attr_lower(activate, &MFT_FRIENDLY_NAME_Attribute),
    ];
    for s in fields.iter().flatten() {
        if s.contains("10de") || s.contains("nvidia") || s.contains("nvenc") {
            return Some(EncoderBackendKind::NvencD3d11);
        }
        if s.contains("1002") || s.contains("amd") || s.contains("amf") || s.contains("radeon") {
            return Some(EncoderBackendKind::AmfMft);
        }
        if s.contains("8086")
            || s.contains("intel")
            || s.contains("quick sync")
            || s.contains("quicksync")
            || s.contains("qsv")
        {
            return Some(EncoderBackendKind::QuickSyncMft);
        }
    }
    None
}

pub struct HardwareH264Encoder {
    pub backend_kind: EncoderBackendKind,
    transform: IMFTransform,
    codec_api: Option<ICodecAPI>,
    event_gen: Option<IMFMediaEventGenerator>,
    _dxgi_manager: Option<IMFDXGIDeviceManager>,
    in_stream_id: u32,
    out_stream_id: u32,
    need_input_count: usize,
    input_pool: Vec<(IMFSample, IMFMediaBuffer)>,
    gpu_input_pool: Vec<(ID3D11Texture2D, IMFSample)>,
    gpu_slot_queries: Vec<Option<ID3D11Query>>,
    gpu_slot_in_flight: Vec<bool>,
    pub zero_copy_active: bool,
    pool_idx: usize,
    last_filled_slot: Option<usize>,
    output_sample: Option<IMFSample>,
    output_buffer: IMFMediaBuffer,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    base_start_ms: u64,
    keyframe_interval_frames: u64,
    encoded_frames: u64,
    produced_packets: u64,
    last_submitted_rel_hns: i64,
    mft_drop_counter: u64,
    offline_mode: bool,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    sink: Option<crate::tracker::EventSink>,
    hud_sample_due: bool,
    out_ring: Option<RingBuffer<CompressedPacket>>,
    last_pts_ms: u64,
    drained_eos: bool,
}

impl HardwareH264Encoder {
    pub fn new(
        duplicator: &DxgiDuplicator,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        keyframe_interval_frames: u32,
        base_start_ms: u64,
        codec_info: &Arc<Mutex<Option<CodecContextInfo>>>,
    ) -> Result<Self, String> {
        Self::new_with_sink(
            duplicator,
            width,
            height,
            fps,
            bitrate_bps,
            keyframe_interval_frames,
            base_start_ms,
            codec_info,
            None,
        )
    }

    pub fn new_with_sink(
        duplicator: &DxgiDuplicator,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        keyframe_interval_frames: u32,
        base_start_ms: u64,
        codec_info: &Arc<Mutex<Option<CodecContextInfo>>>,
        sink: Option<crate::tracker::EventSink>,
    ) -> Result<Self, String> {
        crate::recorder::engine::ensure_mf_initialized()?;

        let mut reset_token = 0u32;
        let mut dxgi_manager: Option<IMFDXGIDeviceManager> = None;
        unsafe {
            if MFCreateDXGIDeviceManager(&mut reset_token, &mut dxgi_manager).is_ok() {
                if let Some(ref mgr) = dxgi_manager {
                    let _ = mgr.ResetDevice(&duplicator.device, reset_token);
                }
            }
        }

        let gop_frames = keyframe_interval_frames.clamp(1, fps.max(1).saturating_mul(10));
        let adapter_luid = unsafe {
            duplicator.adapter.GetDesc1().ok().map(|d| {
                ((d.AdapterLuid.HighPart as u32 as u64) << 32) | (d.AdapterLuid.LowPart as u64)
            })
        };
        let chosen_transform = Self::pick_mft(
            width,
            height,
            fps,
            bitrate_bps,
            gop_frames,
            dxgi_manager.as_ref(),
            adapter_luid,
            duplicator.vendor_id,
            false,
            false,
            true,
        );

        let (transform, event_gen, backend_kind, in_stream_id, out_stream_id, d3d_bound) =
            chosen_transform.ok_or_else(|| {
                let msg = "no suitable H264 encoder MFT found on system".to_string();
                crate::recorder::engine::diag::log_line("ENCODER_ERROR", &msg);
                msg
            })?;

        let codec_api = transform.cast::<ICodecAPI>().ok();

        let (gpu_input_pool, gpu_slot_queries, gpu_slot_in_flight, zero_copy_active) =
            if d3d_bound && backend_kind != EncoderBackendKind::SoftwareMft {
                match Self::allocate_gpu_surface_pool(&duplicator.device, width, height) {
                    Ok(pool) if !pool.is_empty() => {
                        let queries =
                            Self::allocate_gpu_slot_queries(&duplicator.device, pool.len());
                        let in_flight = vec![false; pool.len()];
                        (pool, queries, in_flight, true)
                    }
                    _ => (Vec::new(), Vec::new(), Vec::new(), false),
                }
            } else {
                (Vec::new(), Vec::new(), Vec::new(), false)
            };

        let nv12_size = (width * height * 3) / 2;
        let (input_pool, output_sample, output_buffer) = unsafe {
            let pool = if zero_copy_active {
                Vec::new()
            } else {
                let mut v = Vec::with_capacity(CPU_INPUT_POOL_LEN);
                for _ in 0..CPU_INPUT_POOL_LEN {
                    let s = MFCreateSample()
                        .map_err(|e| format!("MFCreateSample input: {e}"))?;
                    let b = MFCreateMemoryBuffer(nv12_size)
                        .map_err(|e| format!("MFCreateMemoryBuffer input: {e}"))?;
                    s.AddBuffer(&b)
                        .map_err(|e| format!("AddBuffer input: {e}"))?;
                    v.push((s, b));
                }
                v
            };

            let out_info = transform
                .GetOutputStreamInfo(out_stream_id)
                .map_err(|e| format!("GetOutputStreamInfo: {e}"))?;
            let mft_provides_samples = (out_info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                    | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32))
                != 0;

            let out_buf_size = out_info.cbSize.max(256 * 1024);
            let out_buf = MFCreateMemoryBuffer(out_buf_size)
                .map_err(|e| format!("MFCreateMemoryBuffer output: {e}"))?;

            let out_sample = if mft_provides_samples {
                None
            } else {
                let s = MFCreateSample().map_err(|e| format!("MFCreateSample output: {e}"))?;
                s.AddBuffer(&out_buf)
                    .map_err(|e| format!("AddBuffer output: {e}"))?;
                Some(s)
            };

            (pool, out_sample, out_buf)
        };

        crate::recorder::engine::diag::log_gpu_and_enc(
            &duplicator.adapter_name,
            duplicator.vendor_id,
            &duplicator.driver_version,
            &format!("{backend_kind:?}"),
            zero_copy_active,
            width,
            height,
            fps,
            bitrate_bps,
        );

        let mut enc = Self {
            backend_kind,
            transform,
            codec_api,
            event_gen,
            _dxgi_manager: dxgi_manager,
            in_stream_id,
            out_stream_id,
            need_input_count: 0,
            input_pool,
            gpu_input_pool,
            gpu_slot_queries,
            gpu_slot_in_flight,
            zero_copy_active,
            pool_idx: 0,
            last_filled_slot: None,
            output_sample,
            output_buffer,
            width,
            height,
            fps,
            bitrate_bps,
            base_start_ms,
            keyframe_interval_frames: gop_frames as u64,
            encoded_frames: 0,
            produced_packets: 0,
            last_submitted_rel_hns: -1,
            mft_drop_counter: 0,
            offline_mode: false,
            sps: None,
            pps: None,
            sink,
            hud_sample_due: false,
            out_ring: None,
            last_pts_ms: base_start_ms,
            drained_eos: false,
        };

        enc.extract_seq_header(codec_info);
        Ok(enc)
    }

    fn allocate_gpu_surface_pool(
        device: &ID3D11Device,
        width: u32,
        height: u32,
    ) -> Result<Vec<(ID3D11Texture2D, IMFSample)>, String> {
        let tex_desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut pool = Vec::with_capacity(GPU_SURFACE_POOL_LEN);
        unsafe {
            for _ in 0..GPU_SURFACE_POOL_LEN {
                let mut tex_opt: Option<ID3D11Texture2D> = None;
                device
                    .CreateTexture2D(&tex_desc, None, Some(&mut tex_opt))
                    .map_err(|e| format!("CreateTexture2D zero-copy pool: {e}"))?;
                let tex = tex_opt.ok_or_else(|| "null zero-copy texture".to_string())?;
                let surf_buf = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &tex, 0, false)
                    .map_err(|e| format!("MFCreateDXGISurfaceBuffer: {e}"))?;
                let sample = MFCreateSample().map_err(|e| format!("MFCreateSample dxgi: {e}"))?;
                sample
                    .AddBuffer(&surf_buf)
                    .map_err(|e| format!("AddBuffer dxgi: {e}"))?;
                pool.push((tex, sample));
            }
        }
        Ok(pool)
    }

    fn ensure_cpu_input_pool(&mut self) -> Result<(), String> {
        if !self.input_pool.is_empty() {
            return Ok(());
        }
        let nv12_size = (self.width * self.height * 3) / 2;
        unsafe {
            let mut v = Vec::with_capacity(CPU_INPUT_POOL_LEN);
            for _ in 0..CPU_INPUT_POOL_LEN {
                let s = MFCreateSample().map_err(|e| format!("MFCreateSample cpu pool: {e}"))?;
                let b = MFCreateMemoryBuffer(nv12_size)
                    .map_err(|e| format!("MFCreateMemoryBuffer cpu pool: {e}"))?;
                s.AddBuffer(&b).map_err(|e| format!("AddBuffer cpu pool: {e}"))?;
                v.push((s, b));
            }
            self.input_pool = v;
        }
        Ok(())
    }

    pub fn disable_zero_copy(&mut self, reason: &str) {
        if !self.zero_copy_active {
            let _ = self.ensure_cpu_input_pool();
            return;
        }
        if self.ensure_cpu_input_pool().is_err() {
            return;
        }
        crate::recorder::engine::SESSION_ZEROCOPY_DOWNGRADES.fetch_add(1, Ordering::AcqRel);
        self.zero_copy_active = false;
        self.last_filled_slot = None;
        self.gpu_input_pool.clear();
        self.gpu_input_pool.shrink_to_fit();
        self.gpu_slot_queries.clear();
        self.gpu_slot_queries.shrink_to_fit();
        self.gpu_slot_in_flight.clear();
        self.gpu_slot_in_flight.shrink_to_fit();
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }
        let msg = format!("Zero-copy GPU surface encoding fell back to CPU staging pool: {reason}");
        crate::recorder::engine::diag::log_line("ZERO_COPY_FALLBACK", &msg);
        if let Some(ref s) = self.sink {
            s.emit(
                "recorder.encoder_fallback",
                None,
                serde_json::json!({
                    "kind": "zero_copy_to_cpu_staging",
                    "backend": format!("{:?}", self.backend_kind),
                    "reason": reason,
                }),
            );
        }
    }

    fn switch_to_software_mft(
        &mut self,
        codec_info: &Arc<Mutex<Option<CodecContextInfo>>>,
        reason: &str,
    ) -> bool {
        if self.backend_kind == EncoderBackendKind::SoftwareMft {
            return false;
        }
        if self.ensure_cpu_input_pool().is_err() {
            return false;
        }
        let prev_backend = self.backend_kind;
        if let Ok((mft, ev_gen, in_id, out_id, _)) = Self::try_init_mft(
            EncoderBackendKind::SoftwareMft,
            self.width,
            self.height,
            self.fps,
            self.bitrate_bps,
            self.keyframe_interval_frames as u32,
            None,
            None,
        ) {
            unsafe {
                let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                if let Ok(out_info) = mft.GetOutputStreamInfo(out_id) {
                    let mft_provides_samples = (out_info.dwFlags
                        & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                            | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32))
                        != 0;
                    if mft_provides_samples {
                        self.output_sample = None;
                    } else if self.output_sample.is_none() {
                        if let Ok(s) = MFCreateSample() {
                            let _ = s.AddBuffer(&self.output_buffer);
                            self.output_sample = Some(s);
                        }
                    }
                }
            }
            self.gpu_input_pool.clear();
            self.gpu_input_pool.shrink_to_fit();
            self.gpu_slot_queries.clear();
            self.gpu_slot_queries.shrink_to_fit();
            self.gpu_slot_in_flight.clear();
            self.gpu_slot_in_flight.shrink_to_fit();
            self.codec_api = mft.cast::<ICodecAPI>().ok();
            self.transform = mft;
            self.event_gen = ev_gen;
            self.in_stream_id = in_id;
            self.out_stream_id = out_id;
            self.backend_kind = EncoderBackendKind::SoftwareMft;
            self.zero_copy_active = false;
            self.need_input_count = 0;
            self.encoded_frames = 0;
            self.last_filled_slot = None;
            self.last_submitted_rel_hns = -1;
            self.drained_eos = false;
            self.extract_seq_header(codec_info);

            let log_msg = format!(
                "Switched from {prev_backend:?} to SoftwareMft ({}x{} @ {}fps): {reason}",
                self.width, self.height, self.fps
            );
            crate::recorder::engine::diag::log_line("ENCODER_FALLBACK", &log_msg);
            if let Some(ref s) = self.sink {
                s.emit(
                    "recorder.encoder_fallback",
                    None,
                    serde_json::json!({
                        "kind": "hardware_to_software_mft",
                        "from_backend": format!("{prev_backend:?}"),
                        "to_backend": "SoftwareMft",
                        "width": self.width,
                        "height": self.height,
                        "fps": self.fps,
                        "reason": reason,
                    }),
                );
            }
            return true;
        }
        false
    }

    fn force_idr_on_codec_api(&self) {
        if let Some(ref api) = self.codec_api {
            unsafe {
                let v_one = windows::core::VARIANT::from(1u32);
                let _ = api.SetValue(&CODECAPI_AV_ENC_VIDEO_FORCE_KEY_FRAME, &v_one);
            }
        }
    }

    fn extract_seq_header(&mut self, codec_info: &Arc<Mutex<Option<CodecContextInfo>>>) {
        unsafe {
            if let Ok(out_type) = self.transform.GetOutputCurrentType(self.out_stream_id) {
                if let Ok(blob_size) = out_type.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) {
                    if blob_size > 0 && blob_size < 65536 {
                        let mut seq_hdr = vec![0u8; blob_size as usize];
                        if out_type
                            .GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut seq_hdr, None)
                            .is_ok()
                        {
                            for nal in split_annex_b(&seq_hdr) {
                                if nal.is_empty() {
                                    continue;
                                }
                                let nal_type = nal[0] & 0x1F;
                                if nal_type == 7 {
                                    self.sps = Some(nal.to_vec());
                                } else if nal_type == 8 {
                                    self.pps = Some(nal.to_vec());
                                }
                            }
                            if let (Some(ref sps), Some(ref pps)) = (&self.sps, &self.pps) {
                                let mut guard = match codec_info.lock() {
                                    Ok(g) => g,
                                    Err(p) => p.into_inner(),
                                };
                                *guard = Some(CodecContextInfo {
                                    width: self.width,
                                    height: self.height,
                                    fps: self.fps,
                                    sps: sps.clone(),
                                    pps: pps.clone(),
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    fn allocate_gpu_slot_queries(device: &ID3D11Device, count: usize) -> Vec<Option<ID3D11Query>> {
        let desc = D3D11_QUERY_DESC {
            Query: D3D11_QUERY_EVENT,
            MiscFlags: 0,
        };
        let mut queries = Vec::with_capacity(count);
        for _ in 0..count {
            let mut q: Option<ID3D11Query> = None;
            unsafe {
                let _ = device.CreateQuery(&desc, Some(&mut q));
            }
            queries.push(q);
        }
        queries
    }

    pub(crate) fn set_hud_sample_due(&mut self, due: bool) {
        self.hud_sample_due = due;
    }

    pub(crate) fn maybe_sample_hud_zero_copy(
        &mut self,
        duplicator: &DxgiDuplicator,
        converter: &GpuColorConverter,
        pts_ms: u64,
    ) -> bool {
        if !self.zero_copy_active || !crate::tracker::is_hud_sampling_needed() {
            return false;
        }
        let Ok(gpu_res) = converter.nv12_gpu_tex.cast::<ID3D11Resource>() else {
            return false;
        };
        let Ok((stg_a, stg_b)) = converter.get_or_init_nv12_staging_pair(&duplicator.device) else {
            return false;
        };
        unsafe {
            let flip = converter.staging_flip.fetch_add(1, Ordering::AcqRel);
            let write_idx = flip & 1;
            let read_idx = write_idx ^ 1;
            let (write_tex, read_tex) = if write_idx == 0 {
                (&stg_a, &stg_b)
            } else {
                (&stg_b, &stg_a)
            };
            let (Ok(write_res), Ok(read_res)) = (
                write_tex.cast::<ID3D11Resource>(),
                read_tex.cast::<ID3D11Resource>(),
            ) else {
                return false;
            };
            converter.staging_pts_ms[write_idx].store(pts_ms, Ordering::Release);
            duplicator.context.CopyResource(&write_res, &gpu_res);
            if !converter.staging_primed.swap(true, Ordering::AcqRel) {
                return false;
            }
            let sample_pts_ms = {
                let stored = converter.staging_pts_ms[read_idx].load(Ordering::Acquire);
                if stored > 0 { stored } else { pts_ms }
            };
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            if duplicator
                .context
                .Map(&read_res, 0, D3D11_MAP_READ, 0x100000, Some(&mut mapped))
                .is_ok()
            {
                let pitch = mapped.RowPitch as usize;
                let w = self.width as usize;
                let h = self.height as usize;
                let mut published = false;
                if !mapped.pData.is_null() && pitch >= w {
                    let slice_len = pitch.saturating_mul(h).saturating_mul(3) / 2;
                    let nv12_slice =
                        std::slice::from_raw_parts(mapped.pData as *const u8, slice_len);
                    published = super::dispatch_hud_sample_at(
                        nv12_slice,
                        self.width,
                        self.height,
                        pitch,
                        sample_pts_ms,
                    );
                }
                duplicator.context.Unmap(&read_res, 0);
                published
            } else {
                false
            }
        }
    }

    fn wait_gpu_slot_ready(&mut self, ctx: &ID3D11DeviceContext, slot: usize) -> bool {
        if !self.gpu_slot_in_flight.get(slot).copied().unwrap_or(false) {
            return true;
        }
        let mut ready = true;
        if let Some(Some(ref q)) = self.gpu_slot_queries.get(slot) {
            if let Ok(q_async) = q.cast::<ID3D11Asynchronous>() {
                ready = false;
                let wait_start = std::time::Instant::now();
                let deadline = wait_start + std::time::Duration::from_millis(12);
                while std::time::Instant::now() < deadline {
                    let mut done: u32 = 0;
                    let res = unsafe {
                        ctx.GetData(
                            &q_async,
                            Some(&mut done as *mut u32 as *mut c_void),
                            std::mem::size_of::<u32>() as u32,
                            0x1,
                        )
                    };
                    if res.is_ok() && done != 0 {
                        ready = true;
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
        }
        if ready {
            if let Some(flag) = self.gpu_slot_in_flight.get_mut(slot) {
                *flag = false;
            }
        }
        ready
    }

    fn signal_gpu_slot_used(&mut self, ctx: &ID3D11DeviceContext, slot: usize) {
        if let Some(Some(ref q)) = self.gpu_slot_queries.get(slot) {
            if let Ok(q_async) = q.cast::<ID3D11Asynchronous>() {
                unsafe {
                    ctx.End(&q_async);
                }
                if let Some(flag) = self.gpu_slot_in_flight.get_mut(slot) {
                    *flag = true;
                }
            }
        }
    }

    fn try_init_mft(
        kind: EncoderBackendKind,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        keyframe_interval_frames: u32,
        dxgi_manager: Option<&IMFDXGIDeviceManager>,
        adapter_luid: Option<u64>,
    ) -> Result<(IMFTransform, Option<IMFMediaEventGenerator>, u32, u32, bool), String> {
        Self::try_init_mft_with_latency(
            kind,
            width,
            height,
            fps,
            bitrate_bps,
            keyframe_interval_frames,
            dxgi_manager,
            adapter_luid,
            true,
        )
    }

    fn pick_mft(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        gop_frames: u32,
        dxgi_manager: Option<&IMFDXGIDeviceManager>,
        adapter_luid: Option<u64>,
        vendor_id: u32,
        prefer_unbound_primary: bool,
        force_software: bool,
        low_latency: bool,
    ) -> Option<(
        IMFTransform,
        Option<IMFMediaEventGenerator>,
        EncoderBackendKind,
        u32,
        u32,
        bool,
    )> {
        if !force_software {
            let backends = ordered_hw_backends(vendor_id);
            if adapter_luid.is_some() {
                for &kind in &backends {
                    let mgr = if prefer_unbound_primary
                        || (vendor_id != 0 && !backend_matches_vendor(kind, vendor_id))
                    {
                        None
                    } else {
                        dxgi_manager
                    };
                    if let Ok((mft, ev_gen, in_id, out_id, d3d_bound)) =
                        Self::try_init_mft_with_latency(
                            kind,
                            width,
                            height,
                            fps,
                            bitrate_bps,
                            gop_frames,
                            mgr,
                            adapter_luid,
                            low_latency,
                        )
                    {
                        return Some((mft, ev_gen, kind, in_id, out_id, d3d_bound));
                    }
                }
            }
            for &kind in &backends {
                let mgr = if vendor_id == 0 || backend_matches_vendor(kind, vendor_id) {
                    dxgi_manager
                } else {
                    None
                };
                if let Ok((mft, ev_gen, in_id, out_id, d3d_bound)) =
                    Self::try_init_mft_with_latency(
                        kind,
                        width,
                        height,
                        fps,
                        bitrate_bps,
                        gop_frames,
                        mgr,
                        None,
                        low_latency,
                    )
                {
                    return Some((mft, ev_gen, kind, in_id, out_id, d3d_bound));
                }
            }
        }

        if let Ok((mft, ev_gen, in_id, out_id, d3d_bound)) = Self::try_init_mft_with_latency(
            EncoderBackendKind::SoftwareMft,
            width,
            height,
            fps,
            bitrate_bps,
            gop_frames,
            None,
            None,
            low_latency,
        ) {
            return Some((
                mft,
                ev_gen,
                EncoderBackendKind::SoftwareMft,
                in_id,
                out_id,
                d3d_bound,
            ));
        }

        None
    }

    fn try_init_mft_with_latency(
        kind: EncoderBackendKind,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        keyframe_interval_frames: u32,
        dxgi_manager: Option<&IMFDXGIDeviceManager>,
        adapter_luid: Option<u64>,
        low_latency: bool,
    ) -> Result<(IMFTransform, Option<IMFMediaEventGenerator>, u32, u32, bool), String> {
        let input_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let output_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };

        let is_hw_kind = kind != EncoderBackendKind::SoftwareMft;
        let flags = if is_hw_kind {
            MFT_ENUM_FLAG(
                (MFT_ENUM_FLAG_HARDWARE.0
                    | MFT_ENUM_FLAG_ASYNCMFT.0
                    | MFT_ENUM_FLAG_SORTANDFILTER.0)
                    & !MFT_ENUM_FLAG_SYNCMFT.0,
            )
        } else {
            MFT_ENUM_FLAG(
                MFT_ENUM_FLAG_SYNCMFT.0
                    | MFT_ENUM_FLAG_TRANSCODE_ONLY.0
                    | MFT_ENUM_FLAG_SORTANDFILTER.0,
            )
        };

        let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        let mut enum2_tried = false;

        unsafe {
            if is_hw_kind {
                if let (Some(luid), Some(mft_enum2)) = (adapter_luid, load_mft_enum2()) {
                    let mut enum_attrs: Option<IMFAttributes> = None;
                    if MFCreateAttributes(&mut enum_attrs, 1).is_ok() {
                        if let Some(ref attrs) = enum_attrs {
                            let _ = attrs.SetUINT64(&MFT_ENUM_ADAPTER_LUID_GUID, luid);
                            enum2_tried = true;
                            let hr = mft_enum2(
                                MFT_CATEGORY_VIDEO_ENCODER,
                                flags.0 as u32,
                                &input_info as *const MFT_REGISTER_TYPE_INFO,
                                &output_info as *const MFT_REGISTER_TYPE_INFO,
                                attrs.as_raw(),
                                &mut activates_ptr,
                                &mut count,
                            );
                            if hr < 0 {
                                if !activates_ptr.is_null() {
                                    CoTaskMemFree(Some(activates_ptr as *const c_void));
                                    activates_ptr = std::ptr::null_mut();
                                }
                                count = 0;
                                enum2_tried = false;
                            } else if count == 0 && !activates_ptr.is_null() {
                                CoTaskMemFree(Some(activates_ptr as *const c_void));
                                activates_ptr = std::ptr::null_mut();
                            }
                        }
                    }
                }
            }
            if !enum2_tried && (count == 0 || activates_ptr.is_null()) {
                if !activates_ptr.is_null() {
                    CoTaskMemFree(Some(activates_ptr as *const c_void));
                    activates_ptr = std::ptr::null_mut();
                }
                count = 0;
                MFTEnumEx(
                    MFT_CATEGORY_VIDEO_ENCODER,
                    flags,
                    Some(&input_info as *const MFT_REGISTER_TYPE_INFO),
                    Some(&output_info as *const MFT_REGISTER_TYPE_INFO),
                    &mut activates_ptr,
                    &mut count,
                )
                .map_err(|e| format!("MFTEnumEx failed: {e}"))?;
            }
        }

        if count == 0 || activates_ptr.is_null() {
            if !activates_ptr.is_null() {
                unsafe { CoTaskMemFree(Some(activates_ptr as *const c_void)) };
            }
            return Err("no MFTs returned".to_string());
        }

        let mut selected_mft: Option<(
            IMFTransform,
            Option<IMFMediaEventGenerator>,
            u32,
            u32,
            bool,
        )> = None;

        unsafe {
            let slice = std::slice::from_raw_parts_mut(activates_ptr, count as usize);
            let has_known = is_hw_kind
                && slice
                    .iter()
                    .filter_map(|s| s.as_ref().and_then(detect_hw_kind))
                    .next()
                    .is_some();
            for slot in slice.iter_mut() {
                if let Some(activate) = slot.take() {
                    if selected_mft.is_some() {
                        continue;
                    }
                    if is_hw_kind {
                        match detect_hw_kind(&activate) {
                            Some(detected) if detected != kind => continue,
                            None if has_known => continue,
                            _ => {}
                        }
                    }
                    if let Ok(mft) = activate.ActivateObject::<IMFTransform>() {
                        let is_async = mft
                            .GetAttributes()
                            .and_then(|a| a.GetUINT32(&MF_TRANSFORM_ASYNC))
                            .unwrap_or(0)
                            != 0;

                        if is_hw_kind {
                            let d3d11_aware = mft
                                .GetAttributes()
                                .and_then(|a| a.GetUINT32(&MF_SA_D3D11_AWARE_GUID))
                                .unwrap_or(0);
                            if d3d11_aware == 0 {
                                continue;
                            }
                        }

                        if let Ok(attrs) = mft.GetAttributes() {
                            if is_async {
                                let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
                            }
                        }

                        if low_latency {
                            set_low_latency_mft(&mft);
                        } else {
                            set_offline_quality_mft(&mft);
                        }

                        let mut d3d_bound = false;
                        if kind != EncoderBackendKind::SoftwareMft {
                            if let Some(mgr) = dxgi_manager {
                                let mgr_ptr = mgr.as_raw() as usize;
                                if mft
                                    .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr_ptr)
                                    .is_ok()
                                {
                                    d3d_bound = true;
                                }
                            }
                        }

                        let mut in_id = 0u32;
                        let mut out_id = 0u32;
                        let _ = mft.GetStreamIDs(
                            std::slice::from_mut(&mut in_id),
                            std::slice::from_mut(&mut out_id),
                        );

                        let mut configured = Self::configure_media_types(
                            &mft,
                            in_id,
                            out_id,
                            width,
                            height,
                            fps,
                            bitrate_bps,
                            keyframe_interval_frames,
                        )
                        .is_ok();

                        if !configured && d3d_bound {
                            let _ = mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
                            d3d_bound = false;
                            configured = Self::configure_media_types(
                                &mft,
                                in_id,
                                out_id,
                                width,
                                height,
                                fps,
                                bitrate_bps,
                                keyframe_interval_frames,
                            )
                            .is_ok();
                        }

                        if configured {
                            if low_latency {
                            set_low_latency_mft(&mft);
                        } else {
                            set_offline_quality_mft(&mft);
                        }
                            configure_codec_api_rate_and_gop(
                                &mft,
                                keyframe_interval_frames,
                                bitrate_bps,
                            );
                            let ev_gen = if is_async {
                                mft.cast::<IMFMediaEventGenerator>().ok()
                            } else {
                                None
                            };
                            let _ = mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
                            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
                            selected_mft = Some((mft, ev_gen, in_id, out_id, d3d_bound));
                        }
                    }
                }
            }
            CoTaskMemFree(Some(activates_ptr as *const c_void));
        }

        selected_mft.ok_or_else(|| "failed to configure any enumerated MFT".to_string())
    }

    fn configure_media_types(
        mft: &IMFTransform,
        in_id: u32,
        out_id: u32,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        keyframe_interval_frames: u32,
    ) -> Result<(), String> {
        let frame_size_packed = ((width as u64) << 32) | (height as u64);
        let frame_rate_packed = ((fps.max(1) as u64) << 32) | 1u64;
        let aspect_packed = (1u64 << 32) | 1u64;

        unsafe {
            let out_type: IMFMediaType =
                MFCreateMediaType().map_err(|e| format!("MFCreateMediaType out: {e}"))?;
            out_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| format!("{e}"))?;
            out_type
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                .map_err(|e| format!("{e}"))?;
            out_type
                .SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)
                .map_err(|e| format!("{e}"))?;
            out_type
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(|e| format!("{e}"))?;
            out_type
                .SetUINT64(&MF_MT_FRAME_SIZE, frame_size_packed)
                .map_err(|e| format!("{e}"))?;
            out_type
                .SetUINT64(&MF_MT_FRAME_RATE, frame_rate_packed)
                .map_err(|e| format!("{e}"))?;
            out_type
                .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, aspect_packed)
                .map_err(|e| format!("{e}"))?;
            let mb_w = (width + 15) / 16;
            let mb_h = (height + 15) / 16;
            let frame_mbs = mb_w.saturating_mul(mb_h);
            let mbs_per_sec = frame_mbs.saturating_mul(fps.max(1));
            let h264_level: u32 = if frame_mbs > 22_080 || mbs_per_sec > 983_040 {
                52
            } else if frame_mbs > 8_192 || mbs_per_sec > 589_824 {
                51
            } else if mbs_per_sec > 522_240 {
                50
            } else if mbs_per_sec > 245_760 {
                42
            } else if frame_mbs > 8_192 {
                50
            } else {
                41
            };
            let _ = out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, 100);
            let _ = out_type.SetUINT32(&MF_MT_MPEG2_LEVEL_GUID, h264_level);
            let _ = out_type.SetUINT32(
                &MF_MT_VIDEO_NOMINAL_RANGE_GUID,
                MFNominalRange_16_235.0 as u32,
            );
            let _ = out_type.SetUINT32(&MF_MT_MAX_KEYFRAME_SPACING, keyframe_interval_frames);

            if mft.SetOutputType(out_id, &out_type, 0).is_err() {
                let _ = out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, 77);
            }
            if mft.SetOutputType(out_id, &out_type, 0).is_err() {
                let _ = out_type.DeleteItem(&MF_MT_MPEG2_LEVEL_GUID);
                let _ = out_type.DeleteItem(&MF_MT_VIDEO_NOMINAL_RANGE_GUID);
                if mft.SetOutputType(out_id, &out_type, 0).is_err() {
                    let _ = out_type.DeleteItem(&MF_MT_MAX_KEYFRAME_SPACING);
                    let mut set_ok = mft.SetOutputType(out_id, &out_type, 0).is_ok();
                    if !set_ok {
                        for fallback_br in [
                            bitrate_bps.min(24_000_000),
                            18_000_000,
                            12_000_000,
                            8_000_000,
                        ] {
                            let _ = out_type.SetUINT32(&MF_MT_AVG_BITRATE, fallback_br);
                            if mft.SetOutputType(out_id, &out_type, 0).is_ok() {
                                set_ok = true;
                                break;
                            }
                        }
                    }
                    if !set_ok {
                        mft.SetOutputType(out_id, &out_type, 0)
                            .map_err(|e| format!("SetOutputType H264 failed: {e}"))?;
                    }
                }
            }

            let mut input_configured = false;
            for idx in 0..32 {
                let Ok(avail_in) = mft.GetInputAvailableType(in_id, idx) else {
                    break;
                };
                if let Ok(sub) = avail_in.GetGUID(&MF_MT_SUBTYPE) {
                    if sub == MFVideoFormat_NV12 {
                        let _ = avail_in.SetUINT32(
                            &MF_MT_INTERLACE_MODE,
                            MFVideoInterlace_Progressive.0 as u32,
                        );
                        let _ = avail_in.SetUINT64(&MF_MT_FRAME_SIZE, frame_size_packed);
                        let _ = avail_in.SetUINT64(&MF_MT_FRAME_RATE, frame_rate_packed);
                        let _ = avail_in.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, aspect_packed);
                        let _ = avail_in.SetUINT32(
                            &MF_MT_VIDEO_NOMINAL_RANGE_GUID,
                            MFNominalRange_16_235.0 as u32,
                        );
                        if mft.SetInputType(in_id, &avail_in, 0).is_ok() {
                            input_configured = true;
                            break;
                        }
                        let _ = avail_in.DeleteItem(&MF_MT_VIDEO_NOMINAL_RANGE_GUID);
                        if mft.SetInputType(in_id, &avail_in, 0).is_ok() {
                            input_configured = true;
                            break;
                        }
                    }
                }
            }

            if !input_configured {
                let in_type: IMFMediaType = MFCreateMediaType()
                    .map_err(|e| format!("MFCreateMediaType in: {e}"))?;
                in_type
                    .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                    .map_err(|e| format!("{e}"))?;
                in_type
                    .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
                    .map_err(|e| format!("{e}"))?;
                in_type
                    .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                    .map_err(|e| format!("{e}"))?;
                in_type
                    .SetUINT64(&MF_MT_FRAME_SIZE, frame_size_packed)
                    .map_err(|e| format!("{e}"))?;
                in_type
                    .SetUINT64(&MF_MT_FRAME_RATE, frame_rate_packed)
                    .map_err(|e| format!("{e}"))?;
                in_type
                    .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, aspect_packed)
                    .map_err(|e| format!("{e}"))?;
                let _ = in_type.SetUINT32(
                    &MF_MT_VIDEO_NOMINAL_RANGE_GUID,
                    MFNominalRange_16_235.0 as u32,
                );

                if mft.SetInputType(in_id, &in_type, 0).is_err() {
                    let _ = in_type.DeleteItem(&MF_MT_VIDEO_NOMINAL_RANGE_GUID);
                    mft.SetInputType(in_id, &in_type, 0)
                        .map_err(|e| format!("SetInputType NV12 failed: {e}"))?;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn take_mft_drops(&mut self) -> u64 {
        let d = self.mft_drop_counter;
        self.mft_drop_counter = 0;
        d
    }

    pub(crate) fn is_keyframe_boundary(&self) -> bool {
        self.encoded_frames % self.keyframe_interval_frames == 0
    }

    fn track_output_ring(&mut self, pts_ms: u64, buffer: &RingBuffer<CompressedPacket>) {
        if pts_ms >= self.last_pts_ms {
            self.last_pts_ms = pts_ms;
        }
        if self.out_ring.is_none() {
            self.out_ring = Some(buffer.clone());
        }
    }

    fn submit_sample_to_mft(
        &mut self,
        input_sample: &IMFSample,
        pts_ms: u64,
        avcc_scratch: &mut Vec<u8>,
        buffer: &RingBuffer<CompressedPacket>,
        codec_info: &Arc<Mutex<Option<CodecContextInfo>>>,
    ) -> bool {
        let submit_t0 = std::time::Instant::now();
        self.track_output_ring(pts_ms, buffer);
        self.drained_eos = false;
        unsafe {
            self.drain_output_packets(pts_ms, avcc_scratch, buffer, codec_info);

            if self.event_gen.is_some() {
                if self.need_input_count == 0 {
                    let max_wait = if self.offline_mode {
                        std::time::Duration::from_millis(2000)
                    } else {
                        std::time::Duration::from_millis(12)
                    };
                    let wait_start = std::time::Instant::now();
                    while self.need_input_count == 0 && wait_start.elapsed() < max_wait {
                        if wait_start.elapsed() < std::time::Duration::from_micros(300) {
                            std::thread::yield_now();
                        } else {
                            std::thread::sleep(std::time::Duration::from_micros(500));
                        }
                        self.drain_output_packets(pts_ms, avcc_scratch, buffer, codec_info);
                    }
                }

                if self.need_input_count == 0 {
                    self.mft_drop_counter = self.mft_drop_counter.saturating_add(1);
                    crate::recorder::engine::diag::record_dropped_frame();
                    crate::recorder::engine::diag::log_event_suppression_throttled(
                        "mft_drop_stall",
                        2_000,
                        "-",
                        "video.frame",
                        "mft_encoder",
                        "mft_stall",
                        &crate::tracker::current_live_phase(),
                        &format!("fps={} pts_ms={pts_ms}", self.fps),
                    );
                    self.drain_output_packets(pts_ms, avcc_scratch, buffer, codec_info);
                    return false;
                }

                self.need_input_count -= 1;
                if self
                    .transform
                    .ProcessInput(self.in_stream_id, input_sample, 0)
                    .is_ok()
                {
                    self.encoded_frames = self.encoded_frames.wrapping_add(1);
                    self.drain_output_packets(pts_ms, avcc_scratch, buffer, codec_info);
                    crate::recorder::engine::diag::record_encoder_latency_us(
                        submit_t0.elapsed().as_micros() as u64,
                    );
                    return true;
                }
                self.drain_output_packets(pts_ms, avcc_scratch, buffer, codec_info);
                return false;
            } else {
                let mut accepted = self
                    .transform
                    .ProcessInput(self.in_stream_id, input_sample, 0)
                    .is_ok();
                if !accepted {
                    let retry_limit = if self.offline_mode { 200 } else { 1 };
                    for _ in 0..retry_limit {
                        self.drain_output_packets(pts_ms, avcc_scratch, buffer, codec_info);
                        if self
                            .transform
                            .ProcessInput(self.in_stream_id, input_sample, 0)
                            .is_ok()
                        {
                            accepted = true;
                            break;
                        }
                        if self.offline_mode {
                            std::thread::sleep(std::time::Duration::from_millis(1));
                        }
                    }
                }
                if !accepted {
                    self.mft_drop_counter = self.mft_drop_counter.saturating_add(1);
                    crate::recorder::engine::diag::record_dropped_frame();
                    return self.produced_packets > 0 && !self.offline_mode;
                }
                self.encoded_frames = self.encoded_frames.wrapping_add(1);
                self.drain_output_packets(pts_ms, avcc_scratch, buffer, codec_info);
                crate::recorder::engine::diag::record_encoder_latency_us(
                    submit_t0.elapsed().as_micros() as u64,
                );
                return true;
            }
        }
    }

    pub fn encode_repeat_frame(
        &mut self,
        pts_ms: u64,
        rel_hns: i64,
        dur_hns: i64,
        avcc_scratch: &mut Vec<u8>,
        buffer: &RingBuffer<CompressedPacket>,
        codec_info: &Arc<Mutex<Option<CodecContextInfo>>>,
    ) -> Result<(), String> {
        self.encode_repeat_frame_with_keyframe(
            pts_ms,
            rel_hns,
            dur_hns,
            false,
            avcc_scratch,
            buffer,
            codec_info,
        )
    }

    pub fn encode_repeat_frame_with_keyframe(
        &mut self,
        pts_ms: u64,
        rel_hns: i64,
        dur_hns: i64,
        force_keyframe: bool,
        avcc_scratch: &mut Vec<u8>,
        buffer: &RingBuffer<CompressedPacket>,
        codec_info: &Arc<Mutex<Option<CodecContextInfo>>>,
    ) -> Result<(), String> {
        self.drain_output_packets(pts_ms, avcc_scratch, buffer, codec_info);
        if self.event_gen.is_some() && self.need_input_count == 0 {
            return Ok(());
        }
        let Some(prev_slot) = self.last_filled_slot else {
            return Ok(());
        };
        if self.zero_copy_active && !self.gpu_input_pool.is_empty() {
            if prev_slot >= self.gpu_input_pool.len() || self.gpu_input_pool.len() < 2 {
                return Ok(());
            }
            let next_slot = self.pool_idx % self.gpu_input_pool.len();
            let target_slot = if next_slot == prev_slot {
                (next_slot + 1) % self.gpu_input_pool.len()
            } else {
                next_slot
            };
            self.pool_idx = target_slot.wrapping_add(1);
            let src_tex = self.gpu_input_pool[prev_slot].0.clone();
            let dst_tex = self.gpu_input_pool[target_slot].0.clone();
            let dst_sample = self.gpu_input_pool[target_slot].1.clone();
            let safe_rel_hns = if self.last_submitted_rel_hns >= 0
                && rel_hns <= self.last_submitted_rel_hns
            {
                self.last_submitted_rel_hns + dur_hns.max(1)
            } else {
                rel_hns.max(0)
            };
            let gpu_copied = unsafe {
                if let (Ok(src_res), Ok(dst_res), Ok(dev)) = (
                    src_tex.cast::<ID3D11Resource>(),
                    dst_tex.cast::<ID3D11Resource>(),
                    src_tex.GetDevice(),
                ) {
                    if let Ok(ctx) = dev.GetImmediateContext() {
                        if !self.wait_gpu_slot_ready(&ctx, target_slot) {
                            crate::recorder::engine::diag::record_dropped_frame();
                            return Ok(());
                        }
                        ctx.CopyResource(&dst_res, &src_res);
                        self.signal_gpu_slot_used(&ctx, target_slot);
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            };
            if !gpu_copied {
                return Ok(());
            }
            let is_idr = force_keyframe || self.is_keyframe_boundary();
            if is_idr {
                self.force_idr_on_codec_api();
            }
            unsafe {
                self.last_submitted_rel_hns = safe_rel_hns;
                self.last_filled_slot = Some(target_slot);
                let _ = dst_sample.SetSampleTime(safe_rel_hns);
                let _ = dst_sample.SetSampleDuration(dur_hns);
                let _ = dst_sample.SetUINT32(&MFSampleExtension_CleanPoint, if is_idr { 1 } else { 0 });
            }
            let _ = self.submit_sample_to_mft(&dst_sample, pts_ms, avcc_scratch, buffer, codec_info);
            return Ok(());
        }
        if prev_slot >= self.input_pool.len() || self.input_pool.len() < 2 {
            return Ok(());
        }
        let next_slot = self.pool_idx % self.input_pool.len();
        let target_slot = if next_slot == prev_slot {
            (next_slot + 1) % self.input_pool.len()
        } else {
            next_slot
        };
        self.pool_idx = target_slot.wrapping_add(1);

        let src_buf = self.input_pool[prev_slot].1.clone();
        let dst_sample = self.input_pool[target_slot].0.clone();
        let dst_buf = self.input_pool[target_slot].1.clone();
        let total_needed = ((self.width as usize) * (self.height as usize) * 3) / 2;

        let safe_rel_hns = if self.last_submitted_rel_hns >= 0
            && rel_hns <= self.last_submitted_rel_hns
        {
            self.last_submitted_rel_hns + dur_hns.max(1)
        } else {
            rel_hns.max(0)
        };

        unsafe {
            let mut src_ptr: *mut u8 = std::ptr::null_mut();
            let mut src_len = 0u32;
            let mut copied = false;
            if src_buf.Lock(&mut src_ptr, None, Some(&mut src_len)).is_ok() {
                let mut dst_ptr: *mut u8 = std::ptr::null_mut();
                let mut dst_max = 0u32;
                if dst_buf.Lock(&mut dst_ptr, Some(&mut dst_max), None).is_ok() {
                    if !src_ptr.is_null()
                        && !dst_ptr.is_null()
                        && (src_len as usize) >= total_needed
                        && (dst_max as usize) >= total_needed
                    {
                        std::ptr::copy_nonoverlapping(src_ptr, dst_ptr, total_needed);
                        let _ = dst_buf.SetCurrentLength(total_needed as u32);
                        copied = true;
                    }
                    let _ = dst_buf.Unlock();
                }
                let _ = src_buf.Unlock();
            }
            if !copied {
                return Ok(());
            }
            let is_idr = force_keyframe || self.is_keyframe_boundary();
            if is_idr {
                self.force_idr_on_codec_api();
            }
            self.last_submitted_rel_hns = safe_rel_hns;
            self.last_filled_slot = Some(target_slot);
            let _ = dst_sample.SetSampleTime(safe_rel_hns);
            let _ = dst_sample.SetSampleDuration(dur_hns);
            let _ = dst_sample.SetUINT32(&MFSampleExtension_CleanPoint, if is_idr { 1 } else { 0 });
        }
        let _ = self.submit_sample_to_mft(&dst_sample, pts_ms, avcc_scratch, buffer, codec_info);
        Ok(())
    }

    pub fn encode_nv12_frame(
        &mut self,
        duplicator: &DxgiDuplicator,
        converter: &GpuColorConverter,
        pts_ms: u64,
        rel_hns: i64,
        dur_hns: i64,
        force_keyframe: bool,
        avcc_scratch: &mut Vec<u8>,
        buffer: &RingBuffer<CompressedPacket>,
        codec_info: &Arc<Mutex<Option<CodecContextInfo>>>,
    ) -> Result<(), String> {
        let gpu_res: ID3D11Resource = converter
            .nv12_gpu_tex
            .cast()
            .map_err(|e| format!("cast gpu: {e}"))?;

        if self.zero_copy_active && !self.gpu_input_pool.is_empty() {
            let slot = self.pool_idx % self.gpu_input_pool.len();
            self.pool_idx = self.pool_idx.wrapping_add(1);
            let dst_tex = self.gpu_input_pool[slot].0.clone();
            let gpu_sample = self.gpu_input_pool[slot].1.clone();

            let safe_rel_hns = if self.last_submitted_rel_hns >= 0
                && rel_hns <= self.last_submitted_rel_hns
            {
                self.last_submitted_rel_hns + dur_hns.max(1)
            } else {
                rel_hns.max(0)
            };

            let zero_copy_ok = unsafe {
                if let Ok(dst_res) = dst_tex.cast::<ID3D11Resource>() {
                    if !self.wait_gpu_slot_ready(&duplicator.context, slot) {
                        crate::recorder::engine::diag::record_dropped_frame();
                        return Ok(());
                    }
                    duplicator.context.CopyResource(&dst_res, &gpu_res);
                    self.last_submitted_rel_hns = safe_rel_hns;
                    let _ = gpu_sample.SetSampleTime(safe_rel_hns);
                    let _ = gpu_sample.SetSampleDuration(dur_hns);
                    let request_idr = force_keyframe || self.is_keyframe_boundary();
                    if request_idr {
                        self.force_idr_on_codec_api();
                    }
                    let _ = gpu_sample.SetUINT32(
                        &MFSampleExtension_CleanPoint,
                        if request_idr { 1 } else { 0 },
                    );
                    self.last_filled_slot = Some(slot);
                    let submitted = self.submit_sample_to_mft(
                        &gpu_sample,
                        pts_ms,
                        avcc_scratch,
                        buffer,
                        codec_info,
                    );
                    self.signal_gpu_slot_used(&duplicator.context, slot);
                    submitted
                } else {
                    false
                }
            };

            if zero_copy_ok {
                return Ok(());
            }

            if self.pool_idx > (self.fps.max(30) as usize * 2) && self.produced_packets == 0 {
                self.disable_zero_copy("DXGI surface produced 0 packets after 2s");
            } else {
                return Ok(());
            }
        }

        self.ensure_cpu_input_pool()?;
        let (stg_a, stg_b) = converter.get_or_init_nv12_staging_pair(&duplicator.device)?;
        unsafe {
            let flip = converter.staging_flip.fetch_add(1, Ordering::AcqRel);
            let write_idx = flip & 1;
            let read_idx = write_idx ^ 1;
            let (write_tex, read_tex) = if write_idx == 0 {
                (&stg_a, &stg_b)
            } else {
                (&stg_b, &stg_a)
            };

            let write_res: ID3D11Resource = write_tex
                .cast()
                .map_err(|e| format!("cast write staging: {e}"))?;
            let read_res: ID3D11Resource = read_tex
                .cast()
                .map_err(|e| format!("cast read staging: {e}"))?;

            converter.staging_pts_ms[write_idx].store(pts_ms, Ordering::Release);
            duplicator.context.CopyResource(&write_res, &gpu_res);

            if !converter.staging_primed.swap(true, Ordering::AcqRel) {
                self.drain_output_packets(pts_ms, avcc_scratch, buffer, codec_info);
                return Ok(());
            }

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            let map_res = duplicator
                .context
                .Map(&read_res, 0, D3D11_MAP_READ, 0x100000, Some(&mut mapped));
            if map_res.is_err() {
                converter.staging_flip.fetch_sub(1, Ordering::AcqRel);
                self.drain_output_packets(pts_ms, avcc_scratch, buffer, codec_info);
                return Ok(());
            }

            let slot = self.pool_idx % self.input_pool.len();
            self.pool_idx = self.pool_idx.wrapping_add(1);
            let input_sample = self.input_pool[slot].0.clone();
            let cpu_input_buffer = self.input_pool[slot].1.clone();

            let mut dst_ptr: *mut u8 = std::ptr::null_mut();
            let mut max_len = 0u32;
            let w = self.width as usize;
            let h = self.height as usize;
            let pitch = mapped.RowPitch as usize;
            let src_ptr = mapped.pData as *const u8;
            let total_needed = (w * h * 3) / 2;
            let mut copied = false;

            if cpu_input_buffer
                .Lock(&mut dst_ptr, Some(&mut max_len), None)
                .is_ok()
            {
                if !src_ptr.is_null()
                    && !dst_ptr.is_null()
                    && (max_len as usize) >= total_needed
                {
                    if pitch == w {
                        std::ptr::copy_nonoverlapping(src_ptr, dst_ptr, w * h);
                        std::ptr::copy_nonoverlapping(
                            src_ptr.add(h * pitch),
                            dst_ptr.add(w * h),
                            w * h / 2,
                        );
                    } else {
                        for y in 0..h {
                            std::ptr::copy_nonoverlapping(
                                src_ptr.add(y * pitch),
                                dst_ptr.add(y * w),
                                w,
                            );
                        }
                        let uv_src = src_ptr.add(h * pitch);
                        let uv_dst = dst_ptr.add(w * h);
                        for y in 0..(h / 2) {
                            std::ptr::copy_nonoverlapping(
                                uv_src.add(y * pitch),
                                uv_dst.add(y * w),
                                w,
                            );
                        }
                    }
                    let _ = cpu_input_buffer.SetCurrentLength(total_needed as u32);
                    copied = true;
                }
                if self.hud_sample_due {
                    self.hud_sample_due = false;
                    if crate::tracker::is_hud_sampling_needed() && !src_ptr.is_null() && pitch >= w {
                        let sample_pts_ms = {
                            let stored = converter.staging_pts_ms[read_idx].load(Ordering::Acquire);
                            if stored > 0 { stored } else { pts_ms }
                        };
                        let slice_len = pitch.saturating_mul(h).saturating_mul(3) / 2;
                        let nv12_slice = std::slice::from_raw_parts(src_ptr, slice_len);
                        super::dispatch_hud_sample_at(
                            nv12_slice,
                            self.width,
                            self.height,
                            pitch,
                            sample_pts_ms,
                        );
                    }
                }
                duplicator.context.Unmap(&read_res, 0);
                let _ = cpu_input_buffer.Unlock();
            } else {
                duplicator.context.Unmap(&read_res, 0);
            }

            if !copied {
                return Err("failed to fill NV12 input buffer".to_string());
            }

            let safe_rel_hns = if self.last_submitted_rel_hns >= 0
                && rel_hns <= self.last_submitted_rel_hns
            {
                self.last_submitted_rel_hns + dur_hns.max(1)
            } else {
                rel_hns.max(0)
            };
            self.last_submitted_rel_hns = safe_rel_hns;

            input_sample
                .SetSampleTime(safe_rel_hns)
                .map_err(|e| format!("SetSampleTime: {e}"))?;
            input_sample
                .SetSampleDuration(dur_hns)
                .map_err(|e| format!("SetSampleDuration: {e}"))?;

            let request_idr = force_keyframe || self.is_keyframe_boundary();
            if request_idr {
                self.force_idr_on_codec_api();
            }
            let _ = input_sample.SetUINT32(
                &MFSampleExtension_CleanPoint,
                if request_idr { 1 } else { 0 },
            );

            self.last_filled_slot = Some(slot);
            let ok = self.submit_sample_to_mft(
                &input_sample,
                pts_ms,
                avcc_scratch,
                buffer,
                codec_info,
            );
            if (!ok || self.produced_packets == 0)
                && self.backend_kind != EncoderBackendKind::SoftwareMft
                && self.pool_idx > (self.fps.max(30) as usize * 2)
                && self.produced_packets == 0
            {
                if self.switch_to_software_mft(
                    codec_info,
                    "hardware MFT produced 0 packets after 2s",
                ) {
                    let _ = self.submit_sample_to_mft(
                        &input_sample,
                        pts_ms,
                        avcc_scratch,
                        buffer,
                        codec_info,
                    );
                }
            }
        }

        Ok(())
    }

    fn pull_single_output_sample(
        &mut self,
        fallback_pts_ms: u64,
        avcc_scratch: &mut Vec<u8>,
        buffer: Option<&RingBuffer<CompressedPacket>>,
        codec_info: Option<&Arc<Mutex<Option<CodecContextInfo>>>>,
    ) -> bool {
        unsafe {
            if let Some(ref s) = self.output_sample {
                let _ = self.output_buffer.SetCurrentLength(0);
                let _ = s.RemoveAllBuffers();
                let _ = s.AddBuffer(&self.output_buffer);
            }

            let mut out_data = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: self.out_stream_id,
                pSample: ManuallyDrop::new(self.output_sample.clone()),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;

            let hr = self.transform.ProcessOutput(0, &mut out_data, &mut status);
            let _ = ManuallyDrop::take(&mut out_data[0].pEvents);
            let produced_sample = ManuallyDrop::take(&mut out_data[0].pSample);

            match hr {
                Ok(()) => {
                    if let (Some(sample), Some(buf), Some(ci)) =
                        (produced_sample, buffer, codec_info)
                    {
                        let sample_clean_point = sample
                            .GetUINT32(&MFSampleExtension_CleanPoint)
                            .unwrap_or(0)
                            != 0;
                        let sample_hns_opt = sample.GetSampleTime().ok();
                        let sample_pts_ms = sample_hns_opt
                            .filter(|&hns| hns >= 0)
                            .map(|hns| self.base_start_ms.wrapping_add(((hns as u64) + 5_000) / 10_000))
                            .unwrap_or(fallback_pts_ms);
                        let sample_pts_90k = sample_hns_opt
                            .map(|hns| {
                                ((self.base_start_ms as i64) * 90)
                                    .wrapping_add(((hns.max(0) as i128 * 9 + 500) / 1000) as i64)
                            })
                            .unwrap_or((sample_pts_ms as i64) * 90);

                        if let Ok(media_buf) = sample.ConvertToContiguousBuffer() {
                            let mut raw_ptr: *mut u8 = std::ptr::null_mut();
                            let mut cur_len = 0u32;
                            if media_buf
                                .Lock(&mut raw_ptr, None, Some(&mut cur_len))
                                .is_ok()
                            {
                                if !raw_ptr.is_null() && cur_len > 0 {
                                    let annex_b =
                                        std::slice::from_raw_parts(raw_ptr, cur_len as usize);
                                    self.ingest_annex_b_slice(
                                        annex_b,
                                        sample_pts_ms,
                                        sample_pts_90k,
                                        sample_clean_point,
                                        avcc_scratch,
                                        buf,
                                        ci,
                                    );
                                }
                                let _ = media_buf.Unlock();
                            }
                        }
                    }
                    true
                }
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    if let Ok(new_out_type) = self
                        .transform
                        .GetOutputAvailableType(self.out_stream_id, 0)
                    {
                        let _ = self
                            .transform
                            .SetOutputType(self.out_stream_id, &new_out_type, 0);
                        if let Some(ci) = codec_info {
                            self.extract_seq_header(ci);
                        }
                    }
                    true
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => false,
                Err(_) => false,
            }
        }
    }

    fn drain_outputs_loop(
        &mut self,
        pts_ms: u64,
        avcc_scratch: &mut Vec<u8>,
        buffer: Option<&RingBuffer<CompressedPacket>>,
        codec_info: Option<&Arc<Mutex<Option<CodecContextInfo>>>>,
    ) {
        for _ in 0..4096 {
            if !self.pull_single_output_sample(pts_ms, avcc_scratch, buffer, codec_info) {
                break;
            }
        }
    }

    pub fn drain_output_packets(
        &mut self,
        pts_ms: u64,
        avcc_scratch: &mut Vec<u8>,
        buffer: &RingBuffer<CompressedPacket>,
        codec_info: &Arc<Mutex<Option<CodecContextInfo>>>,
    ) {
        self.track_output_ring(pts_ms, buffer);
        if self.event_gen.is_some() {
            loop {
                let ev_opt = unsafe {
                    self.event_gen
                        .as_ref()
                        .and_then(|g| g.GetEvent(MF_EVENT_FLAG_NO_WAIT).ok())
                };
                let Some(ev) = ev_opt else {
                    break;
                };
                let ev_type = unsafe { ev.GetType().unwrap_or(0) };
                if ev_type == 601 {
                    self.need_input_count += 1;
                } else if ev_type == 602 {
                    let _ = self.pull_single_output_sample(
                        pts_ms,
                        avcc_scratch,
                        Some(buffer),
                        Some(codec_info),
                    );
                }
            }
        } else {
            self.drain_outputs_loop(pts_ms, avcc_scratch, Some(buffer), Some(codec_info));
        }
    }

    fn drain_eos(
        &mut self,
        end_pts_ms: u64,
        avcc_scratch: &mut Vec<u8>,
        buffer: Option<&RingBuffer<CompressedPacket>>,
        codec_info: Option<&Arc<Mutex<Option<CodecContextInfo>>>>,
        max_async_ms: u64,
    ) {
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }
        if self.event_gen.is_some() {
            let start = std::time::Instant::now();
            let timeout = std::time::Duration::from_millis(max_async_ms);
            let mut drain_complete = false;
            loop {
                let mut got_any = false;
                loop {
                    let ev_opt = unsafe {
                        self.event_gen
                            .as_ref()
                            .and_then(|g| g.GetEvent(MF_EVENT_FLAG_NO_WAIT).ok())
                    };
                    let Some(ev) = ev_opt else {
                        break;
                    };
                    got_any = true;
                    let ev_type = unsafe { ev.GetType().unwrap_or(0) };
                    if ev_type == 601 {
                        self.need_input_count += 1;
                    } else if ev_type == 602 {
                        self.drain_outputs_loop(end_pts_ms, avcc_scratch, buffer, codec_info);
                    } else if ev_type == 603 {
                        drain_complete = true;
                        break;
                    }
                }
                if drain_complete || start.elapsed() >= timeout {
                    break;
                }
                if !got_any {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
        }
        self.drain_outputs_loop(end_pts_ms, avcc_scratch, buffer, codec_info);
    }

    pub fn finish_and_drain(
        &mut self,
        end_pts_ms: u64,
        avcc_scratch: &mut Vec<u8>,
        buffer: &RingBuffer<CompressedPacket>,
        codec_info: &Arc<Mutex<Option<CodecContextInfo>>>,
    ) {
        self.track_output_ring(end_pts_ms, buffer);
        self.drain_eos(end_pts_ms, avcc_scratch, Some(buffer), Some(codec_info), 3000);
        self.drained_eos = true;
    }

    fn ingest_annex_b_slice(
        &mut self,
        annex_b: &[u8],
        pts_ms: u64,
        pts_90k: i64,
        sample_clean_point: bool,
        avcc_scratch: &mut Vec<u8>,
        buffer: &RingBuffer<CompressedPacket>,
        codec_info: &Arc<Mutex<Option<CodecContextInfo>>>,
    ) {
        let nals = split_annex_b(annex_b);
        avcc_scratch.clear();
        let mut is_keyframe = sample_clean_point;
        let mut updated_headers = false;

        for nal in nals {
            if nal.is_empty() {
                continue;
            }
            let nal_type = nal[0] & 0x1F;
            if nal_type == 7 {
                self.sps = Some(nal.to_vec());
                updated_headers = true;
            } else if nal_type == 8 {
                self.pps = Some(nal.to_vec());
                updated_headers = true;
            } else if nal_type == 9 {
                continue;
            } else {
                if nal_type == 5 {
                    is_keyframe = true;
                }
                let len_be = (nal.len() as u32).to_be_bytes();
                avcc_scratch.extend_from_slice(&len_be);
                avcc_scratch.extend_from_slice(nal);
            }
        }

        if self.sps.is_none() || self.pps.is_none() {
            self.extract_seq_header(codec_info);
        } else if updated_headers {
            if let (Some(ref sps), Some(ref pps)) = (&self.sps, &self.pps) {
                let mut guard = match codec_info.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                *guard = Some(CodecContextInfo {
                    width: self.width,
                    height: self.height,
                    fps: self.fps,
                    sps: sps.clone(),
                    pps: pps.clone(),
                });
            }
        }

        if !avcc_scratch.is_empty() {
            self.produced_packets = self.produced_packets.wrapping_add(1);
            let dur_90k = (90_000 / self.fps.max(1)).max(1) as i64;
            let pkt = Arc::new(CompressedPacket {
                kind: PacketKind::Video,
                pts_ms,
                pts: pts_90k,
                dts: pts_90k,
                duration: dur_90k,
                is_keyframe,
                data: alloc_pooled_bytes(avcc_scratch),
                stems: None,
            });
            let gop_codec = if is_keyframe {
                match codec_info.lock() {
                    Ok(g) => g.clone(),
                    Err(p) => p.into_inner().clone(),
                }
            } else {
                None
            };
            buffer.push_video_with_codec(pts_ms, pkt, gop_codec);
        }
    }
}

impl HardwareH264Encoder {
    pub fn new_standalone(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        keyframe_interval_frames: u32,
        base_start_ms: u64,
        codec_info: &Arc<Mutex<Option<CodecContextInfo>>>,
    ) -> Result<Self, String> {
        Self::new_standalone_opt(
            width,
            height,
            fps,
            bitrate_bps,
            keyframe_interval_frames,
            base_start_ms,
            codec_info,
            false,
        )
    }

    pub fn new_standalone_opt(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        keyframe_interval_frames: u32,
        base_start_ms: u64,
        codec_info: &Arc<Mutex<Option<CodecContextInfo>>>,
        force_software: bool,
    ) -> Result<Self, String> {
        Self::new_standalone_internal(
            width,
            height,
            fps,
            bitrate_bps,
            keyframe_interval_frames,
            base_start_ms,
            codec_info,
            force_software,
            false,
        )
    }

    pub fn new_offline_opt(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        keyframe_interval_frames: u32,
        base_start_ms: u64,
        codec_info: &Arc<Mutex<Option<CodecContextInfo>>>,
        force_software: bool,
    ) -> Result<Self, String> {
        Self::new_standalone_internal(
            width,
            height,
            fps,
            bitrate_bps,
            keyframe_interval_frames,
            base_start_ms,
            codec_info,
            force_software,
            true,
        )
    }

    fn new_standalone_internal(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        keyframe_interval_frames: u32,
        base_start_ms: u64,
        codec_info: &Arc<Mutex<Option<CodecContextInfo>>>,
        force_software: bool,
        offline_mode: bool,
    ) -> Result<Self, String> {
        crate::recorder::engine::ensure_mf_initialized()?;

        let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut hw_dev: Option<ID3D11Device> = None;
        let mut hw_ctx: Option<ID3D11DeviceContext> = None;
        let mut vendor_id = 0u32;
        let mut adapter_luid: Option<u64> = None;
        let mut dxgi_manager: Option<IMFDXGIDeviceManager> = None;

        unsafe {
            if D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut hw_dev),
                None,
                Some(&mut hw_ctx),
            )
            .is_ok()
            {
                if let Some(ref dev) = hw_dev {
                    if let Ok(mt) = dev.cast::<ID3D11Multithread>() {
                        let _ = mt.SetMultithreadProtected(true);
                    }
                    if let Ok(dxgi_dev) = dev.cast::<IDXGIDevice>() {
                        if let Ok(adapter) = dxgi_dev.GetAdapter() {
                            if let Ok(adapter1) = adapter.cast::<IDXGIAdapter1>() {
                                if let Ok(desc) = adapter1.GetDesc1() {
                                    vendor_id = desc.VendorId;
                                    adapter_luid = Some(
                                        ((desc.AdapterLuid.HighPart as u32 as u64) << 32)
                                            | (desc.AdapterLuid.LowPart as u64),
                                    );
                                }
                            }
                        }
                    }
                    let mut reset_token = 0u32;
                    if MFCreateDXGIDeviceManager(&mut reset_token, &mut dxgi_manager).is_ok() {
                        if let Some(ref mgr) = dxgi_manager {
                            let _ = mgr.ResetDevice(dev, reset_token);
                        }
                    }
                }
            }
        }

        let gop_frames = if offline_mode {
            keyframe_interval_frames.max(1)
        } else {
            keyframe_interval_frames.clamp(1, fps.max(1).saturating_mul(10))
        };
        let chosen_transform = Self::pick_mft(
            width,
            height,
            fps,
            bitrate_bps,
            gop_frames,
            dxgi_manager.as_ref(),
            adapter_luid,
            vendor_id,
            true,
            force_software,
            !offline_mode,
        );

        let (transform, event_gen, backend_kind, in_stream_id, out_stream_id, _) =
            chosen_transform
                .ok_or_else(|| "no suitable H264 encoder MFT found on system".to_string())?;
        let codec_api = transform.cast::<ICodecAPI>().ok();

        let nv12_size = (width * height * 3) / 2;
        let (input_pool, output_sample, output_buffer) = unsafe {
            let mut pool = Vec::with_capacity(CPU_INPUT_POOL_LEN);
            for _ in 0..CPU_INPUT_POOL_LEN {
                let s = MFCreateSample().map_err(|e| format!("MFCreateSample input: {e}"))?;
                let b = MFCreateMemoryBuffer(nv12_size)
                    .map_err(|e| format!("MFCreateMemoryBuffer input: {e}"))?;
                s.AddBuffer(&b)
                    .map_err(|e| format!("AddBuffer input: {e}"))?;
                pool.push((s, b));
            }

            let out_info = transform
                .GetOutputStreamInfo(out_stream_id)
                .map_err(|e| format!("GetOutputStreamInfo: {e}"))?;
            let mft_provides_samples = (out_info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                    | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32))
                != 0;

            let out_buf_size = out_info.cbSize.max(256 * 1024);
            let out_buf = MFCreateMemoryBuffer(out_buf_size)
                .map_err(|e| format!("MFCreateMemoryBuffer output: {e}"))?;

            let out_sample = if mft_provides_samples {
                None
            } else {
                let s = MFCreateSample().map_err(|e| format!("MFCreateSample output: {e}"))?;
                s.AddBuffer(&out_buf)
                    .map_err(|e| format!("AddBuffer output: {e}"))?;
                Some(s)
            };

            (pool, out_sample, out_buf)
        };

        let mut enc = Self {
            backend_kind,
            transform,
            codec_api,
            event_gen,
            _dxgi_manager: dxgi_manager,
            in_stream_id,
            out_stream_id,
            need_input_count: 0,
            input_pool,
            gpu_input_pool: Vec::new(),
            gpu_slot_queries: Vec::new(),
            gpu_slot_in_flight: Vec::new(),
            zero_copy_active: false,
            pool_idx: 0,
            last_filled_slot: None,
            output_sample,
            output_buffer,
            width,
            height,
            fps,
            bitrate_bps,
            base_start_ms,
            keyframe_interval_frames: gop_frames as u64,
            encoded_frames: 0,
            produced_packets: 0,
            last_submitted_rel_hns: -1,
            mft_drop_counter: 0,
            offline_mode,
            sps: None,
            pps: None,
            hud_sample_due: false,
            sink: None,
            out_ring: None,
            last_pts_ms: base_start_ms,
            drained_eos: false,
        };

        enc.extract_seq_header(codec_info);
        Ok(enc)
    }

    pub fn encode_nv12_bytes(
        &mut self,
        nv12_bytes: &[u8],
        pts_ms: u64,
        rel_hns: i64,
        dur_hns: i64,
        force_keyframe: bool,
        avcc_scratch: &mut Vec<u8>,
        buffer: &RingBuffer<CompressedPacket>,
        codec_info: &Arc<Mutex<Option<CodecContextInfo>>>,
    ) -> Result<(), String> {
        let total_needed = ((self.width * self.height * 3) / 2) as usize;
        if nv12_bytes.len() < total_needed {
            return Err("nv12_bytes buffer smaller than required frame size".to_string());
        }
        self.ensure_cpu_input_pool()?;

        let slot = self.pool_idx % self.input_pool.len();
        self.pool_idx = self.pool_idx.wrapping_add(1);
        let input_sample = self.input_pool[slot].0.clone();
        let cpu_input_buffer = self.input_pool[slot].1.clone();

        let safe_rel_hns = if self.last_submitted_rel_hns >= 0
            && rel_hns <= self.last_submitted_rel_hns
        {
            self.last_submitted_rel_hns + dur_hns.max(1)
        } else {
            rel_hns.max(0)
        };
        self.last_submitted_rel_hns = safe_rel_hns;

        unsafe {
            input_sample
                .SetSampleTime(safe_rel_hns)
                .map_err(|e| format!("SetSampleTime: {e}"))?;
            input_sample
                .SetSampleDuration(dur_hns)
                .map_err(|e| format!("SetSampleDuration: {e}"))?;

            let request_idr = force_keyframe || self.is_keyframe_boundary();
            if request_idr {
                self.force_idr_on_codec_api();
            }
            let _ = input_sample.SetUINT32(
                &MFSampleExtension_CleanPoint,
                if request_idr { 1 } else { 0 },
            );

            let mut dst_ptr: *mut u8 = std::ptr::null_mut();
            let mut max_len = 0u32;
            let mut copied = false;
            if cpu_input_buffer
                .Lock(&mut dst_ptr, Some(&mut max_len), None)
                .is_ok()
            {
                if !dst_ptr.is_null() && (max_len as usize) >= total_needed {
                    std::ptr::copy_nonoverlapping(nv12_bytes.as_ptr(), dst_ptr, total_needed);
                    let _ = cpu_input_buffer.SetCurrentLength(total_needed as u32);
                    copied = true;
                }
                let _ = cpu_input_buffer.Unlock();
            }
            if !copied {
                return Err("failed to copy NV12 bytes into MFT sample buffer".to_string());
            }

            self.last_filled_slot = Some(slot);
            let submitted = self.submit_sample_to_mft(
                &input_sample,
                pts_ms,
                avcc_scratch,
                buffer,
                codec_info,
            );
            if self.offline_mode && !submitted {
                return Err("MFT encoder dropped frame during offline encode".to_string());
            }
        }

        Ok(())
    }
}

impl Drop for HardwareH264Encoder {
    fn drop(&mut self) {
        if !self.drained_eos {
            let ring = self.out_ring.take();
            let local_codec = ring.as_ref().map(|_| {
                let init = match (&self.sps, &self.pps) {
                    (Some(sps), Some(pps)) => Some(CodecContextInfo {
                        width: self.width,
                        height: self.height,
                        fps: self.fps,
                        sps: sps.clone(),
                        pps: pps.clone(),
                    }),
                    _ => None,
                };
                Arc::new(Mutex::new(init))
            });
            let mut scratch = Vec::new();
            let pts_ms = self.last_pts_ms;
            let timeout_ms = if self.encoded_frames > 0 { 1000 } else { 0 };
            self.drain_eos(
                pts_ms,
                &mut scratch,
                ring.as_ref(),
                local_codec.as_ref(),
                timeout_ms,
            );
            self.drained_eos = true;
        }
        self.codec_api = None;
        self.event_gen = None;
        self.input_pool.clear();
        self.gpu_input_pool.clear();
        self.gpu_slot_queries.clear();
        self.gpu_slot_in_flight.clear();
        self.output_sample = None;
    }
}

impl HardwareH264Encoder {
    pub fn set_mean_bitrate_bps(&mut self, mean_bps: u32) -> bool {
        let clamped = mean_bps.max(500_000);
        if let Some(ref api) = self.codec_api {
            unsafe {
                let v_mean = windows::core::VARIANT::from(clamped);
                let peak = (clamped.saturating_mul(5) / 4).max(clamped);
                let v_max = windows::core::VARIANT::from(peak);
                let ok_mean = api
                    .SetValue(&CODECAPI_AV_ENC_COMMON_MEAN_BIT_RATE, &v_mean)
                    .is_ok();
                let _ = api.SetValue(&CODECAPI_AV_ENC_COMMON_MAX_BIT_RATE, &v_max);
                return ok_mean;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn load_mft_enum2_is_idempotent() {
        let a = load_mft_enum2().map(|f| f as usize);
        let b = load_mft_enum2().map(|f| f as usize);
        assert_eq!(a, b);
    }

    #[test]
    fn ordered_hw_backends_retains_all_dgpu_options_for_hybrid_igpus() {
        for vid in [VENDOR_INTEL, VENDOR_AMD, VENDOR_NVIDIA, 0] {
            let list = ordered_hw_backends(vid);
            assert!(list.contains(&EncoderBackendKind::NvencD3d11));
            assert!(list.contains(&EncoderBackendKind::AmfMft));
            assert!(list.contains(&EncoderBackendKind::QuickSyncMft));
            if vid == VENDOR_INTEL {
                assert_eq!(list[0], EncoderBackendKind::QuickSyncMft);
            } else if vid == VENDOR_AMD {
                assert_eq!(list[0], EncoderBackendKind::AmfMft);
            } else {
                assert_eq!(list[0], EncoderBackendKind::NvencD3d11);
            }
        }
    }

    #[test]
    fn drop_drains_buffered_frames_without_explicit_finish() {
        let ring = RingBuffer::new(Duration::from_secs(30), 600);
        let codec_info = Arc::new(Mutex::new(None));
        let Ok(mut enc) =
            HardwareH264Encoder::new_standalone_opt(128, 128, 30, 500_000, 30, 1_000, &codec_info, true)
        else {
            return;
        };

        let nv12 = vec![128u8; (128 * 128 * 3) / 2];
        let mut scratch = Vec::new();
        for i in 0..5u64 {
            let pts_ms = 1_000 + i * 33;
            let rel_hns = (i as i64) * 333_333;
            enc.encode_nv12_bytes(
                &nv12,
                pts_ms,
                rel_hns,
                333_333,
                i == 0,
                &mut scratch,
                &ring,
                &codec_info,
            )
            .expect("encode nv12 frame");
        }

        drop(enc);

        let snap = ring.snapshot_range(0, u64::MAX);
        let mut packet_count = 0usize;
        snap.for_each_video_gop(|gop| {
            packet_count += gop.len();
            Ok(())
        })
        .expect("read gop");
        assert_eq!(packet_count, 5);
    }

    #[test]
    fn standalone_hybrid_probe_encodes_and_drains_on_drop() {
        let ring = RingBuffer::new(Duration::from_secs(30), 600);
        let codec_info = Arc::new(Mutex::new(None));
        let Ok(mut enc) = HardwareH264Encoder::new_standalone_opt(
            256,
            256,
            30,
            1_000_000,
            30,
            2_000,
            &codec_info,
            false,
        ) else {
            return;
        };

        let nv12 = vec![64u8; (256 * 256 * 3) / 2];
        let mut scratch = Vec::new();
        for i in 0..4u64 {
            let pts_ms = 2_000 + i * 33;
            let rel_hns = (i as i64) * 333_333;
            enc.encode_nv12_bytes(
                &nv12,
                pts_ms,
                rel_hns,
                333_333,
                i == 0,
                &mut scratch,
                &ring,
                &codec_info,
            )
            .expect("encode frame");
        }

        drop(enc);

        let snap = ring.snapshot_range(0, u64::MAX);
        let mut packet_count = 0usize;
        snap.for_each_video_gop(|gop| {
            packet_count += gop.len();
            Ok(())
        })
        .expect("read gop");
        assert!(packet_count >= 1);
    }
}
