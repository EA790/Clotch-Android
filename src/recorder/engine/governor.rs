use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

static HYSTERESIS_GOVERNOR_ENABLED: AtomicBool = AtomicBool::new(true);
static ENV_GOVERNOR_DISABLED: OnceLock<bool> = OnceLock::new();

static RECORDER_PRESSURE_TIER: AtomicU8 = AtomicU8::new(0);
static GOVERNOR_CURRENT_RUNG: AtomicU8 = AtomicU8::new(0);
static GOVERNOR_LAST_REASON: AtomicU8 = AtomicU8::new(0);
static GOVERNOR_DROPS_MFT_STALL: AtomicU64 = AtomicU64::new(0);
static GOVERNOR_DROPS_GPU_SLOT: AtomicU64 = AtomicU64::new(0);
static GOVERNOR_DROPS_CAPTURE_TIMEOUT: AtomicU64 = AtomicU64::new(0);
static GOVERNOR_FORCED_IDR_COUNT: AtomicU64 = AtomicU64::new(0);

pub fn set_hysteresis_governor_enabled(enabled: bool) {
    HYSTERESIS_GOVERNOR_ENABLED.store(enabled, Ordering::Relaxed);
}

pub fn is_hysteresis_governor_enabled() -> bool {
    let env_disabled = *ENV_GOVERNOR_DISABLED.get_or_init(|| {
        std::env::var("CLOTCH_DISABLE_HYSTERESIS_GOVERNOR")
            .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
            .unwrap_or(false)
    });
    !env_disabled && HYSTERESIS_GOVERNOR_ENABLED.load(Ordering::Relaxed)
}

pub fn recorder_pressure_tier() -> u8 {
    RECORDER_PRESSURE_TIER.load(Ordering::Relaxed)
}

pub(crate) fn set_recorder_pressure_tier(tier: u8) {
    RECORDER_PRESSURE_TIER.store(tier.min(3), Ordering::Relaxed);
}

pub fn effective_hud_hz(base_hz: u32, tier: u8) -> u32 {
    if base_hz == 0 {
        return 0;
    }
    let scaled = match tier {
        0 => base_hz,
        1 => base_hz.saturating_mul(50) / 100,
        2 => base_hz.saturating_mul(25) / 100,
        _ => base_hz.saturating_mul(10) / 100,
    };
    scaled.max(1)
}

pub const LOAD_GOVERNOR_CPU_EMA_WINDOW_SECS: f64 = 2.0;
pub const LOAD_GOVERNOR_STAGE1_CPU_PCT: f64 = 80.0;
pub const LOAD_GOVERNOR_STAGE2_CPU_PCT: f64 = 90.0;
pub const LOAD_GOVERNOR_STAGE3_CPU_PCT: f64 = 96.0;
pub const LOAD_GOVERNOR_ESCALATE_HOLD_SECS: f64 = 3.0;
pub const LOAD_GOVERNOR_DEESCALATE_HOLD_SECS: f64 = 5.0;
pub const LOAD_GOVERNOR_MIN_AUTO_FPS: u32 = 30;
pub const MAX_ZEROCOPY_DOWNGRADES_PER_SESSION: u8 = 2;

pub const GOVERNOR_SLIDING_WINDOW_MS: u64 = 5_000;
pub const GOVERNOR_BUCKET_MS: u64 = 100;
const GOVERNOR_BUCKET_COUNT: usize = 50;
pub const GOVERNOR_MIN_STEP_DOWN_DWELL_MS: u64 = 5_000;
pub const GOVERNOR_BASE_STABLE_WINDOW_MS: u64 = 15_000;
pub const GOVERNOR_MAX_STABLE_WINDOW_MS: u64 = 120_000;
pub const GOVERNOR_PROBE_REGRESSION_WINDOW_MS: u64 = 5_000;
pub const GOVERNOR_FORCED_IDR_COOLDOWN_MS: u64 = 10_000;
pub const GOVERNOR_MIN_DROPS_TO_STEP_DOWN: u32 = 4;
pub const GOVERNOR_ENTER_DROP_RATIO: f64 = 0.08;
pub const GOVERNOR_EXIT_DROP_RATIO: f64 = 0.02;

pub(crate) static SESSION_ZEROCOPY_DOWNGRADES: AtomicU8 = AtomicU8::new(0);
pub(crate) static LAST_ZEROCOPY_GUARD_WARN_MS: AtomicU64 = AtomicU64::new(0);

pub fn compute_frame_wait_ms(tier: u8) -> u32 {
    match tier {
        0 => 2,
        1 => 4,
        2 => 8,
        _ => 16,
    }
}

pub fn should_allow_zerocopy_downgrade(tier: u8, session_downgrades: u8) -> bool {
    if tier >= 2 {
        return false;
    }
    session_downgrades < MAX_ZEROCOPY_DOWNGRADES_PER_SESSION
}

pub(crate) fn reset_session_zerocopy_downgrades() {
    SESSION_ZEROCOPY_DOWNGRADES.store(0, Ordering::Release);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum DropCause {
    MftNeedInputStall = 0,
    GpuSlotUnavailable = 1,
    CaptureTimeout = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum GovernorRung {
    Normal = 0,
    BitrateMinus15 = 1,
    BitrateMinus25 = 2,
    FrameDecimateHalf = 3,
    ResolutionScaleDown = 4,
}

impl GovernorRung {
    pub const fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Normal,
            1 => Self::BitrateMinus15,
            2 => Self::BitrateMinus25,
            3 => Self::FrameDecimateHalf,
            _ => Self::ResolutionScaleDown,
        }
    }

    pub const fn step_down(self) -> Self {
        match self {
            Self::Normal => Self::BitrateMinus15,
            Self::BitrateMinus15 => Self::BitrateMinus25,
            Self::BitrateMinus25 => Self::FrameDecimateHalf,
            Self::FrameDecimateHalf => Self::ResolutionScaleDown,
            Self::ResolutionScaleDown => Self::ResolutionScaleDown,
        }
    }

    pub const fn step_up(self) -> Self {
        match self {
            Self::Normal => Self::Normal,
            Self::BitrateMinus15 => Self::Normal,
            Self::BitrateMinus25 => Self::BitrateMinus15,
            Self::FrameDecimateHalf => Self::BitrateMinus25,
            Self::ResolutionScaleDown => Self::FrameDecimateHalf,
        }
    }

    pub const fn bitrate_scale_pct(self) -> u32 {
        match self {
            Self::Normal => 100,
            Self::BitrateMinus15 => 85,
            Self::BitrateMinus25 | Self::FrameDecimateHalf | Self::ResolutionScaleDown => 75,
        }
    }

    pub const fn decimation_factor(self) -> u32 {
        match self {
            Self::Normal | Self::BitrateMinus15 | Self::BitrateMinus25 => 1,
            Self::FrameDecimateHalf | Self::ResolutionScaleDown => 2,
        }
    }

    pub const fn resolution_scale_pct(self) -> u32 {
        match self {
            Self::ResolutionScaleDown => 75,
            _ => 100,
        }
    }

    pub const fn pressure_tier(self) -> u8 {
        match self {
            Self::Normal => 0,
            Self::BitrateMinus15 | Self::BitrateMinus25 => 1,
            Self::FrameDecimateHalf => 2,
            Self::ResolutionScaleDown => 3,
        }
    }
}

pub const fn scale_dimensions(width: u32, height: u32, pct: u32) -> (u32, u32) {
    let base_w = width & !1;
    let base_h = height & !1;
    let safe_w = if base_w < 64 { 64 } else { base_w };
    let safe_h = if base_h < 64 { 64 } else { base_h };
    if pct >= 100 {
        return (safe_w, safe_h);
    }
    let scaled_w = (((safe_w as u64) * (pct as u64)) / 100) as u32 & !1;
    let scaled_h = (((safe_h as u64) * (pct as u64)) / 100) as u32 & !1;
    (
        if scaled_w < 64 { 64 } else { scaled_w },
        if scaled_h < 64 { 64 } else { scaled_h },
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum TransitionReason {
    None = 0,
    MftNeedInputStall = 1,
    GpuSlotUnavailable = 2,
    CaptureTimeout = 3,
    RecoveryProbe = 4,
    ProbeRegression = 5,
    Reset = 6,
}

impl TransitionReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::MftNeedInputStall => "mft_need_input_stall",
            Self::GpuSlotUnavailable => "gpu_slot_unavailable",
            Self::CaptureTimeout => "capture_timeout",
            Self::RecoveryProbe => "recovery_probe",
            Self::ProbeRegression => "probe_regression",
            Self::Reset => "reset",
        }
    }

    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::MftNeedInputStall,
            2 => Self::GpuSlotUnavailable,
            3 => Self::CaptureTimeout,
            4 => Self::RecoveryProbe,
            5 => Self::ProbeRegression,
            6 => Self::Reset,
            _ => Self::None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GovernorDiagSnapshot {
    pub current_rung: GovernorRung,
    pub last_reason: TransitionReason,
    pub drops_mft_stall: u64,
    pub drops_gpu_slot: u64,
    pub drops_capture_timeout: u64,
    pub forced_idr_count: u64,
}

pub fn governor_diag_snapshot() -> GovernorDiagSnapshot {
    GovernorDiagSnapshot {
        current_rung: GovernorRung::from_u8(GOVERNOR_CURRENT_RUNG.load(Ordering::Relaxed)),
        last_reason: TransitionReason::from_u8(GOVERNOR_LAST_REASON.load(Ordering::Relaxed)),
        drops_mft_stall: GOVERNOR_DROPS_MFT_STALL.load(Ordering::Relaxed),
        drops_gpu_slot: GOVERNOR_DROPS_GPU_SLOT.load(Ordering::Relaxed),
        drops_capture_timeout: GOVERNOR_DROPS_CAPTURE_TIMEOUT.load(Ordering::Relaxed),
        forced_idr_count: GOVERNOR_FORCED_IDR_COUNT.load(Ordering::Relaxed),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GovernorAction {
    pub rung: GovernorRung,
    pub bitrate_scale_pct: u32,
    pub decimation_factor: u32,
    pub resolution_scale_pct: u32,
    pub request_forced_idr: bool,
    pub requires_gop_boundary: bool,
    pub reason: TransitionReason,
}

#[derive(Clone, Copy, Debug, Default)]
struct WindowBucket {
    bucket_id: u64,
    frames: u32,
    mft_drops: u32,
    gpu_drops: u32,
    timeout_drops: u32,
}

pub(crate) struct LoadGovernor {
    tier: u8,
    rung: GovernorRung,
    last_reason: TransitionReason,
    epoch: Instant,
    window_start: Instant,
    slow_frames_t1: u32,
    slow_frames_t2: u32,
    mft_drops_window: u64,
    clean_seconds: u32,
    cpu_ema_pct: f64,
    ema_initialized: bool,
    escalate_hold_secs: f64,
    deescalate_hold_secs: f64,
    window_load_sum: f64,
    window_load_samples: u32,
    buckets: [WindowBucket; GOVERNOR_BUCKET_COUNT],
    last_step_down_ms: u64,
    stable_since_ms: Option<u64>,
    current_stable_window_ms: u64,
    last_probe_up_ms: Option<u64>,
    last_forced_idr_ms: Option<u64>,
    publish_diag_atomics: bool,
}

impl LoadGovernor {
    pub(crate) fn new() -> Self {
        Self::new_with_config(true)
    }

    pub(crate) fn new_with_config(publish_diag_atomics: bool) -> Self {
        let now = Instant::now();
        Self {
            tier: 0,
            rung: GovernorRung::Normal,
            last_reason: TransitionReason::None,
            epoch: now,
            window_start: now,
            slow_frames_t1: 0,
            slow_frames_t2: 0,
            mft_drops_window: 0,
            clean_seconds: 0,
            cpu_ema_pct: 0.0,
            ema_initialized: false,
            escalate_hold_secs: 0.0,
            deescalate_hold_secs: 0.0,
            window_load_sum: 0.0,
            window_load_samples: 0,
            buckets: [WindowBucket::default(); GOVERNOR_BUCKET_COUNT],
            last_step_down_ms: 0,
            stable_since_ms: None,
            current_stable_window_ms: GOVERNOR_BASE_STABLE_WINDOW_MS,
            last_probe_up_ms: None,
            last_forced_idr_ms: None,
            publish_diag_atomics,
        }
    }

    pub(crate) fn reset(&mut self) {
        let now = Instant::now();
        self.tier = 0;
        self.rung = GovernorRung::Normal;
        self.last_reason = TransitionReason::Reset;
        self.epoch = now;
        self.window_start = now;
        self.slow_frames_t1 = 0;
        self.slow_frames_t2 = 0;
        self.mft_drops_window = 0;
        self.clean_seconds = 0;
        self.cpu_ema_pct = 0.0;
        self.ema_initialized = false;
        self.escalate_hold_secs = 0.0;
        self.deescalate_hold_secs = 0.0;
        self.window_load_sum = 0.0;
        self.window_load_samples = 0;
        self.buckets = [WindowBucket::default(); GOVERNOR_BUCKET_COUNT];
        self.last_step_down_ms = 0;
        self.stable_since_ms = None;
        self.current_stable_window_ms = GOVERNOR_BASE_STABLE_WINDOW_MS;
        self.last_probe_up_ms = None;
        self.last_forced_idr_ms = None;
        if self.publish_diag_atomics {
            set_recorder_pressure_tier(0);
            GOVERNOR_CURRENT_RUNG.store(GovernorRung::Normal as u8, Ordering::Relaxed);
            GOVERNOR_LAST_REASON.store(TransitionReason::Reset as u8, Ordering::Relaxed);
        }
    }

    pub(crate) fn tier(&self) -> u8 {
        self.tier
    }

    pub(crate) fn rung(&self) -> GovernorRung {
        self.rung
    }

    pub(crate) fn last_reason(&self) -> TransitionReason {
        self.last_reason
    }

    pub(crate) fn current_stable_window_ms(&self) -> u64 {
        self.current_stable_window_ms
    }

    pub(crate) fn record_drop_event_at(&mut self, cause: DropCause, count: u32, now_ms: u64) {
        if count == 0 {
            return;
        }
        let b_id = now_ms / GOVERNOR_BUCKET_MS;
        let idx = (b_id as usize) % GOVERNOR_BUCKET_COUNT;
        let slot = &mut self.buckets[idx];
        if slot.bucket_id != b_id {
            *slot = WindowBucket {
                bucket_id: b_id,
                ..WindowBucket::default()
            };
        }
        match cause {
            DropCause::MftNeedInputStall => {
                slot.mft_drops = slot.mft_drops.saturating_add(count);
                if self.publish_diag_atomics {
                    GOVERNOR_DROPS_MFT_STALL.fetch_add(count as u64, Ordering::Relaxed);
                }
            }
            DropCause::GpuSlotUnavailable => {
                slot.gpu_drops = slot.gpu_drops.saturating_add(count);
                if self.publish_diag_atomics {
                    GOVERNOR_DROPS_GPU_SLOT.fetch_add(count as u64, Ordering::Relaxed);
                }
            }
            DropCause::CaptureTimeout => {
                slot.timeout_drops = slot.timeout_drops.saturating_add(count);
                if self.publish_diag_atomics {
                    GOVERNOR_DROPS_CAPTURE_TIMEOUT.fetch_add(count as u64, Ordering::Relaxed);
                }
            }
        }
    }

    fn window_totals(&self, now_ms: u64) -> (u32, u32, u32, u32) {
        let cur_b = now_ms / GOVERNOR_BUCKET_MS;
        let min_b = cur_b.saturating_sub((GOVERNOR_BUCKET_COUNT as u64).saturating_sub(1));
        let mut frames = 0u32;
        let mut mft = 0u32;
        let mut gpu = 0u32;
        let mut timeout = 0u32;
        for b in &self.buckets {
            if b.bucket_id >= min_b && b.bucket_id <= cur_b {
                frames = frames.saturating_add(b.frames);
                mft = mft.saturating_add(b.mft_drops);
                gpu = gpu.saturating_add(b.gpu_drops);
                timeout = timeout.saturating_add(b.timeout_drops);
            }
        }
        (frames, mft, gpu, timeout)
    }

    pub(crate) fn record_frame_hysteresis_now(
        &mut self,
        mft_drops: u32,
        gpu_drops: u32,
        timeout_drops: u32,
    ) -> Option<GovernorAction> {
        let now_ms = self.epoch.elapsed().as_millis() as u64;
        self.record_frame_hysteresis_at(now_ms, mft_drops, gpu_drops, timeout_drops)
    }

    pub(crate) fn record_frame_hysteresis_at(
        &mut self,
        now_ms: u64,
        mft_drops: u32,
        gpu_drops: u32,
        timeout_drops: u32,
    ) -> Option<GovernorAction> {
        let b_id = now_ms / GOVERNOR_BUCKET_MS;
        let idx = (b_id as usize) % GOVERNOR_BUCKET_COUNT;
        let slot = &mut self.buckets[idx];
        if slot.bucket_id != b_id {
            *slot = WindowBucket {
                bucket_id: b_id,
                ..WindowBucket::default()
            };
        }
        slot.frames = slot.frames.saturating_add(1);
        if mft_drops > 0 {
            self.record_drop_event_at(DropCause::MftNeedInputStall, mft_drops, now_ms);
        }
        if gpu_drops > 0 {
            self.record_drop_event_at(DropCause::GpuSlotUnavailable, gpu_drops, now_ms);
        }
        if timeout_drops > 0 {
            self.record_drop_event_at(DropCause::CaptureTimeout, timeout_drops, now_ms);
        }

        let (frames, mft, gpu, timeout) = self.window_totals(now_ms);
        let total_drops = mft.saturating_add(gpu).saturating_add(timeout);
        let denom = frames.max(1) as f64;
        let drop_ratio = (total_drops as f64) / denom;

        let pressure_high =
            total_drops >= GOVERNOR_MIN_DROPS_TO_STEP_DOWN && drop_ratio >= GOVERNOR_ENTER_DROP_RATIO;
        let pressure_low = drop_ratio <= GOVERNOR_EXIT_DROP_RATIO && total_drops <= 1;

        if pressure_high {
            self.stable_since_ms = None;
            let mut probe_regressed = false;
            if let Some(probe_ms) = self.last_probe_up_ms {
                if now_ms.saturating_sub(probe_ms) <= GOVERNOR_PROBE_REGRESSION_WINDOW_MS {
                    self.current_stable_window_ms = self
                        .current_stable_window_ms
                        .saturating_mul(2)
                        .min(GOVERNOR_MAX_STABLE_WINDOW_MS);
                    self.last_probe_up_ms = None;
                    probe_regressed = true;
                } else {
                    self.last_probe_up_ms = None;
                }
            }

            let dwell_ok = now_ms.saturating_sub(self.last_step_down_ms)
                >= GOVERNOR_MIN_STEP_DOWN_DWELL_MS;
            let next_rung = self.rung.step_down();
            if (dwell_ok || probe_regressed) && next_rung != self.rung {
                let reason = if probe_regressed {
                    TransitionReason::ProbeRegression
                } else if mft >= gpu && mft >= timeout {
                    TransitionReason::MftNeedInputStall
                } else if gpu >= timeout {
                    TransitionReason::GpuSlotUnavailable
                } else {
                    TransitionReason::CaptureTimeout
                };
                self.last_step_down_ms = now_ms;
                return Some(self.apply_transition(next_rung, reason, now_ms));
            }
            return None;
        }

        if pressure_low && self.rung != GovernorRung::Normal {
            if let Some(probe_ms) = self.last_probe_up_ms {
                if now_ms.saturating_sub(probe_ms) > GOVERNOR_PROBE_REGRESSION_WINDOW_MS {
                    self.last_probe_up_ms = None;
                }
            }
            let start = match self.stable_since_ms {
                Some(s) => s,
                None => {
                    self.stable_since_ms = Some(now_ms);
                    now_ms
                }
            };
            if now_ms.saturating_sub(start) >= self.current_stable_window_ms {
                let next_rung = self.rung.step_up();
                self.stable_since_ms = Some(now_ms);
                self.last_probe_up_ms = Some(now_ms);
                if next_rung == GovernorRung::Normal {
                    self.current_stable_window_ms = GOVERNOR_BASE_STABLE_WINDOW_MS;
                }
                return Some(self.apply_transition(
                    next_rung,
                    TransitionReason::RecoveryProbe,
                    now_ms,
                ));
            }
        } else if !pressure_low {
            self.stable_since_ms = None;
        }

        None
    }

    fn apply_transition(
        &mut self,
        next_rung: GovernorRung,
        reason: TransitionReason,
        now_ms: u64,
    ) -> GovernorAction {
        let prev_res = self.rung.resolution_scale_pct();
        let next_res = next_rung.resolution_scale_pct();
        let codec_reconfig_required = prev_res != next_res;

        let request_forced_idr = if codec_reconfig_required {
            let cooldown_ok = self.last_forced_idr_ms.map_or(true, |prev| {
                now_ms.saturating_sub(prev) >= GOVERNOR_FORCED_IDR_COOLDOWN_MS
            });
            if cooldown_ok {
                self.last_forced_idr_ms = Some(now_ms);
                if self.publish_diag_atomics {
                    GOVERNOR_FORCED_IDR_COUNT.fetch_add(1, Ordering::Relaxed);
                }
                true
            } else {
                false
            }
        } else {
            false
        };

        self.rung = next_rung;
        self.tier = next_rung.pressure_tier();
        self.last_reason = reason;

        if self.publish_diag_atomics {
            set_recorder_pressure_tier(self.tier);
            GOVERNOR_CURRENT_RUNG.store(next_rung as u8, Ordering::Relaxed);
            GOVERNOR_LAST_REASON.store(reason as u8, Ordering::Relaxed);
        }

        GovernorAction {
            rung: next_rung,
            bitrate_scale_pct: next_rung.bitrate_scale_pct(),
            decimation_factor: next_rung.decimation_factor(),
            resolution_scale_pct: next_res,
            request_forced_idr,
            requires_gop_boundary: codec_reconfig_required,
            reason,
        }
    }

    fn target_tier_for_cpu(ema_pct: f64) -> u8 {
        if ema_pct > LOAD_GOVERNOR_STAGE3_CPU_PCT {
            3
        } else if ema_pct > LOAD_GOVERNOR_STAGE2_CPU_PCT {
            2
        } else if ema_pct > LOAD_GOVERNOR_STAGE1_CPU_PCT {
            1
        } else {
            0
        }
    }

    pub(crate) fn record_cpu_sample(&mut self, cpu_pct: f64, dt_secs: f64) -> Option<u8> {
        let clamped_cpu = cpu_pct.clamp(0.0, 100.0);
        let safe_dt = dt_secs.max(0.0);
        if !self.ema_initialized {
            self.cpu_ema_pct = clamped_cpu;
            self.ema_initialized = true;
        } else if safe_dt > 0.0 {
            let alpha = 1.0 - (-safe_dt / LOAD_GOVERNOR_CPU_EMA_WINDOW_SECS).exp();
            self.cpu_ema_pct = self.cpu_ema_pct + alpha * (clamped_cpu - self.cpu_ema_pct);
        }
        let target = Self::target_tier_for_cpu(self.cpu_ema_pct);
        let prev_tier = self.tier;
        if target > self.tier {
            self.escalate_hold_secs += safe_dt;
            self.deescalate_hold_secs = 0.0;
            if self.escalate_hold_secs >= LOAD_GOVERNOR_ESCALATE_HOLD_SECS {
                self.tier = self.tier.saturating_add(1).min(target).min(3);
                self.escalate_hold_secs = 0.0;
            }
        } else if target < self.tier {
            self.deescalate_hold_secs += safe_dt;
            self.escalate_hold_secs = 0.0;
            if self.deescalate_hold_secs >= LOAD_GOVERNOR_DEESCALATE_HOLD_SECS {
                self.tier = self.tier.saturating_sub(1).max(target);
                self.deescalate_hold_secs = 0.0;
            }
        } else {
            self.escalate_hold_secs = 0.0;
            self.deescalate_hold_secs = 0.0;
        }
        if self.tier != prev_tier {
            if self.publish_diag_atomics {
                set_recorder_pressure_tier(self.tier);
            }
            Some(self.tier)
        } else {
            None
        }
    }

    pub(crate) fn cadence_fps(&self, base_fps: u32) -> u32 {
        let safe_base = base_fps.max(1);
        let decim = self.rung.decimation_factor().max(if self.tier >= 3 { 2 } else { 1 });
        (safe_base / decim).max(LOAD_GOVERNOR_MIN_AUTO_FPS.min(safe_base))
    }

    pub(crate) fn record_frame(
        &mut self,
        encode_ms: f64,
        budget_ms: f64,
        mft_drops: u64,
    ) -> Option<u8> {
        let safe_budget = budget_ms.max(4.0);
        if encode_ms > safe_budget * 0.85 {
            self.slow_frames_t1 = self.slow_frames_t1.saturating_add(1);
        }
        if encode_ms > safe_budget * 1.35 {
            self.slow_frames_t2 = self.slow_frames_t2.saturating_add(1);
        }
        self.mft_drops_window = self.mft_drops_window.saturating_add(mft_drops);
        let load_pct =
            ((encode_ms / safe_budget) * 100.0 + (mft_drops as f64) * 15.0).clamp(0.0, 100.0);
        self.window_load_sum += load_pct;
        self.window_load_samples = self.window_load_samples.saturating_add(1);

        let elapsed = self.window_start.elapsed();
        if elapsed < std::time::Duration::from_secs(1) {
            return None;
        }
        let dt_secs = elapsed.as_secs_f64();
        self.window_start = Instant::now();

        let avg_load = if self.window_load_samples > 0 {
            self.window_load_sum / (self.window_load_samples as f64)
        } else {
            0.0
        };
        self.window_load_sum = 0.0;
        self.window_load_samples = 0;

        self.slow_frames_t1 = 0;
        self.slow_frames_t2 = 0;
        self.mft_drops_window = 0;
        self.record_cpu_sample(avg_load, dt_secs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_isolated_burst_of_three_drops_causes_no_transition() {
        let mut gov = LoadGovernor::new_with_config(false);
        let mut transitions = 0usize;
        for frame in 0..600u64 {
            let now_ms = (frame * 1000) / 60;
            let drop = if frame == 300 || frame == 301 || frame == 302 {
                1
            } else {
                0
            };
            if gov.record_frame_hysteresis_at(now_ms, drop, 0, 0).is_some() {
                transitions += 1;
            }
        }
        assert_eq!(transitions, 0);
        assert_eq!(gov.rung(), GovernorRung::Normal);
    }

    #[test]
    fn test_sustained_twenty_percent_drops_one_step_per_5s_dwell() {
        let mut gov = LoadGovernor::new_with_config(false);
        let mut step_times: Vec<(u64, GovernorRung)> = Vec::new();
        for frame in 0..1500u64 {
            let now_ms = (frame * 1000) / 60;
            let drop = if frame % 5 == 0 { 1 } else { 0 };
            if let Some(action) = gov.record_frame_hysteresis_at(now_ms, drop, 0, 0) {
                step_times.push((now_ms, action.rung));
            }
        }
        assert_eq!(step_times.len(), 4);
        assert_eq!(step_times[0].1, GovernorRung::BitrateMinus15);
        assert_eq!(step_times[1].1, GovernorRung::BitrateMinus25);
        assert_eq!(step_times[2].1, GovernorRung::FrameDecimateHalf);
        assert_eq!(step_times[3].1, GovernorRung::ResolutionScaleDown);
        for pair in step_times.windows(2) {
            let delta = pair[1].0.saturating_sub(pair[0].0);
            assert!(delta >= GOVERNOR_MIN_STEP_DOWN_DWELL_MS, "dwell violated: {delta}ms");
        }
    }

    #[test]
    fn test_noisy_but_stable_trace_no_oscillation_in_60s() {
        let mut gov = LoadGovernor::new_with_config(false);
        let mut transitions = 0usize;
        for frame in 0..3600u64 {
            let now_ms = (frame * 1000) / 60;
            let drop = if frame % 25 == 0 { 1 } else { 0 };
            if gov.record_frame_hysteresis_at(now_ms, drop, 0, 0).is_some() {
                transitions += 1;
            }
        }
        assert!(transitions <= 2, "expected <= 2 transitions in 60s, got {transitions}");
    }

    #[test]
    fn test_zero_forced_idr_on_bitrate_and_decimation_rungs() {
        let mut gov = LoadGovernor::new_with_config(false);
        let mut forced_idrs_rungs_ab = 0usize;
        let mut saw_rung3 = false;
        for frame in 0..1000u64 {
            let now_ms = (frame * 1000) / 60;
            let drop = if frame % 5 == 0 { 1 } else { 0 };
            if let Some(action) = gov.record_frame_hysteresis_at(now_ms, drop, 0, 0) {
                if action.rung <= GovernorRung::FrameDecimateHalf && action.request_forced_idr {
                    forced_idrs_rungs_ab += 1;
                }
                if action.rung == GovernorRung::FrameDecimateHalf {
                    saw_rung3 = true;
                    break;
                }
            }
        }
        assert!(saw_rung3);
        assert_eq!(forced_idrs_rungs_ab, 0);
        assert_eq!(gov.cadence_fps(60), 30);
    }

    #[test]
    fn test_full_recovery_to_rung_zero_and_probe_regression_doubling() {
        let mut gov = LoadGovernor::new_with_config(false);
        let mut now_ms = 0u64;
        for frame in 0..1500u64 {
            now_ms = (frame * 1000) / 60;
            let drop = if frame % 5 == 0 { 1 } else { 0 };
            let _ = gov.record_frame_hysteresis_at(now_ms, drop, 0, 0);
        }
        assert_eq!(gov.rung(), GovernorRung::ResolutionScaleDown);

        let mut probed_up_once = false;
        let start_recover = now_ms;
        for step in 1..=1500u64 {
            now_ms = start_recover + (step * 1000) / 60;
            if let Some(action) = gov.record_frame_hysteresis_at(now_ms, 0, 0, 0) {
                if action.rung == GovernorRung::FrameDecimateHalf {
                    probed_up_once = true;
                    break;
                }
            }
        }
        assert!(probed_up_once);

        let regress_start = now_ms;
        let mut regressed = false;
        for step in 1..=120u64 {
            now_ms = regress_start + (step * 1000) / 60;
            let drop = if step % 3 == 0 { 1 } else { 0 };
            if let Some(action) = gov.record_frame_hysteresis_at(now_ms, drop, 0, 0) {
                if action.reason == TransitionReason::ProbeRegression {
                    regressed = true;
                    break;
                }
            }
        }
        assert!(regressed);
        assert_eq!(gov.current_stable_window_ms(), 30_000);

        let clean_start = now_ms;
        for step in 1..=9000u64 {
            now_ms = clean_start + (step * 1000) / 60;
            let _ = gov.record_frame_hysteresis_at(now_ms, 0, 0, 0);
            if gov.rung() == GovernorRung::Normal {
                break;
            }
        }
        assert_eq!(gov.rung(), GovernorRung::Normal);
        assert_eq!(gov.current_stable_window_ms(), GOVERNOR_BASE_STABLE_WINDOW_MS);
    }

    #[test]
    fn test_scale_dimensions_evens_and_restores_100() {
        assert_eq!(scale_dimensions(1920, 1080, 75), (1440, 810));
        assert_eq!(scale_dimensions(2560, 1440, 75), (1920, 1080));
        assert_eq!(scale_dimensions(1920, 1080, 100), (1920, 1080));
        assert_eq!(scale_dimensions(101, 79, 75), (74, 64));
        assert_eq!(scale_dimensions(32, 32, 75), (64, 64));
    }
}