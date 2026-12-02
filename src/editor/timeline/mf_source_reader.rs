use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use windows::core::{Interface, GUID, HRESULT};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaType, IMFSample,
    MFCreateMediaType, MFMediaType_Audio, MFMediaType_Video, MFVideoFormat_NV12,
    MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SOURCE_READER_D3D_MANAGER,
};

const MF_SOURCE_READER_ALL_STREAMS: u32 = 0xFFFF_FFFE;
const MF_SOURCE_READER_FIRST_AUDIO_STREAM: u32 = 0xFFFF_FFFD;
const MF_SOURCE_READER_FIRST_VIDEO_STREAM: u32 = 0xFFFF_FFFC;
const MF_SOURCE_READERF_ERROR: u32 = 0x0000_0001;
const MF_SOURCE_READERF_ENDOFSTREAM: u32 = 0x0000_0002;
const MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED: u32 = 0x0000_0010;

const MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING_GUID: GUID =
    GUID::from_u128(0xfb394f3d_ccf1_42ee_bbb3_f9b845d5681d);
const MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS_GUID: GUID =
    GUID::from_u128(0xa634a91c_822b_41b9_a494_4de4643612b0);
const MF_MT_DEFAULT_STRIDE_GUID: GUID =
    GUID::from_u128(0x644b4e48_1e02_4516_b0eb_c01ca9d49ac6);
const MF_VIDEO_FORMAT_RGB32_GUID: GUID =
    GUID::from_u128(0x00000016_0000_0010_8000_00aa00389b71);
const MF_VIDEO_FORMAT_ARGB32_GUID: GUID =
    GUID::from_u128(0x00000015_0000_0010_8000_00aa00389b71);
const MF_AUDIO_FORMAT_FLOAT_GUID: GUID =
    GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
const MF_AUDIO_FORMAT_PCM_GUID: GUID =
    GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
const MF_MT_AUDIO_BLOCK_ALIGNMENT_GUID: GUID =
    GUID::from_u128(0x322de230_9eeb_43bd_ab7a_ff412251541d);
const MF_MT_AUDIO_AVG_BYTES_PER_SECOND_GUID: GUID =
    GUID::from_u128(0x1aab75c8_cfef_451c_ab95_ac034b8e1731);

#[repr(C)]
pub struct PropVariantSeekI64 {
    pub vt: u16,
    pub w_reserved1: u16,
    pub w_reserved2: u16,
    pub w_reserved3: u16,
    pub h_val: i64,
    pub pad: u64,
}

#[repr(C)]
pub struct IMFSourceReaderRaw {
    pub vtbl: *const IMFSourceReaderVtbl,
}

#[repr(C)]
pub struct IMFSourceReaderVtbl {
    pub query_interface: unsafe extern "system" fn(
        *mut IMFSourceReaderRaw,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT,
    pub add_ref: unsafe extern "system" fn(*mut IMFSourceReaderRaw) -> u32,
    pub release: unsafe extern "system" fn(*mut IMFSourceReaderRaw) -> u32,
    pub get_stream_selection:
        unsafe extern "system" fn(*mut IMFSourceReaderRaw, u32, *mut i32) -> HRESULT,
    pub set_stream_selection:
        unsafe extern "system" fn(*mut IMFSourceReaderRaw, u32, i32) -> HRESULT,
    pub get_native_media_type: unsafe extern "system" fn(
        *mut IMFSourceReaderRaw,
        u32,
        u32,
        *mut *mut c_void,
    ) -> HRESULT,
    pub get_current_media_type:
        unsafe extern "system" fn(*mut IMFSourceReaderRaw, u32, *mut *mut c_void) -> HRESULT,
    pub set_current_media_type: unsafe extern "system" fn(
        *mut IMFSourceReaderRaw,
        u32,
        *mut u32,
        *mut c_void,
    ) -> HRESULT,
    pub set_current_position: unsafe extern "system" fn(
        *mut IMFSourceReaderRaw,
        *const GUID,
        *const PropVariantSeekI64,
    ) -> HRESULT,
    pub read_sample: unsafe extern "system" fn(
        *mut IMFSourceReaderRaw,
        u32,
        u32,
        *mut u32,
        *mut u32,
        *mut i64,
        *mut *mut c_void,
    ) -> HRESULT,
    pub flush: unsafe extern "system" fn(*mut IMFSourceReaderRaw, u32) -> HRESULT,
    pub get_service_for_stream: unsafe extern "system" fn(
        *mut IMFSourceReaderRaw,
        u32,
        *const GUID,
        *const GUID,
        *mut *mut c_void,
    ) -> HRESULT,
    pub get_presentation_attribute: unsafe extern "system" fn(
        *mut IMFSourceReaderRaw,
        u32,
        *const GUID,
        *mut PropVariantSeekI64,
    ) -> HRESULT,
}

extern "system" {
    fn LoadLibraryW(lp_lib_file_name: *const u16) -> *mut c_void;
    fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *const c_void;
}

type MFCreateSourceReaderFromURLFn = unsafe extern "system" fn(
    *const u16,
    *mut c_void,
    *mut *mut IMFSourceReaderRaw,
) -> HRESULT;
type MFCreateAttributesFn = unsafe extern "system" fn(*mut *mut c_void, u32) -> HRESULT;

fn resolve_create_source_reader() -> Option<MFCreateSourceReaderFromURLFn> {
    static FN_PTR: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let addr = *FN_PTR.get_or_init(|| unsafe {
        let dll_wide: Vec<u16> = "mfreadwrite.dll\0".encode_utf16().collect();
        let h = LoadLibraryW(dll_wide.as_ptr());
        if h.is_null() {
            return 0;
        }
        let p = GetProcAddress(h, b"MFCreateSourceReaderFromURL\0".as_ptr());
        p as usize
    });
    if addr == 0 {
        None
    } else {
        Some(unsafe { std::mem::transmute::<usize, MFCreateSourceReaderFromURLFn>(addr) })
    }
}

fn create_reader_attributes(
    enable_hw: bool,
    d3d_mgr: Option<&IMFDXGIDeviceManager>,
) -> Option<IMFAttributes> {
    static FN_ATTR: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let addr = *FN_ATTR.get_or_init(|| unsafe {
        let dll_wide: Vec<u16> = "mfplat.dll\0".encode_utf16().collect();
        let h = LoadLibraryW(dll_wide.as_ptr());
        if h.is_null() {
            return 0;
        }
        let p = GetProcAddress(h, b"MFCreateAttributes\0".as_ptr());
        p as usize
    });
    if addr == 0 {
        return None;
    }
    unsafe {
        let create_fn = std::mem::transmute::<usize, MFCreateAttributesFn>(addr);
        let mut raw: *mut c_void = std::ptr::null_mut();
        if create_fn(&mut raw, 4).is_ok() && !raw.is_null() {
            let attrs = IMFAttributes::from_raw(raw);
            if enable_hw {
                let _ = attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS_GUID, 1);
                if let Some(mgr) = d3d_mgr {
                    let _ = attrs.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, mgr);
                } else {
                    let _ = attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING_GUID, 1);
                    let adv_vp_guid = GUID::from_u128(0x0f81da2c_b537_4672_a8b2_a681b17307a3);
                    let _ = attrs.SetUINT32(&adv_vp_guid, 1);
                }
            } else {
                let _ = attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING_GUID, 1);
                let adv_vp_guid = GUID::from_u128(0x0f81da2c_b537_4672_a8b2_a681b17307a3);
                let _ = attrs.SetUINT32(&adv_vp_guid, 1);
            }
            Some(attrs)
        } else {
            None
        }
    }
}

pub struct MfVideoSourceReader {
    reader: *mut IMFSourceReaderRaw,
    stream_idx: u32,
    pub dec_w: u32,
    pub dec_h: u32,
    stride: i32,
    is_rgb32: bool,
    pub eof: bool,
    err_streak: u32,
    gpu_scaler: Option<crate::recorder::capture::D3d11Nv12ToRgbaScaler>,
}

unsafe impl Send for MfVideoSourceReader {}

impl Drop for MfVideoSourceReader {
    fn drop(&mut self) {
        if !self.reader.is_null() {
            unsafe {
                let _ = ((*(*self.reader).vtbl).release)(self.reader);
            }
            self.reader = std::ptr::null_mut();
        }
        self.trim_surfaces();
    }
}

impl MfVideoSourceReader {
    pub fn trim_surfaces(&mut self) {
        if let Some(ref mut sc) = self.gpu_scaler {
            sc.release_surfaces();
        }
    }
    pub fn open(path: &Path) -> Option<Self> {
        Self::open_with_mode(path, true).or_else(|| Self::open_with_mode(path, false))
    }

    pub fn open_software(path: &Path) -> Option<Self> {
        Self::open_with_mode(path, false).or_else(|| Self::open_with_mode(path, true))
    }

    pub(super) fn open_with_mode(path: &Path, enable_hw: bool) -> Option<Self> {
        if !path.is_file() {
            return None;
        }
        let _ = crate::recorder::ensure_mf_initialized();
        let create_fn = resolve_create_source_reader()?;
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide.push(0);
        let gpu_scaler = crate::recorder::capture::D3d11Nv12ToRgbaScaler::new();
        unsafe {
            let mgr_ref = if enable_hw {
                gpu_scaler.as_ref().map(|s| s.dxgi_manager())
            } else {
                None
            };
            let attrs_opt = create_reader_attributes(enable_hw, mgr_ref);
            let attrs_raw = attrs_opt
                .as_ref()
                .map(|a| a.as_raw())
                .unwrap_or(std::ptr::null_mut());
            let mut reader: *mut IMFSourceReaderRaw = std::ptr::null_mut();
            if create_fn(wide.as_ptr(), attrs_raw, &mut reader).is_err() || reader.is_null() {
                if create_fn(wide.as_ptr(), std::ptr::null_mut(), &mut reader).is_err()
                    || reader.is_null()
                {
                    return None;
                }
            }
            let _ = ((*(*reader).vtbl).set_stream_selection)(
                reader,
                MF_SOURCE_READER_ALL_STREAMS,
                0,
            );
            let mut stream_idx = MF_SOURCE_READER_FIRST_VIDEO_STREAM;
            if ((*(*reader).vtbl).set_stream_selection)(
                reader,
                MF_SOURCE_READER_FIRST_VIDEO_STREAM,
                1,
            )
            .is_err()
            {
                let mut matched_v: Option<u32> = None;
                for s_idx in 0..32u32 {
                    let mut native_raw: *mut c_void = std::ptr::null_mut();
                    if ((*(*reader).vtbl).get_native_media_type)(
                        reader,
                        s_idx,
                        0,
                        &mut native_raw,
                    )
                    .is_err()
                        || native_raw.is_null()
                    {
                        break;
                    }
                    let native_mt = IMFMediaType::from_raw(native_raw);
                    if native_mt.GetGUID(&MF_MT_MAJOR_TYPE) == Ok(MFMediaType_Video) {
                        matched_v = Some(s_idx);
                        break;
                    }
                }
                let Some(found_idx) = matched_v else {
                    let _ = ((*(*reader).vtbl).release)(reader);
                    return None;
                };
                if ((*(*reader).vtbl).set_stream_selection)(reader, found_idx, 1).is_err() {
                    let _ = ((*(*reader).vtbl).release)(reader);
                    return None;
                }
                stream_idx = found_idx;
            }
            let mut configured = false;
            let mut is_rgb32 = false;
            if let Ok(mt_nv12) = MFCreateMediaType() {
                let _ = mt_nv12.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
                let _ = mt_nv12.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12);
                if ((*(*reader).vtbl).set_current_media_type)(
                    reader,
                    stream_idx,
                    std::ptr::null_mut(),
                    mt_nv12.as_raw(),
                )
                .is_ok()
                {
                    configured = true;
                    is_rgb32 = false;
                }
            }
            if !configured {
                if let Ok(mt_rgb) = MFCreateMediaType() {
                    let _ = mt_rgb.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
                    let _ = mt_rgb.SetGUID(&MF_MT_SUBTYPE, &MF_VIDEO_FORMAT_RGB32_GUID);
                    if ((*(*reader).vtbl).set_current_media_type)(
                        reader,
                        stream_idx,
                        std::ptr::null_mut(),
                        mt_rgb.as_raw(),
                    )
                    .is_ok()
                    {
                        configured = true;
                        is_rgb32 = true;
                    }
                }
            }
            if !configured {
                let _ = ((*(*reader).vtbl).release)(reader);
                return None;
            }
            let mut s = Self {
                reader,
                stream_idx,
                dec_w: 1920,
                dec_h: 1080,
                stride: if is_rgb32 { 1920 * 4 } else { 1920 },
                is_rgb32,
                eof: false,
                err_streak: 0,
                gpu_scaler,
            };
            s.refresh_format();
            Some(s)
        }
    }

    fn refresh_format(&mut self) {
        unsafe {
            let mut mt_raw: *mut c_void = std::ptr::null_mut();
            if ((*(*self.reader).vtbl).get_current_media_type)(
                self.reader,
                self.stream_idx,
                &mut mt_raw,
            )
            .is_ok()
                && !mt_raw.is_null()
            {
                let mt = IMFMediaType::from_raw(mt_raw);
                if let Ok(packed) = mt.GetUINT64(&MF_MT_FRAME_SIZE) {
                    let w = (packed >> 32) as u32;
                    let h = (packed & 0xFFFF_FFFF) as u32;
                    if w >= 16 && h >= 16 {
                        self.dec_w = w;
                        self.dec_h = h;
                    }
                }
                if let Ok(sub) = mt.GetGUID(&MF_MT_SUBTYPE) {
                    self.is_rgb32 = sub == MF_VIDEO_FORMAT_RGB32_GUID
                        || sub == MF_VIDEO_FORMAT_ARGB32_GUID;
                }
                let default_stride = if self.is_rgb32 {
                    (self.dec_w as i32) * 4
                } else {
                    self.dec_w as i32
                };
                self.stride = mt
                    .GetUINT32(&MF_MT_DEFAULT_STRIDE_GUID)
                    .map(|v| v as i32)
                    .unwrap_or(default_stride);
                if self.stride == 0 {
                    self.stride = default_stride;
                }
            }
        }
    }

    pub fn seek_to_us(&mut self, target_us: u64) {
        if self.reader.is_null() {
            return;
        }
        unsafe {
            let _ = ((*(*self.reader).vtbl).flush)(self.reader, self.stream_idx);
            let pos_var = PropVariantSeekI64 {
                vt: 20,
                w_reserved1: 0,
                w_reserved2: 0,
                w_reserved3: 0,
                h_val: (target_us as i64).saturating_mul(10),
                pad: 0,
            };
            let zero_guid = GUID::from_u128(0);
            let _ = ((*(*self.reader).vtbl).set_current_position)(
                self.reader,
                &zero_guid,
                &pos_var,
            );
            self.eof = false;
            self.err_streak = 0;
        }
    }

    pub fn read_next_frame_us(
        &mut self,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
        out_rgba: &mut Vec<u8>,
    ) -> Option<u64> {
        self.read_next_frame_skip_until_us(0, src_w, src_h, dst_w, dst_h, out_rgba)
    }

    pub fn read_next_frame_skip_until_us(
        &mut self,
        min_pts_us: u64,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
        out_rgba: &mut Vec<u8>,
    ) -> Option<u64> {
        if self.eof || self.reader.is_null() {
            return None;
        }
        let expected_len = (dst_w as usize) * (dst_h as usize) * 4;
        if out_rgba.len() != expected_len {
            out_rgba.resize(expected_len, 0);
        }
        unsafe {
            let t_start = std::time::Instant::now();
            let budget = std::time::Duration::from_millis(1500);
            let mut last_sample_opt: Option<(u64, IMFSample)> = None;
            for _ in 0..240 {
                let mut actual_stream = 0u32;
                let mut flags = 0u32;
                let mut ts_hns = 0i64;
                let mut sample_raw: *mut c_void = std::ptr::null_mut();
                let hr = ((*(*self.reader).vtbl).read_sample)(
                    self.reader,
                    self.stream_idx,
                    0,
                    &mut actual_stream,
                    &mut flags,
                    &mut ts_hns,
                    &mut sample_raw,
                );
                if hr.is_err() {
                    self.err_streak += 1;
                    if self.err_streak >= 3 {
                        self.eof = true;
                    }
                    break;
                }
                if (flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED) != 0 {
                    self.refresh_format();
                }
                let is_eos = (flags & MF_SOURCE_READERF_ENDOFSTREAM) != 0;
                let is_err = (flags & MF_SOURCE_READERF_ERROR) != 0;
                if !sample_raw.is_null() {
                    self.err_streak = 0;
                    let sample = IMFSample::from_raw(sample_raw);
                    let pts_us = (ts_hns.max(0) as u64) / 10;
                    last_sample_opt = Some((pts_us, sample));
                    if min_pts_us == 0
                        || pts_us + 4_000 >= min_pts_us
                        || is_eos
                        || t_start.elapsed() >= budget
                    {
                        if is_eos {
                            self.eof = true;
                        }
                        break;
                    }
                }
                if is_eos {
                    self.eof = true;
                    break;
                }
                if is_err {
                    self.err_streak += 1;
                    if self.err_streak >= 3 {
                        self.eof = true;
                    }
                    break;
                }
            }
            let (pts_us, sample) = last_sample_opt?;
            let eff_w = if self.dec_w >= 16 {
                self.dec_w
            } else {
                src_w.max(16)
            };
            let eff_h = if self.dec_h >= 16 {
                self.dec_h
            } else {
                src_h.max(16)
            };
            let crop_w = src_w.min(eff_w).max(16);
            let crop_h = src_h.min(eff_h).max(16);
            if !self.is_rgb32 {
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
                                        crop_w,
                                        crop_h,
                                        dst_w,
                                        dst_h,
                                        out_rgba,
                                    )
                                    .is_ok()
                                {
                                    return Some(pts_us);
                                }
                            }
                        }
                    }
                }
            }
            let media_buf: IMFMediaBuffer = sample.ConvertToContiguousBuffer().ok()?;
            let mut raw_ptr: *mut u8 = std::ptr::null_mut();
            let mut cur_len = 0u32;
            if media_buf.Lock(&mut raw_ptr, None, Some(&mut cur_len)).is_err() {
                return None;
            }
            let converted = if !raw_ptr.is_null() && cur_len > 0 {
                let slice = std::slice::from_raw_parts(raw_ptr, cur_len as usize);
                if self.is_rgb32 {
                    let gpu_ok = self.gpu_scaler.as_mut().is_some_and(|scaler| {
                        scaler
                            .convert_bgra_slice_to_rgba(
                                slice,
                                eff_w,
                                eff_h,
                                self.stride,
                                dst_w,
                                dst_h,
                                out_rgba,
                            )
                            .is_ok()
                    });
                    gpu_ok
                        || convert_bgra_to_rgba_scaled(
                            slice,
                            eff_w,
                            eff_h,
                            self.stride,
                            dst_w,
                            dst_h,
                            out_rgba,
                        )
                } else {
                    let nv12_stride = (self.stride.unsigned_abs() as u32).max(eff_w);
                    let gpu_ok = self.gpu_scaler.as_mut().is_some_and(|scaler| {
                        scaler
                            .convert_nv12_slice_to_rgba(
                                slice,
                                eff_w,
                                eff_h,
                                nv12_stride,
                                crop_w,
                                crop_h,
                                dst_w,
                                dst_h,
                                out_rgba,
                            )
                            .is_ok()
                    });
                    gpu_ok
                        || super::convert_nv12_to_rgba_scaled(
                            slice,
                            nv12_stride,
                            eff_h,
                            crop_w,
                            crop_h,
                            dst_w,
                            dst_h,
                            out_rgba,
                        )
                }
            } else {
                false
            };
            let _ = media_buf.Unlock();
            if converted {
                Some(pts_us)
            } else {
                None
            }
        }
    }

    pub fn decode_keyframe_thumbnail_rgba(
        &mut self,
        target_ms: u64,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
        out_rgba: &mut Vec<u8>,
    ) -> Option<u64> {
        self.seek_to_us(target_ms.saturating_mul(1000));
        self.read_next_frame_us(src_w, src_h, dst_w, dst_h, out_rgba)
            .map(|pts_us| (pts_us + 500) / 1000)
    }
}

fn convert_bgra_to_rgba_scaled(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    stride: i32,
    dst_w: u32,
    dst_h: u32,
    dst_rgba: &mut [u8],
) -> bool {
    let sw = src_w.max(1) as usize;
    let sh = src_h.max(1) as usize;
    let dw = dst_w.max(1) as usize;
    let dh = dst_h.max(1) as usize;
    let mut row_bytes = stride.unsigned_abs() as usize;
    if row_bytes < sw * 4 {
        row_bytes = sw * 4;
    }
    if src.len() < row_bytes * sh || dst_rgba.len() < dw * dh * 4 {
        return false;
    }
    let bottom_up = stride < 0;
    if dw == sw && dh == sh {
        for dy in 0..dh {
            let actual_sy = if bottom_up { sh - 1 - dy } else { dy };
            let src_row = &src[actual_sy * row_bytes..actual_sy * row_bytes + sw * 4];
            let dst_row = &mut dst_rgba[dy * dw * 4..(dy + 1) * dw * 4];
            for (d_px, s_px) in dst_row.chunks_exact_mut(4).zip(src_row.chunks_exact(4)) {
                d_px[0] = s_px[2];
                d_px[1] = s_px[1];
                d_px[2] = s_px[0];
                d_px[3] = 255;
            }
        }
        return true;
    }
    let x_lut: Vec<usize> = (0..dw)
        .map(|dx| ((dx * sw) / dw).min(sw - 1) * 4)
        .collect();
    for dy in 0..dh {
        let sy = ((dy * sh) / dh).min(sh - 1);
        let actual_sy = if bottom_up { sh - 1 - sy } else { sy };
        let src_row = &src[actual_sy * row_bytes..actual_sy * row_bytes + sw * 4];
        let dst_row = &mut dst_rgba[dy * dw * 4..(dy + 1) * dw * 4];
        for (dx, &s_off) in x_lut.iter().enumerate() {
            let d_off = dx * 4;
            dst_row[d_off] = src_row[s_off + 2];
            dst_row[d_off + 1] = src_row[s_off + 1];
            dst_row[d_off + 2] = src_row[s_off];
            dst_row[d_off + 3] = 255;
        }
    }
    true
}

pub struct Mp4TrackMftReader {
    mp4: mp4::Mp4Reader<crate::editor::clip::CachedSeekReader<std::fs::File>>,
    track_id: u32,
    sample_count: u32,
    timescale: u32,
    next_sample_idx: u32,
    mft: windows::Win32::Media::MediaFoundation::IMFTransform,
    out_sample: windows::Win32::Media::MediaFoundation::IMFSample,
    out_buf: windows::Win32::Media::MediaFoundation::IMFMediaBuffer,
    mft_provides_samples: bool,
    in_ch: u16,
    is_pcm16: bool,
    out_channels: usize,
    out_sr: u32,
    in_sr: u32,
    pub eof: bool,
    pub last_pts_sample_48k: Option<usize>,
}

unsafe impl Send for Mp4TrackMftReader {}

impl Mp4TrackMftReader {
    pub fn open(path: &Path, track_ordinal: usize) -> Option<Self> {
        use std::io::{BufReader, Read};
        use windows::Win32::Media::MediaFoundation::{
            IMFTransform, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
            MFMediaType_Audio, MFT_MESSAGE_COMMAND_FLUSH,
            MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
            MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
            MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE,
            MF_MT_SUBTYPE, MF_MT_USER_DATA,
        };
        use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

        const CLSID_CMS_AAC_DEC_MFT: GUID =
            GUID::from_u128(0x32d186a7_218f_4c75_8876_dd77273a8999);
        const MF_AUDIO_FORMAT_AAC_GUID: GUID =
            GUID::from_u128(0x00001610_0000_0010_8000_00aa00389b71);
        const MEDIASUBTYPE_RAW_AAC1_GUID: GUID =
            GUID::from_u128(0x000000ff_0000_0010_8000_00aa00389b71);
        const MF_MT_AAC_PAYLOAD_TYPE_GUID: GUID =
            GUID::from_u128(0xbfbab799_c9df_4c10_8935_07228f43a8ef);
        const MF_MT_AAC_PROFILE_LEVEL_GUID: GUID =
            GUID::from_u128(0x7632f0e6_9538_4d61_acda_ea29c8c14456);

        let mut probe_f = std::fs::File::open(path).ok()?;
        let file_size = probe_f.metadata().ok()?.len();
        if file_size < 64 {
            return None;
        }
        let mut magic = [0u8; 4];
        if probe_f.read_exact(&mut magic).is_ok() && magic == [0x1A, 0x45, 0xDF, 0xA3] {
            return None;
        }
        let file = std::fs::File::open(path).ok()?;
        let reader =
            crate::editor::clip::CachedSeekReader::with_capacity(file, file_size, 256 * 1024);
        let mp4 = mp4::Mp4Reader::read_header(reader, file_size).ok()?;
        let mut audio_tids: Vec<u32> = mp4
            .tracks()
            .values()
            .filter(|t| matches!(t.track_type(), Ok(mp4::TrackType::Audio)))
            .map(|t| t.track_id())
            .collect();
        audio_tids.sort_unstable();
        let &track_id = audio_tids.get(track_ordinal)?;
        let trk = mp4.tracks().get(&track_id)?;
        let sample_count = trk.sample_count();
        if sample_count == 0 {
            return None;
        }
        let timescale = trk.timescale().max(1);
        let in_sr = trk
            .sample_freq_index()
            .ok()
            .map(|fi| fi.freq())
            .unwrap_or(timescale)
            .max(8_000);
        let in_ch = trk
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
            .unwrap_or(2);
        let asc = crate::audio::build_aac_audio_specific_config(in_sr, in_ch);
        let _ = crate::recorder::ensure_mf_initialized();

        unsafe {
            let mft = CoCreateInstance::<_, IMFTransform>(
                &CLSID_CMS_AAC_DEC_MFT,
                None,
                CLSCTX_INPROC_SERVER,
            )
            .ok()?;

            let mut in_configured = false;
            for prefer_heaac in [false, true] {
                if let Ok(in_type) = MFCreateMediaType() {
                    let _ = in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio);
                    let _ = in_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, in_sr);
                    let _ = in_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, in_ch as u32);
                    let _ = in_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16);
                    let _ = in_type.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 1);
                    if prefer_heaac {
                        let _ = in_type.SetGUID(&MF_MT_SUBTYPE, &MF_AUDIO_FORMAT_AAC_GUID);
                        let _ = in_type.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE_GUID, 0);
                        let _ = in_type.SetUINT32(&MF_MT_AAC_PROFILE_LEVEL_GUID, 0x29);
                        let user_data = crate::audio::build_heaac_waveinfo_user_data(
                            in_sr,
                            in_ch,
                            false,
                            Some(&asc),
                        );
                        let _ = in_type.SetBlob(&MF_MT_USER_DATA, &user_data);
                    } else {
                        let _ = in_type.SetGUID(&MF_MT_SUBTYPE, &MEDIASUBTYPE_RAW_AAC1_GUID);
                        let _ = in_type.SetBlob(&MF_MT_USER_DATA, &asc);
                    }
                    if mft.SetInputType(0, &in_type, 0).is_ok() {
                        in_configured = true;
                        break;
                    }
                }
            }
            if !in_configured {
                return None;
            }

            let mut out_cfg: Option<(bool, usize, u32)> = None;
            for desired_sub in [MF_AUDIO_FORMAT_FLOAT_GUID, MF_AUDIO_FORMAT_PCM_GUID] {
                for idx in 0..32 {
                    let Ok(avail) = mft.GetOutputAvailableType(0, idx) else {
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
                            && mft.SetOutputType(0, &avail, 0).is_ok()
                        {
                            out_cfg = Some((desired_sub == MF_AUDIO_FORMAT_PCM_GUID, ch, sr));
                            break;
                        }
                    }
                }
                if out_cfg.is_some() {
                    break;
                }
                for idx in 0..32 {
                    let Ok(avail) = mft.GetOutputAvailableType(0, idx) else {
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
                        if mft.SetOutputType(0, &avail, 0).is_ok() {
                            out_cfg = Some((desired_sub == MF_AUDIO_FORMAT_PCM_GUID, ch, sr));
                            break;
                        }
                    }
                }
                if out_cfg.is_some() {
                    break;
                }
            }
            let (is_pcm16, out_channels, out_sr) = out_cfg?;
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
            let out_sample = MFCreateSample().ok()?;
            let out_buf = MFCreateMemoryBuffer(alloc_size).ok()?;
            let _ = out_sample.AddBuffer(&out_buf);

            Some(Self {
                mp4,
                track_id,
                sample_count,
                timescale,
                next_sample_idx: 1,
                mft,
                out_sample,
                out_buf,
                in_ch,
                mft_provides_samples,
                is_pcm16,
                out_channels,
                out_sr,
                in_sr,
                eof: false,
                last_pts_sample_48k: None,
            })
        }
    }

    unsafe fn drain_output(&mut self, pcm_dst: &mut Vec<(f32, f32)>) {
        use std::mem::ManuallyDrop;
        use windows::Win32::Media::MediaFoundation::{
            MFT_OUTPUT_DATA_BUFFER, MF_E_TRANSFORM_NEED_MORE_INPUT,
            MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_AUDIO_NUM_CHANNELS,
            MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_SUBTYPE,
        };
        loop {
            let sample_param = if self.mft_provides_samples {
                ManuallyDrop::new(None)
            } else {
                let _ = self.out_buf.SetCurrentLength(0);
                let _ = self.out_sample.RemoveAllBuffers();
                let _ = self.out_sample.AddBuffer(&self.out_buf);
                ManuallyDrop::new(Some(self.out_sample.clone()))
            };
            let mut out_data = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: sample_param,
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let hr = self.mft.ProcessOutput(0, &mut out_data, &mut status);
            let _ = ManuallyDrop::take(&mut out_data[0].pEvents);
            let prod = ManuallyDrop::take(&mut out_data[0].pSample);
            match hr {
                Ok(()) => {
                    if let Some(s) = prod {
                        if let Ok(mb) = s.ConvertToContiguousBuffer() {
                            let mut rptr: *mut u8 = std::ptr::null_mut();
                            let mut clen = 0u32;
                            if mb.Lock(&mut rptr, None, Some(&mut clen)).is_ok() {
                                let ch = self.out_channels.max(1);
                                let mut raw_chunk = Vec::new();
                                if !rptr.is_null() && clen > 0 {
                                    if self.is_pcm16 {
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
                                    if self.out_sr == 48_000 || self.out_sr == 0 {
                                        pcm_dst.extend_from_slice(&raw_chunk);
                                    } else {
                                        let ratio = (self.out_sr as f64) / 48_000.0;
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
                    let target_ch = (self.in_ch as usize).max(1);
                    let target_sr = self.in_sr.max(8_000);
                    for require_exact in [true, false] {
                        let mut set_ok = false;
                        for desired_sub in [MF_AUDIO_FORMAT_FLOAT_GUID, MF_AUDIO_FORMAT_PCM_GUID] {
                            for idx in 0..32 {
                                let Ok(avail) = self.mft.GetOutputAvailableType(0, idx) else {
                                    break;
                                };
                                if avail.GetGUID(&MF_MT_SUBTYPE) == Ok(desired_sub) {
                                    let ch = avail
                                        .GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)
                                        .unwrap_or(target_ch as u32)
                                        .max(1)
                                        as usize;
                                    let sr = avail
                                        .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
                                        .unwrap_or(target_sr)
                                        .max(8_000);
                                    if require_exact && (ch != target_ch || sr != target_sr) {
                                        continue;
                                    }
                                    if self.mft.SetOutputType(0, &avail, 0).is_ok() {
                                        self.is_pcm16 = desired_sub == MF_AUDIO_FORMAT_PCM_GUID;
                                        self.out_channels = ch;
                                        self.out_sr = sr;
                                        set_ok = true;
                                        break;
                                    }
                                }
                            }
                            if set_ok {
                                break;
                            }
                        }
                        if set_ok {
                            break;
                        }
                    }
                    continue;
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(_) => break,
            }
        }
    }

    pub fn seek_to_ms(&mut self, target_ms: u64) {
        use windows::Win32::Media::MediaFoundation::{
            MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
            MFT_MESSAGE_NOTIFY_START_OF_STREAM,
        };
        let target_ticks = ((target_ms as u128) * (self.timescale as u128)) / 1000;
        let mut idx = (((target_ticks / 1024) as u32) + 1).clamp(1, self.sample_count);
        if let Ok(Some(s)) = self.mp4.read_sample(self.track_id, idx) {
            let st = s.start_time as u128;
            let dur = (s.duration.max(512) as u128).min(4096);
            if target_ticks > st + dur {
                let step = ((target_ticks - st) / dur) as u32;
                idx = idx.saturating_add(step).clamp(1, self.sample_count);
            } else if st > target_ticks + dur {
                let step = ((st - target_ticks) / dur) as u32;
                idx = idx.saturating_sub(step).clamp(1, self.sample_count);
            }
        }
        self.next_sample_idx = idx;
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = self
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }
        self.eof = false;
        self.last_pts_sample_48k = None;
    }

    pub fn read_packets(&mut self, max_packets: usize, pcm_out: &mut Vec<(f32, f32)>) -> bool {
        use windows::Win32::Media::MediaFoundation::{
            MFCreateMemoryBuffer, MFCreateSample, MFT_MESSAGE_COMMAND_DRAIN,
        };
        if self.eof {
            return false;
        }
        let start_len = pcm_out.len();
        let base_limit = max_packets.max(1);
        let mut fed = 0usize;
        unsafe {
            while (fed < base_limit || (pcm_out.len() == start_len && fed < base_limit + 2))
                && self.next_sample_idx <= self.sample_count
            {
                let idx = self.next_sample_idx;
                self.next_sample_idx += 1;
                if let Ok(Some(s)) = self.mp4.read_sample(self.track_id, idx) {
                    if self.last_pts_sample_48k.is_none() {
                        let sample_48k = ((s.start_time as u128 * 48_000)
                            / (self.timescale as u128))
                            as usize;
                        self.last_pts_sample_48k = Some(sample_48k);
                    }
                    if !s.bytes.is_empty() {
                        if let (Ok(in_s), Ok(in_b)) = (
                            MFCreateSample(),
                            MFCreateMemoryBuffer(s.bytes.len() as u32),
                        ) {
                            let mut ptr: *mut u8 = std::ptr::null_mut();
                            if in_b.Lock(&mut ptr, None, None).is_ok() {
                                if !ptr.is_null() {
                                    std::ptr::copy_nonoverlapping(
                                        s.bytes.as_ptr(),
                                        ptr,
                                        s.bytes.len(),
                                    );
                                    let _ = in_b.SetCurrentLength(s.bytes.len() as u32);
                                }
                                let _ = in_b.Unlock();
                            }
                            let _ = in_s.AddBuffer(&in_b);
                            let sample_hns =
                                ((idx as i64) * 1024 * 10_000_000) / (self.in_sr as i64);
                            let _ = in_s.SetSampleTime(sample_hns);
                            let _ =
                                in_s.SetSampleDuration((1024 * 10_000_000) / (self.in_sr as i64));
                            if self.mft.ProcessInput(0, &in_s, 0).is_err() {
                                self.drain_output(pcm_out);
                                let _ = self.mft.ProcessInput(0, &in_s, 0);
                            }
                            self.drain_output(pcm_out);
                            fed += 1;
                        }
                    }
                }
                if self.next_sample_idx > self.sample_count {
                    let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
                    self.drain_output(pcm_out);
                    self.eof = true;
                    break;
                }
            }
            if self.next_sample_idx > self.sample_count && !self.eof {
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
                self.drain_output(pcm_out);
                self.eof = true;
            }
        }
        pcm_out.len() > start_len
    }
}

pub struct MfAudioStreamReader {
    mp4_mft: Option<Mp4TrackMftReader>,
    reader: *mut IMFSourceReaderRaw,
    stream_idx: u32,
    out_channels: usize,
    out_sr: u32,
    is_pcm16: bool,
    pub eof: bool,
    err_streak: u32,
    pub last_pts_sample_48k: Option<usize>,
}

unsafe impl Send for MfAudioStreamReader {}

impl Drop for MfAudioStreamReader {
    fn drop(&mut self) {
        if !self.reader.is_null() {
            unsafe {
                let _ = ((*(*self.reader).vtbl).release)(self.reader);
            }
            self.reader = std::ptr::null_mut();
        }
    }
}

impl MfAudioStreamReader {
    pub fn open(path: &Path, track_ordinal: usize) -> Option<Self> {
        if let Some(mut mp4_r) = Mp4TrackMftReader::open(path, track_ordinal) {
            let mut probe_pcm = Vec::with_capacity(2048);
            if mp4_r.read_packets(2, &mut probe_pcm) && !probe_pcm.is_empty() {
                mp4_r.seek_to_ms(0);
                return Some(Self {
                    mp4_mft: Some(mp4_r),
                    reader: std::ptr::null_mut(),
                    stream_idx: 0,
                    out_channels: 2,
                    out_sr: 48_000,
                    is_pcm16: false,
                    eof: false,
                    err_streak: 0,
                    last_pts_sample_48k: None,
                });
            }
        }
        if let Some(native_r) = Self::open_via_mf_source_reader(path, track_ordinal) {
            return Some(native_r);
        }
        None
    }

    fn open_via_mf_source_reader(path: &Path, track_ordinal: usize) -> Option<Self> {
        if !path.is_file() {
            return None;
        }
        let _ = crate::recorder::ensure_mf_initialized();
        let create_fn = resolve_create_source_reader()?;
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide.push(0);
        unsafe {
            let mut reader: *mut IMFSourceReaderRaw = std::ptr::null_mut();
            if create_fn(wide.as_ptr(), std::ptr::null_mut(), &mut reader).is_err()
                || reader.is_null()
            {
                return None;
            }
            let _ = ((*(*reader).vtbl).set_stream_selection)(
                reader,
                MF_SOURCE_READER_ALL_STREAMS,
                0,
            );
            let mut matched_stream_idx: Option<u32> = None;
            let mut cur_audio_ord = 0usize;
            for s_idx in 0..32u32 {
                let mut native_raw: *mut c_void = std::ptr::null_mut();
                if ((*(*reader).vtbl).get_native_media_type)(reader, s_idx, 0, &mut native_raw)
                    .is_err()
                    || native_raw.is_null()
                {
                    break;
                }
                let native_mt = IMFMediaType::from_raw(native_raw);
                if native_mt.GetGUID(&MF_MT_MAJOR_TYPE) == Ok(MFMediaType_Audio) {
                    if cur_audio_ord == track_ordinal {
                        matched_stream_idx = Some(s_idx);
                        break;
                    }
                    cur_audio_ord += 1;
                }
            }
            let Some(stream_idx) = matched_stream_idx else {
                let _ = ((*(*reader).vtbl).release)(reader);
                return None;
            };
            if ((*(*reader).vtbl).set_stream_selection)(reader, stream_idx, 1).is_err() {
                let _ = ((*(*reader).vtbl).release)(reader);
                return None;
            }
            let mut is_pcm16 = false;
            let mut type_set = false;
            if let Ok(mt_flt_exact) = MFCreateMediaType() {
                let all_indep_guid = GUID::from_u128(0xc9173739_5e56_461c_b713_46fb995cb95f);
                let _ = mt_flt_exact.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio);
                let _ = mt_flt_exact.SetGUID(&MF_MT_SUBTYPE, &MF_AUDIO_FORMAT_FLOAT_GUID);
                let _ = mt_flt_exact.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000);
                let _ = mt_flt_exact.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2);
                let _ = mt_flt_exact.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 32);
                let _ = mt_flt_exact.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT_GUID, 8);
                let _ =
                    mt_flt_exact.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND_GUID, 48_000 * 8);
                let _ = mt_flt_exact.SetUINT32(&all_indep_guid, 1);
                if ((*(*reader).vtbl).set_current_media_type)(
                    reader,
                    stream_idx,
                    std::ptr::null_mut(),
                    mt_flt_exact.as_raw(),
                )
                .is_ok()
                {
                    type_set = true;
                    is_pcm16 = false;
                }
            }
            if !type_set {
                if let Ok(mt_pcm_exact) = MFCreateMediaType() {
                    let all_indep_guid = GUID::from_u128(0xc9173739_5e56_461c_b713_46fb995cb95f);
                    let _ = mt_pcm_exact.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio);
                    let _ = mt_pcm_exact.SetGUID(&MF_MT_SUBTYPE, &MF_AUDIO_FORMAT_PCM_GUID);
                    let _ = mt_pcm_exact.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000);
                    let _ = mt_pcm_exact.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2);
                    let _ = mt_pcm_exact.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16);
                    let _ = mt_pcm_exact.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT_GUID, 4);
                    let _ = mt_pcm_exact
                        .SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND_GUID, 48_000 * 4);
                    let _ = mt_pcm_exact.SetUINT32(&all_indep_guid, 1);
                    if ((*(*reader).vtbl).set_current_media_type)(
                        reader,
                        stream_idx,
                        std::ptr::null_mut(),
                        mt_pcm_exact.as_raw(),
                    )
                    .is_ok()
                    {
                        type_set = true;
                        is_pcm16 = true;
                    }
                }
            }
            if !type_set {
                if let Ok(mt_flt) = MFCreateMediaType() {
                    let _ = mt_flt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio);
                    let _ = mt_flt.SetGUID(&MF_MT_SUBTYPE, &MF_AUDIO_FORMAT_FLOAT_GUID);
                    if ((*(*reader).vtbl).set_current_media_type)(
                        reader,
                        stream_idx,
                        std::ptr::null_mut(),
                        mt_flt.as_raw(),
                    )
                    .is_ok()
                    {
                        type_set = true;
                        is_pcm16 = false;
                    }
                }
            }
            if !type_set {
                if let Ok(mt_pcm) = MFCreateMediaType() {
                    let _ = mt_pcm.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio);
                    let _ = mt_pcm.SetGUID(&MF_MT_SUBTYPE, &MF_AUDIO_FORMAT_PCM_GUID);
                    if ((*(*reader).vtbl).set_current_media_type)(
                        reader,
                        stream_idx,
                        std::ptr::null_mut(),
                        mt_pcm.as_raw(),
                    )
                    .is_ok()
                    {
                        type_set = true;
                        is_pcm16 = true;
                    }
                }
            }
            if !type_set {
                let _ = ((*(*reader).vtbl).release)(reader);
                return None;
            }
            let mut out_channels = 2usize;
            let mut out_sr = 48_000u32;
            let mut cur_mt_raw: *mut c_void = std::ptr::null_mut();
            if ((*(*reader).vtbl).get_current_media_type)(reader, stream_idx, &mut cur_mt_raw)
                .is_ok()
                && !cur_mt_raw.is_null()
            {
                let cur_mt = IMFMediaType::from_raw(cur_mt_raw);
                out_channels =
                    cur_mt.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).unwrap_or(2) as usize;
                out_sr = cur_mt
                    .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
                    .unwrap_or(48_000);
                let bits = cur_mt
                    .GetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE)
                    .unwrap_or(if is_pcm16 { 16 } else { 32 });
                if !(1..=8).contains(&out_channels)
                    || !(8_000..=192_000).contains(&out_sr)
                    || (bits != 16 && bits != 32)
                {
                    let _ = ((*(*reader).vtbl).release)(reader);
                    return None;
                }
                if let Ok(sub) = cur_mt.GetGUID(&MF_MT_SUBTYPE) {
                    is_pcm16 = sub == MF_AUDIO_FORMAT_PCM_GUID || bits == 16;
                } else {
                    is_pcm16 = bits == 16;
                }
            }
            Some(Self {
                mp4_mft: None,
                reader,
                stream_idx,
                out_channels,
                out_sr,
                is_pcm16,
                eof: false,
                err_streak: 0,
                last_pts_sample_48k: None,
            })
        }
    }

    pub fn seek_to_ms(&mut self, target_ms: u64) {
        if let Some(ref mut mp4_r) = self.mp4_mft {
            mp4_r.seek_to_ms(target_ms);
            self.eof = mp4_r.eof;
            self.last_pts_sample_48k = mp4_r.last_pts_sample_48k;
            return;
        }
        if self.reader.is_null() {
            return;
        }
        unsafe {
            let _ = ((*(*self.reader).vtbl).flush)(self.reader, self.stream_idx);
            let pos_var = PropVariantSeekI64 {
                vt: 20,
                w_reserved1: 0,
                w_reserved2: 0,
                w_reserved3: 0,
                h_val: (target_ms as i64).saturating_mul(10_000),
                pad: 0,
            };
            let zero_guid = GUID::from_u128(0);
            let _ = ((*(*self.reader).vtbl).set_current_position)(
                self.reader,
                &zero_guid,
                &pos_var,
            );
            self.eof = false;
            self.err_streak = 0;
            self.last_pts_sample_48k = None;
        }
    }

    pub fn read_packets(&mut self, max_packets: usize, pcm_out: &mut Vec<(f32, f32)>) -> bool {
        if let Some(ref mut mp4_r) = self.mp4_mft {
            let ok = mp4_r.read_packets(max_packets, pcm_out);
            self.eof = mp4_r.eof;
            self.last_pts_sample_48k = mp4_r.last_pts_sample_48k;
            return ok;
        }
        if self.eof || self.reader.is_null() {
            return false;
        }
        let mut appended_any = false;
        unsafe {
            for _ in 0..max_packets.max(1) {
                let mut actual_stream = 0u32;
                let mut flags = 0u32;
                let mut ts_hns = 0i64;
                let mut sample_raw: *mut c_void = std::ptr::null_mut();
                let hr = ((*(*self.reader).vtbl).read_sample)(
                    self.reader,
                    self.stream_idx,
                    0,
                    &mut actual_stream,
                    &mut flags,
                    &mut ts_hns,
                    &mut sample_raw,
                );
                if hr.is_err() {
                    self.err_streak += 1;
                    if self.err_streak >= 3 {
                        self.eof = true;
                    }
                    break;
                }
                if (flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED) != 0 {
                    let mut mt_raw: *mut c_void = std::ptr::null_mut();
                    if ((*(*self.reader).vtbl).get_current_media_type)(
                        self.reader,
                        self.stream_idx,
                        &mut mt_raw,
                    )
                    .is_ok()
                        && !mt_raw.is_null()
                    {
                        let mt = IMFMediaType::from_raw(mt_raw);
                        self.out_channels = mt
                            .GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)
                            .unwrap_or(2)
                            .max(1) as usize;
                        self.out_sr = mt
                            .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
                            .unwrap_or(48_000)
                            .max(8_000);
                        if let Ok(sub) = mt.GetGUID(&MF_MT_SUBTYPE) {
                            self.is_pcm16 = sub == MF_AUDIO_FORMAT_PCM_GUID;
                        }
                    }
                }
                if !sample_raw.is_null() {
                    self.err_streak = 0;
                    if ts_hns >= 0 && self.last_pts_sample_48k.is_none() {
                        self.last_pts_sample_48k =
                            Some(((ts_hns as u64).saturating_mul(48) / 10_000) as usize);
                    }
                    let sample = IMFSample::from_raw(sample_raw);
                    if let Ok(mb) = sample.ConvertToContiguousBuffer() {
                        let mut rptr: *mut u8 = std::ptr::null_mut();
                        let mut clen = 0u32;
                        if mb.Lock(&mut rptr, None, Some(&mut clen)).is_ok() {
                            let ch = self.out_channels.max(1);
                            let mut chunk_frames = Vec::new();
                            if !rptr.is_null() && clen > 0 {
                                if self.is_pcm16 {
                                    let i_slice = std::slice::from_raw_parts(
                                        rptr as *const i16,
                                        (clen as usize) / 2,
                                    );
                                    for frame in i_slice.chunks_exact(ch) {
                                        let l = (frame[0] as f32 / 32768.0).clamp(-1.0, 1.0);
                                        let r = if ch >= 2 {
                                            (frame[1] as f32 / 32768.0).clamp(-1.0, 1.0)
                                        } else {
                                            l
                                        };
                                        chunk_frames.push((l, r));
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
                                        chunk_frames.push((l, r));
                                    }
                                }
                            }
                            let _ = mb.Unlock();
                            if !chunk_frames.is_empty() {
                                appended_any = true;
                                if self.out_sr == 48_000 {
                                    pcm_out.extend_from_slice(&chunk_frames);
                                } else {
                                    let ratio = (self.out_sr as f64) / 48_000.0;
                                    let out_len =
                                        ((chunk_frames.len() as f64) / ratio).round() as usize;
                                    for o_i in 0..out_len {
                                        let src_pos = (o_i as f64) * ratio;
                                        let idx0 = (src_pos.floor() as usize)
                                            .min(chunk_frames.len() - 1);
                                        let idx1 = (idx0 + 1).min(chunk_frames.len() - 1);
                                        let frac = (src_pos - (idx0 as f64)) as f32;
                                        let (l0, r0) = chunk_frames[idx0];
                                        let (l1, r1) = chunk_frames[idx1];
                                        pcm_out.push((
                                            l0 + (l1 - l0) * frac,
                                            r0 + (r1 - r0) * frac,
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
                if (flags & MF_SOURCE_READERF_ENDOFSTREAM) != 0 {
                    self.eof = true;
                    break;
                }
                if (flags & MF_SOURCE_READERF_ERROR) != 0 {
                    self.err_streak += 1;
                    if self.err_streak >= 3 {
                        self.eof = true;
                    }
                    break;
                }
            }
        }
        appended_any
    }
}

pub fn decode_audio_via_source_reader(
    path: &Path,
    track_ordinal: usize,
) -> Option<Vec<(f32, f32)>> {
    let mut sr = MfAudioStreamReader::open(path, track_ordinal)?;
    let mut pcm_out = Vec::with_capacity(48_000 * 15);
    while !sr.eof {
        if !sr.read_packets(64, &mut pcm_out) {
            break;
        }
    }
    if pcm_out.is_empty() {
        None
    } else {
        Some(pcm_out)
    }
}

pub fn decode_audio_peaks_via_mp4_mft(
    path: &Path,
    track_ordinal: usize,
    num_bins: usize,
) -> Option<Vec<f32>> {
    use windows::Win32::Media::MediaFoundation::{
        MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
        MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    };

    let bins = num_bins.clamp(8, 2048);
    let mut r = Mp4TrackMftReader::open(path, track_ordinal)?;
    if r.sample_count == 0 {
        return None;
    }
    if r.sample_count <= 384 {
        let mut pcm = Vec::with_capacity((r.sample_count as usize) * 1024);
        while !r.eof {
            if !r.read_packets(64, &mut pcm) {
                break;
            }
        }
        if pcm.is_empty() {
            return None;
        }
        return Some(super::compute_waveform_peaks_from_pcm(&pcm, bins));
    }

    let total = r.sample_count;
    let probe_count = bins.min(32);
    let mut raw_peaks = Vec::with_capacity(probe_count);
    let mut max_peak = 0.01f32;
    let mut scratch = Vec::with_capacity(4096);
    for w in 0..probe_count {
        let center = (((w * 2 + 1) * (total as usize)) / (probe_count * 2)).clamp(1, total as usize) as u32;
        let warm = center.saturating_sub(1).max(1);
        r.eof = false;
        r.next_sample_idx = warm;
        unsafe {
            let _ = r.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = r.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = r.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }
        scratch.clear();
        let _ = r.read_packets(2, &mut scratch);
        let slice_start = if scratch.len() > 1024 && center > warm {
            scratch.len() / 2
        } else {
            0
        };
        let mut bin_peak = 0.0f32;
        for &(l, r_s) in &scratch[slice_start..] {
            let m = l.abs().max(r_s.abs());
            if m > bin_peak {
                bin_peak = m;
            }
        }
        if bin_peak > max_peak {
            max_peak = bin_peak;
        }
        raw_peaks.push(bin_peak);
    }
    let mut peaks = Vec::with_capacity(bins);
    if probe_count == bins {
        for v in raw_peaks {
            peaks.push((v / max_peak).clamp(0.0, 1.0));
        }
    } else {
        let last_src = (probe_count - 1) as f32;
        let last_dst = (bins.saturating_sub(1)).max(1) as f32;
        for b in 0..bins {
            let pos = (b as f32 / last_dst) * last_src;
            let lo = (pos.floor() as usize).min(probe_count - 1);
            let hi = (lo + 1).min(probe_count - 1);
            let t = pos - (lo as f32);
            let interp = raw_peaks[lo] * (1.0 - t) + raw_peaks[hi] * t;
            peaks.push((interp / max_peak).clamp(0.0, 1.0));
        }
    }
    Some(peaks)
}

pub fn decode_mp4_filmstrip_slots_fast<F>(
    path: &Path,
    targets_ms: &[u64],
    dur_ms: u64,
    dst_w: u32,
    dst_h: u32,
    cancel: &std::sync::atomic::AtomicBool,
    mut on_slot: F,
) -> bool
where
    F: FnMut(usize, Vec<u8>),
{
    use std::io::{Read, Seek, SeekFrom};
    use std::sync::atomic::Ordering;

    if targets_ms.is_empty() {
        return true;
    }
    if cancel.load(Ordering::Acquire) {
        return false;
    }
    let mut file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return false,
    };
    let file_size = match file.metadata() {
        Ok(m) => m.len(),
        Err(_) => return false,
    };
    if file_size < 16 {
        return false;
    }
    let mut magic = [0u8; 4];
    if file.read_exact(&mut magic).is_err() || magic == [0x1A, 0x45, 0xDF, 0xA3] {
        return false;
    }
    if file.seek(SeekFrom::Start(0)).is_err() {
        return false;
    }

    let reader = crate::editor::clip::CachedSeekReader::with_capacity(file, file_size, 128 * 1024);
    let mut mp4 = match mp4::Mp4Reader::read_header(reader, file_size) {
        Ok(m) => m,
        Err(_) => return false,
    };

    let track_info = mp4
        .tracks()
        .values()
        .find(|t| matches!(t.track_type(), Ok(mp4::TrackType::Video)))
        .and_then(|trk| {
            if !matches!(trk.media_type(), Ok(mp4::MediaType::H264)) {
                return None;
            }
            let sample_count = trk.sample_count();
            let src_w = trk.width() as u32;
            let src_h = trk.height() as u32;
            if sample_count == 0 || src_w == 0 || src_h == 0 {
                return None;
            }
            let sps = trk
                .sequence_parameter_set()
                .ok()
                .map(|s| s.to_vec())
                .unwrap_or_default();
            let pps = trk
                .picture_parameter_set()
                .ok()
                .map(|p| p.to_vec())
                .unwrap_or_default();
            let stss = trk
                .trak
                .mdia
                .minf
                .stbl
                .stss
                .as_ref()
                .map(|s| s.entries.clone());
            Some((trk.track_id(), sample_count, src_w, src_h, sps, pps, stss))
        });

    let Some((track_id, sample_count, src_w, src_h, sps, pps, stss_opt)) = track_info else {
        return false;
    };
    if let Some(ref entries) = stss_opt {
        if entries.is_empty() {
            return false;
        }
    }

    let eff_dur_ms = dur_ms
        .max(mp4.duration().as_millis().min(u64::MAX as u128) as u64)
        .max(1);
    let slot_bytes = (dst_w.max(1) as usize) * (dst_h.max(1) as usize) * 4;
    let mut mft_dec =
        crate::recorder::capture::MftH264Decoder::new(src_w, src_h, &sps, &pps).ok();
    let mut sw_dec: Option<openh264::decoder::Decoder> = None;
    if mft_dec.is_none() {
        sw_dec = openh264::decoder::Decoder::new().ok();
        if sw_dec.is_none() {
            return false;
        }
    }

    let mut annex_b = Vec::with_capacity(64 * 1024);
    let mut last_sync_idx: Option<u32> = None;
    let mut last_rgba: Vec<u8> = Vec::new();
    let mut any_decoded = false;

    for (slot_idx, &target_ms) in targets_ms.iter().enumerate() {
        if cancel.load(Ordering::Acquire) {
            return false;
        }
        let approx_idx = (((target_ms as u128) * (sample_count as u128)) / (eff_dur_ms as u128))
            .clamp(1, sample_count as u128) as u32;
        let sync_idx = match stss_opt.as_ref() {
            Some(stss) => match stss.binary_search(&approx_idx) {
                Ok(pos) => stss[pos],
                Err(0) => stss[0],
                Err(pos) => stss[pos - 1],
            }
            .clamp(1, sample_count),
            None => approx_idx,
        };

        if last_sync_idx == Some(sync_idx) && last_rgba.len() == slot_bytes {
            on_slot(slot_idx, last_rgba.clone());
            any_decoded = true;
            continue;
        }

        let Ok(Some(sample)) = mp4.read_sample(track_id, sync_idx) else {
            continue;
        };
        crate::editor::export::avcc_to_annex_b(&sample.bytes, true, &sps, &pps, &mut annex_b);
        if annex_b.is_empty() {
            continue;
        }

        let mut rgba = vec![0u8; slot_bytes];
        let mut decoded = false;

        if let Some(ref mut dec) = mft_dec {
            dec.flush();
            if dec.push_annex_b(&annex_b, 0).is_ok() {
                let mut got = false;
                let _ = dec.pull_nv12_frame_with_pts(|nv12, dec_w, dec_h, dec_stride, _pts| {
                    if !got
                        && super::convert_nv12_to_rgba_scaled(
                            nv12,
                            dec_stride.max(dec_w),
                            dec_h,
                            src_w,
                            src_h,
                            dst_w,
                            dst_h,
                            &mut rgba,
                        )
                    {
                        got = true;
                    }
                });
                if !got {
                    dec.drain();
                    let _ = dec.pull_nv12_frame_with_pts(|nv12, dec_w, dec_h, dec_stride, _pts| {
                        if !got
                            && super::convert_nv12_to_rgba_scaled(
                                nv12,
                                dec_stride.max(dec_w),
                                dec_h,
                                src_w,
                                src_h,
                                dst_w,
                                dst_h,
                                &mut rgba,
                            )
                        {
                            got = true;
                        }
                    });
                }
                if got {
                    decoded = true;
                }
            }
        }

        if !decoded {
            if sw_dec.is_none() {
                sw_dec = openh264::decoder::Decoder::new().ok();
            }
            if let Some(ref mut dec) = sw_dec {
                if let Ok(Some(yuv)) = dec.decode(&annex_b) {
                    super::convert_yuv_to_rgba_scaled(&yuv, dst_w, dst_h, &mut rgba);
                    decoded = true;
                }
            }
        }

        if decoded {
            last_sync_idx = Some(sync_idx);
            last_rgba = rgba.clone();
            on_slot(slot_idx, rgba);
            any_decoded = true;
        }
    }

    any_decoded
}
