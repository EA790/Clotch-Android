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

pub(crate) const MAX_STEM_QUEUE_FRAMES: usize = 9_600;

use super::*;

#[repr(C)]
pub(crate) struct AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
    pub(crate) target_process_id: u32,
    pub(crate) process_loopback_mode: u32,
}

#[repr(C)]
pub(crate) struct AUDIOCLIENT_ACTIVATION_PARAMS {
    pub(crate) activation_type: u32,
    pub(crate) process_loopback_params: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
}

#[repr(C)]
pub(crate) struct PropVariantBlob {
    pub(crate) vt: u16,
    pub(crate) r1: u16,
    pub(crate) r2: u16,
    pub(crate) r3: u16,
    pub(crate) cb_size: u32,
    pub(crate) padding: u32,
    pub(crate) p_blob_data: *mut u8,
}

#[repr(C)]
pub(crate) struct PROCESSENTRY32W {
    pub(crate) dw_size: u32,
    pub(crate) cnt_usage: u32,
    pub(crate) th32_process_id: u32,
    pub(crate) th32_default_heap_id: usize,
    pub(crate) th32_module_id: u32,
    pub(crate) cnt_threads: u32,
    pub(crate) th32_parent_process_id: u32,
    pub(crate) pc_pri_class_base: i32,
    pub(crate) dw_flags: u32,
    pub(crate) sz_exe_file: [u16; 260],
}

#[allow(clippy::upper_case_acronyms)]
#[repr(C)]
pub(crate) struct ICONINFO {
    pub(crate) f_icon: i32,
    pub(crate) x_hotspot: u32,
    pub(crate) y_hotspot: u32,
    pub(crate) hbm_mask: isize,
    pub(crate) hbm_color: isize,
}

#[allow(clippy::upper_case_acronyms)]
#[repr(C)]
pub(crate) struct SHFILEINFOW {
    pub(crate) h_icon: isize,
    pub(crate) i_icon: i32,
    pub(crate) dw_attributes: u32,
    pub(crate) sz_display_name: [u16; 260],
    pub(crate) sz_type_name: [u16; 80],
}

#[allow(clippy::upper_case_acronyms)]
#[repr(C)]
pub(crate) struct BITMAPINFOHEADER {
    pub(crate) bi_size: u32,
    pub(crate) bi_width: i32,
    pub(crate) bi_height: i32,
    pub(crate) bi_planes: u16,
    pub(crate) bi_bit_count: u16,
    pub(crate) bi_compression: u32,
    pub(crate) bi_size_image: u32,
    pub(crate) bi_x_pels_per_meter: i32,
    pub(crate) bi_y_pels_per_meter: i32,
    pub(crate) bi_clr_used: u32,
    pub(crate) bi_clr_important: u32,
}

pub(crate) type ActivateAudioInterfaceAsyncFn = unsafe extern "system" fn(
    device_interface_path: *const u16,
    riid: *const GUID,
    activation_params: *const c_void,
    completion_handler: *mut c_void,
    activation_operation: *mut *mut c_void,
) -> windows::core::HRESULT;

extern "system" {
    pub(crate) fn LoadLibraryA(lpLibFileName: *const u8) -> isize;
    pub(crate) fn GetProcAddress(hModule: isize, lpProcName: *const u8) -> *const c_void;
    pub(crate) fn FreeLibrary(hLibModule: isize) -> i32;

    pub(crate) fn CreateToolhelp32Snapshot(dwFlags: u32, th32ProcessID: u32) -> isize;
    pub(crate) fn Process32FirstW(hSnapshot: isize, lppe: *mut PROCESSENTRY32W) -> i32;
    pub(crate) fn Process32NextW(hSnapshot: isize, lppe: *mut PROCESSENTRY32W) -> i32;

    pub(crate) fn GetFileVersionInfoSizeW(lptstrFilename: *const u16, lpdwHandle: *mut u32) -> u32;
    pub(crate) fn GetFileVersionInfoW(
        lptstrFilename: *const u16,
        dwHandle: u32,
        dwLen: u32,
        lpData: *mut c_void,
    ) -> i32;
    pub(crate) fn VerQueryValueW(
        pBlock: *const c_void,
        lpSubBlock: *const u16,
        lplpBuffer: *mut *mut c_void,
        puLen: *mut u32,
    ) -> i32;

    pub(crate) fn ExtractIconExW(
        lpszFile: *const u16,
        nIconIndex: i32,
        phiconLarge: *mut isize,
        phiconSmall: *mut isize,
        nIcons: u32,
    ) -> u32;
    pub(crate) fn DestroyIcon(hIcon: isize) -> i32;
    pub(crate) fn GetIconInfo(hIcon: isize, piconinfo: *mut ICONINFO) -> i32;
    pub(crate) fn DeleteObject(ho: isize) -> i32;
    pub(crate) fn GetDC(hWnd: isize) -> isize;
    pub(crate) fn ReleaseDC(hWnd: isize, hDC: isize) -> i32;
    pub(crate) fn GetDIBits(
        hdc: isize,
        hbm: isize,
        start: u32,
        cLines: u32,
        lpvBits: *mut c_void,
        lpbmi: *mut BITMAPINFOHEADER,
        usage: u32,
    ) -> i32;
    pub(crate) fn SHGetFileInfoW(
        pszPath: *const u16,
        dwFileAttributes: u32,
        psfi: *mut SHFILEINFOW,
        cbFileInfo: u32,
        uFlags: u32,
    ) -> usize;
    pub(crate) fn GetForegroundWindow() -> isize;
    pub(crate) fn GetWindowThreadProcessId(hWnd: isize, lpdwProcessId: *mut u32) -> u32;
    pub(crate) fn EnumWindows(
        lpEnumFunc: unsafe extern "system" fn(isize, isize) -> i32,
        lParam: isize,
    ) -> i32;
    pub(crate) fn IsWindowVisible(hWnd: isize) -> i32;
    #[cfg(target_pointer_width = "64")]
    pub(crate) fn GetClassLongPtrW(hWnd: isize, nIndex: i32) -> usize;
}

pub(crate) const SHARED_BUFFER_TIME_100NS: i64 = 1_000_000;
pub(crate) const FALLBACK_BUFFER_TIME_100NS: i64 = 0;
pub(crate) const KEEPALIVE_BUFFER_TIME_100NS: i64 = 2_000_000;
pub(crate) const TARGET_SAMPLE_RATE: u32 = 48_000;

pub(crate) const AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM_BITS: u32 = 0x8000_0000;
pub(crate) const AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY_BITS: u32 = 0x0800_0000;
pub(crate) const AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY_BITS: u32 = 0x0000_0001;
pub(crate) const AUDCLNT_BUFFERFLAGS_SILENT_BITS: u32 = 0x0000_0002;

pub(crate) const WAVE_FORMAT_PCM_TAG: u16 = 1;
pub(crate) const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 3;
pub(crate) const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;

#[repr(C)]
pub(crate) struct PropertyKeyRaw {
    pub(crate) fmtid: GUID,
    pub(crate) pid: u32,
}

#[repr(C)]
pub(crate) struct PropVariantRaw {
    pub(crate) vt: u16,
    pub(crate) r1: u16,
    pub(crate) r2: u16,
    pub(crate) r3: u16,
    pub(crate) data_ptr: *mut u16,
    pub(crate) data2: usize,
    pub(crate) data3: usize,
}

#[link(name = "ole32")]
extern "system" {
    pub(crate) fn PropVariantClear(pvar: *mut PropVariantRaw) -> i32;
}

pub(crate) const PKEY_DEVICE_FRIENDLY_NAME: PropertyKeyRaw = PropertyKeyRaw {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

pub(crate) const PKEY_DEVICE_INTERFACE_FRIENDLY_NAME: PropertyKeyRaw = PropertyKeyRaw {
    fmtid: GUID::from_u128(0x026e516e_b814_414b_83cd_856d6fef4822),
    pid: 2,
};

pub(crate) unsafe fn com_release(ptr: *mut c_void) {
    if !ptr.is_null() {
        let vtbl = *(ptr as *const *const usize);
        let release_fn: unsafe extern "system" fn(*mut c_void) -> u32 =
            std::mem::transmute(*vtbl.add(2));
        release_fn(ptr);
    }
}

pub(crate) unsafe fn pwstr_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while *ptr.add(len) != 0 && len < 4096 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
}

pub(crate) fn get_device_id(device: &IMMDevice) -> Option<String> {
    unsafe {
        let raw = device.as_raw();
        if raw.is_null() {
            return None;
        }
        let vtbl = *(raw as *const *const usize);
        let get_id_fn: unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> i32 =
            std::mem::transmute(*vtbl.add(5));
        let mut id_ptr: *mut u16 = std::ptr::null_mut();
        let hr = get_id_fn(raw, &mut id_ptr);
        if hr >= 0 && !id_ptr.is_null() {
            let s = pwstr_to_string(id_ptr);
            CoTaskMemFree(Some(id_ptr as *const c_void));
            if !s.is_empty() {
                return Some(s);
            }
        }
        None
    }
}

pub(crate) unsafe fn read_prop_string(
    store_raw: *mut c_void,
    key: &PropertyKeyRaw,
) -> Option<String> {
    let vtbl = *(store_raw as *const *const usize);
    let get_val_fn: unsafe extern "system" fn(
        *mut c_void,
        *const PropertyKeyRaw,
        *mut PropVariantRaw,
    ) -> i32 = std::mem::transmute(*vtbl.add(5));
    let mut pv: PropVariantRaw = std::mem::zeroed();
    let hr = get_val_fn(store_raw, key as *const PropertyKeyRaw, &mut pv);
    if hr >= 0 {
        let res = if pv.vt == 31 && !pv.data_ptr.is_null() {
            let s = pwstr_to_string(pv.data_ptr).trim().to_string();
            if !s.is_empty() {
                Some(s)
            } else {
                None
            }
        } else {
            None
        };
        let _ = PropVariantClear(&mut pv);
        return res;
    }
    None
}

pub(crate) fn get_device_friendly_name(device: &IMMDevice) -> Option<String> {
    unsafe {
        let raw = device.as_raw();
        if raw.is_null() {
            return None;
        }
        let vtbl = *(raw as *const *const usize);
        let open_store_fn: unsafe extern "system" fn(
            *mut c_void,
            u32,
            *mut *mut c_void,
        ) -> i32 = std::mem::transmute(*vtbl.add(4));
        let mut store_raw: *mut c_void = std::ptr::null_mut();
        let hr = open_store_fn(raw, 0, &mut store_raw);
        if hr < 0 || store_raw.is_null() {
            return None;
        }
        let name = read_prop_string(store_raw, &PKEY_DEVICE_FRIENDLY_NAME)
            .or_else(|| read_prop_string(store_raw, &PKEY_DEVICE_INTERFACE_FRIENDLY_NAME));
        com_release(store_raw);
        name
    }
}

pub(crate) fn enumerate_active_devices(
    enumerator: &IMMDeviceEnumerator,
    flow: EDataFlow,
) -> Vec<IMMDevice> {
    let mut out = Vec::new();
    unsafe {
        let raw = enumerator.as_raw();
        if raw.is_null() {
            return out;
        }
        let vtbl = *(raw as *const *const usize);
        let enum_fn: unsafe extern "system" fn(
            *mut c_void,
            i32,
            u32,
            *mut *mut c_void,
        ) -> i32 = std::mem::transmute(*vtbl.add(3));
        let mut coll_raw: *mut c_void = std::ptr::null_mut();
        let hr = enum_fn(raw, flow.0, 1u32, &mut coll_raw);
        if hr < 0 || coll_raw.is_null() {
            return out;
        }
        let coll_vtbl = *(coll_raw as *const *const usize);
        let count_fn: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32 =
            std::mem::transmute(*coll_vtbl.add(3));
        let item_fn: unsafe extern "system" fn(
            *mut c_void,
            u32,
            *mut *mut c_void,
        ) -> i32 = std::mem::transmute(*coll_vtbl.add(4));

        let mut count: u32 = 0;
        if count_fn(coll_raw, &mut count) >= 0 {
            for idx in 0..count.min(64) {
                let mut dev_raw: *mut c_void = std::ptr::null_mut();
                if item_fn(coll_raw, idx, &mut dev_raw) >= 0 && !dev_raw.is_null() {
                    out.push(IMMDevice::from_raw(dev_raw));
                }
            }
        }
        com_release(coll_raw);
    }
    out
}

pub(crate) fn open_device_by_id(
    enumerator: &IMMDeviceEnumerator,
    id_str: &str,
) -> Result<IMMDevice, String> {
    unsafe {
        let raw = enumerator.as_raw();
        if raw.is_null() {
            return Err("null IMMDeviceEnumerator".to_string());
        }
        let vtbl = *(raw as *const *const usize);
        let get_dev_fn: unsafe extern "system" fn(
            *mut c_void,
            *const u16,
            *mut *mut c_void,
        ) -> i32 = std::mem::transmute(*vtbl.add(5));
        let mut wide: Vec<u16> = id_str.encode_utf16().collect();
        wide.push(0);
        let mut dev_raw: *mut c_void = std::ptr::null_mut();
        let hr = get_dev_fn(raw, wide.as_ptr(), &mut dev_raw);
        if hr >= 0 && !dev_raw.is_null() {
            Ok(IMMDevice::from_raw(dev_raw))
        } else {
            Err(format!("GetDevice({id_str}) failed: {:#010x}", hr as u32))
        }
    }
}

pub fn list_input_devices() -> Vec<AudioInputDeviceInfo> {
    ensure_coinit();
    let Ok(enumerator) = create_enumerator() else {
        return Vec::new();
    };
    let default_id = get_default_device(&enumerator, eCapture)
        .ok()
        .and_then(|d| get_device_id(&d))
        .unwrap_or_default();

    let devices = enumerate_active_devices(&enumerator, eCapture);
    let mut list = Vec::with_capacity(devices.len());
    for (idx, dev) in devices.into_iter().enumerate() {
        let id = get_device_id(&dev).unwrap_or_else(|| format!("capture_{idx}"));
        let name = get_device_friendly_name(&dev)
            .unwrap_or_else(|| format!("Microphone {}", idx + 1));
        let is_default = !default_id.is_empty() && id.eq_ignore_ascii_case(&default_id);
        list.push(AudioInputDeviceInfo {
            id,
            name,
            is_default,
        });
    }
    list.sort_by(|a, b| b.is_default.cmp(&a.is_default));
    list
}

pub(crate) fn query_pid_exe_lower(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }
    unsafe {
        if let Ok(proc_handle) =
            OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
        {
            let mut exe_buf = [0u16; 512];
            let mut len = exe_buf.len() as u32;
            let ok = QueryFullProcessImageNameW(
                proc_handle,
                PROCESS_NAME_FORMAT(0),
                windows::core::PWSTR(exe_buf.as_mut_ptr()),
                &mut len,
            )
            .is_ok();
            let _ = CloseHandle(proc_handle);
            if ok && len > 0 {
                let path_str = String::from_utf16_lossy(&exe_buf[..len as usize]);
                if let Some(fname) = Path::new(&path_str)
                    .file_name()
                    .and_then(|n| n.to_str())
                {
                    return fname.to_lowercase();
                }
            }
        }
    }
    String::new()
}

pub(crate) fn query_pid_full_path(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    unsafe {
        if let Ok(proc_handle) =
            OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
        {
            let mut exe_buf = [0u16; 512];
            let mut len = exe_buf.len() as u32;
            let ok = QueryFullProcessImageNameW(
                proc_handle,
                PROCESS_NAME_FORMAT(0),
                windows::core::PWSTR(exe_buf.as_mut_ptr()),
                &mut len,
            )
            .is_ok();
            let _ = CloseHandle(proc_handle);
            if ok && len > 0 {
                return Some(String::from_utf16_lossy(&exe_buf[..len as usize]));
            }
        }
    }
    None
}

unsafe fn save_hicon_to_png(hicon: isize, stem: &str) -> Option<String> {
    if hicon == 0 {
        return None;
    }
    let mut icon_info: ICONINFO = std::mem::zeroed();
    let mut result_path = None;
    if GetIconInfo(hicon, &mut icon_info) != 0 {
        let hbm = if icon_info.hbm_color != 0 {
            icon_info.hbm_color
        } else {
            icon_info.hbm_mask
        };
        if hbm != 0 {
            let hdc = GetDC(0);
            if hdc != 0 {
                let mut bmi: BITMAPINFOHEADER = std::mem::zeroed();
                bmi.bi_size = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
                bmi.bi_width = 32;
                bmi.bi_height = -32;
                bmi.bi_planes = 1;
                bmi.bi_bit_count = 32;
                bmi.bi_compression = 0;
                let mut pixel_bytes = vec![0u8; 32 * 32 * 4];
                if GetDIBits(
                    hdc,
                    hbm,
                    0,
                    32,
                    pixel_bytes.as_mut_ptr() as *mut c_void,
                    &mut bmi,
                    0,
                ) != 0
                {
                    let cache_icons =
                        crate::clips::metadata::resolve_app_cache_dir().join("icons");
                    let _ = std::fs::create_dir_all(&cache_icons);
                    let clean_icon_stem = crate::clips::metadata::sanitize_stem_id(stem);
                    let target_png = cache_icons.join(format!("{clean_icon_stem}.png"));
                    for px in pixel_bytes.chunks_exact_mut(4) {
                        px.swap(0, 2);
                    }
                    if let Some(img) = image::RgbaImage::from_raw(32, 32, pixel_bytes) {
                        if img.save(&target_png).is_ok() {
                            result_path = Some(target_png.to_string_lossy().to_string());
                        }
                    }
                }
                ReleaseDC(0, hdc);
            }
        }
        if icon_info.hbm_color != 0 {
            DeleteObject(icon_info.hbm_color);
        }
        if icon_info.hbm_mask != 0 {
            DeleteObject(icon_info.hbm_mask);
        }
    }
    result_path
}

fn extract_icon_via_extract_icon_ex(exe_path: &Path, stem: &str) -> Option<String> {
    let wide_path: Vec<u16> = exe_path
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let mut large_icon: isize = 0;
        let mut small_icon: isize = 0;
        let count = ExtractIconExW(wide_path.as_ptr(), 0, &mut large_icon, &mut small_icon, 1);
        let chosen_icon = if large_icon != 0 {
            large_icon
        } else if small_icon != 0 {
            small_icon
        } else {
            0
        };
        let result = if count > 0 && chosen_icon != 0 {
            save_hicon_to_png(chosen_icon, stem)
        } else {
            None
        };
        if large_icon != 0 {
            DestroyIcon(large_icon);
        }
        if small_icon != 0 {
            DestroyIcon(small_icon);
        }
        result
    }
}

fn extract_icon_via_shgetfileinfo(exe_path: &Path, stem: &str) -> Option<String> {
    let wide_path: Vec<u16> = exe_path
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let mut shfi: SHFILEINFOW = std::mem::zeroed();
        let ok = SHGetFileInfoW(
            wide_path.as_ptr(),
            0,
            &mut shfi,
            std::mem::size_of::<SHFILEINFOW>() as u32,
            0x0000_0100,
        );
        if ok != 0 && shfi.h_icon != 0 {
            let res = save_hicon_to_png(shfi.h_icon, stem);
            DestroyIcon(shfi.h_icon);
            res
        } else {
            None
        }
    }
}

fn find_ancestor_bootstrapper_exes(exe_path: &Path) -> Vec<std::path::PathBuf> {
    let mut candidates: Vec<(u8, std::path::PathBuf)> = Vec::new();
    let self_low = exe_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_lowercase();
    let self_token = self_low
        .split(|c: char| c == '-' || c == '_' || c == '.')
        .next()
        .unwrap_or_default()
        .to_string();

    let mut cur_dir = exe_path.parent();
    for depth in 0..=3 {
        let Some(dir) = cur_dir else {
            break;
        };
        if depth >= 1 {
            let dir_name = dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_lowercase();
            let is_root_or_shared = dir.parent().is_none()
                || matches!(
                    dir_name.as_str(),
                    "windows"
                        | "system32"
                        | "syswow64"
                        | "program files"
                        | "program files (x86)"
                        | "common"
                        | "steamapps"
                        | "games"
                        | "users"
                );
            if !is_root_or_shared {
                if let Ok(entries) = std::fs::read_dir(dir) {
                    for entry in entries.flatten().take(64) {
                        let p = entry.path();
                        if !p.is_file() {
                            continue;
                        }
                        let is_exe = p
                            .extension()
                            .and_then(|e| e.to_str())
                            .map(|e| e.eq_ignore_ascii_case("exe"))
                            .unwrap_or(false);
                        if !is_exe {
                            continue;
                        }
                        let fname = p
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or_default()
                            .to_lowercase();
                        if fname == self_low
                            || fname.contains("unins")
                            || fname.contains("crash")
                            || fname.contains("redist")
                            || fname.contains("prereq")
                            || fname.contains("dxsetup")
                            || fname.contains("setup")
                            || fname.contains("anticheat")
                            || fname.contains("battleye")
                            || fname.contains("easyanticheat")
                        {
                            continue;
                        }
                        let score = if !self_token.is_empty() && fname.starts_with(&self_token) {
                            0
                        } else if !dir_name.is_empty() && fname.contains(&dir_name) {
                            1
                        } else {
                            2 + depth as u8
                        };
                        candidates.push((score, p));
                    }
                }
            }
        }
        cur_dir = dir.parent();
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    candidates.into_iter().map(|(_, p)| p).collect()
}

struct WindowSearchState {
    target_pid: u32,
    found_hwnd: isize,
}

unsafe extern "system" fn enum_window_for_pid(hwnd: isize, lparam: isize) -> i32 {
    if IsWindowVisible(hwnd) == 0 {
        return 1;
    }
    let state = &mut *(lparam as *mut WindowSearchState);
    let mut win_pid = 0u32;
    GetWindowThreadProcessId(hwnd, &mut win_pid);
    if win_pid == state.target_pid {
        state.found_hwnd = hwnd;
        return 0;
    }
    1
}

fn query_window_hicon(hwnd: isize) -> isize {
    if hwnd == 0 {
        return 0;
    }
    unsafe {
        #[cfg(target_pointer_width = "64")]
        {
            let big = GetClassLongPtrW(hwnd, -14);
            if big != 0 {
                return big as isize;
            }
            let small = GetClassLongPtrW(hwnd, -34);
            if small != 0 {
                return small as isize;
            }
        }
    }
    0
}

fn extract_icon_from_window(pid: u32, stem: &str) -> Option<String> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let fg = GetForegroundWindow();
        if fg != 0 {
            let mut fg_pid = 0u32;
            GetWindowThreadProcessId(fg, &mut fg_pid);
            if fg_pid == pid {
                let hicon = query_window_hicon(fg);
                if hicon != 0 {
                    if let Some(p) = save_hicon_to_png(hicon, stem) {
                        return Some(p);
                    }
                }
            }
        }
        let mut state = WindowSearchState {
            target_pid: pid,
            found_hwnd: 0,
        };
        EnumWindows(
            enum_window_for_pid,
            (&mut state as *mut WindowSearchState) as isize,
        );
        if state.found_hwnd != 0 {
            let hicon = query_window_hicon(state.found_hwnd);
            if hicon != 0 {
                return save_hicon_to_png(hicon, stem);
            }
        }
    }
    None
}

fn resolve_full_path_with_fallbacks(pid: u32, exe_name: &str) -> Option<String> {
    if let Some(p) = query_pid_full_path(pid) {
        return Some(p);
    }
    let target_exe = exe_name.trim().to_lowercase();
    unsafe {
        let fg = GetForegroundWindow();
        if fg != 0 {
            let mut fg_pid = 0u32;
            GetWindowThreadProcessId(fg, &mut fg_pid);
            if fg_pid != 0 && fg_pid != pid {
                if let Some(fg_path) = query_pid_full_path(fg_pid) {
                    let fg_exe = Path::new(&fg_path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or_default()
                        .to_lowercase();
                    if !target_exe.is_empty() && fg_exe == target_exe {
                        return Some(fg_path);
                    }
                }
            }
        }
    }
    let (parent_map, pid_exe_map) = query_process_topology();
    if !target_exe.is_empty() {
        for (&other_pid, other_exe) in &pid_exe_map {
            if other_pid != pid && *other_exe == target_exe {
                if let Some(p) = query_pid_full_path(other_pid) {
                    return Some(p);
                }
            }
        }
    }
    for (&child_pid, &(ppid, _)) in &parent_map {
        if ppid == pid && child_pid != pid {
            if let Some(p) = query_pid_full_path(child_pid) {
                return Some(p);
            }
        }
    }
    if let Some(&(parent_pid, ref parent_exe)) = parent_map.get(&pid) {
        if parent_pid != 0
            && parent_pid != pid
            && !super::super::is_system_or_shell_process(parent_exe)
            && !is_forbidden_stem_capture_root(parent_exe)
        {
            if let Some(p) = query_pid_full_path(parent_pid) {
                return Some(p);
            }
        }
    }
    None
}

pub(crate) fn extract_friendly_name_and_icon(pid: u32, exe_name: &str) -> (String, Option<String>) {
    let full_path = resolve_full_path_with_fallbacks(pid, exe_name);
    let stem = exe_name
        .strip_suffix(".exe")
        .or_else(|| exe_name.strip_suffix(".EXE"))
        .unwrap_or(exe_name);
    let mut default_display = stem.to_string();
    if let Some(first) = default_display.get_mut(0..1) {
        first.make_ascii_uppercase();
    }

    let Some(path_str) = full_path else {
        let icon_path = extract_icon_from_window(pid, stem);
        return (default_display, icon_path);
    };

    let wide_path: Vec<u16> = path_str.encode_utf16().chain(std::iter::once(0)).collect();

    let friendly_name = unsafe {
        let mut handle = 0u32;
        let size = GetFileVersionInfoSizeW(wide_path.as_ptr(), &mut handle);
        if size > 0 {
            let mut data_buf = vec![0u8; size as usize];
            if GetFileVersionInfoW(
                wide_path.as_ptr(),
                0,
                size,
                data_buf.as_mut_ptr() as *mut c_void,
            ) != 0
            {
                let mut lang_codes = vec![
                    "040904b0".to_string(),
                    "040904e4".to_string(),
                    "000004b0".to_string(),
                ];
                let mut trans_ptr: *mut c_void = std::ptr::null_mut();
                let mut trans_len = 0u32;
                let sub_trans: Vec<u16> = "\\VarFileInfo\\Translation\0".encode_utf16().collect();
                if VerQueryValueW(
                    data_buf.as_ptr() as *const c_void,
                    sub_trans.as_ptr(),
                    &mut trans_ptr,
                    &mut trans_len,
                ) != 0
                    && trans_len >= 4
                    && !trans_ptr.is_null()
                {
                    let words = std::slice::from_raw_parts(trans_ptr as *const u16, 2);
                    let code = format!("{:04x}{:04x}", words[0], words[1]);
                    if !lang_codes.contains(&code) {
                        lang_codes.insert(0, code);
                    }
                }

                let mut found_str: Option<String> = None;
                for key_name in ["FileDescription", "ProductName"] {
                    for lc in &lang_codes {
                        let mut p_buf: *mut c_void = std::ptr::null_mut();
                        let mut len = 0u32;
                        let query: Vec<u16> = format!("\\StringFileInfo\\{lc}\\{key_name}\0")
                            .encode_utf16()
                            .collect();
                        if VerQueryValueW(
                            data_buf.as_ptr() as *const c_void,
                            query.as_ptr(),
                            &mut p_buf,
                            &mut len,
                        ) != 0
                            && len > 1
                            && !p_buf.is_null()
                        {
                            let s = pwstr_to_string(p_buf as *const u16).trim().to_string();
                            if !s.is_empty() {
                                found_str = Some(s);
                                break;
                            }
                        }
                    }
                    if found_str.is_some() {
                        break;
                    }
                }
                found_str.unwrap_or_else(|| default_display.clone())
            } else {
                default_display.clone()
            }
        } else {
            default_display.clone()
        }
    };

    let exe_path = Path::new(&path_str);
    let mut icon_path = extract_icon_via_extract_icon_ex(exe_path, stem);
    if icon_path.is_none() {
        for cand in find_ancestor_bootstrapper_exes(exe_path) {
            if let Some(found) = extract_icon_via_extract_icon_ex(&cand, stem) {
                icon_path = Some(found);
                break;
            }
        }
    }
    if icon_path.is_none() {
        icon_path = extract_icon_from_window(pid, stem);
    }
    if icon_path.is_none() {
        icon_path = extract_icon_via_shgetfileinfo(exe_path, stem);
    }

    (friendly_name, icon_path)
}

pub(crate) fn query_process_topology() -> (
    std::collections::HashMap<u32, (u32, String)>,
    std::collections::HashMap<u32, String>,
) {
    let mut raw_entries: std::collections::HashMap<u32, (u32, String)> =
        std::collections::HashMap::new();
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(0x00000002, 0);
        if snapshot != -1 && snapshot != 0 {
            let mut entry: PROCESSENTRY32W = std::mem::zeroed();
            entry.dw_size = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            if Process32FirstW(snapshot, &mut entry) != 0 {
                loop {
                    let pid = entry.th32_process_id;
                    let parent_pid = entry.th32_parent_process_id;
                    let self_exe = pwstr_to_string(entry.sz_exe_file.as_ptr()).to_lowercase();
                    raw_entries.insert(pid, (parent_pid, self_exe));
                    if Process32NextW(snapshot, &mut entry) == 0 {
                        break;
                    }
                }
            }
            let _ = CloseHandle(windows::Win32::Foundation::HANDLE(snapshot as *mut c_void));
        }
    }
    let mut parent_map = std::collections::HashMap::with_capacity(raw_entries.len());
    let mut pid_exe_map = std::collections::HashMap::with_capacity(raw_entries.len());
    for (&pid, &(parent_pid, ref self_exe)) in &raw_entries {
        if !self_exe.is_empty() {
            pid_exe_map.insert(pid, self_exe.clone());
        }
        let parent_exe = raw_entries
            .get(&parent_pid)
            .map(|(_, exe)| exe.clone())
            .unwrap_or_default();
        parent_map.insert(pid, (parent_pid, parent_exe));
    }
    (parent_map, pid_exe_map)
}

pub(crate) fn is_pid_descendant_of(
    pid: u32,
    ancestor_pid: u32,
    parent_map: &std::collections::HashMap<u32, (u32, String)>,
) -> bool {
    if pid == 0 || ancestor_pid == 0 || pid == ancestor_pid {
        return false;
    }
    let mut cur = pid;
    for _ in 0..8 {
        let Some(&(p, _)) = parent_map.get(&cur) else {
            break;
        };
        if p == 0 || p == cur {
            break;
        }
        if p == ancestor_pid {
            return true;
        }
        cur = p;
    }
    false
}