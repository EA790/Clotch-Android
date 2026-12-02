use super::super::{record_stem_failure_reason, ProcessLoopbackError};
use super::ProcessLoopbackCapture;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

pub const MAX_POLICY_ENTRIES: usize = 256;
pub const PERMANENT_BASE_SECS: u64 = 60;
pub const PERMANENT_CAP_SECS: u64 = 900;
pub const TRANSIENT_BASE_SECS: u64 = 2;
pub const TRANSIENT_CAP_SECS: u64 = 60;
pub const TRANSIENT_MAX_ATTEMPTS: u32 = 6;

static LOOPBACK_POLICY_ENABLED: AtomicBool = AtomicBool::new(true);
static ENV_KILL_SWITCH_DISABLED: OnceLock<bool> = OnceLock::new();
static GLOBAL_POLICY: OnceLock<LoopbackActivationPolicy> = OnceLock::new();

pub fn set_loopback_policy_enabled(enabled: bool) {
    LOOPBACK_POLICY_ENABLED.store(enabled, Ordering::Relaxed);
}

pub fn is_loopback_policy_enabled() -> bool {
    let env_disabled = *ENV_KILL_SWITCH_DISABLED.get_or_init(|| {
        std::env::var("CLOTCH_DISABLE_LOOPBACK_POLICY")
            .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
            .unwrap_or(false)
    });
    !env_disabled && LOOPBACK_POLICY_ENABLED.load(Ordering::Relaxed)
}

pub fn global_loopback_policy() -> &'static LoopbackActivationPolicy {
    GLOBAL_POLICY.get_or_init(LoopbackActivationPolicy::new)
}

pub trait PolicyClock: Send + Sync {
    fn now_ms(&self) -> u64;
}

pub struct SystemMonotonicClock {
    epoch: Instant,
}

impl SystemMonotonicClock {
    pub fn new() -> Self {
        Self {
            epoch: Instant::now(),
        }
    }
}

impl Default for SystemMonotonicClock {
    fn default() -> Self {
        Self::new()
    }
}

impl PolicyClock for SystemMonotonicClock {
    fn now_ms(&self) -> u64 {
        Instant::now()
            .saturating_duration_since(self.epoch)
            .as_millis() as u64
    }
}

pub struct FakeClock {
    now_ms: AtomicU64,
}

impl FakeClock {
    pub fn new(initial_ms: u64) -> Self {
        Self {
            now_ms: AtomicU64::new(initial_ms),
        }
    }

    pub fn advance(&self, delta: Duration) {
        self.now_ms
            .fetch_add(delta.as_millis() as u64, Ordering::SeqCst);
    }

    pub fn set_ms(&self, ms: u64) {
        self.now_ms.store(ms, Ordering::SeqCst);
    }
}

impl PolicyClock for FakeClock {
    fn now_ms(&self) -> u64 {
        self.now_ms.load(Ordering::SeqCst)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ProcessKey {
    pub exe_name_lower: String,
    pub process_creation_time: u64,
}

impl ProcessKey {
    pub fn new(exe_name: &str, process_creation_time: u64) -> Self {
        Self {
            exe_name_lower: exe_name.to_ascii_lowercase(),
            process_creation_time,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ActivationErrorClass {
    Permanent,
    Transient,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IsolationUnavailableInfo {
    pub exe_name_lower: String,
    pub process_creation_time: u64,
    pub isolation_unavailable: bool,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailureOutcome {
    pub effective_class: ActivationErrorClass,
    pub delay: Duration,
    pub next_retry_at_ms: u64,
    pub should_log: bool,
    pub newly_marked_unavailable: bool,
}

#[derive(Clone, Debug)]
struct BackoffEntry {
    transient_failures: u32,
    permanent_failures: u32,
    escalated_permanent: bool,
    next_retry_at_ms: u64,
    last_updated_ms: u64,
    last_logged_window_until_ms: Option<u64>,
    last_logged_class: Option<ActivationErrorClass>,
    isolation_unavailable: bool,
    last_reason: String,
}

struct PolicyState {
    entries: HashMap<ProcessKey, BackoffEntry>,
    pid_keys: HashMap<u32, ProcessKey>,
    jitter_counter: u64,
}

pub struct LoopbackActivationPolicy {
    clock: Arc<dyn PolicyClock>,
    state: Mutex<PolicyState>,
    jitter_enabled: bool,
}

impl Default for LoopbackActivationPolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl LoopbackActivationPolicy {
    pub fn new() -> Self {
        Self::with_clock(Arc::new(SystemMonotonicClock::new()))
    }

    pub fn with_clock(clock: Arc<dyn PolicyClock>) -> Self {
        Self::with_clock_and_jitter(clock, true)
    }

    pub fn with_clock_and_jitter(clock: Arc<dyn PolicyClock>, jitter_enabled: bool) -> Self {
        Self {
            clock,
            state: Mutex::new(PolicyState {
                entries: HashMap::with_capacity(64),
                pid_keys: HashMap::with_capacity(64),
                jitter_counter: 0x9E37_79B9_7F4A_7C15,
            }),
            jitter_enabled,
        }
    }

    pub fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    pub fn should_attempt(&self, key: &ProcessKey, now_ms: u64) -> bool {
        let guard = self.state.lock();
        match guard.entries.get(key) {
            Some(entry) => now_ms >= entry.next_retry_at_ms,
            None => true,
        }
    }

    pub fn should_attempt_now(&self, key: &ProcessKey) -> bool {
        self.should_attempt(key, self.clock.now_ms())
    }

    pub fn should_attempt_for_pid(&self, pid: u32, exe_hint: &str) -> bool {
        let now_ms = self.clock.now_ms();
        let guard = self.state.lock();
        let Some(key) = guard.pid_keys.get(&pid) else {
            return true;
        };
        if !exe_hint.is_empty() && !key.exe_name_lower.eq_ignore_ascii_case(exe_hint) {
            return true;
        }
        match guard.entries.get(key) {
            Some(entry) => now_ms >= entry.next_retry_at_ms,
            None => true,
        }
    }

    pub fn register_pid_key(&self, pid: u32, key: ProcessKey) {
        let mut guard = self.state.lock();
        if guard.pid_keys.len() >= MAX_POLICY_ENTRIES && !guard.pid_keys.contains_key(&pid) {
            if let Some(evict_pid) = guard.pid_keys.keys().next().copied() {
                guard.pid_keys.remove(&evict_pid);
            }
        }
        guard.pid_keys.insert(pid, key);
    }

    pub fn key_for_pid(&self, pid: u32, exe_hint: &str) -> ProcessKey {
        let guard = self.state.lock();
        if let Some(key) = guard.pid_keys.get(&pid) {
            if exe_hint.is_empty() || key.exe_name_lower.eq_ignore_ascii_case(exe_hint) {
                return key.clone();
            }
        }
        ProcessKey::new(exe_hint, 0)
    }

    pub fn record_failure(
        &self,
        key: &ProcessKey,
        class: ActivationErrorClass,
        reason: &str,
    ) -> FailureOutcome {
        let now_ms = self.clock.now_ms();
        self.record_failure_at(key, class, reason, now_ms)
    }

    pub fn record_failure_at(
        &self,
        key: &ProcessKey,
        class: ActivationErrorClass,
        reason: &str,
        now_ms: u64,
    ) -> FailureOutcome {
        let mut guard = self.state.lock();
        if !guard.entries.contains_key(key) && guard.entries.len() >= MAX_POLICY_ENTRIES {
            Self::evict_one_locked(&mut guard.entries, now_ms);
        }

        let seed_mix = Self::next_jitter_bits(&mut guard.jitter_counter, key);
        let jitter_enabled = self.jitter_enabled;

        let entry = guard
            .entries
            .entry(key.clone())
            .or_insert_with(|| BackoffEntry {
                transient_failures: 0,
                permanent_failures: 0,
                escalated_permanent: false,
                next_retry_at_ms: 0,
                last_updated_ms: now_ms,
                last_logged_window_until_ms: None,
                last_logged_class: None,
                isolation_unavailable: false,
                last_reason: String::new(),
            });

        let in_same_window = entry
            .last_logged_window_until_ms
            .is_some_and(|until| now_ms < until);

        let (effective_class, base_secs) = match class {
            ActivationErrorClass::Permanent => {
                entry.escalated_permanent = true;
                entry.permanent_failures = entry.permanent_failures.saturating_add(1);
                let shift = entry.permanent_failures.saturating_sub(1).min(10);
                let raw = PERMANENT_BASE_SECS.saturating_mul(1u64 << shift);
                (ActivationErrorClass::Permanent, raw.min(PERMANENT_CAP_SECS))
            }
            ActivationErrorClass::Transient => {
                if entry.escalated_permanent {
                    entry.permanent_failures = entry.permanent_failures.saturating_add(1);
                    let shift = entry.permanent_failures.saturating_sub(1).min(10);
                    let raw = PERMANENT_BASE_SECS.saturating_mul(1u64 << shift);
                    (ActivationErrorClass::Permanent, raw.min(PERMANENT_CAP_SECS))
                } else {
                    entry.transient_failures = entry.transient_failures.saturating_add(1);
                    if entry.transient_failures >= TRANSIENT_MAX_ATTEMPTS {
                        entry.escalated_permanent = true;
                        entry.permanent_failures = 1;
                        (ActivationErrorClass::Permanent, PERMANENT_BASE_SECS)
                    } else {
                        let shift = entry.transient_failures.saturating_sub(1).min(10);
                        let raw = TRANSIENT_BASE_SECS.saturating_mul(1u64 << shift);
                        (ActivationErrorClass::Transient, raw.min(TRANSIENT_CAP_SECS))
                    }
                }
            }
        };

        let delay = Self::apply_jitter(base_secs, seed_mix, jitter_enabled);
        let delay_ms = delay.as_millis() as u64;
        let next_retry_at_ms = now_ms.saturating_add(delay_ms);

        let same_class_logged = entry.last_logged_class == Some(effective_class);
        let should_log = !(in_same_window && same_class_logged);
        if should_log {
            entry.last_logged_window_until_ms = Some(next_retry_at_ms);
            entry.last_logged_class = Some(effective_class);
        }

        entry.next_retry_at_ms = next_retry_at_ms;
        entry.last_updated_ms = now_ms;
        entry.last_reason.clear();
        entry.last_reason.push_str(reason);

        let newly_marked_unavailable =
            effective_class == ActivationErrorClass::Permanent && !entry.isolation_unavailable;
        if newly_marked_unavailable {
            entry.isolation_unavailable = true;
        }

        FailureOutcome {
            effective_class,
            delay,
            next_retry_at_ms,
            should_log,
            newly_marked_unavailable,
        }
    }

    pub fn record_success(&self, key: &ProcessKey) {
        let mut guard = self.state.lock();
        guard.entries.remove(key);
    }

    pub fn on_process_exit(&self, key: &ProcessKey) {
        let mut guard = self.state.lock();
        guard.entries.remove(key);
        guard.pid_keys.retain(|_, v| v != key);
    }

    pub fn on_pid_exit(&self, pid: u32) {
        let mut guard = self.state.lock();
        if let Some(key) = guard.pid_keys.remove(&pid) {
            guard.entries.remove(&key);
        }
    }

    pub fn is_isolation_unavailable(&self, key: &ProcessKey) -> bool {
        let guard = self.state.lock();
        guard
            .entries
            .get(key)
            .is_some_and(|e| e.isolation_unavailable)
    }

    pub fn isolation_unavailable_sessions(&self) -> Vec<IsolationUnavailableInfo> {
        let guard = self.state.lock();
        guard
            .entries
            .iter()
            .filter(|(_, e)| e.isolation_unavailable)
            .map(|(k, e)| IsolationUnavailableInfo {
                exe_name_lower: k.exe_name_lower.clone(),
                process_creation_time: k.process_creation_time,
                isolation_unavailable: true,
                reason: e.last_reason.clone(),
            })
            .collect()
    }

    pub fn len(&self) -> usize {
        self.state.lock().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.state.lock().entries.is_empty()
    }

    pub fn contains_key(&self, key: &ProcessKey) -> bool {
        self.state.lock().entries.contains_key(key)
    }

    fn evict_one_locked(entries: &mut HashMap<ProcessKey, BackoffEntry>, now_ms: u64) {
        let oldest_expired = entries
            .iter()
            .filter(|(_, e)| e.next_retry_at_ms <= now_ms)
            .min_by_key(|(_, e)| (e.next_retry_at_ms, e.last_updated_ms))
            .map(|(k, _)| k.clone());

        if let Some(k) = oldest_expired {
            entries.remove(&k);
            return;
        }

        let oldest_any = entries
            .iter()
            .min_by_key(|(_, e)| (e.last_updated_ms, e.next_retry_at_ms))
            .map(|(k, _)| k.clone());

        if let Some(k) = oldest_any {
            entries.remove(&k);
        }
    }

    fn next_jitter_bits(counter: &mut u64, key: &ProcessKey) -> u64 {
        let mut x = *counter ^ key.process_creation_time;
        for &b in key.exe_name_lower.as_bytes() {
            x = x.wrapping_mul(0x100_0000_01B3).wrapping_add(b as u64);
        }
        *counter = counter.wrapping_add(0x9E37_79B9_7F4A_7C15);
        x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        x ^ (x >> 31)
    }

    fn apply_jitter(base_secs: u64, bits: u64, jitter_enabled: bool) -> Duration {
        let base_ms = base_secs.saturating_mul(1000);
        if !jitter_enabled || base_ms < 10 {
            return Duration::from_millis(base_ms);
        }
        let range = base_ms / 10;
        let span = range.saturating_mul(2).saturating_add(1);
        let offset = (bits % span) as i64 - (range as i64);
        let final_ms = (base_ms as i64 + offset).max(1) as u64;
        Duration::from_millis(final_ms)
    }
}

pub fn classify_error_message(msg: &str) -> ActivationErrorClass {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("0x80070005")
        || lower.contains("e_accessdenied")
        || lower.contains("access denied")
        || lower.contains("access_denied")
        || lower.contains("0x80004001")
        || lower.contains("0x80004002")
        || lower.contains("0x80070032")
        || lower.contains("0x88890008")
        || lower.contains("unsupported")
        || lower.contains("blocked")
        || lower.contains("protected")
        || lower.contains("protection")
        || lower.contains("getprocaddress")
    {
        return ActivationErrorClass::Permanent;
    }
    ActivationErrorClass::Transient
}

pub fn classify_loopback_error(err: &ProcessLoopbackError) -> ActivationErrorClass {
    match err {
        ProcessLoopbackError::UnsupportedPlatform
        | ProcessLoopbackError::UnsupportedWindowsBuild(_)
        | ProcessLoopbackError::InvalidTargetPid => ActivationErrorClass::Permanent,
        ProcessLoopbackError::ActivationFailed(msg) => classify_error_message(msg),
    }
}

#[cfg(windows)]
pub fn query_process_creation_time(pid: u32) -> u64 {
    if pid == 0 {
        return 0;
    }
    unsafe {
        let Ok(handle) = windows::Win32::System::Threading::OpenProcess(
            windows::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            pid,
        ) else {
            return 0;
        };
        let mut creation = windows::Win32::Foundation::FILETIME::default();
        let mut exit = windows::Win32::Foundation::FILETIME::default();
        let mut kernel = windows::Win32::Foundation::FILETIME::default();
        let mut user = windows::Win32::Foundation::FILETIME::default();
        let ok = windows::Win32::System::Threading::GetProcessTimes(
            handle,
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
        .is_ok();
        let _ = windows::Win32::Foundation::CloseHandle(handle);
        if ok {
            ((creation.dwHighDateTime as u64) << 32) | (creation.dwLowDateTime as u64)
        } else {
            0
        }
    }
}

#[cfg(not(windows))]
pub fn query_process_creation_time(_pid: u32) -> u64 {
    0
}

pub fn isolation_unavailable_sessions() -> Vec<IsolationUnavailableInfo> {
    global_loopback_policy().isolation_unavailable_sessions()
}

pub(crate) fn poll_pending_activation_with_policy(
    pending_activations: &mut HashMap<
        u32,
        std::sync::mpsc::Receiver<Result<ProcessLoopbackCapture, ProcessLoopbackError>>,
    >,
    failed_pids: &mut HashMap<u32, Instant>,
    rpid: u32,
    exe_hint: &str,
    _now: Instant,
) -> Option<ProcessLoopbackCapture> {
    let policy = global_loopback_policy();
    if let Some(rx) = pending_activations.get(&rpid) {
        match rx.try_recv() {
            Ok(Ok(cap)) => {
                pending_activations.remove(&rpid);
                failed_pids.remove(&rpid);
                let key = policy.key_for_pid(rpid, exe_hint);
                policy.record_success(&key);
                crate::recorder::diag::log_line(
                    "AUDIO_STEMS",
                    &format!("activated process loopback pid={rpid} exe={exe_hint}"),
                );
                return Some(cap);
            }
            Ok(Err(err)) => {
                pending_activations.remove(&rpid);
                let key = policy.key_for_pid(rpid, exe_hint);
                let class = classify_loopback_error(&err);
                let reason = err.to_string();
                let outcome = policy.record_failure(&key, class, &reason);
                if outcome.should_log {
                    crate::recorder::diag::log_line(
                        "AUDIO_STEMS_WARN",
                        &format!(
                            "process loopback activation failed pid={rpid} exe={} class={:?} retry_in_ms={} isolation_unavailable={} err={reason}",
                            key.exe_name_lower,
                            outcome.effective_class,
                            outcome.delay.as_millis(),
                            policy.is_isolation_unavailable(&key),
                        ),
                    );
                }
                if outcome.newly_marked_unavailable {
                    record_stem_failure_reason(Some(format!(
                        "isolation_unavailable: {} ({reason})",
                        key.exe_name_lower
                    )));
                }
                return None;
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                pending_activations.remove(&rpid);
                let key = policy.key_for_pid(rpid, exe_hint);
                let reason = "activation worker disconnected";
                let outcome = policy.record_failure(&key, ActivationErrorClass::Transient, reason);
                if outcome.should_log {
                    crate::recorder::diag::log_line(
                        "AUDIO_STEMS_WARN",
                        &format!(
                            "process loopback activation disconnected pid={rpid} exe={} class={:?} retry_in_ms={}",
                            key.exe_name_lower,
                            outcome.effective_class,
                            outcome.delay.as_millis(),
                        ),
                    );
                }
                return None;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                return None;
            }
        }
    }

    if !policy.should_attempt_for_pid(rpid, exe_hint) {
        return None;
    }

    let (tx, rx) = std::sync::mpsc::channel();
    pending_activations.insert(rpid, rx);
    let exe_owned = exe_hint.to_string();
    let _ = std::thread::Builder::new()
        .name("clotch-audio-loopback".into())
        .spawn(move || {
        let creation_time = query_process_creation_time(rpid);
        let key = ProcessKey::new(&exe_owned, creation_time);
        global_loopback_policy().register_pid_key(rpid, key);
        let _ = tx.send(ProcessLoopbackCapture::new_include_tree(rpid));
    });
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_permanent_backoff_ladder_deterministic() {
        let clock = Arc::new(FakeClock::new(1_000));
        let policy = LoopbackActivationPolicy::with_clock_and_jitter(clock.clone(), false);
        let key = ProcessKey::new("VALORANT-Win64-Shipping.exe", 999_001);

        let expected_secs = [60u64, 120, 240, 480, 900, 900];
        for (idx, &secs) in expected_secs.iter().enumerate() {
            assert!(policy.should_attempt_now(&key));
            let out = policy.record_failure(
                &key,
                ActivationErrorClass::Permanent,
                "HRESULT 0x80070005 E_ACCESSDENIED",
            );
            assert_eq!(out.effective_class, ActivationErrorClass::Permanent);
            assert_eq!(out.delay, Duration::from_secs(secs));
            assert!(out.should_log);
            assert_eq!(out.newly_marked_unavailable, idx == 0);
            assert!(policy.is_isolation_unavailable(&key));

            assert!(!policy.should_attempt_now(&key));
            clock.advance(Duration::from_secs(secs) - Duration::from_millis(1));
            assert!(!policy.should_attempt_now(&key));
            clock.advance(Duration::from_millis(1));
            assert!(policy.should_attempt_now(&key));
        }
    }

    #[test]
    fn test_transient_backoff_ladder_and_escalation_to_permanent() {
        let clock = Arc::new(FakeClock::new(0));
        let policy = LoopbackActivationPolicy::with_clock_and_jitter(clock.clone(), false);
        let key = ProcessKey::new("cs2.exe", 555_001);

        let expected_transient = [2u64, 4, 8, 16, 32];
        for &secs in &expected_transient {
            assert!(policy.should_attempt_now(&key));
            let out = policy.record_failure(&key, ActivationErrorClass::Transient, "device busy");
            assert_eq!(out.effective_class, ActivationErrorClass::Transient);
            assert_eq!(out.delay, Duration::from_secs(secs));
            assert!(!out.newly_marked_unavailable);
            assert!(!policy.is_isolation_unavailable(&key));
            clock.advance(out.delay);
        }

        let escalated = policy.record_failure(&key, ActivationErrorClass::Transient, "device busy");
        assert_eq!(escalated.effective_class, ActivationErrorClass::Permanent);
        assert_eq!(escalated.delay, Duration::from_secs(60));
        assert!(escalated.newly_marked_unavailable);
        assert!(policy.is_isolation_unavailable(&key));
        clock.advance(escalated.delay);

        let next_perm = policy.record_failure(&key, ActivationErrorClass::Transient, "device busy");
        assert_eq!(next_perm.effective_class, ActivationErrorClass::Permanent);
        assert_eq!(next_perm.delay, Duration::from_secs(120));
        assert!(!next_perm.newly_marked_unavailable);
    }

    #[test]
    fn test_jitter_bounds_within_plus_minus_ten_percent() {
        let clock = Arc::new(FakeClock::new(0));
        let policy = LoopbackActivationPolicy::with_clock_and_jitter(clock.clone(), true);
        let mut distinct_delays = std::collections::HashSet::new();

        for i in 0..200u64 {
            let key = ProcessKey::new(&format!("game_{i}.exe"), 10_000 + i);
            let out = policy.record_failure(&key, ActivationErrorClass::Permanent, "0x80070005");
            let ms = out.delay.as_millis() as u64;
            assert!((54_000..=66_000).contains(&ms), "permanent jitter out of bounds: {ms}");
            distinct_delays.insert(ms);
        }
        assert!(distinct_delays.len() > 10);

        for i in 0..100u64 {
            let key = ProcessKey::new(&format!("transient_{i}.exe"), 20_000 + i);
            let out = policy.record_failure(&key, ActivationErrorClass::Transient, "timeout");
            let ms = out.delay.as_millis() as u64;
            assert!((1_800..=2_200).contains(&ms), "transient jitter out of bounds: {ms}");
        }
    }

    #[test]
    fn test_pid_reuse_isolation() {
        let clock = Arc::new(FakeClock::new(10_000));
        let policy = LoopbackActivationPolicy::with_clock_and_jitter(clock.clone(), false);

        let protected = ProcessKey::new("VALORANT-Win64-Shipping.exe", 111_111);
        policy.register_pid_key(4242, protected.clone());
        let _ = policy.record_failure(&protected, ActivationErrorClass::Permanent, "0x80070005");
        assert!(!policy.should_attempt_now(&protected));
        assert!(!policy.should_attempt_for_pid(4242, "valorant-win64-shipping.exe"));

        let healthy_same_pid = ProcessKey::new("discord.exe", 222_222);
        assert!(policy.should_attempt_now(&healthy_same_pid));
        assert!(policy.should_attempt_for_pid(4242, "discord.exe"));

        let restarted_same_exe = ProcessKey::new("VALORANT-Win64-Shipping.exe", 333_333);
        assert!(policy.should_attempt_now(&restarted_same_exe));
    }

    #[test]
    fn test_success_reset_and_process_exit_reset() {
        let clock = Arc::new(FakeClock::new(5_000));
        let policy = LoopbackActivationPolicy::with_clock_and_jitter(clock.clone(), false);
        let key = ProcessKey::new("fortniteclient-win64-shipping.exe", 777_001);

        let _ = policy.record_failure(&key, ActivationErrorClass::Permanent, "0x80070005");
        clock.advance(Duration::from_secs(60));
        let second = policy.record_failure(&key, ActivationErrorClass::Permanent, "0x80070005");
        assert_eq!(second.delay, Duration::from_secs(120));
        assert!(!policy.should_attempt_now(&key));
        assert!(policy.is_isolation_unavailable(&key));

        policy.record_success(&key);
        assert!(policy.should_attempt_now(&key));
        assert!(!policy.is_isolation_unavailable(&key));

        let after_reset = policy.record_failure(&key, ActivationErrorClass::Permanent, "0x80070005");
        assert_eq!(after_reset.delay, Duration::from_secs(60));

        policy.on_process_exit(&key);
        assert!(policy.should_attempt_now(&key));
        assert!(!policy.is_isolation_unavailable(&key));
    }

    #[test]
    fn test_map_bounded_evicts_oldest_expired() {
        let clock = Arc::new(FakeClock::new(0));
        let policy = LoopbackActivationPolicy::with_clock_and_jitter(clock.clone(), false);

        let oldest_expired = ProcessKey::new("expired_0.exe", 1);
        let _ = policy.record_failure(&oldest_expired, ActivationErrorClass::Transient, "busy");
        clock.advance(Duration::from_secs(1));

        let second_expired = ProcessKey::new("expired_1.exe", 2);
        let _ = policy.record_failure(&second_expired, ActivationErrorClass::Transient, "busy");
        clock.advance(Duration::from_secs(10));

        for i in 2..MAX_POLICY_ENTRIES {
            let k = ProcessKey::new(&format!("active_{i}.exe"), (i + 10) as u64);
            let _ = policy.record_failure(&k, ActivationErrorClass::Permanent, "0x80070005");
        }
        assert_eq!(policy.len(), MAX_POLICY_ENTRIES);

        let newcomer = ProcessKey::new("newcomer.exe", 999_999);
        let _ = policy.record_failure(&newcomer, ActivationErrorClass::Permanent, "0x80070005");
        assert_eq!(policy.len(), MAX_POLICY_ENTRIES);
        assert!(!policy.contains_key(&oldest_expired));
        assert!(policy.contains_key(&second_expired));
        assert!(policy.is_isolation_unavailable(&newcomer));
    }

    #[test]
    fn test_log_rate_limiting_once_per_backoff_window() {
        let clock = Arc::new(FakeClock::new(0));
        let policy = LoopbackActivationPolicy::with_clock_and_jitter(clock.clone(), false);
        let key = ProcessKey::new("r5apex.exe", 444_001);

        let first = policy.record_failure(&key, ActivationErrorClass::Permanent, "0x80070005");
        assert!(first.should_log);

        clock.advance(Duration::from_secs(5));
        let dup_same_window = policy.record_failure(&key, ActivationErrorClass::Permanent, "0x80070005");
        assert!(!dup_same_window.should_log);

        clock.advance(Duration::from_secs(125));
        let next_window = policy.record_failure(&key, ActivationErrorClass::Permanent, "0x80070005");
        assert!(next_window.should_log);
    }

    #[test]
    fn test_integration_ten_minutes_permanent_failure_attempts_and_logs_bounded() {
        let clock = Arc::new(FakeClock::new(0));
        let policy = LoopbackActivationPolicy::with_clock_and_jitter(clock.clone(), true);
        let key = ProcessKey::new("VALORANT-Win64-Shipping.exe", 888_001);
        let err = ProcessLoopbackError::ActivationFailed(
            "step 'GetActivateResult' failed with HRESULT 0x80070005 (Windows build 22631)"
                .to_string(),
        );
        assert_eq!(classify_loopback_error(&err), ActivationErrorClass::Permanent);

        let mut attempts = 0usize;
        let mut log_lines = 0usize;
        let total_ticks = 1_200usize;
        for _ in 0..total_ticks {
            if policy.should_attempt_now(&key) {
                attempts += 1;
                let class = classify_loopback_error(&err);
                let outcome = policy.record_failure(&key, class, &err.to_string());
                if outcome.should_log {
                    log_lines += 1;
                }
            }
            clock.advance(Duration::from_millis(500));
        }

        assert!((1..=8).contains(&attempts), "expected <= 8 attempts in 10 min, got {attempts}");
        assert!((1..=8).contains(&log_lines), "expected <= 8 log lines in 10 min, got {log_lines}");
        assert!(policy.is_isolation_unavailable(&key));
        let unavailable = policy.isolation_unavailable_sessions();
        assert_eq!(unavailable.len(), 1);
        assert_eq!(unavailable[0].exe_name_lower, "valorant-win64-shipping.exe");
        assert!(unavailable[0].isolation_unavailable);
    }
}