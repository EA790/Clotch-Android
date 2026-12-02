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

#[allow(non_snake_case)]
#[repr(C)]
pub(crate) struct IActivateAudioInterfaceCompletionHandlerVtbl {
    pub(crate) QueryInterface: unsafe extern "system" fn(
        this: *mut c_void,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> windows::core::HRESULT,
    pub(crate) AddRef: unsafe extern "system" fn(this: *mut c_void) -> u32,
    pub(crate) Release: unsafe extern "system" fn(this: *mut c_void) -> u32,
    pub(crate) ActivateCompleted: unsafe extern "system" fn(
        this: *mut c_void,
        activateOperation: *mut c_void,
    ) -> windows::core::HRESULT,
}

pub(crate) struct ActivateCompletionState {
    pub(crate) done: AtomicBool,
    pub(crate) result_hr: AtomicI32,
    pub(crate) client: parking_lot::Mutex<Option<IAudioClient>>,
    pub(crate) condvar: parking_lot::Condvar,
}

unsafe impl Send for ActivateCompletionState {}
unsafe impl Sync for ActivateCompletionState {}

#[repr(C)]
pub(crate) struct ActivateCompletionComObject {
    pub(crate) vtbl: &'static IActivateAudioInterfaceCompletionHandlerVtbl,
    pub(crate) ref_count: AtomicU32,
    pub(crate) state: Arc<ActivateCompletionState>,
    pub(crate) activation_params: AUDIOCLIENT_ACTIVATION_PARAMS,
    pub(crate) prop_variant: PropVariantBlob,
}

unsafe extern "system" fn completion_query_interface(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> windows::core::HRESULT {
    if ppv.is_null() || riid.is_null() {
        return windows::core::HRESULT(-2147467261);
    }
    const IID_IUNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_C000_000000000046);
    const IID_IAGILE_OBJECT: GUID = GUID::from_u128(0x94EA2B94_E9CC_49E0_C0FF_EE64CA8F5B90);
    const IID_IACTIVATE_HANDLER: GUID =
        GUID::from_u128(0x41D949AB_9862_444A_80F6_C261334DA5EB);
    const IID_IACTIVATE_HANDLER_ALT: GUID =
        GUID::from_u128(0x41D8262E_0064_4B96_A94F_A62E8888B37E);
    let r = *riid;
    if r == IID_IUNKNOWN
        || r == IID_IAGILE_OBJECT
        || r == IID_IACTIVATE_HANDLER
        || r == IID_IACTIVATE_HANDLER_ALT
    {
        *ppv = this;
        completion_add_ref(this);
        windows::core::HRESULT(0)
    } else {
        *ppv = std::ptr::null_mut();
        windows::core::HRESULT(-2147467262)
    }
}

unsafe extern "system" fn completion_add_ref(this: *mut c_void) -> u32 {
    let obj = &*(this as *const ActivateCompletionComObject);
    obj.ref_count.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn completion_release(this: *mut c_void) -> u32 {
    let obj = &*(this as *const ActivateCompletionComObject);
    let prev = obj.ref_count.fetch_sub(1, Ordering::Release);
    if prev == 1 {
        std::sync::atomic::fence(Ordering::Acquire);
        let boxed = Box::from_raw(this as *mut ActivateCompletionComObject);
        drop(boxed);
        0
    } else {
        prev - 1
    }
}

unsafe extern "system" fn completion_activate_completed(
    this: *mut c_void,
    activate_operation: *mut c_void,
) -> windows::core::HRESULT {
    let obj = &*(this as *const ActivateCompletionComObject);
    if !activate_operation.is_null() {
        let vtbl = *(activate_operation as *const *const usize);
        let get_result_fn: unsafe extern "system" fn(
            *mut c_void,
            *mut windows::core::HRESULT,
            *mut *mut c_void,
        ) -> windows::core::HRESULT = std::mem::transmute(*vtbl.add(3));

        let mut activate_hr = windows::core::HRESULT(0);
        let mut activated_iface: *mut c_void = std::ptr::null_mut();
        let hr = get_result_fn(activate_operation, &mut activate_hr, &mut activated_iface);
        if hr.is_ok() && activate_hr.is_ok() && !activated_iface.is_null() {
            let unk_vtbl = *(activated_iface as *const *const usize);
            let qi_fn: unsafe extern "system" fn(
                *mut c_void,
                *const GUID,
                *mut *mut c_void,
            ) -> windows::core::HRESULT = std::mem::transmute(*unk_vtbl.add(0));
            let rel_fn: unsafe extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(*unk_vtbl.add(2));
            let mut audio_client_ptr: *mut c_void = std::ptr::null_mut();
            let qi_hr = qi_fn(activated_iface, &IAudioClient::IID, &mut audio_client_ptr);
            if qi_hr.is_ok() && !audio_client_ptr.is_null() {
                rel_fn(activated_iface);
                let client = IAudioClient::from_raw(audio_client_ptr);
                *obj.state.client.lock() = Some(client);
                obj.state.result_hr.store(0, Ordering::Release);
            } else {
                let client = IAudioClient::from_raw(activated_iface);
                *obj.state.client.lock() = Some(client);
                obj.state.result_hr.store(0, Ordering::Release);
            }
        } else {
            let code = if !hr.is_ok() { hr.0 } else { activate_hr.0 };
            obj.state.result_hr.store(code, Ordering::Release);
        }
    } else {
        obj.state.result_hr.store(-2147467259, Ordering::Release);
    }
    obj.state.done.store(true, Ordering::Release);
    obj.state.condvar.notify_all();
    completion_release(this);
    windows::core::HRESULT(0)
}

pub(crate) static COMPLETION_VTBL: IActivateAudioInterfaceCompletionHandlerVtbl =
    IActivateAudioInterfaceCompletionHandlerVtbl {
        QueryInterface: completion_query_interface,
        AddRef: completion_add_ref,
        Release: completion_release,
        ActivateCompleted: completion_activate_completed,
    };

pub struct ProcessLoopbackCapture {
    _client: IAudioClient,
    capture_client: IAudioCaptureClient,
    mix_format: NativeMixFormat,
    resampler: LinearStereoResampler,
    scratch: Vec<(f32, f32)>,
    last_qpc_100ns: Option<u64>,
    target_pid: u32,
}

unsafe impl Send for ProcessLoopbackCapture {}

impl Drop for ProcessLoopbackCapture {
    fn drop(&mut self) {
        unsafe {
            let _ = self._client.Stop();
        }
    }
}

impl ProcessLoopbackCapture {
    #[allow(clippy::manual_c_str_literals)]
    pub fn new_include_tree(pid: u32) -> Result<Self, ProcessLoopbackError> {
        ensure_coinit();
        let build = query_windows_build_number();
        if !is_process_loopback_build_supported(build) {
            let err = ProcessLoopbackError::UnsupportedWindowsBuild(build);
            let msg = format!("[WARN] Process loopback unavailable: {err}");
            crate::recorder::diag::log_line("AUDIO_STEMS_WARN", &msg);
            eprintln!("{msg}");
            record_stem_failure_reason(Some(err.to_string()));
            return Err(err);
        }
        if pid == 0 {
            return Err(ProcessLoopbackError::InvalidTargetPid);
        }

        let log_and_fail = |step_msg: String| -> ProcessLoopbackError {
            let warn_line = format!("[WARN] Process loopback activation failed for PID {pid}: {step_msg}");
            crate::recorder::diag::log_line("AUDIO_STEMS_WARN", &warn_line);
            eprintln!("{warn_line}");
            record_stem_failure_reason(Some(step_msg.clone()));
            ProcessLoopbackError::ActivationFailed(step_msg)
        };

        unsafe {
            static MMDEVAPI_PROC: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
            let proc_addr = *MMDEVAPI_PROC.get_or_init(|| {
                let lib = LoadLibraryA(b"mmdevapi.dll\0".as_ptr());
                if lib == 0 {
                    0
                } else {
                    GetProcAddress(lib, b"ActivateAudioInterfaceAsync\0".as_ptr()) as usize
                }
            });
            if proc_addr == 0 {
                return Err(log_and_fail(format!(
                    "step 'GetProcAddress(ActivateAudioInterfaceAsync)' failed (Windows build {build})"
                )));
            }
            let activate_async_fn: ActivateAudioInterfaceAsyncFn =
                std::mem::transmute(proc_addr as *const c_void);

            let state = Arc::new(ActivateCompletionState {
                done: AtomicBool::new(false),
                result_hr: AtomicI32::new(-1),
                client: parking_lot::Mutex::new(None),
                condvar: parking_lot::Condvar::new(),
            });
            let completion_handler = Box::into_raw(Box::new(ActivateCompletionComObject {
                vtbl: &COMPLETION_VTBL,
                ref_count: AtomicU32::new(2),
                state: state.clone(),
                activation_params: AUDIOCLIENT_ACTIVATION_PARAMS {
                    activation_type: 1,
                    process_loopback_params: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                        target_process_id: pid,
                        process_loopback_mode: 0,
                    },
                },
                prop_variant: PropVariantBlob {
                    vt: 0x0041,
                    r1: 0,
                    r2: 0,
                    r3: 0,
                    cb_size: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                    padding: 0,
                    p_blob_data: std::ptr::null_mut(),
                },
            }));
            (*completion_handler).prop_variant.p_blob_data =
                &mut (*completion_handler).activation_params as *mut _ as *mut u8;

            let mut async_op: *mut c_void = std::ptr::null_mut();
            let wide_path: Vec<u16> = "VAD\\Process_Loopback\0".encode_utf16().collect();
            let hr = activate_async_fn(
                wide_path.as_ptr(),
                &IAudioClient::IID,
                &(*completion_handler).prop_variant as *const _ as *const c_void,
                completion_handler as *mut c_void,
                &mut async_op,
            );

            let release_async_and_handler = |op: *mut c_void, handler: *mut c_void| {
                if !op.is_null() {
                    let op_vtbl = *(op as *const *const usize);
                    let rel_fn: unsafe extern "system" fn(*mut c_void) -> u32 =
                        std::mem::transmute(*op_vtbl.add(2));
                    rel_fn(op);
                }
                completion_release(handler);
            };

            if hr.0 < 0 {
                completion_release(completion_handler as *mut c_void);
                release_async_and_handler(async_op, completion_handler as *mut c_void);
                return Err(log_and_fail(format!(
                    "step 'ActivateAudioInterfaceAsync' failed with HRESULT 0x{:08X} (Windows build {build})",
                    hr.0 as u32
                )));
            }

            let mut guard = state.client.lock();
            if !state.done.load(Ordering::Acquire) {
                let _ = state.condvar.wait_for(&mut guard, Duration::from_millis(600));
            }
            if !state.done.load(Ordering::Acquire) {
                drop(guard);
                release_async_and_handler(async_op, completion_handler as *mut c_void);
                return Err(log_and_fail(format!(
                    "step 'ActivateCompleted timeout' with HRESULT 0x800705B4 (Windows build {build})"
                )));
            }
            let res_hr = state.result_hr.load(Ordering::Acquire);
            if res_hr < 0 {
                drop(guard);
                release_async_and_handler(async_op, completion_handler as *mut c_void);
                return Err(log_and_fail(format!(
                    "step 'GetActivateResult' failed with HRESULT 0x{:08X} (Windows build {build})",
                    res_hr as u32
                )));
            }
            let Some(client) = guard.take() else {
                drop(guard);
                release_async_and_handler(async_op, completion_handler as *mut c_void);
                return Err(log_and_fail(format!(
                    "step 'GetActivateResult returned null client' with HRESULT 0x80004005 (Windows build {build})"
                )));
            };
            drop(guard);
            release_async_and_handler(async_op, completion_handler as *mut c_void);

            let target_wf = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_IEEE_FLOAT_TAG,
                nChannels: 2,
                nSamplesPerSec: TARGET_SAMPLE_RATE,
                nAvgBytesPerSec: TARGET_SAMPLE_RATE * 8,
                nBlockAlign: 8,
                wBitsPerSample: 32,
                cbSize: 0,
            };
            let pcm16_wf = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM_TAG,
                nChannels: 2,
                nSamplesPerSec: TARGET_SAMPLE_RATE,
                nAvgBytesPerSec: TARGET_SAMPLE_RATE * 4,
                nBlockAlign: 4,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            let loopback_autoconvert_flags = AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM_BITS
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY_BITS;
            let mut initialized = false;
            let mut last_init_hr: u32 = 0;
            let mut chosen_mix = NativeMixFormat {
                channels: 2,
                sample_rate: TARGET_SAMPLE_RATE,
                block_align: 8,
                encoding: SampleEncoding::Float32,
                channel_weights: vec![(1.0, 0.0), (0.0, 1.0)],
            };

            for (flags, wf, enc, align) in [
                (loopback_autoconvert_flags, &target_wf, SampleEncoding::Float32, 8usize),
                (AUDCLNT_STREAMFLAGS_LOOPBACK, &target_wf, SampleEncoding::Float32, 8usize),
                (loopback_autoconvert_flags, &pcm16_wf, SampleEncoding::Pcm16, 4usize),
                (AUDCLNT_STREAMFLAGS_LOOPBACK, &pcm16_wf, SampleEncoding::Pcm16, 4usize),
            ] {
                match client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    flags,
                    SHARED_BUFFER_TIME_100NS,
                    0,
                    wf,
                    None,
                ) {
                    Ok(()) => {
                        chosen_mix.encoding = enc;
                        chosen_mix.block_align = align;
                        initialized = true;
                        break;
                    }
                    Err(e) => {
                        last_init_hr = e.code().0 as u32;
                    }
                }
            }

            if !initialized {
                if let Ok(mix_ptr) = client.GetMixFormat() {
                    if let Ok(parsed) = parse_mix_format(mix_ptr) {
                        chosen_mix = parsed;
                        match client.Initialize(
                            AUDCLNT_SHAREMODE_SHARED,
                            AUDCLNT_STREAMFLAGS_LOOPBACK,
                            SHARED_BUFFER_TIME_100NS,
                            0,
                            mix_ptr,
                            None,
                        ) {
                            Ok(()) => initialized = true,
                            Err(e2) => last_init_hr = e2.code().0 as u32,
                        }
                    }
                    CoTaskMemFree(Some(mix_ptr as *const c_void));
                }
            }

            if !initialized {
                return Err(log_and_fail(format!(
                    "step 'IAudioClient::Initialize' failed with HRESULT 0x{last_init_hr:08X} (Windows build {build})"
                )));
            }

            let capture_client: IAudioCaptureClient = match client.GetService() {
                Ok(c) => c,
                Err(e) => {
                    return Err(log_and_fail(format!(
                        "step 'GetService<IAudioCaptureClient>' failed with HRESULT 0x{:08X} (Windows build {build})",
                        e.code().0 as u32
                    )));
                }
            };

            if let Err(e) = client.Start() {
                return Err(log_and_fail(format!(
                    "step 'IAudioClient::Start' failed with HRESULT 0x{:08X} (Windows build {build})",
                    e.code().0 as u32
                )));
            }
            record_stem_failure_reason(None);
            let resampler =
                LinearStereoResampler::new(chosen_mix.sample_rate, TARGET_SAMPLE_RATE);
            Ok(Self {
                _client: client,
                capture_client,
                mix_format: chosen_mix,
                resampler,
                scratch: Vec::with_capacity(2048),
                last_qpc_100ns: None,
                target_pid: pid,
            })
        }
    }

    pub fn target_pid(&self) -> u32 {
        self.target_pid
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

pub(crate) const STEM_SESSION_REFRESH_INTERVAL: Duration = Duration::from_millis(500);
pub(crate) const STEM_ACTIVATION_HYSTERESIS: Duration = Duration::from_secs(12);
pub(crate) const STEM_REAL_WASAPI_GAP_MS: u64 = 75;
