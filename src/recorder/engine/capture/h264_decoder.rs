#![allow(unused_imports, dead_code)]
use super::matches_game_executable;
use crate::recorder::engine::buffer::{CaptureContext, CompressedPacket, PacketKind, RingBuffer};
use crate::recorder::engine::encoder::{split_annex_b, CodecContextInfo};
use bytes::Bytes;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use windows::core::{Interface, GUID, VARIANT};
use windows::Win32::Foundation::{CloseHandle, BOOL, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0,
    D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Asynchronous, ID3D11Device, ID3D11DeviceContext,
    ID3D11Multithread, ID3D11Query, ID3D11Resource, ID3D11Texture2D, ID3D11VideoContext,
    ID3D11VideoContext1, ID3D11VideoDevice, ID3D11VideoProcessor,
    ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_CPU_ACCESS_READ, D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_MAP_WRITE,
    D3D11_QUERY_DESC, D3D11_QUERY_EVENT, D3D11_SDK_VERSION, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11_VIDEO_USAGE,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_ALPHA_FILL_MODE_OPAQUE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709, DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_RATIONAL,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIAdapter1, IDXGIDevice, IDXGIDevice1, IDXGIFactory1,
    IDXGIOutput, IDXGIOutput1, IDXGIOutput5, IDXGIOutputDuplication, DXGI_ADAPTER_DESC1,
    DXGI_OUTPUT_DESC,
};
use windows::Win32::Graphics::Gdi::{
    MonitorFromWindow, HMONITOR, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVDecVideoAcceleration_H264, ICodecAPI, IMFActivate, IMFAttributes, IMFDXGIBuffer,
    IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaEventGenerator, IMFMediaType, IMFSample,
    IMFTransform, MFCreateAttributes, MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFTEnumEx, MFMediaType_Video,
    MFSampleExtension_CleanPoint, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG,
    MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_FLAG_SYNCMFT, MFT_ENUM_FLAG_TRANSCODE_ONLY, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MF_EVENT_FLAG_NO_WAIT, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MAX_KEYFRAME_SPACING,
    MF_MT_MPEG2_PROFILE, MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MF_SA_D3D11_AWARE, MF_SA_D3D_AWARE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Performance::{
    QueryPerformanceCounter, QueryPerformanceFrequency,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClientRect, GetForegroundWindow, GetWindowThreadProcessId, IsIconic,
    IsWindow, IsWindowVisible,
};

use super::*;

const MFT_CATEGORY_VIDEO_DECODER_GUID: GUID =
    GUID::from_u128(0xd6c02d4b_6833_45b4_971a_05a4b04bab91);

pub struct D3d11Nv12ToRgbaScaler {
    dxgi_manager: IMFDXGIDeviceManager,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    proc_enum: Option<ID3D11VideoProcessorEnumerator>,
    processor: Option<ID3D11VideoProcessor>,
    out_tex: Option<ID3D11Texture2D>,
    staging_tex: Option<ID3D11Texture2D>,
    out_view: Option<ID3D11VideoProcessorOutputView>,
    up_stg: Option<ID3D11Texture2D>,
    up_tex: Option<ID3D11Texture2D>,
    up_w: u32,
    up_h: u32,
    up_fmt: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
    input_views: Vec<(usize, u32, ID3D11VideoProcessorInputView)>,
    cached_in_w: u32,
    cached_in_h: u32,
    cached_dst_w: u32,
    cached_dst_h: u32,
    cached_src_w: u32,
    cached_src_h: u32,
    cached_in_is_bgra: bool,
    is_bgra: bool,
    configured: bool,
}

impl D3d11Nv12ToRgbaScaler {
    pub fn new() -> Option<Self> {
        unsafe {
            let mut dev_opt = None;
            let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
            if D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                flags,
                None,
                D3D11_SDK_VERSION,
                Some(&mut dev_opt),
                None,
                None,
            )
            .is_err()
            {
                return None;
            }
            let device = dev_opt?;
            let context = device.GetImmediateContext().ok()?;
            if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(BOOL(1));
            }
            let video_device = device.cast::<ID3D11VideoDevice>().ok()?;
            let video_context = context.cast::<ID3D11VideoContext>().ok()?;
            let mut reset_token = 0u32;
            let mut mgr_opt = None;
            if MFCreateDXGIDeviceManager(&mut reset_token, &mut mgr_opt).is_err() {
                return None;
            }
            let dxgi_manager = mgr_opt?;
            if dxgi_manager.ResetDevice(&device, reset_token).is_err() {
                return None;
            }
            Some(Self {
                dxgi_manager,
                device,
                context,
                video_device,
                video_context,
                proc_enum: None,
                processor: None,
                out_tex: None,
                staging_tex: None,
                out_view: None,
                up_stg: None,
                up_tex: None,
                up_w: 0,
                up_h: 0,
                up_fmt: DXGI_FORMAT_NV12,
                input_views: Vec::with_capacity(4),
                cached_in_w: 0,
                cached_in_h: 0,
                cached_dst_w: 0,
                cached_dst_h: 0,
                cached_src_w: 0,
                cached_src_h: 0,
                cached_in_is_bgra: false,
                is_bgra: false,
                configured: false,
            })
        }
    }

    pub fn dxgi_mgr_ptr(&self) -> usize {
        self.dxgi_manager.as_raw() as usize
    }

    pub fn dxgi_manager(&self) -> &IMFDXGIDeviceManager {
        &self.dxgi_manager
    }

    fn clear_input_views(&mut self) {
        self.input_views.clear();
    }

    pub fn release_surfaces(&mut self) {
        self.input_views.clear();
        self.out_view = None;
        self.out_tex = None;
        self.staging_tex = None;
        self.up_stg = None;
        self.up_tex = None;
        self.up_w = 0;
        self.up_h = 0;
        self.processor = None;
        self.proc_enum = None;
        self.cached_in_w = 0;
        self.cached_in_h = 0;
        self.cached_dst_w = 0;
        self.cached_dst_h = 0;
        self.cached_src_w = 0;
        self.cached_src_h = 0;
        self.configured = false;
        unsafe {
            self.context.ClearState();
            self.context.Flush();
        }
    }

    fn ensure_pipeline(
        &mut self,
        in_w: u32,
        in_h: u32,
        dst_w: u32,
        dst_h: u32,
    ) -> Result<(), String> {
        if self.processor.is_some()
            && self.out_tex.is_some()
            && self.staging_tex.is_some()
            && self.out_view.is_some()
            && self.cached_in_w == in_w
            && self.cached_in_h == in_h
            && self.cached_dst_w == dst_w
            && self.cached_dst_h == dst_h
        {
            return Ok(());
        }

        self.input_views.clear();
        self.out_view = None;
        self.out_tex = None;
        self.staging_tex = None;
        self.processor = None;
        self.proc_enum = None;
        self.configured = false;

        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            InputWidth: in_w,
            InputHeight: in_h,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            OutputWidth: dst_w,
            OutputHeight: dst_h,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };

        unsafe {
            let pe = self
                .video_device
                .CreateVideoProcessorEnumerator(&content_desc)
                .map_err(|e| format!("CreateVideoProcessorEnumerator: {e}"))?;
            let proc = self
                .video_device
                .CreateVideoProcessor(&pe, 0)
                .map_err(|e| format!("CreateVideoProcessor: {e}"))?;

            let try_formats = [
                (DXGI_FORMAT_R8G8B8A8_UNORM, false),
                (DXGI_FORMAT_B8G8R8A8_UNORM, true),
            ];
            let mut created = None;
            for &(fmt, is_bgra) in &try_formats {
                let out_desc = D3D11_TEXTURE2D_DESC {
                    Width: dst_w,
                    Height: dst_h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: fmt,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32
                        | D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut out_tex: Option<ID3D11Texture2D> = None;
                if self
                    .device
                    .CreateTexture2D(&out_desc, None, Some(&mut out_tex))
                    .is_err()
                {
                    continue;
                }
                let Some(out_tex) = out_tex else { continue };
                let Ok(out_res) = out_tex.cast::<ID3D11Resource>() else {
                    continue;
                };
                let ov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                    },
                };
                let mut ov: Option<ID3D11VideoProcessorOutputView> = None;
                if self
                    .video_device
                    .CreateVideoProcessorOutputView(&out_res, &pe, &ov_desc, Some(&mut ov))
                    .is_err()
                {
                    continue;
                }
                let Some(ov) = ov else { continue };

                let st_desc = D3D11_TEXTURE2D_DESC {
                    Width: dst_w,
                    Height: dst_h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: fmt,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut staging_tex: Option<ID3D11Texture2D> = None;
                if self
                    .device
                    .CreateTexture2D(&st_desc, None, Some(&mut staging_tex))
                    .is_ok()
                {
                    if let Some(staging_tex) = staging_tex {
                        created = Some((out_tex, staging_tex, ov, is_bgra));
                        break;
                    }
                }
            }

            let Some((out_tex, staging_tex, ov, is_bgra)) = created else {
                return Err("VideoProcessor output texture creation failed".to_string());
            };
            self.proc_enum = Some(pe);
            self.processor = Some(proc);
            self.out_tex = Some(out_tex);
            self.staging_tex = Some(staging_tex);
            self.out_view = Some(ov);
            self.is_bgra = is_bgra;
            self.cached_in_w = in_w;
            self.cached_in_h = in_h;
            self.cached_dst_w = dst_w;
            self.cached_dst_h = dst_h;
            Ok(())
        }
    }

    fn ensure_upload_textures(
        &mut self,
        w: u32,
        h: u32,
        fmt: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
    ) -> Result<(), String> {
        if self.up_stg.is_some()
            && self.up_tex.is_some()
            && self.up_w == w
            && self.up_h == h
            && self.up_fmt == fmt
        {
            return Ok(());
        }
        self.input_views.clear();
        self.up_stg = None;
        self.up_tex = None;
        let stg_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: fmt,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            MiscFlags: 0,
        };
        let tex_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: fmt,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: if fmt == DXGI_FORMAT_NV12 {
                0
            } else {
                D3D11_BIND_SHADER_RESOURCE.0 as u32
            },
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        unsafe {
            let mut stg_opt = None;
            self.device
                .CreateTexture2D(&stg_desc, None, Some(&mut stg_opt))
                .map_err(|e| format!("CreateTexture2D upload staging: {e}"))?;
            let mut tex_opt = None;
            self.device
                .CreateTexture2D(&tex_desc, None, Some(&mut tex_opt))
                .map_err(|e| format!("CreateTexture2D upload default: {e}"))?;
            self.up_stg = Some(stg_opt.ok_or("null upload staging")?);
            self.up_tex = Some(tex_opt.ok_or("null upload tex")?);
        }
        self.up_w = w;
        self.up_h = h;
        self.up_fmt = fmt;
        Ok(())
    }

    pub fn convert_nv12_slice_to_rgba(
        &mut self,
        slice: &[u8],
        dec_w: u32,
        dec_h: u32,
        dec_stride: u32,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
        out_rgba: &mut [u8],
    ) -> Result<(), String> {
        let w = dec_w.max(2) & !1;
        let h = dec_h.max(2) & !1;
        let stride = dec_stride.max(w) as usize;
        let min_len = stride
            .saturating_mul(h as usize + (h as usize / 2).saturating_sub(1))
            .saturating_add(w as usize);
        if slice.len() < min_len {
            return Err("nv12 slice too small".to_string());
        }
        self.ensure_upload_textures(w, h, DXGI_FORMAT_NV12)?;
        let stg = self.up_stg.as_ref().ok_or("no up_stg")?;
        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(stg, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))
                .map_err(|e| format!("Map upload staging: {e}"))?;
            let dst_ptr = mapped.pData as *mut u8;
            let mapped_pitch = mapped.RowPitch as usize;
            if !dst_ptr.is_null() && mapped_pitch >= w as usize {
                let copy_w = w as usize;
                for y in 0..(h as usize) {
                    std::ptr::copy_nonoverlapping(
                        slice.as_ptr().add(y * stride),
                        dst_ptr.add(y * mapped_pitch),
                        copy_w,
                    );
                }
                let uv_src = (h as usize) * stride;
                let uv_dst = (h as usize) * mapped_pitch;
                for y in 0..((h as usize) / 2) {
                    std::ptr::copy_nonoverlapping(
                        slice.as_ptr().add(uv_src + y * stride),
                        dst_ptr.add(uv_dst + y * mapped_pitch),
                        copy_w,
                    );
                }
            }
            self.context.Unmap(stg, 0);
            let up_tex = self.up_tex.as_ref().ok_or("no up_tex")?;
            self.context.CopyResource(up_tex, stg);
        }
        let up_tex = self.up_tex.clone().ok_or("no up_tex")?;
        self.convert_tex_to_rgba_inner(&up_tex, 0, false, src_w, src_h, dst_w, dst_h, out_rgba)
    }

    pub fn convert_bgra_slice_to_rgba(
        &mut self,
        slice: &[u8],
        src_w: u32,
        src_h: u32,
        stride: i32,
        dst_w: u32,
        dst_h: u32,
        out_rgba: &mut [u8],
    ) -> Result<(), String> {
        let sw = src_w.max(2);
        let sh = src_h.max(2);
        let row_bytes = (stride.unsigned_abs() as usize).max((sw as usize) * 4);
        if slice.len() < row_bytes.saturating_mul(sh as usize) {
            return Err("bgra slice too small".to_string());
        }
        self.ensure_upload_textures(sw, sh, DXGI_FORMAT_B8G8R8A8_UNORM)?;
        let stg = self.up_stg.as_ref().ok_or("no up_stg")?;
        let bottom_up = stride < 0;
        let copy_bytes = (sw as usize) * 4;
        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(stg, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))
                .map_err(|e| format!("Map bgra upload staging: {e}"))?;
            let dst_ptr = mapped.pData as *mut u8;
            let mapped_pitch = mapped.RowPitch as usize;
            if !dst_ptr.is_null() && mapped_pitch >= copy_bytes {
                for dy in 0..(sh as usize) {
                    let sy = if bottom_up { (sh as usize) - 1 - dy } else { dy };
                    std::ptr::copy_nonoverlapping(
                        slice.as_ptr().add(sy * row_bytes),
                        dst_ptr.add(dy * mapped_pitch),
                        copy_bytes,
                    );
                }
            }
            self.context.Unmap(stg, 0);
            let up_tex = self.up_tex.as_ref().ok_or("no up_tex")?;
            self.context.CopyResource(up_tex, stg);
        }
        let up_tex = self.up_tex.clone().ok_or("no up_tex")?;
        self.convert_tex_to_rgba_inner(&up_tex, 0, true, sw, sh, dst_w, dst_h, out_rgba)
    }

    pub fn convert_nv12_tex_to_rgba(
        &mut self,
        in_tex: &ID3D11Texture2D,
        subresource_idx: u32,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
        out_rgba: &mut [u8],
    ) -> Result<(), String> {
        self.convert_tex_to_rgba_inner(
            in_tex,
            subresource_idx,
            false,
            src_w,
            src_h,
            dst_w,
            dst_h,
            out_rgba,
        )
    }

    fn convert_tex_to_rgba_inner(
        &mut self,
        in_tex: &ID3D11Texture2D,
        subresource_idx: u32,
        in_is_bgra: bool,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
        out_rgba: &mut [u8],
    ) -> Result<(), String> {
        let needed = (dst_w.max(1) as usize) * (dst_h.max(1) as usize) * 4;
        if out_rgba.len() < needed {
            return Err("output buffer too small".to_string());
        }
        let mut in_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            in_tex.GetDesc(&mut in_desc);
        }
        let in_w = in_desc.Width.max(2);
        let in_h = in_desc.Height.max(2);
        let dw = dst_w.max(1);
        let dh = dst_h.max(1);
        self.ensure_pipeline(in_w, in_h, dw, dh)?;

        let tex_key = in_tex.as_raw() as usize;
        let iv_pos = self
            .input_views
            .iter()
            .position(|(k, sub, _)| *k == tex_key && *sub == subresource_idx);
        let iv = if let Some(idx) = iv_pos {
            self.input_views[idx].2.clone()
        } else {
            let pe = self.proc_enum.as_ref().ok_or("no proc_enum")?;
            let in_res: ID3D11Resource = in_tex
                .cast()
                .map_err(|e| format!("in_tex cast ID3D11Resource: {e}"))?;
            let iv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: subresource_idx,
                    },
                },
            };
            let mut iv_opt: Option<ID3D11VideoProcessorInputView> = None;
            unsafe {
                self.video_device
                    .CreateVideoProcessorInputView(&in_res, pe, &iv_desc, Some(&mut iv_opt))
                    .map_err(|e| format!("CreateVideoProcessorInputView: {e}"))?;
            }
            let new_iv = iv_opt.ok_or("null input view")?;
            if self.input_views.len() >= 2 {
                self.input_views.remove(0);
            }
            self.input_views
                .push((tex_key, subresource_idx, new_iv.clone()));
            new_iv
        };

        let proc = self.processor.as_ref().ok_or("no proc")?;
        let ov = self.out_view.as_ref().ok_or("no out_view")?;
        let out_tex = self.out_tex.as_ref().ok_or("no out_tex")?;
        let staging_tex = self.staging_tex.as_ref().ok_or("no staging_tex")?;

        let crop_w = src_w.clamp(2, in_w) as i32;
        let crop_h = src_h.clamp(2, in_h) as i32;
        if !self.configured
            || self.cached_src_w != crop_w as u32
            || self.cached_src_h != crop_h as u32
            || self.cached_in_is_bgra != in_is_bgra
        {
            let src_rect = RECT {
                left: 0,
                top: 0,
                right: crop_w,
                bottom: crop_h,
            };
            let dst_rect = RECT {
                left: 0,
                top: 0,
                right: dw as i32,
                bottom: dh as i32,
            };
            let in_cs = if in_is_bgra {
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
            } else {
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709
            };
            unsafe {
                self.video_context
                    .VideoProcessorSetStreamAutoProcessingMode(proc, 0, BOOL(0));
                self.video_context
                    .VideoProcessorSetStreamSourceRect(proc, 0, BOOL(1), Some(&src_rect));
                self.video_context
                    .VideoProcessorSetStreamDestRect(proc, 0, BOOL(1), Some(&dst_rect));
                self.video_context
                    .VideoProcessorSetOutputTargetRect(proc, BOOL(1), Some(&dst_rect));
                self.video_context.VideoProcessorSetOutputAlphaFillMode(
                    proc,
                    D3D11_VIDEO_PROCESSOR_ALPHA_FILL_MODE_OPAQUE,
                    0,
                );
                if let Ok(vc1) = self.video_context.cast::<ID3D11VideoContext1>() {
                    vc1.VideoProcessorSetStreamColorSpace1(proc, 0, in_cs);
                    vc1.VideoProcessorSetOutputColorSpace1(
                        proc,
                        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                    );
                }
            }
            self.cached_src_w = crop_w as u32;
            self.cached_src_h = crop_h as u32;
            self.cached_in_is_bgra = in_is_bgra;
            self.configured = true;
        }

        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: BOOL(1),
            OutputIndex: 0,
            InputFrameOrField: 0,
            PastFrames: 0,
            FutureFrames: 0,
            ppPastSurfaces: std::ptr::null_mut(),
            pInputSurface: ManuallyDrop::new(Some(iv)),
            ppFutureSurfaces: std::ptr::null_mut(),
            ppPastSurfacesRight: std::ptr::null_mut(),
            pInputSurfaceRight: ManuallyDrop::new(None),
            ppFutureSurfacesRight: std::ptr::null_mut(),
        };
        let streams = [stream];
        let blt_res = unsafe { self.video_context.VideoProcessorBlt(proc, ov, 0, &streams) };
        let [mut stream_cleanup] = streams;
        unsafe {
            let _ = ManuallyDrop::take(&mut stream_cleanup.pInputSurface);
        }
        blt_res.map_err(|e| format!("VideoProcessorBlt: {e}"))?;

        unsafe {
            self.context.CopyResource(staging_tex, out_tex);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(staging_tex, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| format!("Map staging: {e}"))?;
            let row_bytes = (dw as usize) * 4;
            let pitch = mapped.RowPitch as usize;
            let src_ptr = mapped.pData as *const u8;
            if !src_ptr.is_null() {
                if pitch == row_bytes {
                    std::ptr::copy_nonoverlapping(src_ptr, out_rgba.as_mut_ptr(), needed);
                } else {
                    for y in 0..(dh as usize) {
                        std::ptr::copy_nonoverlapping(
                            src_ptr.add(y * pitch),
                            out_rgba.as_mut_ptr().add(y * row_bytes),
                            row_bytes,
                        );
                    }
                }
            }
            self.context.Unmap(staging_tex, 0);
        }
        if self.is_bgra {
            for px in out_rgba[..needed].chunks_exact_mut(4) {
                px.swap(0, 2);
            }
        }
        Ok(())
    }
}

impl Drop for D3d11Nv12ToRgbaScaler {
    fn drop(&mut self) {
        self.release_surfaces();
    }
}

unsafe fn configure_dec_attrs(mft: &IMFTransform, use_d3d: bool, is_async: bool) {
    if let Ok(attrs) = mft.GetAttributes() {
        if is_async {
            let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
        }
        let _ = attrs.SetUINT32(&CODECAPI_AV_LOW_LATENCY_MODE, 1);
        if use_d3d {
            let _ = attrs.SetUINT32(&CODECAPI_AVDecVideoAcceleration_H264, 1);
        }
    }
    if let Ok(api) = mft.cast::<ICodecAPI>() {
        let v_one = VARIANT::from(1u32);
        let _ = api.SetValue(&CODECAPI_AV_LOW_LATENCY_MODE, &v_one);
        if use_d3d {
            let v_true = VARIANT::from(true);
            let _ = api
                .SetValue(&CODECAPI_AVDecVideoAcceleration_H264, &v_true)
                .or_else(|_| api.SetValue(&CODECAPI_AVDecVideoAcceleration_H264, &v_one));
        }
    }
}

pub struct MftH264Decoder {
    transform: ManuallyDrop<IMFTransform>,
    event_gen: Option<IMFMediaEventGenerator>,
    need_input_count: usize,
    have_output_count: usize,
    in_stream_id: u32,
    out_stream_id: u32,
    output_sample: Option<IMFSample>,
    output_buffer: Option<IMFMediaBuffer>,
    gpu_scaler: Option<D3d11Nv12ToRgbaScaler>,
    pub dec_width: u32,
    pub dec_height: u32,
    pub dec_stride: u32,
}

impl MftH264Decoder {
    pub fn new(width: u32, height: u32, sps: &[u8], pps: &[u8]) -> Result<Self, String> {
        Self::create_with_options(width, height, sps, pps, false)
    }

    pub fn new_gpu_dxva(width: u32, height: u32, sps: &[u8], pps: &[u8]) -> Result<Self, String> {
        Self::create_with_options(width, height, sps, pps, true)
    }

    fn create_with_options(
        width: u32,
        height: u32,
        sps: &[u8],
        pps: &[u8],
        use_d3d: bool,
    ) -> Result<Self, String> {
        crate::recorder::engine::ensure_mf_initialized()?;

        let scaler_opt = if use_d3d {
            D3d11Nv12ToRgbaScaler::new()
        } else {
            None
        };

        let input_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };
        let output_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };

        let flag_passes = [
            MFT_ENUM_FLAG(
                MFT_ENUM_FLAG_SYNCMFT.0
                    | MFT_ENUM_FLAG_ASYNCMFT.0
                    | MFT_ENUM_FLAG_HARDWARE.0
                    | MFT_ENUM_FLAG_SORTANDFILTER.0,
            ),
            MFT_ENUM_FLAG(MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0),
        ];

        let mut selected: Option<(
            IMFTransform,
            Option<IMFMediaEventGenerator>,
            u32,
            u32,
            u32,
            u32,
            bool,
        )> = None;
        let mut sw_cand: Option<(
            IMFTransform,
            Option<IMFMediaEventGenerator>,
            u32,
            u32,
            u32,
            u32,
            bool,
        )> = None;
        let frame_size_packed = ((width as u64) << 32) | (height as u64);

        for flags in flag_passes {
            if selected.is_some() {
                break;
            }
            let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;

            unsafe {
                if MFTEnumEx(
                    MFT_CATEGORY_VIDEO_DECODER_GUID,
                    flags,
                    Some(&input_info as *const MFT_REGISTER_TYPE_INFO),
                    Some(&output_info as *const MFT_REGISTER_TYPE_INFO),
                    &mut activates_ptr,
                    &mut count,
                )
                .is_err()
                {
                    continue;
                }
                if count == 0 || activates_ptr.is_null() {
                    continue;
                }

                let slice = std::slice::from_raw_parts_mut(activates_ptr, count as usize);
                for slot in slice.iter_mut() {
                    if let Some(activate) = slot.take() {
                        if selected.is_some() {
                            continue;
                        }
                        if let Ok(mft) = activate.ActivateObject::<IMFTransform>() {
                            let attrs_res = mft.GetAttributes();
                            let is_async = attrs_res
                                .as_ref()
                                .ok()
                                .and_then(|a| a.GetUINT32(&MF_TRANSFORM_ASYNC).ok())
                                .unwrap_or(0)
                                != 0;
                            let d3d_aware = attrs_res.as_ref().ok().is_some_and(|a| {
                                a.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) != 0
                                    || a.GetUINT32(&MF_SA_D3D_AWARE).unwrap_or(0) != 0
                            });
                            configure_dec_attrs(&mft, use_d3d && scaler_opt.is_some(), is_async);

                            let ev_gen = if is_async {
                                mft.cast::<IMFMediaEventGenerator>().ok()
                            } else {
                                None
                            };
                            if is_async && ev_gen.is_none() {
                                continue;
                            }

                            let mut in_id = 0u32;
                            let mut out_id = 0u32;
                            let _ = mft.GetStreamIDs(
                                std::slice::from_mut(&mut in_id),
                                std::slice::from_mut(&mut out_id),
                            );

                            let mut bound_d3d = false;
                            if let Some(ref sc) = scaler_opt {
                                if mft
                                    .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, sc.dxgi_mgr_ptr())
                                    .is_ok()
                                {
                                    bound_d3d = true;
                                }
                            }

                            if let Ok(in_type) = MFCreateMediaType() {
                                let _ = in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
                                let _ = in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264);
                                let _ = in_type.SetUINT64(&MF_MT_FRAME_SIZE, frame_size_packed);
                                let _ = in_type.SetUINT32(
                                    &MF_MT_INTERLACE_MODE,
                                    MFVideoInterlace_Progressive.0 as u32,
                                );
                                if !sps.is_empty() && !pps.is_empty() {
                                    let mut seq_blob =
                                        Vec::with_capacity(sps.len() + pps.len() + 8);
                                    seq_blob.extend_from_slice(&[0, 0, 0, 1]);
                                    seq_blob.extend_from_slice(sps);
                                    seq_blob.extend_from_slice(&[0, 0, 0, 1]);
                                    seq_blob.extend_from_slice(pps);
                                    let _ = in_type
                                        .SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &seq_blob);
                                }

                                let configure_io = |d3d_active: bool| -> Option<(u32, u32)> {
                                    if !d3d_active {
                                        let _ = mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
                                    }
                                    if mft.SetInputType(in_id, &in_type, 0).is_err() {
                                        return None;
                                    }
                                    let mut dw = width;
                                    let mut dh = height;
                                    for idx in 0..32 {
                                        let Ok(avail_out) = mft.GetOutputAvailableType(out_id, idx)
                                        else {
                                            break;
                                        };
                                        if avail_out.GetGUID(&MF_MT_SUBTYPE)
                                            == Ok(MFVideoFormat_NV12)
                                        {
                                            if let Ok(packed) =
                                                avail_out.GetUINT64(&MF_MT_FRAME_SIZE)
                                            {
                                                let w = (packed >> 32) as u32;
                                                let h = (packed & 0xFFFF_FFFF) as u32;
                                                if w > 0 && h > 0 {
                                                    dw = w;
                                                    dh = h;
                                                }
                                            }
                                            if mft.SetOutputType(out_id, &avail_out, 0).is_ok() {
                                                return Some((dw, dh));
                                            }
                                        }
                                    }
                                    None
                                };

                                let mut dims_opt = configure_io(bound_d3d);
                                if dims_opt.is_none() && bound_d3d {
                                    bound_d3d = false;
                                    dims_opt = configure_io(false);
                                }

                                if let Some((dec_w, dec_h)) = dims_opt {
                                    let _ = mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                                    let _ = mft.ProcessMessage(
                                        MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
                                        0,
                                    );
                                    let _ = mft.ProcessMessage(
                                        MFT_MESSAGE_NOTIFY_START_OF_STREAM,
                                        0,
                                    );
                                    let cand = (mft, ev_gen, in_id, out_id, dec_w, dec_h, bound_d3d);
                                    if !use_d3d || scaler_opt.is_none() || (bound_d3d && d3d_aware) {
                                        selected = Some(cand);
                                    } else if bound_d3d {
                                        if sw_cand.as_ref().is_none_or(|c| !c.6) {
                                            sw_cand = Some(cand);
                                        }
                                    } else if sw_cand.is_none() {
                                        sw_cand = Some(cand);
                                    }
                                }
                            }
                        }
                    }
                }
                CoTaskMemFree(Some(activates_ptr as *const c_void));
            }
        }

        let (transform, event_gen, in_stream_id, out_stream_id, dec_width, dec_height, bound_d3d) =
            selected
                .or(sw_cand)
                .ok_or_else(|| "failed to configure H264 MFT decoder".to_string())?;
        let _ = bound_d3d;

        let aligned_w = (dec_width.max(width) + 127) & !127;
        let aligned_h = (dec_height.max(height) + 31) & !31;
        let buf_cap = ((aligned_w * aligned_h * 3) / 2).max(4 * 1024 * 1024);

        let (output_sample, output_buffer) = unsafe {
            let out_info = transform
                .GetOutputStreamInfo(out_stream_id)
                .map_err(|e| format!("decoder GetOutputStreamInfo: {e}"))?;
            let provides = (out_info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                    | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32))
                != 0;
            if provides {
                (None, None)
            } else {
                let alloc_sz = out_info.cbSize.max(buf_cap);
                let out_buf = MFCreateMemoryBuffer(alloc_sz)
                    .map_err(|e| format!("decoder MFCreateMemoryBuffer: {e}"))?;
                let s = MFCreateSample()
                    .map_err(|e| format!("decoder MFCreateSample: {e}"))?;
                s.AddBuffer(&out_buf)
                    .map_err(|e| format!("decoder AddBuffer: {e}"))?;
                (Some(s), Some(out_buf))
            }
        };

        let dec_stride = unsafe {
            transform
                .GetOutputCurrentType(out_stream_id)
                .ok()
                .and_then(|mt| mt.GetUINT32(&MF_MT_DEFAULT_STRIDE).ok())
                .map(|s| (s as i32).unsigned_abs())
                .filter(|&s| s >= dec_width)
                .unwrap_or(dec_width)
        };

        let mut dec = Self {
            transform: ManuallyDrop::new(transform),
            event_gen,
            need_input_count: 0,
            have_output_count: 0,
            in_stream_id,
            out_stream_id,
            output_sample,
            output_buffer,
            gpu_scaler: scaler_opt,
            dec_width,
            dec_height,
            dec_stride,
        };
        dec.pump_events();
        Ok(dec)
    }

    fn pump_events(&mut self) {
        let Some(ref ev_gen) = self.event_gen else {
            return;
        };
        unsafe {
            for _ in 0..32 {
                match ev_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                    Ok(event) => {
                        if let Ok(ev_type) = event.GetType() {
                            if ev_type == 601 {
                                self.need_input_count =
                                    self.need_input_count.saturating_add(1);
                            } else if ev_type == 602 {
                                self.have_output_count =
                                    self.have_output_count.saturating_add(1);
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        }
    }

    pub fn push_annex_b(
        &mut self,
        annex_b: &[u8],
        sample_time_hns: i64,
    ) -> Result<(), String> {
        if self.event_gen.is_some() {
            self.pump_events();
            if self.need_input_count == 0 {
                for _ in 0..20 {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                    self.pump_events();
                    if self.need_input_count > 0 {
                        break;
                    }
                }
                if self.need_input_count == 0 {
                    return Err("async decoder not ready for input".to_string());
                }
            }
            self.need_input_count -= 1;
        }
        unsafe {
            let sample = MFCreateSample().map_err(|e| format!("MFCreateSample: {e}"))?;
            let buf = MFCreateMemoryBuffer(annex_b.len().max(64) as u32)
                .map_err(|e| format!("MFCreateMemoryBuffer: {e}"))?;
            let mut ptr: *mut u8 = std::ptr::null_mut();
            if buf.Lock(&mut ptr, None, None).is_ok() {
                if !ptr.is_null() && !annex_b.is_empty() {
                    std::ptr::copy_nonoverlapping(annex_b.as_ptr(), ptr, annex_b.len());
                    let _ = buf.SetCurrentLength(annex_b.len() as u32);
                }
                let _ = buf.Unlock();
            }
            sample
                .AddBuffer(&buf)
                .map_err(|e| format!("AddBuffer: {e}"))?;
            let _ = sample.SetSampleTime(sample_time_hns);
            let res = self
                .transform
                .ProcessInput(self.in_stream_id, &sample, 0)
                .map_err(|e| format!("decoder ProcessInput: {e}"));
            self.pump_events();
            res
        }
    }

    pub fn pull_nv12_frame<F>(&mut self, mut on_frame: F) -> bool
    where
        F: FnMut(&[u8], u32, u32),
    {
        self.pull_nv12_frame_with_pts(|slice, w, h, _stride, _pts| on_frame(slice, w, h))
    }

    fn pull_raw_sample(&mut self) -> Option<IMFSample> {
        unsafe {
            loop {
                if self.event_gen.is_some() {
                    self.pump_events();
                    if self.have_output_count == 0 {
                        return None;
                    }
                    self.have_output_count -= 1;
                }
                if let (Some(ref s), Some(ref ob)) = (&self.output_sample, &self.output_buffer) {
                    let _ = ob.SetCurrentLength(0);
                    let _ = s.RemoveAllBuffers();
                    let _ = s.AddBuffer(ob);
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
                let produced = ManuallyDrop::take(&mut out_data[0].pSample);

                match hr {
                    Ok(()) => {
                        if let Some(sample) = produced {
                            return Some(sample);
                        }
                        return None;
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        if let Some(ref mut sc) = self.gpu_scaler {
                            sc.clear_input_views();
                        }
                        for idx in 0..32 {
                            let Ok(avail_out) = self
                                .transform
                                .GetOutputAvailableType(self.out_stream_id, idx)
                            else {
                                break;
                            };
                            if avail_out.GetGUID(&MF_MT_SUBTYPE) == Ok(MFVideoFormat_NV12) {
                                if let Ok(packed) = avail_out.GetUINT64(&MF_MT_FRAME_SIZE) {
                                    let w = (packed >> 32) as u32;
                                    let h = (packed & 0xFFFF_FFFF) as u32;
                                    if w > 0 && h > 0 {
                                        self.dec_width = w;
                                        self.dec_height = h;
                                    }
                                }
                                if self
                                    .transform
                                    .SetOutputType(self.out_stream_id, &avail_out, 0)
                                    .is_ok()
                                {
                                    self.dec_stride = self
                                        .transform
                                        .GetOutputCurrentType(self.out_stream_id)
                                        .ok()
                                        .and_then(|mt| mt.GetUINT32(&MF_MT_DEFAULT_STRIDE).ok())
                                        .map(|s| (s as i32).unsigned_abs())
                                        .filter(|&s| s >= self.dec_width)
                                        .unwrap_or(self.dec_width);
                                    let needed = (((self.dec_width.max(self.dec_stride) + 127)
                                        * (self.dec_height + 31)
                                        * 3)
                                        / 2)
                                        .max(4 * 1024 * 1024);
                                    let mut alloc_sz = needed;
                                    let mut provides = false;
                                    if let Ok(out_info) =
                                        self.transform.GetOutputStreamInfo(self.out_stream_id)
                                    {
                                        provides = (out_info.dwFlags
                                            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                                                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0
                                                    as u32))
                                            != 0;
                                        alloc_sz = out_info.cbSize.max(needed);
                                    }
                                    if provides {
                                        self.output_sample = None;
                                        self.output_buffer = None;
                                    } else if let (Ok(new_buf), Ok(s)) =
                                        (MFCreateMemoryBuffer(alloc_sz), MFCreateSample())
                                    {
                                        let _ = s.AddBuffer(&new_buf);
                                        self.output_buffer = Some(new_buf);
                                        self.output_sample = Some(s);
                                    }
                                    break;
                                }
                            }
                        }
                        continue;
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return None,
                    Err(_) => return None,
                }
            }
        }
    }

    pub fn pull_frame_rgba_scaled<F>(
        &mut self,
        skip_convert: bool,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
        out_rgba: &mut [u8],
        mut cpu_nv12_fallback: F,
    ) -> Option<Option<i64>>
    where
        F: FnMut(&[u8], u32, u32, u32, &mut [u8]) -> bool,
    {
        let sample = self.pull_raw_sample()?;
        unsafe {
            let sample_pts_hns = sample.GetSampleTime().ok();
            if skip_convert {
                return Some(sample_pts_hns);
            }
            if let Some(ref mut scaler) = self.gpu_scaler {
                if let Ok(buf) = sample.GetBufferByIndex(0) {
                    if let Ok(dxgi_buf) = buf.cast::<IMFDXGIBuffer>() {
                        let mut tex_raw: *mut c_void = std::ptr::null_mut();
                        if dxgi_buf
                            .GetResource(&ID3D11Texture2D::IID, &mut tex_raw)
                            .is_ok()
                            && !tex_raw.is_null()
                        {
                            let in_tex = ID3D11Texture2D::from_raw(tex_raw);
                            let subresource = dxgi_buf.GetSubresourceIndex().unwrap_or(0);
                            if scaler
                                .convert_nv12_tex_to_rgba(
                                    &in_tex,
                                    subresource,
                                    src_w,
                                    src_h,
                                    dst_w,
                                    dst_h,
                                    out_rgba,
                                )
                                .is_ok()
                            {
                                return Some(sample_pts_hns);
                            }
                        }
                    }
                }
            }
            if let Ok(media_buf) = sample.ConvertToContiguousBuffer() {
                let mut raw_ptr: *mut u8 = std::ptr::null_mut();
                let mut cur_len = 0u32;
                if media_buf.Lock(&mut raw_ptr, None, Some(&mut cur_len)).is_ok() {
                    let ok = if !raw_ptr.is_null() && cur_len > 0 {
                        let slice = std::slice::from_raw_parts(raw_ptr, cur_len as usize);
                        let gpu_ok = self
                            .gpu_scaler
                            .as_mut()
                            .is_some_and(|scaler| {
                                scaler
                                    .convert_nv12_slice_to_rgba(
                                        slice,
                                        self.dec_width,
                                        self.dec_height,
                                        self.dec_stride,
                                        src_w,
                                        src_h,
                                        dst_w,
                                        dst_h,
                                        out_rgba,
                                    )
                                    .is_ok()
                            });
                        gpu_ok
                            || cpu_nv12_fallback(
                                slice,
                                self.dec_width,
                                self.dec_height,
                                self.dec_stride,
                                out_rgba,
                            )
                    } else {
                        false
                    };
                    let _ = media_buf.Unlock();
                    if ok {
                        return Some(sample_pts_hns);
                    }
                }
            }
        }
        None
    }

    pub fn pull_nv12_frame_with_pts<F>(&mut self, mut on_frame: F) -> bool
    where
        F: FnMut(&[u8], u32, u32, u32, Option<i64>),
    {
        let Some(sample) = self.pull_raw_sample() else {
            return false;
        };
        unsafe {
            let sample_pts_hns = sample.GetSampleTime().ok();
            if let Ok(media_buf) = sample.ConvertToContiguousBuffer() {
                let mut raw_ptr: *mut u8 = std::ptr::null_mut();
                let mut cur_len = 0u32;
                if media_buf.Lock(&mut raw_ptr, None, Some(&mut cur_len)).is_ok() {
                    if !raw_ptr.is_null() && cur_len > 0 {
                        let slice = std::slice::from_raw_parts(raw_ptr, cur_len as usize);
                        on_frame(
                            slice,
                            self.dec_width,
                            self.dec_height,
                            self.dec_stride,
                            sample_pts_hns,
                        );
                    }
                    let _ = media_buf.Unlock();
                }
            }
        }
        true
    }
}

impl MftH264Decoder {
    pub fn trim_surfaces(&mut self) {
        if let Some(ref mut scaler) = self.gpu_scaler {
            scaler.release_surfaces();
        }
    }

    pub fn flush(&mut self) {
        if let Some(ref mut scaler) = self.gpu_scaler {
            scaler.clear_input_views();
        }
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }
    }

    pub fn drain(&mut self) {
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }
        if self.event_gen.is_some() {
            for _ in 0..30 {
                self.pump_events();
                if self.have_output_count > 0 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
    }
}

impl Drop for MftH264Decoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
        }
        self.output_sample = None;
        self.output_buffer = None;
        unsafe {
            ManuallyDrop::drop(&mut self.transform);
        }
        if let Some(ref mut scaler) = self.gpu_scaler {
            scaler.release_surfaces();
        }
        self.gpu_scaler = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn test_dxva_decode_scales_without_cpu_fallback() {
        let _ = crate::recorder::engine::ensure_mf_initialized();
        let ring = RingBuffer::new(Duration::from_secs(10), 120);
        let codec_info = Arc::new(Mutex::new(None));
        let Ok(mut enc) = HardwareH264Encoder::new_standalone_opt(
            640,
            360,
            15,
            2_000_000,
            15,
            1_000,
            &codec_info,
            true,
        ) else {
            return;
        };
        let nv12 = vec![128u8; (640 * 360 * 3) / 2];
        let mut scratch = Vec::new();
        for i in 0..8u64 {
            let _ = enc.encode_nv12_bytes(
                &nv12,
                1000 + i * 66,
                (i as i64) * 666_666,
                666_666,
                i == 0,
                &mut scratch,
                &ring,
                &codec_info,
            );
        }
        drop(enc);
        let snap = ring.snapshot_range(0, u64::MAX);
        let mut pkts = Vec::new();
        let _ = snap.for_each_video_gop(|gop| {
            pkts.extend_from_slice(gop);
            Ok(())
        });
        let info = codec_info.lock().ok().and_then(|g| g.clone());
        let (sps, pps) = info.map(|c| (c.sps, c.pps)).unwrap_or_default();
        if pkts.is_empty() || sps.is_empty() || pps.is_empty() {
            return;
        }
        let Ok(mut dec) = MftH264Decoder::new_gpu_dxva(640, 360, &sps, &pps) else {
            return;
        };
        let mut ab = Vec::new();
        let mut rgba = vec![0u8; 320 * 180 * 4];
        let mut gpu_frames = 0usize;
        for (i, p) in pkts.iter().enumerate() {
            crate::editor::export::avcc_to_annex_b(
                &p.data,
                p.is_keyframe || i == 0,
                &sps,
                &pps,
                &mut ab,
            );
            if dec.push_annex_b(&ab, (i as i64) * 666_666).is_ok() {
                while dec
                    .pull_frame_rgba_scaled(
                        false,
                        640,
                        360,
                        320,
                        180,
                        &mut rgba,
                        |_, _, _, _, _| false,
                    )
                    .is_some()
                {
                    gpu_frames += 1;
                }
            }
        }
        dec.drain();
        while dec
            .pull_frame_rgba_scaled(
                false,
                640,
                360,
                320,
                180,
                &mut rgba,
                |_, _, _, _, _| false,
            )
            .is_some()
        {
            gpu_frames += 1;
        }
        dec.trim_surfaces();
        drop(dec);
        assert!(gpu_frames > 0);
    }
}


