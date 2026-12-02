#[cfg(all(not(windows), not(target_os = "android")))]
use serde_json::json;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

use super::buffer;
#[cfg(windows)]
use super::capture;
use super::config::RecorderConfig;
#[cfg(windows)]
use super::diag;
use super::encoder;
#[cfg(windows)]
use super::governor::{reset_session_zerocopy_downgrades, LoadGovernor};
#[cfg(all(not(windows), not(target_os = "android")))]
use super::linux_support;
use super::priority;
#[cfg(windows)]
use super::{apply_bitrate_buffer_limits, lock_config, now_ms};
use super::{EventSink, SessionState};


#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameUpdateKind {
    ContentUpdated,
    PointerOnly,
    Empty,
}

pub fn classify_dxgi_frame(
    last_present_time: i64,
    accumulated_frames: u32,
    last_mouse_update_time: i64,
    total_metadata_bytes: u32,
) -> FrameUpdateKind {
    if last_present_time != 0 || accumulated_frames > 0 || total_metadata_bytes > 0 {
        FrameUpdateKind::ContentUpdated
    } else if last_mouse_update_time != 0 {
        FrameUpdateKind::PointerOnly
    } else {
        FrameUpdateKind::Empty
    }
}

#[derive(Clone, Debug)]
pub struct FreshnessWatchdog {
    pub has_valid_nv12_frame: bool,
    pub waiting_for_fresh_content: bool,
    pub consecutive_timeouts: u32,
    pub consecutive_pointer_only: u32,
    pub next_reinit_timeout_threshold: u32,
    pub next_stall_ms: u64,
}

impl Default for FreshnessWatchdog {
    fn default() -> Self {
        Self::new()
    }
}

impl FreshnessWatchdog {
    pub fn new() -> Self {
        Self {
            has_valid_nv12_frame: false,
            waiting_for_fresh_content: false,
            consecutive_timeouts: 0,
            consecutive_pointer_only: 0,
            next_reinit_timeout_threshold: 240,
            next_stall_ms: 4_000,
        }
    }

    pub fn on_duplicator_reset(&mut self) {
        self.has_valid_nv12_frame = false;
        self.waiting_for_fresh_content = true;
        self.consecutive_timeouts = 0;
        self.consecutive_pointer_only = 0;
        self.next_reinit_timeout_threshold = 240;
        self.next_stall_ms = 4_000;
    }

    pub fn on_context_switch(&mut self) {
        self.has_valid_nv12_frame = false;
        self.waiting_for_fresh_content = true;
        self.consecutive_timeouts = 0;
        self.consecutive_pointer_only = 0;
        self.next_reinit_timeout_threshold = 240;
        self.next_stall_ms = 4_000;
    }

    pub fn on_dxgi_error(&mut self) {
        self.has_valid_nv12_frame = false;
        self.waiting_for_fresh_content = true;
        self.consecutive_pointer_only = 0;
    }

    pub fn decide_acquire(&mut self, kind: FrameUpdateKind, allow_cold_empty_bootstrap: bool) -> bool {
        match kind {
            FrameUpdateKind::ContentUpdated => {
                self.consecutive_timeouts = 0;
                self.consecutive_pointer_only = 0;
                self.next_reinit_timeout_threshold = 240;
                self.next_stall_ms = 4_000;
                self.waiting_for_fresh_content = false;
                true
            }
            FrameUpdateKind::PointerOnly => {
                self.consecutive_pointer_only = self.consecutive_pointer_only.saturating_add(1);
                false
            }
            FrameUpdateKind::Empty => {
                allow_cold_empty_bootstrap
                    && !self.has_valid_nv12_frame
                    && !self.waiting_for_fresh_content
            }
        }
    }

    pub fn mark_valid_nv12(&mut self) {
        self.has_valid_nv12_frame = true;
        self.waiting_for_fresh_content = false;
    }

    pub fn can_render_pointer_update(&self, cursor_changed: bool) -> bool {
        cursor_changed && self.has_valid_nv12_frame && !self.waiting_for_fresh_content
    }

    pub fn should_recover_timeout(
        &mut self,
        has_pending_staged_frame: bool,
        active_game_unminimized: bool,
        since_last_content_ms: u64,
    ) -> bool {
        if has_pending_staged_frame {
            return false;
        }
        self.consecutive_timeouts = self.consecutive_timeouts.saturating_add(1);
        if !self.has_valid_nv12_frame
            && self.consecutive_timeouts >= self.next_reinit_timeout_threshold
        {
            self.next_reinit_timeout_threshold =
                self.next_reinit_timeout_threshold.saturating_mul(2).min(3840);
            return true;
        }
        if active_game_unminimized
            && (self.consecutive_pointer_only >= 45 || since_last_content_ms >= self.next_stall_ms)
        {
            self.next_stall_ms = self.next_stall_ms.saturating_mul(2).min(30_000);
            self.consecutive_pointer_only = 0;
            return true;
        }
        false
    }

    pub fn should_recover_pointer_stall(
        &mut self,
        active_game_unminimized: bool,
        since_last_content_ms: u64,
    ) -> bool {
        if active_game_unminimized
            && (self.consecutive_pointer_only >= 45
                || (!self.has_valid_nv12_frame && since_last_content_ms >= 2_500)
                || since_last_content_ms >= self.next_stall_ms)
        {
            self.next_stall_ms = self.next_stall_ms.saturating_mul(2).min(30_000);
            self.consecutive_pointer_only = 0;
            return true;
        }
        false
    }

    pub fn allow_repeat_keepalive(&self, duplication_alive: bool) -> bool {
        duplication_alive && self.has_valid_nv12_frame && !self.waiting_for_fresh_content
    }
}

#[cfg(windows)]
enum DuplLoopAction {
    Proceed,
    ContinueSleepMs(u64),
    ResetPipelineSleepMs(u64),
    DropAndRebuild { reason: &'static str, hr: i32 },
}

fn scaled_bitrate(base_bps: u32, pct: u32) -> u32 {
    if pct >= 100 {
        return base_bps;
    }
    ((base_bps as u64).saturating_mul(pct as u64) / 100).max(500_000) as u32
}

fn step_res_scale_at_boundary(
    base_w: u32,
    base_h: u32,
    dst_w: &mut u32,
    dst_h: &mut u32,
    active_pct: &mut u32,
    pending_pct: u32,
    pending_gop: &mut bool,
    gop_boundary: bool,
) -> bool {
    if pending_pct == *active_pct || (*pending_gop && !gop_boundary) {
        return false;
    }
    *active_pct = pending_pct;
    *pending_gop = false;
    let (scaled_w, scaled_h) = super::governor::scale_dimensions(base_w, base_h, *active_pct);
    if scaled_w != *dst_w || scaled_h != *dst_h {
        *dst_w = scaled_w;
        *dst_h = scaled_h;
        return true;
    }
    false
}

// Portable failure-streak bookkeeping: kept for the watchdog tests and for
// the Linux capture backend, which will reuse it.
fn record_conv_failure_step(
    watchdog: &mut FreshnessWatchdog,
    has_pending_staged_frame: &mut bool,
    conv_fail_streak: &mut u32,
    conv_recovery_count: &mut u32,
) -> (bool, bool) {
    *has_pending_staged_frame = false;
    *conv_fail_streak = conv_fail_streak.saturating_add(1);
    if *conv_fail_streak < 3 {
        return (false, false);
    }
    watchdog.on_dxgi_error();
    *conv_fail_streak = 0;
    *conv_recovery_count = conv_recovery_count.saturating_add(1);
    if *conv_recovery_count >= 2 {
        *conv_recovery_count = 0;
        return (true, true);
    }
    (true, false)
}

#[cfg(windows)]
fn is_window_unminimized_visible(hwnd: windows::Win32::Foundation::HWND) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(hwnd).as_bool()
            && !windows::Win32::UI::WindowsAndMessaging::IsIconic(hwnd).as_bool()
    }
}

#[cfg(windows)]
fn target_hwnd_switched_monitor(
    target_hwnd: Option<windows::Win32::Foundation::HWND>,
    cur_monitor: windows::Win32::Graphics::Gdi::HMONITOR,
) -> bool {
    target_hwnd.is_some_and(|h| {
        if h.0.is_null() {
            return false;
        }
        let hm = unsafe {
            windows::Win32::Graphics::Gdi::MonitorFromWindow(
                h,
                windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST,
            )
        };
        !hm.0.is_null() && hm != cur_monitor
    })
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn apply_dupl_reinit(
    dupl: &mut capture::DxgiDuplicator,
    is_stall: bool,
    reason: &'static str,
    ctx_str: &str,
    pid: u32,
    target_hwnd: Option<windows::Win32::Foundation::HWND>,
    watchdog: &mut FreshnessWatchdog,
    has_pending_staged_frame: &mut bool,
    force_next_idr: &mut bool,
    hresult: i32,
) -> DuplLoopAction {
    let prev_dev = windows::core::Interface::as_raw(&dupl.device) as usize;
    match dupl.reinitialize_for_window(target_hwnd) {
        Ok(()) => {
            diag::record_dxgi_reinit(true, is_stall);
            *force_next_idr = true;
            let mon = dupl.monitor.0 as usize;
            let hwnd_val = target_hwnd.map_or(0, |h| h.0 as usize);
            diag::log_capture_health_transition(reason, ctx_str, pid, hwnd_val, mon, hresult);
            let next_dev = windows::core::Interface::as_raw(&dupl.device) as usize;
            if next_dev != prev_dev {
                DuplLoopAction::ResetPipelineSleepMs(0)
            } else {
                DuplLoopAction::ContinueSleepMs(0)
            }
        }
        Err(_) => {
            diag::record_dxgi_reinit(false, is_stall);
            watchdog.on_dxgi_error();
            *has_pending_staged_frame = false;
            *force_next_idr = true;
            crate::games::invalidate_shared_nv12_hud_cache();
            DuplLoopAction::DropAndRebuild {
                reason: "reinit_drop",
                hr: hresult,
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotSubmissionKind {
    NewFrame,
    RepeatPrevious,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotSubmission {
    pub slot_index: u64,
    pub slot_qpc: i64,
    pub pts_ms: u64,
    pub rel_hns: i64,
    pub kind: SlotSubmissionKind,
}

#[derive(Clone, Debug)]
pub struct SlotScheduler {
    start_qpc: i64,
    qpc_freq: i64,
    fps_num: u64,
    fps_den: u64,
    next_slot_index: u64,
    catchup_cap_slots: u64,
    slots_total: u64,
    frames_new: u64,
    frames_repeated: u64,
    grid_resyncs: u64,
}

impl SlotScheduler {
    pub fn new(start_qpc: i64, qpc_freq: i64, fps_num: u64, fps_den: u64) -> Self {
        let safe_num = fps_num.max(1);
        let safe_den = fps_den.max(1);
        let catchup_cap_slots = ((safe_num / safe_den) / 2).max(1);
        Self {
            start_qpc,
            qpc_freq: qpc_freq.max(1),
            fps_num: safe_num,
            fps_den: safe_den,
            next_slot_index: 0,
            catchup_cap_slots,
            slots_total: 0,
            frames_new: 0,
            frames_repeated: 0,
            grid_resyncs: 0,
        }
    }

    pub fn set_fps_rational(&mut self, now_qpc: i64, fps_num: u64, fps_den: u64) {
        let safe_num = fps_num.max(1);
        let safe_den = fps_den.max(1);
        if self.fps_num == safe_num && self.fps_den == safe_den {
            return;
        }
        self.fps_num = safe_num;
        self.fps_den = safe_den;
        self.catchup_cap_slots = ((safe_num / safe_den) / 2).max(1);
        let offset = Self::slot_offset_qpc(self.qpc_freq, self.fps_num, self.fps_den, self.next_slot_index);
        self.start_qpc = now_qpc.saturating_sub(offset);
    }

    pub fn slot_offset_qpc(qpc_freq: i64, fps_num: u64, fps_den: u64, slot_index: u64) -> i64 {
        let num = (slot_index as u128)
            .saturating_mul(qpc_freq.max(1) as u128)
            .saturating_mul(fps_den.max(1) as u128);
        let den = fps_num.max(1) as u128;
        (num / den) as i64
    }

    pub fn slot_time_qpc_for(
        start_qpc: i64,
        qpc_freq: i64,
        fps_num: u64,
        fps_den: u64,
        slot_index: u64,
    ) -> i64 {
        start_qpc.saturating_add(Self::slot_offset_qpc(qpc_freq, fps_num, fps_den, slot_index))
    }

    pub fn next_slot_qpc(&self) -> i64 {
        Self::slot_time_qpc_for(
            self.start_qpc,
            self.qpc_freq,
            self.fps_num,
            self.fps_den,
            self.next_slot_index,
        )
    }

    pub fn frame_interval_ms(&self) -> u32 {
        let ms = (1000u128.saturating_mul(self.fps_den as u128) / (self.fps_num as u128)).max(1);
        ms.min(u32::MAX as u128) as u32
    }

    pub fn acquire_timeout_ms(&self, now_qpc: i64) -> u32 {
        let max_ms = self.frame_interval_ms().max(1);
        let rem_qpc = self.next_slot_qpc().saturating_sub(now_qpc).max(0) as u128;
        let rem_ms = ((rem_qpc.saturating_mul(1000)) / (self.qpc_freq as u128)) as u32;
        rem_ms.clamp(1, max_ms)
    }

    pub fn slots_total(&self) -> u64 {
        self.slots_total
    }

    pub fn frames_new(&self) -> u64 {
        self.frames_new
    }

    pub fn frames_repeated(&self) -> u64 {
        self.frames_repeated
    }

    pub fn grid_resyncs(&self) -> u64 {
        self.grid_resyncs
    }

    fn build_submission(
        &self,
        slot_index: u64,
        slot_qpc: i64,
        epoch_qpc: i64,
        v_start_ms: u64,
        kind: SlotSubmissionKind,
    ) -> SlotSubmission {
        let qpc_delta = slot_qpc.saturating_sub(epoch_qpc).max(0) as u128;
        let rel_ms = ((qpc_delta.saturating_mul(1000)) / (self.qpc_freq as u128)) as u64;
        let pts_ms = v_start_ms.wrapping_add(rel_ms);
        let rel_hns = ((qpc_delta.saturating_mul(10_000_000)) / (self.qpc_freq as u128)) as i64;
        SlotSubmission {
            slot_index,
            slot_qpc,
            pts_ms,
            rel_hns,
            kind,
        }
    }

    pub fn advance_into(
        &mut self,
        now_qpc: i64,
        epoch_qpc: i64,
        v_start_ms: u64,
        has_new_frame: bool,
        has_valid_frame: bool,
        out: &mut Vec<SlotSubmission>,
    ) -> bool {
        out.clear();
        if !has_new_frame && !has_valid_frame {
            return false;
        }

        if self.next_slot_index == 0 {
            self.start_qpc = now_qpc;
            let kind = if has_new_frame {
                self.frames_new = self.frames_new.saturating_add(1);
                SlotSubmissionKind::NewFrame
            } else {
                self.frames_repeated = self.frames_repeated.saturating_add(1);
                SlotSubmissionKind::RepeatPrevious
            };
            out.push(self.build_submission(0, now_qpc, epoch_qpc, v_start_ms, kind));
            self.next_slot_index = 1;
            self.slots_total = self.slots_total.saturating_add(1);
            return false;
        }

        let step_qpc = Self::slot_offset_qpc(self.qpc_freq, self.fps_num, self.fps_den, 1).max(1);
        let tolerance_qpc = (step_qpc / 16).max(1);
        let first_due_qpc = self.next_slot_qpc();
        if now_qpc < first_due_qpc.saturating_sub(tolerance_qpc) {
            return false;
        }

        let mut due_slots = 0u64;
        while due_slots <= self.catchup_cap_slots {
            let probe_qpc = Self::slot_time_qpc_for(
                self.start_qpc,
                self.qpc_freq,
                self.fps_num,
                self.fps_den,
                self.next_slot_index.saturating_add(due_slots),
            );
            if now_qpc >= probe_qpc.saturating_sub(tolerance_qpc) {
                due_slots = due_slots.saturating_add(1);
            } else {
                break;
            }
        }

        if due_slots == 0 {
            return false;
        }

        if due_slots > self.catchup_cap_slots {
            self.grid_resyncs = self.grid_resyncs.saturating_add(1);
            let offset = Self::slot_offset_qpc(
                self.qpc_freq,
                self.fps_num,
                self.fps_den,
                self.next_slot_index,
            );
            self.start_qpc = now_qpc.saturating_sub(offset);
            let kind = if has_new_frame {
                self.frames_new = self.frames_new.saturating_add(1);
                SlotSubmissionKind::NewFrame
            } else {
                self.frames_repeated = self.frames_repeated.saturating_add(1);
                SlotSubmissionKind::RepeatPrevious
            };
            let idx = self.next_slot_index;
            out.push(self.build_submission(idx, now_qpc, epoch_qpc, v_start_ms, kind));
            self.next_slot_index = self.next_slot_index.saturating_add(1);
            self.slots_total = self.slots_total.saturating_add(1);
            return true;
        }

        for i in 0..due_slots {
            let idx = self.next_slot_index;
            let slot_qpc = Self::slot_time_qpc_for(
                self.start_qpc,
                self.qpc_freq,
                self.fps_num,
                self.fps_den,
                idx,
            );
            let is_last = i + 1 == due_slots;
            let kind = if is_last && has_new_frame {
                self.frames_new = self.frames_new.saturating_add(1);
                SlotSubmissionKind::NewFrame
            } else {
                self.frames_repeated = self.frames_repeated.saturating_add(1);
                SlotSubmissionKind::RepeatPrevious
            };
            out.push(self.build_submission(idx, slot_qpc, epoch_qpc, v_start_ms, kind));
            self.next_slot_index = self.next_slot_index.saturating_add(1);
            self.slots_total = self.slots_total.saturating_add(1);
        }
        false
    }

    pub fn advance(
        &mut self,
        now_qpc: i64,
        epoch_qpc: i64,
        v_start_ms: u64,
        has_new_frame: bool,
        has_valid_frame: bool,
    ) -> (Vec<SlotSubmission>, bool) {
        let mut out = Vec::with_capacity(4);
        let resynced = self.advance_into(
            now_qpc,
            epoch_qpc,
            v_start_ms,
            has_new_frame,
            has_valid_frame,
            &mut out,
        );
        (out, resynced)
    }
}

static SAVE_REQUESTED_PTS_MS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn request_save_watermark_o1(target_pts_ms: u64) {
    SAVE_REQUESTED_PTS_MS.fetch_max(target_pts_ms, Ordering::Release);
}

#[allow(dead_code)]
pub(crate) fn last_save_requested_pts_ms() -> u64 {
    SAVE_REQUESTED_PTS_MS.load(Ordering::Acquire)
}

pub(crate) fn wait_for_encoder_watermark(
    buffer: &buffer::RingBuffer<buffer::CompressedPacket>,
    target_pts_ms: u64,
    video_thread_alive: &Arc<AtomicBool>,
    timeout: Duration,
) -> bool {
    request_save_watermark_o1(target_pts_ms);
    if !video_thread_alive.load(Ordering::Acquire) {
        return buffer.last_video_pts_ms() >= target_pts_ms;
    }
    buffer.wait_for_video_pts(target_pts_ms, timeout)
}

pub(crate) const MAX_CAPTURE_FLUSH_WAIT_MS: u64 = 4;

pub(crate) async fn wait_for_flush_bounded(
    flush_signal: &Arc<AtomicBool>,
    flush_done: &Arc<AtomicBool>,
    video_thread_alive: &Arc<AtomicBool>,
    max_wait: Duration,
) -> bool {
    static FLUSH_SERIAL_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> =
        std::sync::OnceLock::new();
    let _guard = FLUSH_SERIAL_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await;
    if !video_thread_alive.load(Ordering::Acquire) {
        flush_signal.store(false, Ordering::Release);
        return false;
    }
    let capped = max_wait.min(Duration::from_millis(MAX_CAPTURE_FLUSH_WAIT_MS));
    flush_done.store(false, Ordering::Release);
    flush_signal.store(true, Ordering::Release);
    let t0 = Instant::now();
    let mut completed = false;
    while t0.elapsed() < capped {
        if flush_done.load(Ordering::Acquire) {
            completed = true;
            break;
        }
        if !video_thread_alive.load(Ordering::Acquire) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    if flush_done.load(Ordering::Acquire) {
        completed = true;
    }
    flush_signal.store(false, Ordering::Release);
    completed
}

pub(crate) async fn wait_for_flush(
    flush_signal: &Arc<AtomicBool>,
    flush_done: &Arc<AtomicBool>,
    video_thread_alive: &Arc<AtomicBool>,
) {
    let _ = wait_for_flush_bounded(
        flush_signal,
        flush_done,
        video_thread_alive,
        Duration::from_millis(MAX_CAPTURE_FLUSH_WAIT_MS),
    )
    .await;
}

#[cfg(all(not(windows), not(target_os = "android")))]
pub(crate) fn spawn_capture_workers(
    _config: Arc<RwLock<RecorderConfig>>,
    _buffer: buffer::RingBuffer<buffer::CompressedPacket>,
    _codec_info: Arc<Mutex<Option<encoder::CodecContextInfo>>>,
    sink: Option<EventSink>,
    cancel: CancellationToken,
    _game_name: Option<String>,
    _target_pid: Option<u32>,
    _shared_target_pid: Arc<AtomicUsize>,
    _shared_audio_mode: Arc<AtomicUsize>,
    _shared_audio_kbps: Arc<AtomicUsize>,
    _shared_mic_muted: Arc<AtomicBool>,
    _shared_separate_tracks: Arc<AtomicBool>,
    _shared_mic_device: Arc<RwLock<Option<String>>>,
    _shared_game_name: Arc<RwLock<Option<String>>>,
    _captured_hwnd: Arc<AtomicUsize>,
    _reset_capture_signal: Arc<AtomicBool>,
    _shared_capture_paused: Arc<AtomicBool>,
    _shared_paused_qpc: Arc<AtomicI64>,
    flush_signal: Arc<AtomicBool>,
    flush_done: Arc<AtomicBool>,
    video_thread_alive: Arc<AtomicBool>,
) -> (
    Option<std::thread::JoinHandle<()>>,
    Option<std::thread::JoinHandle<()>>,
) {
    video_thread_alive.store(true, Ordering::Release);
    let display_srv = linux_support::LinuxDisplayServer::detect();
    let backend = display_srv.recommended_backend();
    if let Some(ref s) = sink {
        s.emit(
            "recorder.platform_unsupported",
            None,
            json!({
                "display_server": format!("{:?}", display_srv),
                "recommended_backend": format!("{:?}", backend),
                "reason": "Linux video capture backend is not implemented in this build",
            }),
        );
    }
    let v_thread = std::thread::Builder::new()
        .name("clotch-video-linux".into())
        .spawn(move || {
            struct AliveGuard(Arc<AtomicBool>);
            impl Drop for AliveGuard {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Release);
                }
            }
            let _alive_guard = AliveGuard(video_thread_alive);
            priority::set_low_priority();
            while !cancel.is_cancelled() {
                if flush_signal.load(Ordering::Relaxed) && flush_signal.swap(false, Ordering::AcqRel) {
                    flush_done.store(true, Ordering::Release);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            if flush_signal.load(Ordering::Relaxed) && flush_signal.swap(false, Ordering::AcqRel) {
                flush_done.store(true, Ordering::Release);
            }
        })
        .ok();
    (v_thread, None)
}

#[cfg(target_os = "android")]
pub(crate) fn spawn_capture_workers(
    config: Arc<RwLock<RecorderConfig>>,
    buffer: buffer::RingBuffer<buffer::CompressedPacket>,
    codec_info: Arc<Mutex<Option<encoder::CodecContextInfo>>>,
    sink: Option<EventSink>,
    cancel: CancellationToken,
    _game_name: Option<String>,
    _target_pid: Option<u32>,
    _shared_target_pid: Arc<AtomicUsize>,
    _shared_audio_mode: Arc<AtomicUsize>,
    _shared_audio_kbps: Arc<AtomicUsize>,
    _shared_mic_muted: Arc<AtomicBool>,
    _shared_separate_tracks: Arc<AtomicBool>,
    _shared_mic_device: Arc<RwLock<Option<String>>>,
    _shared_game_name: Arc<RwLock<Option<String>>>,
    captured_hwnd: Arc<AtomicUsize>,
    _reset_capture_signal: Arc<AtomicBool>,
    shared_capture_paused: Arc<AtomicBool>,
    shared_paused_qpc: Arc<AtomicI64>,
    flush_signal: Arc<AtomicBool>,
    flush_done: Arc<AtomicBool>,
    video_thread_alive: Arc<AtomicBool>,
) -> (
    Option<std::thread::JoinHandle<()>>,
    Option<std::thread::JoinHandle<()>>,
) {
    // The Android backend owns the whole pipeline: MediaProjection mirrors into
    // a MediaCodec input surface, so capture and encode are one step and there
    // is no separate audio thread yet.
    video_thread_alive.store(true, Ordering::Release);
    let args = crate::platform::android::capture::AndroidCaptureArgs {
        config,
        buffer,
        codec_info,
        sink,
        cancel,
        shared_capture_paused,
        shared_paused_qpc,
        captured_hwnd,
        flush_signal,
        flush_done,
        video_thread_alive: video_thread_alive.clone(),
    };

    let v_thread = std::thread::Builder::new()
        .name("clotch-video-android".into())
        .spawn(move || {
            struct AliveGuard(Arc<AtomicBool>);
            impl Drop for AliveGuard {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Release);
                }
            }
            let _alive_guard = AliveGuard(video_thread_alive);
            crate::platform::android::capture::run_capture(args);
        })
        .ok();

    (v_thread, None)
}

#[cfg(windows)]
pub(crate) fn spawn_capture_workers(
    config: Arc<RwLock<RecorderConfig>>,
    buffer: buffer::RingBuffer<buffer::CompressedPacket>,
    codec_info: Arc<Mutex<Option<encoder::CodecContextInfo>>>,
    sink: Option<EventSink>,
    cancel: CancellationToken,
    game_name: Option<String>,
    target_pid: Option<u32>,
    shared_target_pid: Arc<AtomicUsize>,
    shared_audio_mode: Arc<AtomicUsize>,
    shared_audio_kbps: Arc<AtomicUsize>,
    shared_mic_muted: Arc<AtomicBool>,
    shared_separate_tracks: Arc<AtomicBool>,
    shared_mic_device: Arc<RwLock<Option<String>>>,
    shared_game_name: Arc<RwLock<Option<String>>>,
    captured_hwnd: Arc<AtomicUsize>,
    reset_capture_signal: Arc<AtomicBool>,
    shared_capture_paused: Arc<AtomicBool>,
    shared_paused_qpc: Arc<AtomicI64>,
    flush_signal: Arc<AtomicBool>,
    flush_done: Arc<AtomicBool>,
    video_thread_alive: Arc<AtomicBool>,
) -> (
    Option<std::thread::JoinHandle<()>>,
    Option<std::thread::JoinHandle<()>>,
) {
    video_thread_alive.store(true, Ordering::Release);
    let capture_start_ms = now_ms();
    let epoch_qpc = capture::query_qpc();
    let qpc_freq = capture::query_qpc_freq();

    fn pts_from_qpc(
        qpc: i64,
        epoch_qpc: i64,
        paused_qpc: i64,
        qpc_freq: i64,
        v_start_ms: u64,
    ) -> (u64, i64) {
        let eff_epoch = epoch_qpc.saturating_add(paused_qpc);
        let qpc_delta = qpc.saturating_sub(eff_epoch).max(0) as u128;
        let freq = qpc_freq.max(1) as u128;
        let rel_ms = (qpc_delta.saturating_mul(1000) / freq) as u64;
        let rel_hns = (qpc_delta.saturating_mul(10_000_000) / freq) as i64;
        (v_start_ms.wrapping_add(rel_ms), rel_hns)
    }

    let v_cancel = cancel.clone();
    let v_buffer = buffer.clone();
    let v_codec_info = codec_info;
    let v_sink = sink.clone();
    let v_config = config;
    let v_game = game_name;
    let v_pid = target_pid;
    let v_shared_pid = shared_target_pid.clone();
    let v_captured_hwnd = captured_hwnd;
    let v_start_ms = capture_start_ms;
    let v_shared_game = shared_game_name.clone();

    fn normalized_capture_target(cfg: &super::config::RecorderConfig) -> (u32, u32, u32) {
        (
            cfg.width.max(64) & !1,
            cfg.height.max(64) & !1,
            cfg.fps.as_u32().max(1),
        )
    }

    let audio_thread = crate::audio::spawn_audio_worker(
        cancel,
        buffer,
        sink,
        capture_start_ms,
        epoch_qpc,
        qpc_freq,
        shared_target_pid,
        shared_audio_mode,
        shared_audio_kbps,
        shared_mic_muted,
        shared_separate_tracks,
        shared_mic_device,
        shared_game_name,
        shared_capture_paused.clone(),
        shared_paused_qpc.clone(),
    );

    let video_thread = std::thread::Builder::new()
        .name("clotch-video-dxgi".into())
        .spawn(move || {
            struct AliveGuard(Arc<AtomicBool>);
            impl Drop for AliveGuard {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Release);
                }
            }
            let _alive_guard = AliveGuard(video_thread_alive);
            priority::set_video_priority();
            let high_res_timer = priority::HighResWaitableTimer::new();
            let _timer_guard = if high_res_timer.is_none() {
                Some(priority::TimerPeriodGuard::new(1))
            } else {
                None
            };

            let init_cfg = lock_config(&v_config);
            let (mut base_w, mut base_h, mut current_fps) = normalized_capture_target(&init_cfg);
            let (mut dst_w, mut dst_h) = (base_w, base_h);
            let mut active_cadence_fps = current_fps;
            let mut pending_cadence_fps = current_fps;
            let mut current_bitrate = init_cfg
                .quality
                .bitrate_kbps_for(current_fps, base_w, base_h)
                .saturating_mul(1000);
            apply_bitrate_buffer_limits(&v_buffer, &init_cfg);
            let mut current_gop_secs = init_cfg.gop_secs.clamp(1, 10);
            let mut keyframe_interval_frames =
                current_fps.max(1).saturating_mul(current_gop_secs);
            let mut idr_qpc_step = qpc_freq.saturating_mul(current_gop_secs as i64).max(1);

            let mut resolved_pid = v_pid;
            let existing_hwnd = v_captured_hwnd.load(Ordering::Acquire);
            let mut target_hwnd = if existing_hwnd != 0 && existing_hwnd != usize::MAX {
                Some(windows::Win32::Foundation::HWND(existing_hwnd as *mut _))
            } else {
                resolved_pid.and_then(capture::find_window_by_pid)
            };

            if target_hwnd.is_none() {
                if let Some((hwnd, pid)) = capture::find_target_window(v_game.as_deref()) {
                    target_hwnd = Some(hwnd);
                    if pid != 0 {
                        resolved_pid = Some(pid);
                        v_shared_pid.store(pid as usize, Ordering::Relaxed);
                    }
                }
            }

            if let Some(hwnd) = target_hwnd {
                v_captured_hwnd.store(hwnd.0 as usize, Ordering::Release);
            } else {
                v_captured_hwnd.store(usize::MAX, Ordering::Release);
            }

            let mut duplicator_opt: Option<capture::DxgiDuplicator> = None;
            let mut converter_opt: Option<capture::GpuColorConverter> = None;
            let mut encoder_opt: Option<capture::HardwareH264Encoder> = None;

            let mut avcc_scratch: Vec<u8> = Vec::with_capacity(256 * 1024);
            let mut min_frame_qpc_step = (qpc_freq / active_cadence_fps as i64).max(1);
            let mut frame_dur_hns = ((10_000_000 + (active_cadence_fps as i64 / 2))
                / active_cadence_fps as i64)
                .max(1);
            let mut last_encoded_qpc: i64 = 0;
            let mut next_frame_qpc: i64 = 0;
            let mut slot_scheduler =
                SlotScheduler::new(epoch_qpc, qpc_freq, active_cadence_fps as u64, 1);
            let mut submissions_scratch: Vec<SlotSubmission> = Vec::with_capacity(32);
            let mut desktop_idle_since: Option<Instant> = Some(Instant::now());
            let mut conv_retry_at = Instant::now();
            let mut conv_retry_step = Duration::from_millis(500);
            let mut enc_retry_at = Instant::now();
            let mut enc_retry_step = Duration::from_millis(500);
            let mut last_conv_err = String::new();
            let mut last_enc_err = String::new();
            super::telemetry::reset_cfr_telemetry();
            diag::reset_capture_health();
            let mut watchdog = FreshnessWatchdog::new();
            let mut last_content_instant = Instant::now();
            let mut has_pending_staged_frame = false;
            let mut last_monitor_check = Instant::now();
            let mut last_full_window_scan = Instant::now();
            let mut last_switch_target: Option<windows::Win32::Graphics::Gdi::HMONITOR> = None;
            let mut force_next_idr = true;
            let mut last_idr_qpc: i64 = 0;
            let mut last_packet_qpc: i64 = 0;
            let mut last_capture_ctx = buffer::CaptureContext::Desktop;
            let mut last_ctx_check = Instant::now() - Duration::from_secs(1);
            let mut last_hud_sample_at = Instant::now() - Duration::from_secs(1);
            let mut last_init_error = String::new();
            let mut load_governor = LoadGovernor::new();
            let mut zero_copy_drop_streak: u32 = 0;
            let mut active_decimation: u32 = 1;
            let mut pending_decimation: u32 = 1;
            let mut decimation_frame_idx: u64 = 0;
            let mut pending_governor_idr: bool = false;
            let mut active_res_pct: u32 = 100;
            let mut pending_res_pct: u32 = 100;
            let mut pending_res_gop: bool = false;
            let mut active_bitrate_pct: u32 = 100;
            let mut conv_fail_streak: u32 = 0;
            let mut conv_recovery_count: u32 = 0;
            let mut was_paused = false;
            reset_session_zerocopy_downgrades();

            while !v_cancel.is_cancelled() {
                if shared_capture_paused.load(Ordering::Acquire) {
                    if !was_paused {
                        was_paused = true;
                        has_pending_staged_frame = false;
                        if let Some(ref mut enc) = encoder_opt {
                            let cur_qpc = capture::query_qpc();
                            let paused_qpc = shared_paused_qpc.load(Ordering::Acquire);
                            let (pts_ms, _) =
                                pts_from_qpc(cur_qpc, epoch_qpc, paused_qpc, qpc_freq, v_start_ms);
                            enc.drain_output_packets(
                                pts_ms,
                                &mut avcc_scratch,
                                &v_buffer,
                                &v_codec_info,
                            );
                        }
                    }
                    if flush_signal.load(Ordering::Relaxed)
                        && flush_signal.swap(false, Ordering::AcqRel)
                    {
                        flush_done.store(true, Ordering::Release);
                    }
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
                if was_paused {
                    was_paused = false;
                    has_pending_staged_frame = false;
                    force_next_idr = true;
                    next_frame_qpc = 0;
                    last_idr_qpc = 0;
                    last_packet_qpc = 0;
                    slot_scheduler = SlotScheduler::new(
                        capture::query_qpc(),
                        qpc_freq,
                        active_cadence_fps as u64,
                        active_decimation as u64,
                    );
                    last_monitor_check = Instant::now();
                }
                let dyn_pid = v_shared_pid.load(Ordering::Relaxed) as u32;
                let active_pid_filter = if dyn_pid != 0 {
                    Some(dyn_pid)
                } else {
                    resolved_pid
                };
                if last_ctx_check.elapsed() >= Duration::from_millis(250) {
                    last_ctx_check = Instant::now();
                    let cur_ctx = {
                        let guard = v_shared_game
                            .read()
                            .unwrap_or_else(|p| p.into_inner());
                        let game_ref = guard.as_deref().or(v_game.as_deref());
                        capture::detect_foreground_context(active_pid_filter, game_ref)
                    };
                    if cur_ctx != last_capture_ctx {
                        last_capture_ctx = cur_ctx;
                        v_buffer.set_active_context(cur_ctx);
                        force_next_idr = true;
                        has_pending_staged_frame = false;
                        watchdog.on_context_switch();
                        crate::games::invalidate_shared_nv12_hud_cache();
                        desktop_idle_since = if cur_ctx == buffer::CaptureContext::Game {
                            None
                        } else {
                            Some(Instant::now())
                        };
                        let mon = duplicator_opt.as_ref().map_or(0, |d| d.monitor.0 as usize);
                        let hwnd_val = target_hwnd.map_or(0, |h| h.0 as usize);
                        diag::log_capture_health_transition(
                            "ctx_switch",
                            last_capture_ctx.label(),
                            active_pid_filter.unwrap_or(0),
                            hwnd_val,
                            mon,
                            0,
                        );
                    }
                }

                if reset_capture_signal.swap(false, Ordering::AcqRel) {
                    let latest_cfg = lock_config(&v_config);
                    let (new_w, new_h, new_fps) = normalized_capture_target(&latest_cfg);
                    let new_gop_secs = latest_cfg.gop_secs.clamp(1, 10);
                    let new_bitrate = latest_cfg
                        .quality
                        .bitrate_kbps_for(new_fps, new_w, new_h)
                        .saturating_mul(1000);
                    if new_w != base_w
                        || new_h != base_h
                        || new_fps != current_fps
                        || new_bitrate != current_bitrate
                        || new_gop_secs != current_gop_secs
                    {
                        base_w = new_w;
                        base_h = new_h;
                        dst_w = new_w;
                        dst_h = new_h;
                        current_fps = new_fps;
                        active_cadence_fps = new_fps;
                        pending_cadence_fps = new_fps;
                        current_bitrate = new_bitrate;
                        current_gop_secs = new_gop_secs;
                        keyframe_interval_frames =
                            current_fps.max(1).saturating_mul(current_gop_secs);
                        idr_qpc_step = qpc_freq.saturating_mul(current_gop_secs as i64).max(1);
                        min_frame_qpc_step = (qpc_freq / active_cadence_fps as i64).max(1);
                        frame_dur_hns = ((10_000_000 + (active_cadence_fps as i64 / 2))
                            / active_cadence_fps as i64)
                            .max(1);
                        converter_opt = None;
                        encoder_opt = None;
                    }
                    active_decimation = 1;
                    pending_decimation = 1;
                    pending_governor_idr = false;
                    active_res_pct = 100;
                    pending_res_pct = 100;
                    pending_res_gop = false;
                    active_bitrate_pct = 100;
                    dst_w = base_w;
                    dst_h = base_h;
                    conv_fail_streak = 0;
                    conv_recovery_count = 0;
                    has_pending_staged_frame = false;
                    next_frame_qpc = 0;
                    load_governor.reset();
                    watchdog.on_duplicator_reset();
                    crate::games::invalidate_shared_nv12_hud_cache();
                    force_next_idr = true;
                    let cur_game_str = v_shared_game
                        .tx_or_clone()
                        .or_else(|| v_game.clone());
                    let new_hwnd = active_pid_filter
                        .and_then(capture::find_window_by_pid)
                        .or_else(|| {
                            capture::find_target_window(cur_game_str.as_deref()).map(
                                |(h, found_pid)| {
                                    if found_pid != 0 {
                                        resolved_pid = Some(found_pid);
                                        v_shared_pid.store(found_pid as usize, Ordering::Relaxed);
                                    }
                                    h
                                },
                            )
                        });
                    if let Some(hwnd) = new_hwnd {
                        target_hwnd = Some(hwnd);
                        v_captured_hwnd.store(hwnd.0 as usize, Ordering::Release);
                        if let Some(ref cur_dupl) = duplicator_opt {
                            let hmon = unsafe {
                                windows::Win32::Graphics::Gdi::MonitorFromWindow(
                                    hwnd,
                                    windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST,
                                )
                            };
                            if !hmon.0.is_null() && hmon != cur_dupl.monitor {
                                duplicator_opt = None;
                                converter_opt = None;
                                encoder_opt = None;
                            }
                        }
                    }
                    if duplicator_opt.is_none() {
                        watchdog.on_duplicator_reset();
                    }
                    let mon = duplicator_opt.as_ref().map_or(0, |d| d.monitor.0 as usize);
                    let hwnd_val = target_hwnd.map_or(0, |h| h.0 as usize);
                    diag::log_capture_health_transition(
                        "capture_reset",
                        last_capture_ctx.label(),
                        active_pid_filter.unwrap_or(0),
                        hwnd_val,
                        mon,
                        0,
                    );
                }

                if flush_signal.load(Ordering::Relaxed) && flush_signal.swap(false, Ordering::AcqRel) {
                    if let (Some(dupl), Some(conv), Some(ref mut enc)) =
                        (duplicator_opt.as_ref(), converter_opt.as_ref(), &mut encoder_opt)
                    {
                        let cur_qpc = capture::query_qpc();
                        let paused_qpc = shared_paused_qpc.load(Ordering::Acquire);
                        let encode_qpc = cur_qpc.max(last_encoded_qpc + 1);
                        let (pts_ms, rel_hns) =
                            pts_from_qpc(encode_qpc, epoch_qpc, paused_qpc, qpc_freq, v_start_ms);
                        if has_pending_staged_frame {
                            let conv_ok = conv
                                .convert_staged_to_nv12(&dupl.context, &dupl.video_context)
                                .is_ok();
                            has_pending_staged_frame = false;
                            if conv_ok {
                                conv_fail_streak = 0;
                                conv_recovery_count = 0;
                                watchdog.mark_valid_nv12();
                                last_encoded_qpc = encode_qpc;
                                if next_frame_qpc <= encode_qpc {
                                    next_frame_qpc = encode_qpc + min_frame_qpc_step;
                                } else {
                                    next_frame_qpc += min_frame_qpc_step;
                                }
                                let act_qpc = encode_qpc.saturating_sub(paused_qpc);
                                let time_for_idr = last_idr_qpc == 0
                                    || act_qpc.saturating_sub(last_idr_qpc) >= idr_qpc_step;
                                let is_idr = force_next_idr || time_for_idr;
                                force_next_idr = false;
                                if is_idr {
                                    last_idr_qpc = act_qpc;
                                }
                                last_packet_qpc = act_qpc;
                                let _ = enc.encode_nv12_frame(
                                    dupl,
                                    conv,
                                    pts_ms,
                                    rel_hns,
                                    frame_dur_hns,
                                    is_idr,
                                    &mut avcc_scratch,
                                    &v_buffer,
                                    &v_codec_info,
                                );
                            }
                        }
                        enc.drain_output_packets(
                            pts_ms,
                            &mut avcc_scratch,
                            &v_buffer,
                            &v_codec_info,
                        );
                    }
                    flush_done.store(true, Ordering::Release);
                }

                if last_monitor_check.elapsed() >= Duration::from_secs(2) {
                    last_monitor_check = Instant::now();
                    if let Ok(live_cfg) = v_config.try_read() {
                        let (next_w, next_h, next_fps) = normalized_capture_target(&live_cfg);
                        let next_gop_secs = live_cfg.gop_secs.clamp(1, 10);
                        let next_bitrate = live_cfg
                            .quality
                            .bitrate_kbps_for(next_fps, next_w, next_h)
                            .saturating_mul(1000);
                        if next_w != base_w
                            || next_h != base_h
                            || next_fps != current_fps
                            || next_bitrate != current_bitrate
                            || next_gop_secs != current_gop_secs
                        {
                            base_w = next_w;
                            base_h = next_h;
                            dst_w = next_w;
                            dst_h = next_h;
                            current_fps = next_fps;
                            active_cadence_fps = next_fps;
                            pending_cadence_fps = next_fps;
                            current_bitrate = next_bitrate;
                            current_gop_secs = next_gop_secs;
                            keyframe_interval_frames =
                                current_fps.max(1).saturating_mul(current_gop_secs);
                            idr_qpc_step =
                                qpc_freq.saturating_mul(current_gop_secs as i64).max(1);
                            min_frame_qpc_step = (qpc_freq / active_cadence_fps as i64).max(1);
                            frame_dur_hns = ((10_000_000 + (active_cadence_fps as i64 / 2))
                                / active_cadence_fps as i64)
                                .max(1);
                            active_decimation = 1;
                            pending_decimation = 1;
                            pending_governor_idr = false;
                            active_res_pct = 100;
                            pending_res_pct = 100;
                            pending_res_gop = false;
                            active_bitrate_pct = 100;
                            conv_fail_streak = 0;
                            conv_recovery_count = 0;
                            load_governor.reset();
                            converter_opt = None;
                            encoder_opt = None;
                            has_pending_staged_frame = false;
                            next_frame_qpc = 0;
                            force_next_idr = true;
                        }
                    }
                    let valid_existing =
                        target_hwnd.filter(|&h| capture::is_valid_game_window(h));

                    let candidate_hwnd = if let Some(hwnd) = valid_existing {
                        Some(hwnd)
                    } else if last_full_window_scan.elapsed() >= Duration::from_secs(10) {
                        last_full_window_scan = Instant::now();
                        let cur_game_str = v_shared_game
                            .tx_or_clone()
                            .or_else(|| v_game.clone());
                        active_pid_filter
                            .and_then(capture::find_window_by_pid)
                            .or_else(|| {
                                capture::find_target_window(cur_game_str.as_deref()).map(
                                    |(h, found_pid)| {
                                        if found_pid != 0 {
                                            resolved_pid = Some(found_pid);
                                            v_shared_pid
                                                .store(found_pid as usize, Ordering::Relaxed);
                                        }
                                        h
                                    },
                                )
                            })
                    } else {
                        None
                    };

                    if let (Some(hwnd), Some(cur_mon)) =
                        (candidate_hwnd, duplicator_opt.as_ref().map(|d| d.monitor))
                    {
                        target_hwnd = Some(hwnd);
                        v_captured_hwnd.store(hwnd.0 as usize, Ordering::Release);
                        let hmon = unsafe {
                            windows::Win32::Graphics::Gdi::MonitorFromWindow(
                                hwnd,
                                windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST,
                            )
                        };
                        if hmon.0.is_null() || hmon == cur_mon {
                            last_switch_target = None;
                        } else if Some(hmon) != last_switch_target {
                            last_switch_target = Some(hmon);
                            duplicator_opt = None;
                            converter_opt = None;
                            encoder_opt = None;
                            conv_fail_streak = 0;
                            conv_recovery_count = 0;
                            watchdog.on_duplicator_reset();
                            has_pending_staged_frame = false;
                            next_frame_qpc = 0;
                            force_next_idr = true;
                            crate::games::invalidate_shared_nv12_hud_cache();
                            diag::log_capture_health_transition(
                                "monitor_switch",
                                last_capture_ctx.label(),
                                active_pid_filter.unwrap_or(0),
                                hwnd.0 as usize,
                                hmon.0 as usize,
                                0,
                            );
                        }
                    }
                }

                if duplicator_opt.is_none() {
                    match capture::DxgiDuplicator::new_for_window(target_hwnd) {
                        Ok(dupl) => {
                            last_init_error.clear();
                            let mon = dupl.monitor.0 as usize;
                            let hwnd_val = target_hwnd.map_or(0, |h| h.0 as usize);
                            diag::log_capture_health_transition(
                                "duplicator_init",
                                last_capture_ctx.label(),
                                active_pid_filter.unwrap_or(0),
                                hwnd_val,
                                mon,
                                0,
                            );
                            duplicator_opt = Some(dupl);
                            converter_opt = None;
                            encoder_opt = None;
                        }
                        Err(e) => {
                            if last_init_error != e {
                                last_init_error = e.clone();
                                diag::log_line("DXGI_DUPLICATOR_RETRY", &e);
                            }
                            for _ in 0..20 {
                                if v_cancel.is_cancelled() {
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(25));
                            }
                            continue;
                        }
                    }
                }

                if converter_opt.is_none() || encoder_opt.is_none() {
                    if let Some(ref dupl) = duplicator_opt {
                        let (eff_w, eff_h) =
                            capture::GpuColorConverter::clamp_resolution_for_vram(
                                &dupl.device,
                                dst_w,
                                dst_h,
                            );
                        let conv_res = capture::GpuColorConverter::new(
                            &dupl.device,
                            &dupl.video_device,
                            dupl.src_width,
                            dupl.src_height,
                            eff_w,
                            eff_h,
                            current_fps,
                        );
                        let enc_res = capture::HardwareH264Encoder::new_with_sink(
                            dupl,
                            eff_w,
                            eff_h,
                            current_fps,
                            scaled_bitrate(current_bitrate, active_bitrate_pct),
                            keyframe_interval_frames,
                            v_start_ms,
                            &v_codec_info,
                            v_sink.clone(),
                        );
                        match (conv_res, enc_res) {
                            (Ok(conv), Ok(mut enc)) => {
                                if !conv.has_hardware_processor() && enc.zero_copy_active {
                                    enc.disable_zero_copy("no hardware processor");
                                }
                                last_init_error.clear();
                                converter_opt = Some(conv);
                                encoder_opt = Some(enc);
                                conv_fail_streak = 0;
                                has_pending_staged_frame = false;
                                next_frame_qpc = 0;
                                force_next_idr = true;
                            }
                            (Err(e), _) | (_, Err(e)) => {
                                if last_init_error != e {
                                    last_init_error = e.clone();
                                    diag::log_line("DXGI_PIPELINE_RETRY", &e);
                                }
                                duplicator_opt = None;
                                for _ in 0..20 {
                                    if v_cancel.is_cancelled() {
                                        break;
                                    }
                                    std::thread::sleep(Duration::from_millis(25));
                                }
                                continue;
                            }
                        }
                    }
                }

                let pre_qpc = capture::query_qpc();
                if next_frame_qpc <= 0 {
                    next_frame_qpc = pre_qpc;
                }
                if (watchdog.has_valid_nv12_frame || has_pending_staged_frame)
                    && !flush_signal.load(Ordering::Relaxed)
                {
                    let rem_qpc = next_frame_qpc - pre_qpc;
                    if rem_qpc > 0 {
                        let rem_us = ((rem_qpc as u128 * 1_000_000) / (qpc_freq as u128)) as u64;
                        let lead_us: u64 = if has_pending_staged_frame { 400 } else { 1_800 };
                        if rem_us > lead_us.saturating_add(300) {
                            let mut remaining_sleep_us = (rem_us - lead_us).min(14_000);
                            while remaining_sleep_us > 0
                                && !flush_signal.load(Ordering::Relaxed)
                                && !v_cancel.is_cancelled()
                            {
                                let slice_us = remaining_sleep_us.min(3_000);
                                if let Some(ref tmr) = high_res_timer {
                                    tmr.sleep_us(slice_us);
                                } else {
                                    std::thread::sleep(Duration::from_micros(slice_us));
                                }
                                remaining_sleep_us = remaining_sleep_us.saturating_sub(slice_us);
                            }
                        } else if has_pending_staged_frame && rem_us > 50 {
                            std::thread::yield_now();
                        }
                    }
                }

                let action = {
                    let Some(dupl) = duplicator_opt.as_mut() else {
                        continue;
                    };
                    if dupl.duplication.is_none() {
                        match apply_dupl_reinit(
                            dupl,
                            false,
                            "dupl_missing_reinit",
                            last_capture_ctx.label(),
                            active_pid_filter.unwrap_or(0),
                            target_hwnd,
                            &mut watchdog,
                            &mut has_pending_staged_frame,
                            &mut force_next_idr,
                            0,
                        ) {
                            DuplLoopAction::ContinueSleepMs(0) => DuplLoopAction::ContinueSleepMs(0),
                            other => other,
                        }
                    } else {
                        let mut frame_info =
                            windows::Win32::Graphics::Dxgi::DXGI_OUTDUPL_FRAME_INFO::default();
                        let mut desktop_resource: Option<
                            windows::Win32::Graphics::Dxgi::IDXGIResource,
                        > = None;

                        let wait_timeout_ms = if has_pending_staged_frame {
                            0
                        } else {
                            slot_scheduler.acquire_timeout_ms(capture::query_qpc())
                        };

                        let acquire_res = {
                            let Some(ref dupl_iface_active) = dupl.duplication else {
                                continue;
                            };
                            unsafe {
                                dupl_iface_active.AcquireNextFrame(
                                    wait_timeout_ms,
                                    &mut frame_info,
                                    &mut desktop_resource,
                                )
                            }
                        };

                        let active_game_unminimized = last_capture_ctx == buffer::CaptureContext::Game
                            && target_hwnd.is_some_and(is_window_unminimized_visible);
                        let since_last_content_ms =
                            last_content_instant.elapsed().as_millis() as u64;

                        match acquire_res {
                            Ok(()) => {
                                let cursor_changed = dupl.update_cursor(&frame_info);
                                let kind = classify_dxgi_frame(
                                    frame_info.LastPresentTime,
                                    frame_info.AccumulatedFrames,
                                    frame_info.LastMouseUpdateTime,
                                    frame_info.TotalMetadataBufferSize,
                                );
                                match kind {
                                    FrameUpdateKind::ContentUpdated => {
                                        diag::record_dxgi_outcome(diag::DxgiAcquireOutcome::Content);
                                        last_content_instant = Instant::now();
                                    }
                                    FrameUpdateKind::PointerOnly => {
                                        diag::record_dxgi_outcome(
                                            diag::DxgiAcquireOutcome::PointerOnly,
                                        );
                                    }
                                    FrameUpdateKind::Empty => {
                                        diag::record_dxgi_outcome(diag::DxgiAcquireOutcome::Empty);
                                    }
                                }
                                let allow_cold_bootstrap = last_capture_ctx
                                    != buffer::CaptureContext::Game
                                    && watchdog.consecutive_timeouts >= 2;
                                let should_stage =
                                    watchdog.decide_acquire(kind, allow_cold_bootstrap);
                                let mut pointer_rendered = false;
                                if should_stage {
                                    if let Some(res) = desktop_resource.take() {
                                        if let Ok(bgra_tex) = windows::core::Interface::cast::<
                                            windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
                                        >(&res)
                                        {
                                            let mut tex_desc = windows::Win32::Graphics::Direct3D11::D3D11_TEXTURE2D_DESC::default();
                                            unsafe {
                                                bgra_tex.GetDesc(&mut tex_desc);
                                            }

                                            if tex_desc.Width >= 64 && tex_desc.Height >= 64 {
                                                let (vram_w, vram_h) = capture::GpuColorConverter::clamp_resolution_for_vram(
                                                    &dupl.device,
                                                    dst_w,
                                                    dst_h,
                                                );
                                                let scale_mode = v_config
                                                    .try_read()
                                                    .map(|c| c.scale_mode)
                                                    .unwrap_or_default();
                                                let output_plan = super::geometry::plan_output(
                                                    super::geometry::Size::new(
                                                        tex_desc.Width,
                                                        tex_desc.Height,
                                                    ),
                                                    super::geometry::Size::new(vram_w, vram_h),
                                                    scale_mode,
                                                    2,
                                                );
                                                let (eff_w, eff_h) = (
                                                    output_plan.encode.width,
                                                    output_plan.encode.height,
                                                );
                                                if let Some(ref mut conv) = converter_opt {
                                                    if conv.src_width == tex_desc.Width
                                                        && conv.src_height == tex_desc.Height
                                                        && conv.dst_width == eff_w
                                                        && conv.dst_height == eff_h
                                                        && conv.raw_src_format != tex_desc.Format
                                                    {
                                                        if conv
                                                            .ensure_src_format(
                                                                &dupl.device,
                                                                &dupl.video_device,
                                                                tex_desc.Format,
                                                            )
                                                            .is_err()
                                                        {
                                                            converter_opt = None;
                                                        }
                                                    }
                                                }
                                                let need_recreate_conv = converter_opt
                                                    .as_ref()
                                                    .map(|c| {
                                                        c.src_width != tex_desc.Width
                                                            || c.src_height != tex_desc.Height
                                                            || c.dst_width != eff_w
                                                            || c.dst_height != eff_h
                                                            || c.raw_src_format != tex_desc.Format
                                                    })
                                                    .unwrap_or(true);

                                                if need_recreate_conv
                                                    && Instant::now() >= conv_retry_at
                                                {
                                                    match capture::GpuColorConverter::new_with_format(
                                                        &dupl.device,
                                                        &dupl.video_device,
                                                        tex_desc.Width,
                                                        tex_desc.Height,
                                                        eff_w,
                                                        eff_h,
                                                        current_fps,
                                                        tex_desc.Format,
                                                    ) {
                                                        Ok(new_conv) => {
                                                            converter_opt = Some(new_conv);
                                                            conv_retry_step =
                                                                Duration::from_millis(500);
                                                            conv_retry_at = Instant::now();
                                                            last_conv_err.clear();
                                                            conv_fail_streak = 0;
                                                        }
                                                        Err(e) => {
                                                            if last_conv_err != e {
                                                                last_conv_err = e.clone();
                                                                diag::log_line(
                                                                    "DXGI_CONV_RECREATE_ERR",
                                                                    &e,
                                                                );
                                                            }
                                                            conv_retry_at =
                                                                Instant::now() + conv_retry_step;
                                                            conv_retry_step = (conv_retry_step
                                                                * 2)
                                                            .min(Duration::from_secs(30));
                                                        }
                                                    }
                                                }

                                                if let Some(ref conv) = converter_opt {
                                                    match conv.stage_desktop_frame(
                                                        &dupl.context,
                                                        &bgra_tex,
                                                    ) {
                                                        Ok(()) => {
                                                            if dupl.cursor.visible
                                                                && !dupl.cursor.shape.is_empty()
                                                            {
                                                                let _ = conv.composite_cursor(
                                                                    &dupl.device,
                                                                    &dupl.context,
                                                                    &dupl.cursor,
                                                                );
                                                            }
                                                            has_pending_staged_frame = true;
                                                        }
                                                        Err(e) => {
                                                            diag::log_event_suppression_throttled(
                                                                "dxgi_stage_fail",
                                                                2_000,
                                                                "-",
                                                                "video.frame",
                                                                "dxgi_stage",
                                                                "stage_err",
                                                                &crate::tracker::current_live_phase(),
                                                                &e,
                                                            );
                                                            let (reset_conv, _) =
                                                                record_conv_failure_step(
                                                                    &mut watchdog,
                                                                    &mut has_pending_staged_frame,
                                                                    &mut conv_fail_streak,
                                                                    &mut conv_recovery_count,
                                                                );
                                                            if reset_conv {
                                                                converter_opt = None;
                                                                force_next_idr = true;
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        drop(res);
                                    }
                                } else {
                                    drop(desktop_resource.take());
                                    if kind == FrameUpdateKind::PointerOnly
                                        && watchdog.can_render_pointer_update(cursor_changed)
                                    {
                                        if let Some(ref conv) = converter_opt {
                                            if conv.has_clean_frame() {
                                                match conv.composite_cursor(
                                                    &dupl.device,
                                                    &dupl.context,
                                                    &dupl.cursor,
                                                ) {
                                                    Ok(()) => {
                                                        has_pending_staged_frame = true;
                                                        pointer_rendered = true;
                                                    }
                                                    Err(e) => {
                                                        diag::log_event_suppression_throttled(
                                                            "dxgi_cursor_fail",
                                                            2_000,
                                                            "-",
                                                            "video.frame",
                                                            "dxgi_cursor",
                                                            "cursor_err",
                                                            &crate::tracker::current_live_phase(),
                                                            &e,
                                                        );
                                                        let (reset_conv, _) =
                                                            record_conv_failure_step(
                                                                &mut watchdog,
                                                                &mut has_pending_staged_frame,
                                                                &mut conv_fail_streak,
                                                                &mut conv_recovery_count,
                                                            );
                                                        if reset_conv {
                                                            converter_opt = None;
                                                            force_next_idr = true;
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }

                                unsafe {
                                    if let Some(ref dupl_iface) = dupl.duplication {
                                        let _ = dupl_iface.ReleaseFrame();
                                    }
                                }

                                if !should_stage
                                    && !pointer_rendered
                                    && kind == FrameUpdateKind::PointerOnly
                                    && watchdog.should_recover_pointer_stall(
                                        active_game_unminimized,
                                        since_last_content_ms,
                                    )
                                {
                                    watchdog.on_dxgi_error();
                                    has_pending_staged_frame = false;
                                    crate::games::invalidate_shared_nv12_hud_cache();
                                    if target_hwnd_switched_monitor(target_hwnd, dupl.monitor) {
                                        diag::record_dxgi_reinit(false, true);
                                        DuplLoopAction::DropAndRebuild {
                                            reason: "ptr_stall_mon_switch",
                                            hr: 0,
                                        }
                                    } else {
                                        apply_dupl_reinit(
                                            dupl,
                                            true,
                                            "ptr_stall_reinit",
                                            last_capture_ctx.label(),
                                            active_pid_filter.unwrap_or(0),
                                            target_hwnd,
                                            &mut watchdog,
                                            &mut has_pending_staged_frame,
                                            &mut force_next_idr,
                                            0,
                                        )
                                    }
                                } else {
                                    if let Some(ref conv) = converter_opt {
                                        let need_recreate_enc = encoder_opt
                                            .as_ref()
                                            .map(|e| {
                                                e.width != conv.dst_width
                                                    || e.height != conv.dst_height
                                                    || e.fps != current_fps
                                            })
                                            .unwrap_or(true);

                                        if need_recreate_enc && Instant::now() >= enc_retry_at {
                                            match capture::HardwareH264Encoder::new_with_sink(
                                                dupl,
                                                conv.dst_width,
                                                conv.dst_height,
                                                current_fps,
                                                scaled_bitrate(current_bitrate, active_bitrate_pct),
                                                keyframe_interval_frames,
                                                v_start_ms,
                                                &v_codec_info,
                                                v_sink.clone(),
                                            ) {
                                                Ok(mut new_enc) => {
                                                    if !conv.has_hardware_processor()
                                                        && new_enc.zero_copy_active
                                                    {
                                                        new_enc.disable_zero_copy(
                                                            "no hardware processor",
                                                        );
                                                    }
                                                    encoder_opt = Some(new_enc);
                                                    force_next_idr = true;
                                                    enc_retry_step = Duration::from_millis(500);
                                                    enc_retry_at = Instant::now();
                                                    last_enc_err.clear();
                                                }
                                                Err(e) => {
                                                    if last_enc_err != e {
                                                        last_enc_err = e.clone();
                                                        diag::log_line(
                                                            "DXGI_ENC_RECREATE_ERR",
                                                            &e,
                                                        );
                                                    }
                                                    enc_retry_at =
                                                        Instant::now() + enc_retry_step;
                                                    enc_retry_step = (enc_retry_step * 2)
                                                        .min(Duration::from_secs(30));
                                                }
                                            }
                                        }
                                    }
                                    DuplLoopAction::Proceed
                                }
                            }
                            Err(e)
                                if e.code()
                                    == windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAIT_TIMEOUT =>
                            {
                                diag::record_dxgi_outcome(diag::DxgiAcquireOutcome::Timeout);
                                if watchdog.should_recover_timeout(
                                    has_pending_staged_frame,
                                    active_game_unminimized,
                                    since_last_content_ms,
                                ) {
                                    if target_hwnd_switched_monitor(target_hwnd, dupl.monitor) {
                                        watchdog.on_dxgi_error();
                                        crate::games::invalidate_shared_nv12_hud_cache();
                                        diag::record_dxgi_reinit(false, true);
                                        DuplLoopAction::DropAndRebuild {
                                            reason: "timeout_mon_switch",
                                            hr: e.code().0,
                                        }
                                    } else {
                                        apply_dupl_reinit(
                                            dupl,
                                            true,
                                            "timeout_stall_reinit",
                                            last_capture_ctx.label(),
                                            active_pid_filter.unwrap_or(0),
                                            target_hwnd,
                                            &mut watchdog,
                                            &mut has_pending_staged_frame,
                                            &mut force_next_idr,
                                            e.code().0,
                                        )
                                    }
                                } else {
                                    DuplLoopAction::Proceed
                                }
                            }
                            Err(e)
                                if e.code()
                                    == windows::Win32::Graphics::Dxgi::DXGI_ERROR_ACCESS_LOST
                                    || e.code()
                                        == windows::Win32::Graphics::Dxgi::DXGI_ERROR_INVALID_CALL =>
                            {
                                let is_lost = e.code()
                                    == windows::Win32::Graphics::Dxgi::DXGI_ERROR_ACCESS_LOST;
                                diag::record_dxgi_outcome(if is_lost {
                                    diag::DxgiAcquireOutcome::AccessLost
                                } else {
                                    diag::DxgiAcquireOutcome::InvalidCall
                                });
                                watchdog.on_dxgi_error();
                                has_pending_staged_frame = false;
                                force_next_idr = true;
                                crate::games::invalidate_shared_nv12_hud_cache();
                                if let Some(hwnd) = target_hwnd {
                                    if !capture::is_valid_game_window(hwnd) {
                                        target_hwnd = None;
                                        v_captured_hwnd.store(usize::MAX, Ordering::Release);
                                    }
                                }
                                apply_dupl_reinit(
                                    dupl,
                                    false,
                                    if is_lost {
                                        "access_lost_reinit"
                                    } else {
                                        "invalid_call_reinit"
                                    },
                                    last_capture_ctx.label(),
                                    active_pid_filter.unwrap_or(0),
                                    target_hwnd,
                                    &mut watchdog,
                                    &mut has_pending_staged_frame,
                                    &mut force_next_idr,
                                    e.code().0,
                                )
                            }
                            Err(e)
                                if e.code()
                                    == windows::Win32::Graphics::Dxgi::DXGI_ERROR_DEVICE_REMOVED
                                    || e.code()
                                        == windows::Win32::Graphics::Dxgi::DXGI_ERROR_DEVICE_RESET
                                    || e.code()
                                        == windows::Win32::Graphics::Dxgi::DXGI_ERROR_DEVICE_HUNG =>
                            {
                                diag::record_dxgi_outcome(diag::DxgiAcquireOutcome::DeviceReset);
                                watchdog.on_duplicator_reset();
                                has_pending_staged_frame = false;
                                force_next_idr = true;
                                crate::games::invalidate_shared_nv12_hud_cache();
                                DuplLoopAction::DropAndRebuild {
                                    reason: "device_reset",
                                    hr: e.code().0,
                                }
                            }
                            Err(e)
                                if e.code()
                                    == windows::Win32::Graphics::Dxgi::DXGI_ERROR_SESSION_DISCONNECTED
                                    || e.code()
                                        == windows::Win32::Graphics::Dxgi::DXGI_ERROR_MODE_CHANGE_IN_PROGRESS
                                    || e.code()
                                        == windows::Win32::Graphics::Dxgi::DXGI_ERROR_NOT_CURRENTLY_AVAILABLE
                                    || e.code().0 == 0x80070005u32 as i32 =>
                            {
                                diag::record_dxgi_outcome(diag::DxgiAcquireOutcome::SessionOrMode);
                                watchdog.on_dxgi_error();
                                has_pending_staged_frame = false;
                                force_next_idr = true;
                                dupl.duplication = None;
                                crate::games::invalidate_shared_nv12_hud_cache();
                                let hwnd_val = target_hwnd.map_or(0, |h| h.0 as usize);
                                diag::log_capture_health_transition(
                                    "session_or_mode",
                                    last_capture_ctx.label(),
                                    active_pid_filter.unwrap_or(0),
                                    hwnd_val,
                                    dupl.monitor.0 as usize,
                                    e.code().0,
                                );
                                DuplLoopAction::ContinueSleepMs(100)
                            }
                            Err(e) => {
                                diag::record_dxgi_outcome(diag::DxgiAcquireOutcome::Unexpected);
                                watchdog.on_dxgi_error();
                                has_pending_staged_frame = false;
                                force_next_idr = true;
                                crate::games::invalidate_shared_nv12_hud_cache();
                                let hwnd_val = target_hwnd.map_or(0, |h| h.0 as usize);
                                diag::log_capture_health_transition(
                                    "acquire_unexpected",
                                    last_capture_ctx.label(),
                                    active_pid_filter.unwrap_or(0),
                                    hwnd_val,
                                    dupl.monitor.0 as usize,
                                    e.code().0,
                                );
                                DuplLoopAction::ContinueSleepMs(25)
                            }
                        }
                    }
                };

                match action {
                    DuplLoopAction::Proceed => {}
                    DuplLoopAction::ContinueSleepMs(ms) => {
                        if ms > 0 && !v_cancel.is_cancelled() {
                            std::thread::sleep(Duration::from_millis(ms));
                        }
                        continue;
                    }
                    DuplLoopAction::ResetPipelineSleepMs(ms) => {
                        converter_opt = None;
                        encoder_opt = None;
                        has_pending_staged_frame = false;
                        conv_fail_streak = 0;
                        conv_recovery_count = 0;
                        crate::games::invalidate_shared_nv12_hud_cache();
                        if ms > 0 && !v_cancel.is_cancelled() {
                            std::thread::sleep(Duration::from_millis(ms));
                        }
                        continue;
                    }
                    DuplLoopAction::DropAndRebuild { reason, hr } => {
                        duplicator_opt = None;
                        converter_opt = None;
                        encoder_opt = None;
                        has_pending_staged_frame = false;
                        conv_fail_streak = 0;
                        conv_recovery_count = 0;
                        let hwnd_val = target_hwnd.map_or(0, |h| h.0 as usize);
                        diag::log_capture_health_transition(
                            reason,
                            last_capture_ctx.label(),
                            active_pid_filter.unwrap_or(0),
                            hwnd_val,
                            0,
                            hr,
                        );
                        if !v_cancel.is_cancelled() {
                            std::thread::sleep(Duration::from_millis(25));
                        }
                        continue;
                    }
                }

                {
                    let cur_qpc = capture::query_qpc();
                    if super::governor::is_hysteresis_governor_enabled() {
                        if pending_decimation != active_decimation {
                            active_decimation = pending_decimation.max(1);
                        }
                        let gop_boundary = encoder_opt
                            .as_ref()
                            .map_or(true, |e| e.is_keyframe_boundary());
                        if pending_governor_idr && gop_boundary {
                            pending_governor_idr = false;
                            force_next_idr = true;
                        }
                        if step_res_scale_at_boundary(
                            base_w,
                            base_h,
                            &mut dst_w,
                            &mut dst_h,
                            &mut active_res_pct,
                            pending_res_pct,
                            &mut pending_res_gop,
                            gop_boundary,
                        ) {
                            converter_opt = None;
                            encoder_opt = None;
                            has_pending_staged_frame = false;
                            conv_fail_streak = 0;
                            force_next_idr = true;
                        }
                    } else if pending_cadence_fps != active_cadence_fps
                        && encoder_opt.as_ref().map_or(true, |e| e.is_keyframe_boundary())
                    {
                        active_cadence_fps = pending_cadence_fps.max(1);
                        min_frame_qpc_step = (qpc_freq / active_cadence_fps as i64).max(1);
                        frame_dur_hns = ((10_000_000 + (active_cadence_fps as i64 / 2))
                            / active_cadence_fps as i64)
                            .max(1);
                        force_next_idr = true;
                    }

                    let is_desktop_idle = last_capture_ctx != buffer::CaptureContext::Game
                        && desktop_idle_since
                            .map_or(false, |t| t.elapsed() >= Duration::from_secs(5));
                    let target_slot_fps = if is_desktop_idle {
                        active_cadence_fps.min(5).max(1)
                    } else {
                        active_cadence_fps.max(1)
                    };
                    slot_scheduler.set_fps_rational(cur_qpc, target_slot_fps as u64, 1);
                    let eff_dur_hns = ((10_000_000 + (target_slot_fps as i64 / 2))
                        / target_slot_fps as i64)
                        .max(1);
                    let paused_qpc = shared_paused_qpc.load(Ordering::Acquire);
                    let eff_epoch = epoch_qpc.saturating_add(paused_qpc);
                    let did_resync = slot_scheduler.advance_into(
                        cur_qpc,
                        eff_epoch,
                        v_start_ms,
                        has_pending_staged_frame,
                        watchdog.has_valid_nv12_frame,
                        &mut submissions_scratch,
                    );
                    next_frame_qpc = slot_scheduler.next_slot_qpc();
                    if did_resync {
                        super::telemetry::record_cfr_grid_resync();
                        if diag::should_emit_diag() {
                            diag::log_line(
                                "CFR_GRID_RESYNC",
                                &format!(
                                    "resyncs={} slots_total={} frames_new={} frames_repeated={}",
                                    slot_scheduler.grid_resyncs(),
                                    slot_scheduler.slots_total(),
                                    slot_scheduler.frames_new(),
                                    slot_scheduler.frames_repeated()
                                ),
                            );
                        }
                    }

                    if !submissions_scratch.is_empty() {
                        for sub in submissions_scratch.iter().copied() {
                            let encode_qpc = sub.slot_qpc;
                            let pts_ms = sub.pts_ms;
                            let rel_hns = sub.rel_hns;
                            let hud_hz = super::governor::effective_hud_hz(8, load_governor.tier()).max(4);
                            let hud_interval_ms = (1000u64 / hud_hz as u64).clamp(125, 250);
                            let hud_due = sub.kind == SlotSubmissionKind::NewFrame
                                && last_capture_ctx == buffer::CaptureContext::Game
                                && crate::tracker::is_hud_sampling_needed()
                                && last_hud_sample_at.elapsed() >= Duration::from_millis(hud_interval_ms);
                            let decimated_skip = super::governor::is_hysteresis_governor_enabled()
                                && active_decimation > 1
                                && sub.slot_index > 0
                                && (decimation_frame_idx % (active_decimation as u64) != 0);
                            decimation_frame_idx = decimation_frame_idx.wrapping_add(1);
                            if decimated_skip {
                                if hud_due {
                                    if let (Some(dupl), Some(conv), Some(ref mut enc)) = (
                                        duplicator_opt.as_ref(),
                                        converter_opt.as_ref(),
                                        &mut encoder_opt,
                                    ) {
                                        if enc.zero_copy_active
                                            && conv
                                                .convert_staged_to_nv12(
                                                    &dupl.context,
                                                    &dupl.video_context,
                                                )
                                                .is_ok()
                                            && enc.maybe_sample_hud_zero_copy(dupl, conv, pts_ms)
                                        {
                                            last_hud_sample_at = Instant::now();
                                        }
                                    }
                                }
                                has_pending_staged_frame = false;
                                if let Some(ref mut enc) = encoder_opt {
                                    enc.drain_output_packets(
                                        pts_ms,
                                        &mut avcc_scratch,
                                        &v_buffer,
                                        &v_codec_info,
                                    );
                                }
                                continue;
                            }
                            match sub.kind {
                                SlotSubmissionKind::NewFrame => {
                                    let mut conv_err: Option<String> = None;
                                    if let (Some(dupl), Some(conv), Some(enc)) = (
                                        duplicator_opt.as_ref(),
                                        converter_opt.as_ref(),
                                        encoder_opt.as_mut(),
                                    ) {
                                        let enc_t0 = Instant::now();
                                        match conv
                                            .convert_staged_to_nv12(&dupl.context, &dupl.video_context)
                                        {
                                            Ok(_) => {
                                                conv_fail_streak = 0;
                                                conv_recovery_count = 0;
                                                has_pending_staged_frame = false;
                                                watchdog.mark_valid_nv12();
                                                last_encoded_qpc = encode_qpc;
                                                super::telemetry::record_cfr_slot_new();
                                                if hud_due && !enc.zero_copy_active {
                                                    last_hud_sample_at = Instant::now();
                                                    enc.set_hud_sample_due(true);
                                                }
                                                let act_qpc = encode_qpc.saturating_sub(paused_qpc);
                                                let time_for_idr = last_idr_qpc == 0
                                                    || act_qpc.saturating_sub(last_idr_qpc)
                                                        >= idr_qpc_step;
                                                let is_idr = force_next_idr || time_for_idr;
                                                force_next_idr = false;
                                                if is_idr {
                                                    last_idr_qpc = act_qpc;
                                                }
                                                last_packet_qpc = act_qpc;
                                                let _ = enc.encode_nv12_frame(
                                                    dupl,
                                                    conv,
                                                    pts_ms,
                                                    rel_hns,
                                                    eff_dur_hns,
                                                    is_idr,
                                                    &mut avcc_scratch,
                                                    &v_buffer,
                                                    &v_codec_info,
                                                );
                                                let enc_ms = enc_t0.elapsed().as_secs_f64() * 1000.0;
                                                let drops = enc.take_mft_drops();
                                                if drops > 0 {
                                                    zero_copy_drop_streak = zero_copy_drop_streak.saturating_add(1);
                                                } else {
                                                    zero_copy_drop_streak = 0;
                                                }
                                                let budget_ms = 1000.0 / (active_cadence_fps.max(1) as f64);
                                                if super::governor::is_hysteresis_governor_enabled() {
                                                    if let Some(action) = load_governor
                                                        .record_frame_hysteresis_now(drops as u32, 0, 0)
                                                    {
                                                        active_bitrate_pct = action.bitrate_scale_pct;
                                                        let target_bps = scaled_bitrate(
                                                            current_bitrate,
                                                            active_bitrate_pct,
                                                        );
                                                        let _ = enc.set_mean_bitrate_bps(target_bps);
                                                        pending_decimation = action.decimation_factor;
                                                        pending_res_pct = action.resolution_scale_pct;
                                                        pending_res_gop = pending_res_pct != active_res_pct
                                                            && action.requires_gop_boundary;
                                                        if action.request_forced_idr {
                                                            pending_governor_idr = true;
                                                        }
                                                        if diag::should_emit_diag() {
                                                            let snap = super::governor::governor_diag_snapshot();
                                                            diag::log_line(
                                                                "LOAD_GOVERNOR",
                                                                &format!(
                                                                    "rung={:?} reason={} bitrate_pct={} decimation={} res_pct={} forced_idr={} mft_drops={} gpu_drops={} timeout_drops={} enc_ms={enc_ms:.1}",
                                                                    action.rung,
                                                                    action.reason.as_str(),
                                                                    action.bitrate_scale_pct,
                                                                    action.decimation_factor,
                                                                    action.resolution_scale_pct,
                                                                    action.request_forced_idr,
                                                                    snap.drops_mft_stall,
                                                                    snap.drops_gpu_slot,
                                                                    snap.drops_capture_timeout,
                                                                ),
                                                            );
                                                        }
                                                    }
                                                } else if let Some(new_tier) =
                                                    load_governor.record_frame(enc_ms, budget_ms, drops)
                                                {
                                                    pending_cadence_fps = if enc.zero_copy_active && zero_copy_drop_streak < 3 {
                                                        current_fps
                                                    } else {
                                                        load_governor.cadence_fps(current_fps)
                                                    };
                                                    if diag::should_emit_diag() {
                                                        diag::log_line(
                                                            "LOAD_GOVERNOR",
                                                            &format!(
                                                                "pressure tier={new_tier} pending_fps={pending_cadence_fps} enc_ms={enc_ms:.1}"
                                                            ),
                                                        );
                                                    }
                                                }
                                                if hud_due && enc.zero_copy_active {
                                                    if enc.maybe_sample_hud_zero_copy(dupl, conv, pts_ms) {
                                                        last_hud_sample_at = Instant::now();
                                                    }
                                                }
                                            }
                                            Err(e) => {
                                                has_pending_staged_frame = false;
                                                conv_err = Some(e);
                                            }
                                        }
                                    }
                                    if let Some(e) = conv_err {
                                        diag::record_dropped_frame();
                                        diag::log_event_suppression_throttled(
                                            "dxgi_conv_fail",
                                            2_000,
                                            "-",
                                            "video.frame",
                                            "dxgi_conv",
                                            "convert_err",
                                            &crate::tracker::current_live_phase(),
                                            &e,
                                        );
                                        let (reset_conv, reset_dupl) = record_conv_failure_step(
                                            &mut watchdog,
                                            &mut has_pending_staged_frame,
                                            &mut conv_fail_streak,
                                            &mut conv_recovery_count,
                                        );
                                        if reset_conv {
                                            converter_opt = None;
                                            force_next_idr = true;
                                        }
                                        if reset_dupl {
                                            duplicator_opt = None;
                                            encoder_opt = None;
                                        }
                                    }
                                }
                                SlotSubmissionKind::RepeatPrevious => {
                                    let dupl_alive = duplicator_opt
                                        .as_ref()
                                        .is_some_and(|d| d.duplication.is_some());
                                    if watchdog.allow_repeat_keepalive(dupl_alive) {
                                        last_encoded_qpc = encode_qpc;
                                        super::telemetry::record_cfr_slot_repeated();
                                        let keepalive_interval_qpc = ((qpc_freq * 3) / 4).max(1);
                                        let act_qpc = encode_qpc.saturating_sub(paused_qpc);
                                        let time_for_idr = last_idr_qpc == 0
                                            || act_qpc.saturating_sub(last_idr_qpc)
                                                >= idr_qpc_step;
                                        let need_keepalive = force_next_idr
                                            || time_for_idr
                                            || last_packet_qpc == 0
                                            || act_qpc.saturating_sub(last_packet_qpc)
                                                >= keepalive_interval_qpc;
                                        if need_keepalive {
                                            if let Some(ref mut enc) = encoder_opt {
                                                let is_idr = force_next_idr || time_for_idr;
                                                force_next_idr = false;
                                                if is_idr {
                                                    last_idr_qpc = act_qpc;
                                                }
                                                last_packet_qpc = act_qpc;
                                                diag::record_repeat_keepalive();
                                                let _ = enc.encode_repeat_frame_with_keyframe(
                                                    pts_ms,
                                                    rel_hns,
                                                    eff_dur_hns,
                                                    is_idr,
                                                    &mut avcc_scratch,
                                                    &v_buffer,
                                                    &v_codec_info,
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    } else if let Some(ref mut enc) = encoder_opt {
                        let (pts_ms, _) =
                            pts_from_qpc(cur_qpc, epoch_qpc, paused_qpc, qpc_freq, v_start_ms);
                        enc.drain_output_packets(
                            pts_ms,
                            &mut avcc_scratch,
                            &v_buffer,
                            &v_codec_info,
                        );
                    }
                }
            }

            load_governor.reset();
            if flush_signal.load(Ordering::Relaxed) && flush_signal.swap(false, Ordering::AcqRel) {
                flush_done.store(true, Ordering::Release);
            }
            encoder_opt = None;
            converter_opt = None;
            duplicator_opt = None;
        })
        .ok();

    (video_thread, audio_thread)
}

pub trait RwLockOptStringExt {
    fn tx_or_clone(&self) -> Option<String>;
}

impl RwLockOptStringExt for Arc<RwLock<Option<String>>> {
    fn tx_or_clone(&self) -> Option<String> {
        match self.read() {
            Ok(g) => g.clone(),
            Err(poison) => poison.into_inner().clone(),
        }
    }
}

pub(crate) async fn stop_capture(state: &mut SessionState) -> bool {
    if let Some(token) = state.capture_cancel.take() {
        token.cancel();
    }
    let v_opt = state.video_thread.take();
    let a_opt = state.audio_thread.take();
    let v_fut = async move {
        if let Some(v_handle) = v_opt {
            tokio::time::timeout(
                Duration::from_millis(2500),
                tokio::task::spawn_blocking(move || v_handle.join()),
            )
            .await
            .is_ok()
        } else {
            true
        }
    };
    let a_fut = async move {
        if let Some(a_handle) = a_opt {
            tokio::time::timeout(
                Duration::from_millis(2500),
                tokio::task::spawn_blocking(move || a_handle.join()),
            )
            .await
            .is_ok()
        } else {
            true
        }
    };
    let (v_joined, a_joined) = tokio::join!(v_fut, a_fut);
    if !v_joined || !a_joined {
        #[cfg(windows)]
        diag::log_line(
            "CAPTURE_STOP_TIMEOUT",
            &format!("video_joined={v_joined} audio_joined={a_joined}"),
        );
    }
    state.captured_hwnd.store(0, Ordering::Release);
    v_joined && a_joined
}

#[cfg(test)]
mod flush_tests {
    use super::*;
    use std::thread::ThreadId;

    #[test]
    fn test_save_watermark_wait_never_blocks_video_thread() {
        let ring = buffer::RingBuffer::new(Duration::from_secs(10), 64);
        let alive = Arc::new(AtomicBool::new(true));
        let video_tid = Arc::new(Mutex::new(None::<ThreadId>));
        let wait_tid = Arc::new(Mutex::new(None::<ThreadId>));

        let ring_v = ring.clone();
        let v_tid_slot = Arc::clone(&video_tid);
        let video_handle = std::thread::Builder::new()
            .name("clotch-test-video".into())
            .spawn(move || {
                if let Ok(mut g) = v_tid_slot.lock() {
                    *g = Some(std::thread::current().id());
                }
                let pkt = Arc::new(buffer::CompressedPacket {
                    kind: buffer::PacketKind::Video,
                    pts_ms: 5_000,
                    pts: 5_000,
                    dts: 5_000,
                    duration: 16,
                    is_keyframe: true,
                    data: buffer::alloc_pooled_bytes(&[0u8; 64]),
                    stems: None,
                });
                ring_v.push_video(5_000, pkt);
            })
            .unwrap();

        let ring_s = ring.clone();
        let alive_s = Arc::clone(&alive);
        let w_tid_slot = Arc::clone(&wait_tid);
        let saver_handle = std::thread::Builder::new()
            .name("clotch-test-saver".into())
            .spawn(move || {
                if let Ok(mut g) = w_tid_slot.lock() {
                    *g = Some(std::thread::current().id());
                }
                wait_for_encoder_watermark(&ring_s, 5_000, &alive_s, Duration::from_millis(100))
            })
            .unwrap();

        video_handle.join().unwrap();
        let reached = saver_handle.join().unwrap();
        assert!(reached);
        let vt = video_tid.lock().unwrap().unwrap();
        let wt = wait_tid.lock().unwrap().unwrap();
        assert_ne!(vt, wt);
    }

    #[test]
    fn test_slot_scheduler_one_submission_per_slot_and_monotonic_pts() {
        let qpc_freq = 10_000_000i64;
        let epoch_qpc = 1_000_000i64;
        let v_start_ms = 50_000u64;
        let mut sched = SlotScheduler::new(epoch_qpc, qpc_freq, 60, 1);

        let mut all_subs = Vec::new();
        let outcomes = [true, false, false, true, false, true];
        for (i, &has_new) in outcomes.iter().enumerate() {
            let now_qpc = SlotScheduler::slot_time_qpc_for(epoch_qpc, qpc_freq, 60, 1, i as u64);
            let (subs, resynced) =
                sched.advance(now_qpc, epoch_qpc, v_start_ms, has_new, i > 0);
            assert!(!resynced);
            assert_eq!(subs.len(), 1);
            all_subs.extend(subs);
        }

        assert_eq!(all_subs.len(), 6);
        assert_eq!(sched.slots_total(), 6);
        assert_eq!(sched.frames_new(), 3);
        assert_eq!(sched.frames_repeated(), 3);
        for (i, sub) in all_subs.iter().enumerate() {
            assert_eq!(sub.slot_index, i as u64);
            if i > 0 {
                assert!(sub.pts_ms > all_subs[i - 1].pts_ms);
                assert!(sub.rel_hns > all_subs[i - 1].rel_hns);
            }
        }
    }

    #[test]
    fn test_slot_scheduler_catchup_cap_and_grid_resync() {
        let qpc_freq = 10_000_000i64;
        let epoch_qpc = 0i64;
        let mut sched = SlotScheduler::new(epoch_qpc, qpc_freq, 60, 1);

        let (first, r0) = sched.advance(0, epoch_qpc, 1_000, true, false);
        assert!(!r0);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].slot_index, 0);

        let short_stall_qpc = SlotScheduler::slot_time_qpc_for(epoch_qpc, qpc_freq, 60, 1, 5);
        let (catchup, r1) = sched.advance(short_stall_qpc, epoch_qpc, 1_000, true, true);
        assert!(!r1);
        assert_eq!(catchup.len(), 5);
        assert_eq!(catchup[0].kind, SlotSubmissionKind::RepeatPrevious);
        assert_eq!(catchup[4].kind, SlotSubmissionKind::NewFrame);
        assert_eq!(catchup[4].slot_index, 5);

        let huge_stall_qpc = short_stall_qpc + 2 * qpc_freq;
        let (resync_subs, r2) = sched.advance(huge_stall_qpc, epoch_qpc, 1_000, false, true);
        assert!(r2);
        assert_eq!(sched.grid_resyncs(), 1);
        assert_eq!(resync_subs.len(), 1);
        assert_eq!(resync_subs[0].slot_index, 6);
        assert_eq!(resync_subs[0].kind, SlotSubmissionKind::RepeatPrevious);
    }

    #[test]
    fn test_slot_time_qpc_zero_drift_over_24h_all_frame_rates() {
        let qpc_freq = 10_000_000i64;
        let start_qpc = 500_000_000i64;
        let secs_24h = 86_400u128;
        let rates: [(u64, u64); 5] = [(30, 1), (60_000, 1_001), (60, 1), (120, 1), (144, 1)];

        for (fps_num, fps_den) in rates {
            let slots_24h = ((secs_24h * fps_num as u128) / fps_den as u128) as u64;
            let end_qpc =
                SlotScheduler::slot_time_qpc_for(start_qpc, qpc_freq, fps_num, fps_den, slots_24h);
            let elapsed_qpc = (end_qpc - start_qpc) as u128;
            let expected_exact_qpc =
                (slots_24h as u128 * qpc_freq as u128 * fps_den as u128) / fps_num as u128;
            assert_eq!(elapsed_qpc, expected_exact_qpc);
        }
    }

    #[test]
    fn test_dxgi_frame_classification_pointer_vs_content() {
        assert_eq!(
            classify_dxgi_frame(0, 0, 123_456, 0),
            FrameUpdateKind::PointerOnly
        );
        assert_eq!(
            classify_dxgi_frame(123_456, 1, 0, 0),
            FrameUpdateKind::ContentUpdated
        );
        assert_eq!(
            classify_dxgi_frame(123_456, 0, 0, 0),
            FrameUpdateKind::ContentUpdated
        );
        assert_eq!(
            classify_dxgi_frame(0, 1, 123_456, 0),
            FrameUpdateKind::ContentUpdated
        );
        assert_eq!(
            classify_dxgi_frame(0, 0, 123_456, 64),
            FrameUpdateKind::ContentUpdated
        );
        assert_eq!(classify_dxgi_frame(0, 0, 0, 0), FrameUpdateKind::Empty);
    }

    #[test]
    fn test_freshness_watchdog_blocks_stale_keepalive_and_catches_pointer_or_timeout_stalls() {
        let mut wd = FreshnessWatchdog::new();
        assert!(!wd.allow_repeat_keepalive(true));
        assert!(!wd.decide_acquire(FrameUpdateKind::PointerOnly, true));
        assert!(wd.decide_acquire(FrameUpdateKind::ContentUpdated, false));
        wd.mark_valid_nv12();
        assert!(wd.allow_repeat_keepalive(true));
        assert!(!wd.allow_repeat_keepalive(false));

        wd.on_context_switch();
        assert!(!wd.has_valid_nv12_frame);
        assert!(wd.waiting_for_fresh_content);
        assert!(!wd.allow_repeat_keepalive(true));
        assert!(!wd.can_render_pointer_update(true));
        assert!(!wd.decide_acquire(FrameUpdateKind::Empty, true));
        for _ in 0..45 {
            assert!(!wd.decide_acquire(FrameUpdateKind::PointerOnly, true));
        }
        assert!(!wd.allow_repeat_keepalive(true));
        assert!(wd.should_recover_pointer_stall(true, 1_000));

        assert!(wd.decide_acquire(FrameUpdateKind::ContentUpdated, false));
        wd.mark_valid_nv12();
        assert!(wd.allow_repeat_keepalive(true));
        assert!(wd.can_render_pointer_update(true));
        assert!(!wd.can_render_pointer_update(false));

        assert!(!wd.should_recover_timeout(false, false, 10_000));
        assert!(!wd.should_recover_timeout(false, true, 1_500));
        assert!(wd.should_recover_timeout(false, true, 4_000));
        assert!(!wd.should_recover_timeout(false, true, 4_500));
        assert!(wd.should_recover_timeout(false, true, 8_000));

        wd.on_dxgi_error();
        assert!(!wd.allow_repeat_keepalive(true));
    }

    #[test]
    fn test_res_scale_waits_for_gop_boundary_and_restores_100() {
        let mut dst_w = 1920u32;
        let mut dst_h = 1080u32;
        let mut active_pct = 100u32;
        let mut pending_gop = true;

        assert!(!step_res_scale_at_boundary(
            1920,
            1080,
            &mut dst_w,
            &mut dst_h,
            &mut active_pct,
            75,
            &mut pending_gop,
            false,
        ));
        assert_eq!((dst_w, dst_h, active_pct, pending_gop), (1920, 1080, 100, true));

        assert!(step_res_scale_at_boundary(
            1920,
            1080,
            &mut dst_w,
            &mut dst_h,
            &mut active_pct,
            75,
            &mut pending_gop,
            true,
        ));
        assert_eq!((dst_w, dst_h, active_pct, pending_gop), (1440, 810, 75, false));

        pending_gop = true;
        assert!(!step_res_scale_at_boundary(
            1920,
            1080,
            &mut dst_w,
            &mut dst_h,
            &mut active_pct,
            100,
            &mut pending_gop,
            false,
        ));
        assert!(step_res_scale_at_boundary(
            1920,
            1080,
            &mut dst_w,
            &mut dst_h,
            &mut active_pct,
            100,
            &mut pending_gop,
            true,
        ));
        assert_eq!((dst_w, dst_h, active_pct, pending_gop), (1920, 1080, 100, false));
    }

    #[test]
    fn test_conv_failure_clears_staged_flag_and_escalates_on_streak() {
        let mut wd = FreshnessWatchdog::new();
        wd.mark_valid_nv12();
        let mut staged = true;
        let mut streak = 0u32;
        let mut recoveries = 0u32;

        assert_eq!(
            record_conv_failure_step(&mut wd, &mut staged, &mut streak, &mut recoveries),
            (false, false)
        );
        assert!(!staged);
        assert_eq!(streak, 1);
        assert!(wd.has_valid_nv12_frame);

        staged = true;
        assert_eq!(
            record_conv_failure_step(&mut wd, &mut staged, &mut streak, &mut recoveries),
            (false, false)
        );
        assert!(!staged);
        assert_eq!(streak, 2);

        staged = true;
        assert_eq!(
            record_conv_failure_step(&mut wd, &mut staged, &mut streak, &mut recoveries),
            (true, false)
        );
        assert!(!staged);
        assert_eq!(streak, 0);
        assert_eq!(recoveries, 1);
        assert!(!wd.has_valid_nv12_frame);

        for _ in 0..3 {
            staged = true;
            let res = record_conv_failure_step(&mut wd, &mut staged, &mut streak, &mut recoveries);
            if streak == 0 {
                assert_eq!(res, (true, true));
            } else {
                assert_eq!(res, (false, false));
            }
        }
        assert_eq!(recoveries, 0);
    }
}