use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

static EVENT_HITCH_PROBE_ENABLED: AtomicBool = AtomicBool::new(false);
static MAX_RING_PUSH_US: AtomicU64 = AtomicU64::new(0);
static MAX_SNAPSHOT_LOCK_US: AtomicU64 = AtomicU64::new(0);
static MAX_EVENT_DISPATCH_US: AtomicU64 = AtomicU64::new(0);

static DROPPED_VIDEO_FRAMES: AtomicU64 = AtomicU64::new(0);
static TELEMETRY_DROPS: AtomicU64 = AtomicU64::new(0);
const ENC_LATENCY_WINDOW: usize = 128;
static ENC_LATENCY_IDX: AtomicUsize = AtomicUsize::new(0);
static ENC_LATENCY_COUNT: AtomicU64 = AtomicU64::new(0);
static ENC_LATENCY_SAMPLES_US: [AtomicU64; ENC_LATENCY_WINDOW] = [const { AtomicU64::new(0) }; ENC_LATENCY_WINDOW];

static CAP_CONTENT_FRAMES: AtomicU64 = AtomicU64::new(0);
static CAP_POINTER_ONLY_FRAMES: AtomicU64 = AtomicU64::new(0);
static CAP_EMPTY_FRAMES: AtomicU64 = AtomicU64::new(0);
static CAP_TIMEOUTS: AtomicU64 = AtomicU64::new(0);
static CAP_ACCESS_LOST: AtomicU64 = AtomicU64::new(0);
static CAP_INVALID_CALL: AtomicU64 = AtomicU64::new(0);
static CAP_DEVICE_RESETS: AtomicU64 = AtomicU64::new(0);
static CAP_SESSION_OR_MODE_ERRORS: AtomicU64 = AtomicU64::new(0);
static CAP_UNEXPECTED_ERRORS: AtomicU64 = AtomicU64::new(0);
static CAP_REINITS_OK: AtomicU64 = AtomicU64::new(0);
static CAP_REINITS_ERR: AtomicU64 = AtomicU64::new(0);
static CAP_STALL_RECOVERIES: AtomicU64 = AtomicU64::new(0);
static CAP_REPEAT_KEEPALIVES: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DxgiAcquireOutcome {
    Content,
    PointerOnly,
    Empty,
    Timeout,
    AccessLost,
    InvalidCall,
    DeviceReset,
    SessionOrMode,
    Unexpected,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CaptureHealthSnap {
    pub content_frames: u64,
    pub pointer_only_frames: u64,
    pub empty_frames: u64,
    pub timeouts: u64,
    pub access_lost: u64,
    pub invalid_call: u64,
    pub device_resets: u64,
    pub session_or_mode_errors: u64,
    pub unexpected_errors: u64,
    pub reinits_ok: u64,
    pub reinits_err: u64,
    pub stall_recoveries: u64,
    pub repeat_keepalives: u64,
}

pub fn record_dxgi_outcome(outcome: DxgiAcquireOutcome) {
    match outcome {
        DxgiAcquireOutcome::Content => CAP_CONTENT_FRAMES.fetch_add(1, Ordering::Relaxed),
        DxgiAcquireOutcome::PointerOnly => CAP_POINTER_ONLY_FRAMES.fetch_add(1, Ordering::Relaxed),
        DxgiAcquireOutcome::Empty => CAP_EMPTY_FRAMES.fetch_add(1, Ordering::Relaxed),
        DxgiAcquireOutcome::Timeout => CAP_TIMEOUTS.fetch_add(1, Ordering::Relaxed),
        DxgiAcquireOutcome::AccessLost => CAP_ACCESS_LOST.fetch_add(1, Ordering::Relaxed),
        DxgiAcquireOutcome::InvalidCall => CAP_INVALID_CALL.fetch_add(1, Ordering::Relaxed),
        DxgiAcquireOutcome::DeviceReset => CAP_DEVICE_RESETS.fetch_add(1, Ordering::Relaxed),
        DxgiAcquireOutcome::SessionOrMode => CAP_SESSION_OR_MODE_ERRORS.fetch_add(1, Ordering::Relaxed),
        DxgiAcquireOutcome::Unexpected => CAP_UNEXPECTED_ERRORS.fetch_add(1, Ordering::Relaxed),
    };
}

pub fn record_dxgi_reinit(ok: bool, is_stall_recovery: bool) {
    if ok {
        CAP_REINITS_OK.fetch_add(1, Ordering::Relaxed);
    } else {
        CAP_REINITS_ERR.fetch_add(1, Ordering::Relaxed);
    }
    if is_stall_recovery {
        CAP_STALL_RECOVERIES.fetch_add(1, Ordering::Relaxed);
    }
}

pub fn record_repeat_keepalive() {
    CAP_REPEAT_KEEPALIVES.fetch_add(1, Ordering::Relaxed);
}

pub fn reset_capture_health() {
    CAP_CONTENT_FRAMES.store(0, Ordering::Relaxed);
    CAP_POINTER_ONLY_FRAMES.store(0, Ordering::Relaxed);
    CAP_EMPTY_FRAMES.store(0, Ordering::Relaxed);
    CAP_TIMEOUTS.store(0, Ordering::Relaxed);
    CAP_ACCESS_LOST.store(0, Ordering::Relaxed);
    CAP_INVALID_CALL.store(0, Ordering::Relaxed);
    CAP_DEVICE_RESETS.store(0, Ordering::Relaxed);
    CAP_SESSION_OR_MODE_ERRORS.store(0, Ordering::Relaxed);
    CAP_UNEXPECTED_ERRORS.store(0, Ordering::Relaxed);
    CAP_REINITS_OK.store(0, Ordering::Relaxed);
    CAP_REINITS_ERR.store(0, Ordering::Relaxed);
    CAP_STALL_RECOVERIES.store(0, Ordering::Relaxed);
    CAP_REPEAT_KEEPALIVES.store(0, Ordering::Relaxed);
}

pub fn capture_health_snapshot() -> CaptureHealthSnap {
    CaptureHealthSnap {
        content_frames: CAP_CONTENT_FRAMES.load(Ordering::Relaxed),
        pointer_only_frames: CAP_POINTER_ONLY_FRAMES.load(Ordering::Relaxed),
        empty_frames: CAP_EMPTY_FRAMES.load(Ordering::Relaxed),
        timeouts: CAP_TIMEOUTS.load(Ordering::Relaxed),
        access_lost: CAP_ACCESS_LOST.load(Ordering::Relaxed),
        invalid_call: CAP_INVALID_CALL.load(Ordering::Relaxed),
        device_resets: CAP_DEVICE_RESETS.load(Ordering::Relaxed),
        session_or_mode_errors: CAP_SESSION_OR_MODE_ERRORS.load(Ordering::Relaxed),
        unexpected_errors: CAP_UNEXPECTED_ERRORS.load(Ordering::Relaxed),
        reinits_ok: CAP_REINITS_OK.load(Ordering::Relaxed),
        reinits_err: CAP_REINITS_ERR.load(Ordering::Relaxed),
        stall_recoveries: CAP_STALL_RECOVERIES.load(Ordering::Relaxed),
        repeat_keepalives: CAP_REPEAT_KEEPALIVES.load(Ordering::Relaxed),
    }
}

pub fn log_capture_health_transition(
    reason: &str,
    ctx: &str,
    pid: u32,
    hwnd: usize,
    monitor: usize,
    hresult: i32,
) {
    if !should_emit_diag() {
        return;
    }
    let s = capture_health_snapshot();
    log_line(
        "CAPTURE_HEALTH",
        &format!(
            "reason={reason} ctx={ctx} pid={pid} hwnd=0x{hwnd:x} hmon=0x{monitor:x} hr=0x{:08x} content={} ptr={} empty={} timeouts={} access_lost={} invalid_call={} dev_reset={} sess_mode={} unexp={} reinit={}/{} stalls={} repeats={}",
            hresult as u32,
            s.content_frames,
            s.pointer_only_frames,
            s.empty_frames,
            s.timeouts,
            s.access_lost,
            s.invalid_call,
            s.device_resets,
            s.session_or_mode_errors,
            s.unexpected_errors,
            s.reinits_ok,
            s.reinits_err,
            s.stall_recoveries,
            s.repeat_keepalives,
        ),
    );
}

pub fn record_dropped_frame() {
    DROPPED_VIDEO_FRAMES.fetch_add(1, Ordering::Relaxed);
}

pub fn dropped_video_frames() -> u64 {
    DROPPED_VIDEO_FRAMES.load(Ordering::Relaxed)
}

pub fn record_telemetry_drop() {
    TELEMETRY_DROPS.fetch_add(1, Ordering::Relaxed);
}

pub fn telemetry_drops() -> u64 {
    TELEMETRY_DROPS.load(Ordering::Relaxed)
}

pub fn record_encoder_latency_us(us: u64) {
    let idx = ENC_LATENCY_IDX.fetch_add(1, Ordering::Relaxed) % ENC_LATENCY_WINDOW;
    ENC_LATENCY_SAMPLES_US[idx].store(us, Ordering::Relaxed);
    ENC_LATENCY_COUNT.fetch_add(1, Ordering::Relaxed);
}

pub fn encoder_latency_p99_us() -> u64 {
    let total = ENC_LATENCY_COUNT.load(Ordering::Relaxed) as usize;
    if total == 0 {
        return 0;
    }
    let n = total.min(ENC_LATENCY_WINDOW);
    let mut vals = [0u64; ENC_LATENCY_WINDOW];
    for i in 0..n {
        vals[i] = ENC_LATENCY_SAMPLES_US[i].load(Ordering::Relaxed);
    }
    let slice = &mut vals[..n];
    slice.sort_unstable();
    let p99_idx = ((n * 99) / 100).min(n - 1);
    slice[p99_idx]
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HitchSnap {
    pub enabled: bool,
    pub max_ring_push_us: u64,
    pub max_snapshot_lock_us: u64,
    pub max_event_dispatch_us: u64,
}

pub struct HitchProbe;

impl HitchProbe {
    pub fn set_enabled(enabled: bool) {
        EVENT_HITCH_PROBE_ENABLED.store(enabled, Ordering::Release);
    }

    pub fn is_enabled() -> bool {
        EVENT_HITCH_PROBE_ENABLED.load(Ordering::Relaxed)
    }

    pub fn reset() {
        MAX_RING_PUSH_US.store(0, Ordering::Release);
        MAX_SNAPSHOT_LOCK_US.store(0, Ordering::Release);
        MAX_EVENT_DISPATCH_US.store(0, Ordering::Release);
    }

    #[inline]
    pub fn begin_qpc() -> Option<i64> {
        if Self::is_enabled() {
            Some(super::capture::query_qpc())
        } else {
            None
        }
    }

    #[inline]
    fn qpc_elapsed_us(start_qpc: i64) -> u64 {
        let end_qpc = super::capture::query_qpc();
        let freq = super::capture::query_qpc_freq().max(1) as u128;
        let delta = (end_qpc - start_qpc).max(0) as u128;
        ((delta * 1_000_000) / freq) as u64
    }

    #[inline]
    pub fn record_ring_push(start_qpc: Option<i64>) {
        if let Some(s) = start_qpc {
            let us = Self::qpc_elapsed_us(s);
            MAX_RING_PUSH_US.fetch_max(us, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn record_snapshot_lock(start_qpc: Option<i64>) {
        if let Some(s) = start_qpc {
            let us = Self::qpc_elapsed_us(s);
            MAX_SNAPSHOT_LOCK_US.fetch_max(us, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn record_event_dispatch(start_qpc: Option<i64>) {
        if let Some(s) = start_qpc {
            let us = Self::qpc_elapsed_us(s);
            MAX_EVENT_DISPATCH_US.fetch_max(us, Ordering::Relaxed);
        }
    }

    pub fn snapshot() -> HitchSnap {
        HitchSnap {
            enabled: Self::is_enabled(),
            max_ring_push_us: MAX_RING_PUSH_US.load(Ordering::Acquire),
            max_snapshot_lock_us: MAX_SNAPSHOT_LOCK_US.load(Ordering::Acquire),
            max_event_dispatch_us: MAX_EVENT_DISPATCH_US.load(Ordering::Acquire),
        }
    }
}

static LOG_LOCK: OnceLock<Mutex<PathBuf>> = OnceLock::new();
static LOG_WRITE_COUNT: AtomicU64 = AtomicU64::new(0);

pub fn resolve_log_path() -> PathBuf {
    #[cfg(test)]
    {
        let dir = std::env::temp_dir()
            .join("clotch_unit_tests")
            .join(format!("diag_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        return dir.join("clotch_diagnostics.log");
    }
    #[cfg(not(test))]
    {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                if dir.join("portable.flag").is_file() {
                    let candidate = dir.join("clotch_diagnostics.log");
                    if OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&candidate)
                        .is_ok()
                    {
                        return candidate;
                    }
                }
            }
        }
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
            if !local_app_data.is_empty() {
                let dir = PathBuf::from(local_app_data).join("Clotch");
                let _ = std::fs::create_dir_all(&dir);
                let candidate = dir.join("clotch_diagnostics.log");
                if OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&candidate)
                    .is_ok()
                {
                    return candidate;
                }
            }
        }
        #[cfg(not(windows))]
        {
            if let Some(xdg_state) = std::env::var_os("XDG_STATE_HOME") {
                if !xdg_state.is_empty() {
                    let dir = PathBuf::from(xdg_state).join("clotch");
                    let _ = std::fs::create_dir_all(&dir);
                    let candidate = dir.join("clotch_diagnostics.log");
                    if OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&candidate)
                        .is_ok()
                    {
                        return candidate;
                    }
                }
            }
            if let Some(home) = std::env::var_os("HOME") {
                if !home.is_empty() {
                    let dir = PathBuf::from(home)
                        .join(".local")
                        .join("state")
                        .join("clotch");
                    let _ = std::fs::create_dir_all(&dir);
                    let candidate = dir.join("clotch_diagnostics.log");
                    if OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&candidate)
                        .is_ok()
                    {
                        return candidate;
                    }
                }
            }
        }
        let dir = std::env::temp_dir().join("Clotch");
        let _ = std::fs::create_dir_all(&dir);
        dir.join("clotch_diagnostics.log")
    }
}

pub fn log_path() -> PathBuf {
    let mtx = LOG_LOCK.get_or_init(|| Mutex::new(resolve_log_path()));
    match mtx.lock() {
        Ok(g) => g.clone(),
        Err(p) => p.into_inner().clone(),
    }
}

static ASYNC_LOG_TX: OnceLock<crossbeam_channel::Sender<String>> = OnceLock::new();

#[track_caller]
pub fn log_line(category: &str, message: &str) {
    crate::dev_probe::record_diag_line(category, message, std::panic::Location::caller());
    if !is_diagnostics_enabled() {
        return;
    }
    let tx = ASYNC_LOG_TX.get_or_init(|| {
        let (s, r) = crossbeam_channel::bounded::<String>(512);
        let _ = std::thread::Builder::new()
            .name("clotch-async-diag".to_string())
            .spawn(move || {
                super::priority::set_low_priority();
                let target = log_path();
                while let Ok(line) = r.recv() {
                    let count = LOG_WRITE_COUNT.fetch_add(1, Ordering::Relaxed);
                    if count % 200 == 0 {
                        if let Ok(meta) = std::fs::metadata(&target) {
                            if meta.len() > 5 * 1024 * 1024 {
                                let mut rot_os = target.as_os_str().to_os_string();
                                rot_os.push(".1");
                                let rot_path = PathBuf::from(rot_os);
                                let _ = std::fs::remove_file(&rot_path);
                                let _ = std::fs::rename(&target, &rot_path);
                            }
                        }
                    }
                    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&target) {
                        let _ = writeln!(file, "{line}");
                        while let Ok(more) = r.try_recv() {
                            let _ = writeln!(file, "{more}");
                        }
                    }
                }
            });
        s
    });
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let _ = tx.try_send(format!("[{ts_ms}] [{category}] {message}"));
}

#[allow(clippy::too_many_arguments)]
pub fn log_gpu_and_enc(
    adapter_name: &str,
    vendor_id: u32,
    driver_version: &str,
    backend: &str,
    zero_copy: bool,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
) {
    let path_mode = if zero_copy {
        "ZERO_COPY_DXGI_SURFACE"
    } else {
        "CPU_STAGING_READBACK"
    };
    super::record_detected_gpu_vendor(vendor_id);
    let msg = format!(
        "gpu='{adapter_name}' vendor_id=0x{vendor_id:04x} driver='{driver_version}' backend={backend} path={path_mode} res={width}x{height} fps={fps} bitrate_bps={bitrate_bps}"
    );
    log_line("ENCODER_INIT", &msg);
}

static DIAGNOSTICS_ENABLED: AtomicBool = AtomicBool::new(false);
static LAST_RING_BUFFER_BYTES: AtomicUsize = AtomicUsize::new(0);
static LAST_DIAG_LOG_EPOCH_SECS: AtomicU64 = AtomicU64::new(0);

pub fn set_diagnostics_enabled(enabled: bool) {
    DIAGNOSTICS_ENABLED.store(enabled, Ordering::Release);
}

pub fn is_diagnostics_enabled() -> bool {
    DIAGNOSTICS_ENABLED.load(Ordering::Acquire)
}

#[inline]
pub fn should_emit_diag() -> bool {
    is_diagnostics_enabled() || crate::dev_probe::is_enabled()
}

pub fn record_ring_buffer_bytes(bytes: usize) {
    LAST_RING_BUFFER_BYTES.store(bytes, Ordering::Release);
}

pub fn current_ring_buffer_bytes() -> usize {
    LAST_RING_BUFFER_BYTES.load(Ordering::Acquire)
}

#[derive(Clone, Debug)]
pub struct DiagSnap {
    pub working_set_bytes: u64,
    pub private_bytes: u64,
    pub ring_buffer_bytes: usize,
    pub stem_buffer_bytes: usize,
    pub thumb_cache_mem_bytes: usize,
    pub thumb_cache_disk_bytes: u64,
    pub decoded_frame_cache_bytes: usize,
    pub thread_count: usize,
    pub cpu_percent: f32,
    pub dominant_subsystem: String,
    pub idle_policy_state: String,
    pub dropped_frames: u64,
    pub encoder_latency_p99_us: u64,
    pub telemetry_drops: u64,
}

pub fn collect_proc_diag(
    thumb_cache_mem_bytes: usize,
    thumb_cache_disk_bytes: u64,
    decoded_frame_cache_bytes: usize,
    idle_policy_state: &str,
) -> DiagSnap {
    let mut working_set_bytes: u64 = 0;
    let mut private_bytes: u64 = 0;
    let mut cpu_percent: f32 = 0.0;
    let mut thread_count: usize = 1;

    static DIAG_SYS: OnceLock<Mutex<sysinfo::System>> = OnceLock::new();
    if let Ok(pid) = sysinfo::get_current_pid() {
        let sys_mtx = DIAG_SYS.get_or_init(|| Mutex::new(sysinfo::System::new()));
        let mut sys = match sys_mtx.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        sys.refresh_process(pid);
        if let Some(proc_info) = sys.process(pid) {
            working_set_bytes = proc_info.memory();
            private_bytes = proc_info.virtual_memory().max(working_set_bytes);
            cpu_percent = proc_info.cpu_usage();
        }
    }

    #[cfg(windows)]
    {
        #[repr(C)]
        struct ProcessMemoryCountersEx {
            cb: u32,
            page_fault_count: u32,
            peak_working_set_size: usize,
            working_set_size: usize,
            quota_peak_paged_pool_usage: usize,
            quota_paged_pool_usage: usize,
            quota_peak_non_paged_pool_usage: usize,
            quota_non_paged_pool_usage: usize,
            pagefile_usage: usize,
            peak_pagefile_usage: usize,
            private_usage: usize,
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn GetCurrentProcess() -> isize;
            fn K32GetProcessMemoryInfo(
                process: isize,
                ppsmemcounters: *mut ProcessMemoryCountersEx,
                cb: u32,
            ) -> i32;
        }
        unsafe {
            let mut pmc = std::mem::zeroed::<ProcessMemoryCountersEx>();
            pmc.cb = std::mem::size_of::<ProcessMemoryCountersEx>() as u32;
            if K32GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb) != 0 {
                if pmc.private_usage > 0 {
                    private_bytes = pmc.private_usage as u64;
                }
                if working_set_bytes == 0 && pmc.working_set_size > 0 {
                    working_set_bytes = pmc.working_set_size as u64;
                }
            }
        }

        #[repr(C)]
        struct ThreadEntry32 {
            dw_size: u32,
            cnt_usage: u32,
            th32_thread_id: u32,
            th32_owner_process_id: u32,
            tp_base_pri: i32,
            tp_delta_pri: i32,
            dw_flags: u32,
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> isize;
            fn Thread32First(h_snapshot: isize, lpte: *mut ThreadEntry32) -> i32;
            fn Thread32Next(h_snapshot: isize, lpte: *mut ThreadEntry32) -> i32;
            fn CloseHandle(h_object: isize) -> i32;
        }
        let cur_pid = std::process::id();
        unsafe {
            let snap = CreateToolhelp32Snapshot(0x00000004, 0);
            if snap != -1 && snap != 0 {
                let mut te = ThreadEntry32 {
                    dw_size: std::mem::size_of::<ThreadEntry32>() as u32,
                    cnt_usage: 0,
                    th32_thread_id: 0,
                    th32_owner_process_id: 0,
                    tp_base_pri: 0,
                    tp_delta_pri: 0,
                    dw_flags: 0,
                };
                let mut count = 0usize;
                if Thread32First(snap, &mut te) != 0 {
                    loop {
                        if te.th32_owner_process_id == cur_pid {
                            count += 1;
                        }
                        if Thread32Next(snap, &mut te) == 0 {
                            break;
                        }
                    }
                }
                let _ = CloseHandle(snap);
                if count > 0 {
                    thread_count = count;
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        if let Ok(tasks) = std::fs::read_dir("/proc/self/task") {
            thread_count = tasks.count().max(1);
        }
    }

    let ring_buffer_bytes = current_ring_buffer_bytes();
    let stem_buffer_bytes = crate::audio::current_stem_memory_bytes();

    let mut subsystems = [
        ("RingBuffer", ring_buffer_bytes),
        ("DecodedFrameCache", decoded_frame_cache_bytes),
        ("ThumbnailCache", thumb_cache_mem_bytes),
        ("AudioStems", stem_buffer_bytes),
    ];
    subsystems.sort_by(|a, b| b.1.cmp(&a.1));
    let dominant_subsystem = if subsystems[0].1 > 0 {
        subsystems[0].0.to_string()
    } else {
        "ProcessBase".to_string()
    };

    DiagSnap {
        working_set_bytes,
        private_bytes,
        ring_buffer_bytes,
        stem_buffer_bytes,
        thumb_cache_mem_bytes,
        thumb_cache_disk_bytes,
        decoded_frame_cache_bytes,
        thread_count,
        cpu_percent,
        dominant_subsystem,
        idle_policy_state: idle_policy_state.to_string(),
        dropped_frames: dropped_video_frames(),
        encoder_latency_p99_us: encoder_latency_p99_us(),
        telemetry_drops: telemetry_drops(),
    }
}

pub fn maybe_log_diag(
    thumb_cache_mem_bytes: usize,
    thumb_cache_disk_bytes: u64,
    decoded_frame_cache_bytes: usize,
    idle_policy_state: &str,
) -> Option<DiagSnap> {
    if !is_diagnostics_enabled() {
        return None;
    }
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    loop {
        let prev = LAST_DIAG_LOG_EPOCH_SECS.load(Ordering::Acquire);
        if now_secs.saturating_sub(prev) < 10 {
            return None;
        }
        if LAST_DIAG_LOG_EPOCH_SECS
            .compare_exchange(prev, now_secs, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            break;
        }
    }
    let snap = collect_proc_diag(
        thumb_cache_mem_bytes,
        thumb_cache_disk_bytes,
        decoded_frame_cache_bytes,
        idle_policy_state,
    );
    let msg = format!(
        "working_set_bytes={} private_bytes={} ring_buffer_bytes={} stem_buffer_bytes={} thumb_cache_mem_bytes={} thumb_cache_disk_bytes={} decoded_frame_cache_bytes={} threads={} cpu_pct={:.1} dominant={} idle_state={} dropped_frames={} enc_p99_us={} telemetry_drops={}",
        snap.working_set_bytes,
        snap.private_bytes,
        snap.ring_buffer_bytes,
        snap.stem_buffer_bytes,
        snap.thumb_cache_mem_bytes,
        snap.thumb_cache_disk_bytes,
        snap.decoded_frame_cache_bytes,
        snap.thread_count,
        snap.cpu_percent,
        snap.dominant_subsystem,
        snap.idle_policy_state,
        snap.dropped_frames,
        snap.encoder_latency_p99_us,
        snap.telemetry_drops
    );
    log_line("DIAGNOSTICS_10S", &msg);
    Some(snap)
}

static SUPPRESSION_THROTTLE: OnceLock<Mutex<std::collections::HashMap<String, std::time::Instant>>> =
    OnceLock::new();

#[track_caller]
pub fn log_event_suppression(
    game: &str,
    kind: &str,
    source: &str,
    reason: &str,
    phase: &str,
    details: &str,
) {
    log_event_suppression_from(
        game,
        kind,
        source,
        reason,
        phase,
        details,
        std::panic::Location::caller(),
    );
}

pub fn log_event_suppression_from(
    game: &str,
    kind: &str,
    source: &str,
    reason: &str,
    phase: &str,
    details: &str,
    caller: &'static std::panic::Location<'static>,
) {
    crate::dev_probe::record_suppression(
        game,
        kind,
        source,
        reason,
        phase,
        details,
        caller,
    );
    if !is_diagnostics_enabled() {
        return;
    }
    let clean_game = if game.trim().is_empty() { "-" } else { game.trim() };
    let clean_kind = if kind.trim().is_empty() { "-" } else { kind.trim() };
    let clean_src = if source.trim().is_empty() { "-" } else { source.trim() };
    let clean_phase = if phase.trim().is_empty() { "IDLE" } else { phase.trim() };
    let clean_details = details.trim();
    if clean_details.is_empty() {
        log_line(
            "EVT_SUPPRESS",
            &format!(
                "game={clean_game} kind={clean_kind} source={clean_src} reason={reason} phase={clean_phase}"
            ),
        );
    } else {
        log_line(
            "EVT_SUPPRESS",
            &format!(
                "game={clean_game} kind={clean_kind} source={clean_src} reason={reason} phase={clean_phase} {clean_details}"
            ),
        );
    }
}

#[track_caller]
pub fn log_event_suppression_throttled(
    throttle_key: &str,
    interval_ms: u64,
    game: &str,
    kind: &str,
    source: &str,
    reason: &str,
    phase: &str,
    details: &str,
) {
    if !should_emit_diag() {
        return;
    }
    let caller = std::panic::Location::caller();
    let map = SUPPRESSION_THROTTLE.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    let now = std::time::Instant::now();
    let should_log = {
        let mut guard = match map.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if guard.len() > 256 {
            guard.retain(|_, t| now.saturating_duration_since(*t).as_millis() < 60_000);
        }
        let allow = guard
            .get(throttle_key)
            .is_none_or(|prev| now.saturating_duration_since(*prev).as_millis() >= interval_ms as u128);
        if allow {
            guard.insert(throttle_key.to_string(), now);
        }
        allow
    };
    if should_log {
        crate::dev_probe::record_suppression(game, kind, source, reason, phase, details, caller);
        if is_diagnostics_enabled() {
            log_event_suppression(game, kind, source, reason, phase, details);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HighlightDiagnosticEntry {
    pub ts_ms: u64,
    pub game: String,
    pub decision: String,
    pub event_kind: String,
    pub window_id: u64,
    pub kill_count: u32,
    pub window_start_ms: u64,
    pub window_end_ms: u64,
    pub reason: String,
}

const MAX_HIGHLIGHT_DIAG_ENTRIES: usize = 128;
static HIGHLIGHT_DIAG_RING: OnceLock<Mutex<std::collections::VecDeque<HighlightDiagnosticEntry>>> =
    OnceLock::new();

#[track_caller]
pub fn record_highlight_diagnostic(
    ts_ms: u64,
    game: &str,
    decision: &str,
    event_kind: &str,
    window_id: u64,
    kill_count: u32,
    window_start_ms: u64,
    window_end_ms: u64,
    reason: &str,
) {
    crate::dev_probe::record_highlight(
        game,
        decision,
        event_kind,
        window_id,
        kill_count,
        reason,
        std::panic::Location::caller(),
    );
    if !is_diagnostics_enabled() {
        return;
    }
    let ring = HIGHLIGHT_DIAG_RING
        .get_or_init(|| Mutex::new(std::collections::VecDeque::with_capacity(MAX_HIGHLIGHT_DIAG_ENTRIES)));
    let mut guard = match ring.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    while guard.len() >= MAX_HIGHLIGHT_DIAG_ENTRIES {
        guard.pop_front();
    }
    guard.push_back(HighlightDiagnosticEntry {
        ts_ms,
        game: game.to_string(),
        decision: decision.to_string(),
        event_kind: event_kind.to_string(),
        window_id,
        kill_count,
        window_start_ms,
        window_end_ms,
        reason: reason.to_string(),
    });
}

pub fn snapshot_highlight_diagnostics() -> Vec<HighlightDiagnosticEntry> {
    let Some(ring) = HIGHLIGHT_DIAG_RING.get() else {
        return Vec::new();
    };
    let guard = match ring.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    guard.iter().cloned().collect()
}

pub fn clear_highlight_diagnostics() {
    if let Some(ring) = HIGHLIGHT_DIAG_RING.get() {
        let mut guard = match ring.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.clear();
    }
}

#[cfg(test)]
mod capture_health_tests {
    use super::*;

    #[test]
    fn test_capture_health_outcome_counters() {
        reset_capture_health();
        record_dxgi_outcome(DxgiAcquireOutcome::Content);
        record_dxgi_outcome(DxgiAcquireOutcome::PointerOnly);
        record_dxgi_outcome(DxgiAcquireOutcome::Timeout);
        record_dxgi_outcome(DxgiAcquireOutcome::AccessLost);
        record_dxgi_outcome(DxgiAcquireOutcome::DeviceReset);
        record_dxgi_reinit(true, true);
        record_repeat_keepalive();
        let snap = capture_health_snapshot();
        assert!(snap.content_frames >= 1);
        assert!(snap.pointer_only_frames >= 1);
        assert!(snap.timeouts >= 1);
        assert!(snap.access_lost >= 1);
        assert!(snap.device_resets >= 1);
        assert!(snap.reinits_ok >= 1);
        assert!(snap.stall_recoveries >= 1);
        assert!(snap.repeat_keepalives >= 1);

        let before = is_diagnostics_enabled();
        set_diagnostics_enabled(false);
        log_event_suppression("valorant", "player.kill", "hud", "noop", "IDLE", "k=v");
        log_capture_health_transition("noop", "Desktop", 0, 0, 0, 0);
        assert!(!is_diagnostics_enabled());
        set_diagnostics_enabled(before);
    }
}
