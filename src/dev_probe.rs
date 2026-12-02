use std::collections::{HashMap, VecDeque};
use std::fs::OpenOptions;
use std::io::Write;
use std::panic::Location;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::Local;
use crossbeam_channel::{Receiver, Sender};
use serde_json::Value;

const CHANNEL_CAP: usize = 2048;
const SAMPLE_INTERVAL_MS: u64 = 1000;
const WRITE_DEBOUNCE_MS: u64 = 2000;
const THREAD_SAMPLE_INTERVAL_MS: u64 = 2000;
const MAX_TIMELINE: usize = 65;
const MAX_SPIKES: usize = 28;
const MAX_HIGHLIGHTS: usize = 15;
const MAX_BUCKETS: usize = 80;

static PROBE_ENABLED: AtomicBool = AtomicBool::new(false);
static START_MS: AtomicU64 = AtomicU64::new(0);

static GUI_THUMB_MEM_BYTES: AtomicUsize = AtomicUsize::new(0);
static GUI_THUMB_DISK_BYTES: AtomicU64 = AtomicU64::new(0);
static GUI_DECODED_MEM_BYTES: AtomicUsize = AtomicUsize::new(0);
static GUI_PLAYING: AtomicBool = AtomicBool::new(false);

static LATEST_CPU_SYS_X10: AtomicU32 = AtomicU32::new(0);
static LATEST_CPU_CORE_X10: AtomicU32 = AtomicU32::new(0);
static LATEST_WS_BYTES: AtomicU64 = AtomicU64::new(0);
static LATEST_PRIV_BYTES: AtomicU64 = AtomicU64::new(0);

static PROBE_TX: OnceLock<Sender<ProbeMsg>> = OnceLock::new();
static PROBE_STATE: OnceLock<Arc<Mutex<ProbeState>>> = OnceLock::new();
static PROBE_PATH: OnceLock<PathBuf> = OnceLock::new();
static GUI_VIEW_CTX: OnceLock<Mutex<(String, String)>> = OnceLock::new();

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Severity {
    Info,
    Warn,
    Error,
    Panic,
}

impl Severity {
    fn label(self) -> &'static str {
        match self {
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
            Self::Panic => "PANIC",
        }
    }
}

#[derive(Clone, Default)]
struct ProcSample {
    cpu_sys_pct: f32,
    cpu_core_pct: f32,
    ws_bytes: u64,
    priv_bytes: u64,
    peak_ws_bytes: u64,
    threads: usize,
    handles: u32,
    gdi_objs: u32,
    user_objs: u32,
    top_thread: String,
    top_thread_pct: f32,
}

struct ThreadTrack {
    name: String,
    name_checked: bool,
    prev_ticks: u64,
    total_ticks: u64,
    recent_core_pct: f32,
    peak_core_pct: f32,
    last_seen: Instant,
    alive: bool,
}

struct ErrorBucket {
    severity: Severity,
    category: String,
    location: String,
    sample_msg: String,
    count: u64,
    last_ts: String,
    last_cpu: f32,
    last_ram_mb: f64,
    last_seq: u64,
}

struct SuppressBucket {
    game: String,
    kind: String,
    source: String,
    phase: String,
    reason: String,
    location: String,
    last_detail: String,
    count: u64,
    last_ts: String,
    last_seq: u64,
}

struct EventBucket {
    game: String,
    kind: String,
    source: String,
    confidence: String,
    location: String,
    last_payload: String,
    last_bus_seq: u64,
    count: u64,
    last_ts: String,
    last_order: u64,
}

struct SpikeRow {
    ts: String,
    cause: String,
    cpu_before: f32,
    cpu_after: f32,
    ram_before_mb: f64,
    ram_after_mb: f64,
    hot_thread: String,
    location: String,
}

struct HighlightRow {
    ts: String,
    game: String,
    decision: String,
    kind: String,
    kills: u32,
    window_id: u64,
    reason: String,
    location: String,
}

struct TimelineRow {
    ts: String,
    tag: &'static str,
    fold_key: String,
    repeats: u64,
    cpu_pct: f32,
    cpu_delta: f32,
    ram_mb: f64,
    ram_delta_mb: f64,
    details: String,
    hot_thread: String,
    location: String,
    created_at: Instant,
}

struct PendingAction {
    label: String,
    location: String,
    at: Instant,
    cpu_pct: f32,
    ram_mb: f64,
    priv_mb: f64,
    threads: usize,
    spike_logged: bool,
}

struct RecorderMeta {
    status: String,
    target: String,
    recording: bool,
    gpu: String,
    backend: String,
    path_mode: String,
    res: String,
    fps: String,
    governor: String,
    active_game: String,
}

impl Default for RecorderMeta {
    fn default() -> Self {
        Self {
            status: "Idle".to_string(),
            target: "-".to_string(),
            recording: false,
            gpu: "-".to_string(),
            backend: "-".to_string(),
            path_mode: "-".to_string(),
            res: "-".to_string(),
            fps: "-".to_string(),
            governor: "normal".to_string(),
            active_game: "-".to_string(),
        }
    }
}

struct ProbeState {
    started_local: String,
    started_at: Instant,
    status_label: String,
    launch_args: String,
    logical_cores: usize,
    seq_counter: u64,
    baseline: Option<ProcSample>,
    current: ProcSample,
    prev_timeline: Option<ProcSample>,
    last_spike_sample: Option<ProcSample>,
    peak_cpu_sys: f32,
    peak_cpu_core: f32,
    peak_priv_bytes: u64,
    peak_threads: usize,
    peak_handles: u32,
    last_action: Option<PendingAction>,
    threads: HashMap<u32, ThreadTrack>,
    errors: HashMap<String, ErrorBucket>,
    suppressions: HashMap<String, SuppressBucket>,
    events: HashMap<String, EventBucket>,
    spikes: VecDeque<SpikeRow>,
    highlights: VecDeque<HighlightRow>,
    timeline: VecDeque<TimelineRow>,
    recorder: RecorderMeta,
    total_events: u64,
    total_suppressed: u64,
    total_errors: u64,
    dirty: bool,
    last_flush_cpu: f32,
    last_flush_priv_b: u64,
    last_flush_ws_b: u64,
    last_flush_threads: usize,
}

enum ProbeMsg {
    Action {
        ts: String,
        kind: String,
        detail: String,
        loc: String,
        ws_bytes: u64,
        priv_bytes: u64,
    },
    Error {
        ts: String,
        sev: Severity,
        category: String,
        reason: String,
        loc: String,
        ws_bytes: u64,
        priv_bytes: u64,
    },
    DiagLine {
        ts: String,
        category: String,
        message: String,
        loc: String,
        ws_bytes: u64,
        priv_bytes: u64,
    },
    Suppression {
        ts: String,
        game: String,
        kind: String,
        source: String,
        reason: String,
        phase: String,
        details: String,
        loc: String,
    },
    Highlight {
        ts: String,
        game: String,
        decision: String,
        kind: String,
        window_id: u64,
        kill_count: u32,
        reason: String,
        loc: String,
    },
    BusEvent {
        ts: String,
        seq: u64,
        game: String,
        source: String,
        kind: String,
        confidence: String,
        pid: Option<u32>,
        payload_summary: String,
        loc: String,
        ws_bytes: u64,
        priv_bytes: u64,
    },
    FlushNow,
}

#[inline]
pub fn is_enabled() -> bool {
    PROBE_ENABLED.load(Ordering::Relaxed)
}

fn resolve_probe_path_from_val(val: &std::ffi::OsStr) -> Option<PathBuf> {
    let s = val.to_string_lossy();
    let trimmed = s.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("0")
        || trimmed.eq_ignore_ascii_case("false")
        || trimmed.eq_ignore_ascii_case("off")
    {
        return None;
    }
    if trimmed.eq_ignore_ascii_case("1")
        || trimmed.eq_ignore_ascii_case("true")
        || trimmed.eq_ignore_ascii_case("on")
        || trimmed.eq_ignore_ascii_case("yes")
    {
        if let Some(manifest_dir) = option_env!("CARGO_MANIFEST_DIR") {
            let p = Path::new(manifest_dir);
            if p.is_dir() {
                return Some(p.join("clotch_live_probe.md"));
            }
        }
        if let Ok(cwd) = std::env::current_dir() {
            return Some(cwd.join("clotch_live_probe.md"));
        }
        return Some(PathBuf::from("clotch_live_probe.md"));
    }
    let p = PathBuf::from(trimmed);
    if p.is_dir() {
        Some(p.join("clotch_live_probe.md"))
    } else {
        Some(p)
    }
}

fn resolve_dev_target_default_path() -> Option<PathBuf> {
    let manifest_dir = option_env!("CARGO_MANIFEST_DIR")?;
    let root = Path::new(manifest_dir);
    if !root.join("Cargo.toml").is_file() {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let target_dir = root.join("target");
    let exe_raw = exe.to_string_lossy().to_ascii_lowercase();
    let tgt_raw = target_dir.to_string_lossy().to_ascii_lowercase();
    let exe_l = exe_raw.strip_prefix("\\\\?\\").unwrap_or(&exe_raw);
    let tgt_l = tgt_raw.strip_prefix("\\\\?\\").unwrap_or(&tgt_raw);
    if exe_l.starts_with(tgt_l) {
        Some(root.join("clotch_live_probe.md"))
    } else {
        None
    }
}

pub fn init() {
    if cfg!(test) {
        return;
    }
    let report_path = match std::env::var_os("CLOTCH_DEV_PROBE") {
        Some(raw) => match resolve_probe_path_from_val(&raw) {
            Some(p) => p,
            None => return,
        },
        None => match resolve_dev_target_default_path() {
            Some(p) => p,
            None => return,
        },
    };
    if PROBE_TX.get().is_some() {
        return;
    }

    let _ = PROBE_PATH.set(report_path.clone());
    let args_line = std::env::args().collect::<Vec<_>>().join(" ");
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);

    let mut sampler = WinProcSampler::new(cores);
    let init_sample = sampler.sample(&mut HashMap::new());
    LATEST_WS_BYTES.store(init_sample.ws_bytes, Ordering::Relaxed);
    LATEST_PRIV_BYTES.store(init_sample.priv_bytes, Ordering::Relaxed);

    let state = Arc::new(Mutex::new(ProbeState::new(
        args_line,
        cores,
        init_sample,
        sampler.threads_snapshot_placeholder(),
    )));
    let _ = PROBE_STATE.set(Arc::clone(&state));
    let _ = GUI_VIEW_CTX.set(Mutex::new(("Clips".to_string(), "startup".to_string())));
    START_MS.store(now_epoch_ms(), Ordering::Relaxed);

    let (tx, rx) = crossbeam_channel::bounded::<ProbeMsg>(CHANNEL_CAP);
    if PROBE_TX.set(tx).is_err() {
        return;
    }
    PROBE_ENABLED.store(true, Ordering::Release);

    install_panic_hook();

    if let Ok(mut guard) = state.lock() {
        guard.push_timeline(
            Local::now().format("%H:%M:%S%.3f").to_string(),
            "SYS",
            "probe_init".to_string(),
            format!("Live probe armed -> {}", report_path.display()),
            "src/dev_probe.rs".to_string(),
        );
        let md = guard.render_markdown(&report_path);
        write_markdown_file(&report_path, &md);
        guard.mark_flushed();
    }

    let state_bg = Arc::clone(&state);
    let path_bg = report_path;
    let _ = std::thread::Builder::new()
        .name("clotch-dev-probe".to_string())
        .spawn(move || worker_loop(rx, state_bg, path_bg, sampler));
}

pub fn shutdown() {
    if !is_enabled() {
        return;
    }
    if let Some(tx) = PROBE_TX.get() {
        let _ = tx.try_send(ProbeMsg::FlushNow);
    }
    if let (Some(state), Some(path)) = (PROBE_STATE.get(), PROBE_PATH.get()) {
        if let Ok(mut guard) = state.lock() {
            guard.status_label = "SHUTDOWN_CLEAN".to_string();
            let ts = Local::now().format("%H:%M:%S%.3f").to_string();
            guard.push_timeline(
                ts,
                "SYS",
                "shutdown".to_string(),
                "Clean application shutdown".to_string(),
                "src/main.rs".to_string(),
            );
            let md = guard.render_markdown(path);
            write_markdown_file(path, &md);
            guard.mark_flushed();
        }
    }
    PROBE_ENABLED.store(false, Ordering::Release);
}

fn install_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if is_enabled() {
            let loc = info
                .location()
                .map(|l| format_location(l))
                .unwrap_or_else(|| "unknown:0".to_string());
            let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = info.payload().downcast_ref::<String>() {
                s.clone()
            } else {
                "panic payload".to_string()
            };
            let tname = std::thread::current()
                .name()
                .unwrap_or("unnamed")
                .to_string();
            let reason = format!("thread={tname} panic={payload}");
            if let (Some(state), Some(path)) = (PROBE_STATE.get(), PROBE_PATH.get()) {
                if let Ok(mut guard) = state.lock() {
                    let ts = Local::now().format("%H:%M:%S%.3f").to_string();
                    guard.status_label = "PANICKED".to_string();
                    let (ws, priv_b) = read_fast_mem_bytes();
                    if ws > 0 {
                        guard.current.ws_bytes = ws;
                    }
                    if priv_b > 0 {
                        guard.current.priv_bytes = priv_b;
                    }
                    guard.record_error_bucket(Severity::Panic, "PANIC", &reason, &loc, ts.clone());
                    guard.push_timeline(
                        ts,
                        "PANIC",
                        format!("panic:{loc}"),
                        reason,
                        loc,
                    );
                    let md = guard.render_markdown(path);
                    write_markdown_file(path, &md);
                    guard.mark_flushed();
                }
            }
        }
        prev(info);
    }));
}

pub fn update_gui_metrics(
    view: &str,
    idle_state: &str,
    thumb_mem_bytes: usize,
    thumb_disk_bytes: u64,
    decoded_mem_bytes: usize,
    is_playing: bool,
) {
    if !is_enabled() {
        return;
    }
    GUI_THUMB_MEM_BYTES.store(thumb_mem_bytes, Ordering::Relaxed);
    GUI_THUMB_DISK_BYTES.store(thumb_disk_bytes, Ordering::Relaxed);
    GUI_DECODED_MEM_BYTES.store(decoded_mem_bytes, Ordering::Relaxed);
    GUI_PLAYING.store(is_playing, Ordering::Relaxed);
    if let Some(mtx) = GUI_VIEW_CTX.get() {
        if let Ok(mut g) = mtx.try_lock() {
            if g.0 != view {
                g.0 = view.to_string();
            }
            if g.1 != idle_state {
                g.1 = idle_state.to_string();
            }
        }
    }
}

#[track_caller]
pub fn record_action(kind: &str, detail: &str) {
    if !is_enabled() {
        return;
    }
    let loc = format_location(Location::caller());
    let (ws_bytes, priv_bytes) = read_fast_mem_bytes();
    send_msg(ProbeMsg::Action {
        ts: Local::now().format("%H:%M:%S%.3f").to_string(),
        kind: kind.to_string(),
        detail: detail.to_string(),
        loc,
        ws_bytes,
        priv_bytes,
    });
}

#[track_caller]
pub fn record_error(category: &str, reason: &str) {
    if !is_enabled() {
        return;
    }
    let loc = format_location(Location::caller());
    let (ws_bytes, priv_bytes) = read_fast_mem_bytes();
    send_msg(ProbeMsg::Error {
        ts: Local::now().format("%H:%M:%S%.3f").to_string(),
        sev: Severity::Error,
        category: category.to_string(),
        reason: reason.to_string(),
        loc,
        ws_bytes,
        priv_bytes,
    });
}

#[track_caller]
pub fn record_warn(category: &str, reason: &str) {
    if !is_enabled() {
        return;
    }
    let loc = format_location(Location::caller());
    let (ws_bytes, priv_bytes) = read_fast_mem_bytes();
    send_msg(ProbeMsg::Error {
        ts: Local::now().format("%H:%M:%S%.3f").to_string(),
        sev: Severity::Warn,
        category: category.to_string(),
        reason: reason.to_string(),
        loc,
        ws_bytes,
        priv_bytes,
    });
}

pub fn record_diag_line(category: &str, message: &str, loc: &'static Location<'static>) {
    if !is_enabled() {
        return;
    }
    let (ws_bytes, priv_bytes) = read_fast_mem_bytes();
    send_msg(ProbeMsg::DiagLine {
        ts: Local::now().format("%H:%M:%S%.3f").to_string(),
        category: category.to_string(),
        message: message.to_string(),
        loc: format_location(loc),
        ws_bytes,
        priv_bytes,
    });
}

pub fn record_suppression(
    game: &str,
    kind: &str,
    source: &str,
    reason: &str,
    phase: &str,
    details: &str,
    loc: &'static Location<'static>,
) {
    if !is_enabled() {
        return;
    }
    send_msg(ProbeMsg::Suppression {
        ts: Local::now().format("%H:%M:%S%.3f").to_string(),
        game: game.to_string(),
        kind: kind.to_string(),
        source: source.to_string(),
        reason: reason.to_string(),
        phase: phase.to_string(),
        details: details.to_string(),
        loc: format_location(loc),
    });
}

pub fn record_highlight(
    game: &str,
    decision: &str,
    kind: &str,
    window_id: u64,
    kill_count: u32,
    reason: &str,
    loc: &'static Location<'static>,
) {
    if !is_enabled() {
        return;
    }
    send_msg(ProbeMsg::Highlight {
        ts: Local::now().format("%H:%M:%S%.3f").to_string(),
        game: game.to_string(),
        decision: decision.to_string(),
        kind: kind.to_string(),
        window_id,
        kill_count,
        reason: reason.to_string(),
        loc: format_location(loc),
    });
}

#[allow(clippy::too_many_arguments)]
pub fn record_bus_event(
    seq: u64,
    game: &str,
    source: &str,
    kind: &str,
    confidence: &str,
    pid: Option<u32>,
    data: &Value,
    loc: &'static Location<'static>,
) {
    if !is_enabled() {
        return;
    }
    let (ws_bytes, priv_bytes) = read_fast_mem_bytes();
    send_msg(ProbeMsg::BusEvent {
        ts: Local::now().format("%H:%M:%S%.3f").to_string(),
        seq,
        game: game.to_string(),
        source: source.to_string(),
        kind: kind.to_string(),
        confidence: confidence.to_string(),
        pid,
        payload_summary: summarize_json_payload(data),
        loc: format_location(loc),
        ws_bytes,
        priv_bytes,
    });
}

fn send_msg(msg: ProbeMsg) {
    if let Some(tx) = PROBE_TX.get() {
        let _ = tx.try_send(msg);
    }
}

fn worker_loop(
    rx: Receiver<ProbeMsg>,
    state: Arc<Mutex<ProbeState>>,
    path: PathBuf,
    mut sampler: WinProcSampler,
) {
    let mut last_sample = Instant::now();
    let mut last_write = Instant::now();

    loop {
        if !is_enabled() {
            break;
        }
        let sample_wait = Duration::from_millis(SAMPLE_INTERVAL_MS)
            .saturating_sub(last_sample.elapsed())
            .max(Duration::from_millis(20));
        let first = rx.recv_timeout(sample_wait);
        let mut flush_now = false;
        let mut msgs = Vec::new();
        match first {
            Ok(ProbeMsg::FlushNow) => flush_now = true,
            Ok(m) => {
                msgs.push(m);
                while let Ok(more) = rx.try_recv() {
                    if matches!(more, ProbeMsg::FlushNow) {
                        flush_now = true;
                    } else {
                        msgs.push(more);
                    }
                    if msgs.len() >= 128 {
                        break;
                    }
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        }

        let need_sample = is_enabled()
            && last_sample.elapsed() >= Duration::from_millis(SAMPLE_INTERVAL_MS);

        if let Ok(mut guard) = state.lock() {
            if need_sample {
                let sample = sampler.sample(&mut guard.threads);
                last_sample = Instant::now();
                guard.apply_sample(sample);
            }

            for m in msgs {
                guard.handle_msg(m);
            }

            let elapsed_write = last_write.elapsed().as_millis() as u64;
            let should_write =
                (flush_now || (guard.dirty && elapsed_write >= WRITE_DEBOUNCE_MS))
                    && (flush_now || guard.dirty);
            if should_write {
                let md = guard.render_markdown(&path);
                write_markdown_file(&path, &md);
                guard.mark_flushed();
                last_write = Instant::now();
            }
        }
    }
}

impl ProbeState {
    fn new(
        launch_args: String,
        logical_cores: usize,
        init_sample: ProcSample,
        threads: HashMap<u32, ThreadTrack>,
    ) -> Self {
        let baseline = Some(init_sample.clone());
        let peak_cpu_sys = init_sample.cpu_sys_pct;
        let peak_cpu_core = init_sample.cpu_core_pct;
        let peak_priv_bytes = init_sample.priv_bytes;
        let peak_threads = init_sample.threads;
        let peak_handles = init_sample.handles;
        let init_cpu = init_sample.cpu_sys_pct;
        let init_priv = init_sample.priv_bytes;
        let init_ws = init_sample.ws_bytes;
        let init_threads = init_sample.threads;
        Self {
            started_local: Local::now().format("%H:%M:%S%.3f").to_string(),
            started_at: Instant::now(),
            status_label: "RUNNING".to_string(),
            launch_args,
            logical_cores: logical_cores.max(1),
            seq_counter: 0,
            baseline,
            prev_timeline: Some(init_sample.clone()),
            last_spike_sample: Some(init_sample.clone()),
            current: init_sample,
            peak_cpu_sys,
            peak_cpu_core,
            peak_priv_bytes,
            peak_threads,
            peak_handles,
            last_action: None,
            threads,
            errors: HashMap::new(),
            suppressions: HashMap::new(),
            events: HashMap::new(),
            spikes: VecDeque::with_capacity(MAX_SPIKES),
            highlights: VecDeque::with_capacity(MAX_HIGHLIGHTS),
            timeline: VecDeque::with_capacity(MAX_TIMELINE),
            recorder: RecorderMeta::default(),
            total_events: 0,
            total_suppressed: 0,
            total_errors: 0,
            dirty: true,
            last_flush_cpu: init_cpu,
            last_flush_priv_b: init_priv,
            last_flush_ws_b: init_ws,
            last_flush_threads: init_threads,
        }
    }

    fn mark_flushed(&mut self) {
        self.dirty = false;
        self.last_flush_cpu = self.current.cpu_sys_pct;
        self.last_flush_priv_b = self.current.priv_bytes;
        self.last_flush_ws_b = self.current.ws_bytes;
        self.last_flush_threads = self.current.threads;
    }

    fn apply_sample(&mut self, sample: ProcSample) {
        LATEST_CPU_SYS_X10.store((sample.cpu_sys_pct * 10.0).round() as u32, Ordering::Relaxed);
        LATEST_CPU_CORE_X10.store((sample.cpu_core_pct * 10.0).round() as u32, Ordering::Relaxed);
        LATEST_WS_BYTES.store(sample.ws_bytes, Ordering::Relaxed);
        LATEST_PRIV_BYTES.store(sample.priv_bytes, Ordering::Relaxed);

        self.peak_cpu_sys = self.peak_cpu_sys.max(sample.cpu_sys_pct);
        self.peak_cpu_core = self.peak_cpu_core.max(sample.cpu_core_pct);
        self.peak_priv_bytes = self.peak_priv_bytes.max(sample.priv_bytes);
        self.peak_threads = self.peak_threads.max(sample.threads);
        self.peak_handles = self.peak_handles.max(sample.handles);

        let cur_ws_mb = to_mb(sample.ws_bytes);
        let cur_priv_mb = to_mb(sample.priv_bytes);

        let mut spike_cause: Option<(String, String, f32, f64)> = None;
        if let Some(ref mut act) = self.last_action {
            let age = act.at.elapsed();
            if age <= Duration::from_millis(1800) && !act.spike_logged {
                let cpu_jump = sample.cpu_sys_pct - act.cpu_pct;
                let ws_jump = cur_ws_mb - act.ram_mb;
                let priv_jump = cur_priv_mb - act.priv_mb;
                let thread_jump = sample.threads as isize - act.threads as isize;
                if (sample.cpu_sys_pct >= 18.0 && cpu_jump >= 7.0)
                    || ws_jump >= 8.0
                    || priv_jump >= 10.0
                    || thread_jump >= 2
                {
                    act.spike_logged = true;
                    spike_cause = Some((
                        format!("{} (+{}ms after action)", act.label, age.as_millis()),
                        act.location.clone(),
                        act.cpu_pct,
                        act.ram_mb,
                    ));
                }
            }
        }

        if spike_cause.is_none() {
            if let Some(ref prev) = self.last_spike_sample {
                let prev_ws_mb = to_mb(prev.ws_bytes);
                let prev_priv_mb = to_mb(prev.priv_bytes);
                let cpu_jump = sample.cpu_sys_pct - prev.cpu_sys_pct;
                let ws_jump = cur_ws_mb - prev_ws_mb;
                let priv_jump = cur_priv_mb - prev_priv_mb;
                if (sample.cpu_sys_pct >= 25.0 && cpu_jump >= 10.0)
                    || ws_jump >= 12.0
                    || priv_jump >= 16.0
                {
                    let reason = if ws_jump >= 12.0 || priv_jump >= 16.0 {
                        format!(
                            "Background RAM growth (WS {:+.1} MB, Priv {:+.1} MB)",
                            ws_jump, priv_jump
                        )
                    } else {
                        format!(
                            "Background CPU spike (thread={} {:.1}% core)",
                            sample.top_thread, sample.top_thread_pct
                        )
                    };
                    spike_cause = Some((
                        reason,
                        "runtime/background".to_string(),
                        prev.cpu_sys_pct,
                        prev_ws_mb,
                    ));
                }
            }
        }

        if let Some((cause, loc, cpu_b, ram_b)) = spike_cause {
            let ts = Local::now().format("%H:%M:%S%.3f").to_string();
            let hot = if sample.top_thread.is_empty() {
                "-".to_string()
            } else {
                format!("{} ({:.1}%)", sample.top_thread, sample.top_thread_pct)
            };
            while self.spikes.len() >= MAX_SPIKES {
                self.spikes.pop_front();
            }
            self.spikes.push_back(SpikeRow {
                ts: ts.clone(),
                cause: cause.clone(),
                cpu_before: cpu_b,
                cpu_after: sample.cpu_sys_pct,
                ram_before_mb: ram_b,
                ram_after_mb: cur_ws_mb,
                hot_thread: hot.clone(),
                location: loc.clone(),
            });
            self.last_spike_sample = Some(sample.clone());
            self.current = sample;
            self.push_timeline(ts, "SPIKE", format!("spike:{loc}"), cause, loc);
            self.dirty = true;
            return;
        }

        let delta_changed = (sample.cpu_sys_pct - self.last_flush_cpu).abs() >= 1.5
            || sample.priv_bytes.abs_diff(self.last_flush_priv_b) >= 4 * 1024 * 1024
            || sample.ws_bytes.abs_diff(self.last_flush_ws_b) >= 4 * 1024 * 1024
            || sample.threads != self.last_flush_threads;
        self.last_spike_sample = Some(sample.clone());
        self.current = sample;
        if delta_changed {
            self.dirty = true;
        }
    }

    fn apply_fast_mem(&mut self, ws_bytes: u64, priv_bytes: u64) {
        if ws_bytes > 0 {
            self.current.ws_bytes = ws_bytes;
            self.current.peak_ws_bytes = self.current.peak_ws_bytes.max(ws_bytes);
        }
        if priv_bytes > 0 {
            self.current.priv_bytes = priv_bytes;
            self.peak_priv_bytes = self.peak_priv_bytes.max(priv_bytes);
        }
    }

    fn set_pending_action(&mut self, label: String, location: String) {
        self.last_action = Some(PendingAction {
            label,
            location,
            at: Instant::now(),
            cpu_pct: self.current.cpu_sys_pct,
            ram_mb: to_mb(self.current.ws_bytes),
            priv_mb: to_mb(self.current.priv_bytes),
            threads: self.current.threads,
            spike_logged: false,
        });
    }

    fn handle_msg(&mut self, msg: ProbeMsg) {
        match msg {
            ProbeMsg::Action {
                ts,
                kind,
                detail,
                loc,
                ws_bytes,
                priv_bytes,
            } => {
                self.apply_fast_mem(ws_bytes, priv_bytes);
                let label = if detail.is_empty() {
                    kind.clone()
                } else {
                    format!("{kind}: {detail}")
                };
                self.set_pending_action(label.clone(), loc.clone());
                let tag = if kind.starts_with("ui.") { "UI" } else { "ACT" };
                self.push_timeline(ts, tag, format!("{kind}:{detail}"), label, loc);
                self.dirty = true;
            }
            ProbeMsg::Error {
                ts,
                sev,
                category,
                reason,
                loc,
                ws_bytes,
                priv_bytes,
            } => {
                self.apply_fast_mem(ws_bytes, priv_bytes);
                let msg_text = format!("{category}: {reason}");
                self.record_error_bucket(sev, &category, &reason, &loc, ts.clone());
                self.push_timeline(
                    ts,
                    sev.label(),
                    format!("err:{category}:{loc}"),
                    msg_text,
                    loc,
                );
                self.dirty = true;
            }
            ProbeMsg::DiagLine {
                ts,
                category,
                message,
                loc,
                ws_bytes,
                priv_bytes,
            } => {
                self.apply_fast_mem(ws_bytes, priv_bytes);
                if self.handle_diag_line(ts, category, message, loc) {
                    self.dirty = true;
                }
            }
            ProbeMsg::Suppression {
                ts,
                game,
                kind,
                source,
                reason,
                phase,
                details,
                loc,
            } => {
                self.handle_suppression(ts, game, kind, source, reason, phase, details, loc);
                self.dirty = true;
            }
            ProbeMsg::Highlight {
                ts,
                game,
                decision,
                kind,
                window_id,
                kill_count,
                reason,
                loc,
            } => {
                while self.highlights.len() >= MAX_HIGHLIGHTS {
                    self.highlights.pop_front();
                }
                self.highlights.push_back(HighlightRow {
                    ts: ts.clone(),
                    game: game.clone(),
                    decision: decision.clone(),
                    kind: kind.clone(),
                    kills: kill_count,
                    window_id,
                    reason: reason.clone(),
                    location: loc.clone(),
                });
                self.push_timeline(
                    ts,
                    "HL",
                    format!("hl:{game}:{decision}:{kind}"),
                    format!("{game} {decision} ({kind}, kills={kill_count}, win={window_id}): {reason}"),
                    loc,
                );
                self.dirty = true;
            }
            ProbeMsg::BusEvent {
                ts,
                seq,
                game,
                source,
                kind,
                confidence,
                pid,
                payload_summary,
                loc,
                ws_bytes,
                priv_bytes,
            } => {
                self.apply_fast_mem(ws_bytes, priv_bytes);
                self.handle_bus_event(
                    ts,
                    seq,
                    game,
                    source,
                    kind,
                    confidence,
                    pid,
                    payload_summary,
                    loc,
                );
                self.dirty = true;
            }
            ProbeMsg::FlushNow => {}
        }
    }

    fn handle_diag_line(&mut self, ts: String, category: String, message: String, loc: String) -> bool {
        if category == "DIAGNOSTICS_10S" {
            return false;
        }
        if category == "ENCODER_INIT" {
            self.recorder.gpu = extract_kv(&message, "gpu").unwrap_or_else(|| "-".to_string());
            self.recorder.backend = extract_kv(&message, "backend").unwrap_or_else(|| "-".to_string());
            self.recorder.path_mode = extract_kv(&message, "path").unwrap_or_else(|| "-".to_string());
            self.recorder.res = extract_kv(&message, "res").unwrap_or_else(|| "-".to_string());
            self.recorder.fps = extract_kv(&message, "fps").unwrap_or_else(|| "-".to_string());
        } else if category == "LOAD_GOVERNOR" {
            self.recorder.governor = message.clone();
        }

        let sev = classify_diag_severity(&category, &message);
        if sev >= Severity::Warn {
            self.record_error_bucket(sev, &category, &message, &loc, ts.clone());
        }
        self.push_timeline(
            ts,
            if sev >= Severity::Error {
                "ERROR"
            } else if sev == Severity::Warn {
                "WARN"
            } else {
                "ENGINE"
            },
            format!("diag:{category}:{}", normalize_reason(&message)),
            format!("[{category}] {message}"),
            loc,
        );
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_suppression(
        &mut self,
        ts: String,
        game: String,
        kind: String,
        source: String,
        reason: String,
        phase: String,
        details: String,
        loc: String,
    ) {
        self.total_suppressed = self.total_suppressed.saturating_add(1);
        self.seq_counter = self.seq_counter.wrapping_add(1);
        let order = self.seq_counter;
        let key = format!("{game}|{kind}|{source}|{reason}|{loc}");
        let is_first = !self.suppressions.contains_key(&key);
        if self.suppressions.len() >= MAX_BUCKETS && is_first {
            if let Some(evict_k) = self
                .suppressions
                .iter()
                .min_by_key(|(_, b)| b.last_seq)
                .map(|(k, _)| k.clone())
            {
                self.suppressions.remove(&evict_k);
            }
        }
        let count_now = if let Some(b) = self.suppressions.get_mut(&key) {
            b.count = b.count.saturating_add(1);
            b.last_ts = ts.clone();
            b.phase = phase.clone();
            if !details.is_empty() {
                b.last_detail = details.clone();
            }
            b.last_seq = order;
            b.count
        } else {
            self.suppressions.insert(
                key,
                SuppressBucket {
                    game: game.clone(),
                    kind: kind.clone(),
                    source: source.clone(),
                    phase: phase.clone(),
                    reason: reason.clone(),
                    location: loc.clone(),
                    last_detail: details.clone(),
                    count: 1,
                    last_ts: ts.clone(),
                    last_seq: order,
                },
            );
            1
        };

        if is_first || count_now % 25 == 0 {
            let det = if details.is_empty() {
                format!("suppressed {game}/{kind} via {source} reason={reason} phase={phase} (×{count_now})")
            } else {
                format!("suppressed {game}/{kind} via {source} reason={reason} phase={phase} ({details}) (×{count_now})")
            };
            self.push_timeline(
                ts,
                "DROP",
                format!("drop:{game}:{kind}:{reason}"),
                det,
                loc,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_bus_event(
        &mut self,
        ts: String,
        seq: u64,
        game: String,
        source: String,
        kind: String,
        confidence: String,
        pid: Option<u32>,
        payload_summary: String,
        loc: String,
    ) {
        self.total_events = self.total_events.saturating_add(1);
        self.seq_counter = self.seq_counter.wrapping_add(1);
        let order = self.seq_counter;

        match kind.as_str() {
            "game.started" | "game.pid_updated" => {
                self.recorder.active_game = format!(
                    "{game}{}",
                    pid.map(|p| format!(" (PID {p})")).unwrap_or_default()
                );
            }
            "game.stopped" => {
                self.recorder.active_game = "-".to_string();
            }
            "recorder.status" => {
                self.recorder.recording = payload_summary.contains("recording=true");
                if let Some(t) = extract_kv(&payload_summary, "target") {
                    self.recorder.target = t;
                }
                self.recorder.status = if self.recorder.recording {
                    "Recording".to_string()
                } else {
                    self.recorder.target.clone()
                };
            }
            "recorder.error"
            | "reader.error"
            | "source.error"
            | "discord.compress_error"
            | "recorder.encoder_fallback" => {
                let sev = if kind == "recorder.encoder_fallback" {
                    Severity::Warn
                } else {
                    Severity::Error
                };
                let reason = format!("{game}/{source}: {payload_summary}");
                self.record_error_bucket(sev, &kind, &reason, &loc, ts.clone());
            }
            _ => {}
        }

        let b_key = format!("{game}|{kind}|{source}");
        if self.events.len() >= MAX_BUCKETS && !self.events.contains_key(&b_key) {
            if let Some(evict_k) = self
                .events
                .iter()
                .min_by_key(|(_, b)| b.last_order)
                .map(|(k, _)| k.clone())
            {
                self.events.remove(&evict_k);
            }
        }
        if let Some(b) = self.events.get_mut(&b_key) {
            b.count = b.count.saturating_add(1);
            b.last_ts = ts.clone();
            b.last_bus_seq = seq;
            b.last_order = order;
            b.confidence = confidence.clone();
            b.location = loc.clone();
            if !payload_summary.is_empty() {
                b.last_payload = payload_summary.clone();
            }
        } else {
            self.events.insert(
                b_key,
                EventBucket {
                    game: game.clone(),
                    kind: kind.clone(),
                    source: source.clone(),
                    confidence: confidence.clone(),
                    location: loc.clone(),
                    last_payload: payload_summary.clone(),
                    last_bus_seq: seq,
                    count: 1,
                    last_ts: ts.clone(),
                    last_order: order,
                },
            );
        }

        if matches!(
            kind.as_str(),
            "manual.clip"
                | "manual.direct_clip"
                | "clip.saved"
                | "game.started"
                | "game.stopped"
                | "settings.updated"
        ) {
            self.set_pending_action(format!("event:{kind} ({game})"), loc.clone());
        }

        let is_err_ev = kind.ends_with(".error") || kind == "recorder.encoder_fallback";
        let tag = if is_err_ev { "ERROR" } else { "EVENT" };
        let pid_txt = pid.map(|p| format!(" pid={p}")).unwrap_or_default();
        let detail = if payload_summary.is_empty() {
            format!("#{seq} {game} :: {kind} ({source}, {confidence}{pid_txt})")
        } else {
            format!("#{seq} {game} :: {kind} ({source}, {confidence}{pid_txt}) | {payload_summary}")
        };
        let fold_key = format!("ev:{game}:{kind}:{source}");
        self.push_timeline(ts, tag, fold_key, detail, loc);
    }

    fn record_error_bucket(
        &mut self,
        severity: Severity,
        category: &str,
        reason: &str,
        location: &str,
        ts: String,
    ) {
        self.total_errors = self.total_errors.saturating_add(1);
        self.seq_counter = self.seq_counter.wrapping_add(1);
        let seq = self.seq_counter;
        let norm = normalize_reason(reason);
        let key = format!("{}|{category}|{location}|{norm}", severity.label());
        if self.errors.len() >= MAX_BUCKETS && !self.errors.contains_key(&key) {
            if let Some(evict_k) = self
                .errors
                .iter()
                .min_by_key(|(_, b)| b.last_seq)
                .map(|(k, _)| k.clone())
            {
                self.errors.remove(&evict_k);
            }
        }
        let ram_mb = to_mb(self.current.ws_bytes);
        let cpu = self.current.cpu_sys_pct;
        if let Some(b) = self.errors.get_mut(&key) {
            b.count = b.count.saturating_add(1);
            b.last_ts = ts;
            b.sample_msg = reason.to_string();
            b.last_cpu = cpu;
            b.last_ram_mb = ram_mb;
            b.last_seq = seq;
        } else {
            self.errors.insert(
                key,
                ErrorBucket {
                    severity,
                    category: category.to_string(),
                    location: location.to_string(),
                    sample_msg: reason.to_string(),
                    count: 1,
                    last_ts: ts,
                    last_cpu: cpu,
                    last_ram_mb: ram_mb,
                    last_seq: seq,
                },
            );
        }
    }

    fn push_timeline(
        &mut self,
        ts: String,
        tag: &'static str,
        fold_key: String,
        details: String,
        location: String,
    ) {
        let cur_ws_mb = to_mb(self.current.ws_bytes);
        let (prev_cpu, prev_ram_mb) = self
            .prev_timeline
            .as_ref()
            .map(|p| (p.cpu_sys_pct, to_mb(p.ws_bytes)))
            .unwrap_or((self.current.cpu_sys_pct, cur_ws_mb));
        let cpu_delta = self.current.cpu_sys_pct - prev_cpu;
        let ram_delta_mb = cur_ws_mb - prev_ram_mb;
        let hot = if self.current.top_thread.is_empty() {
            "-".to_string()
        } else {
            format!(
                "{} ({:.1}%)",
                self.current.top_thread, self.current.top_thread_pct
            )
        };

        if let Some(last) = self.timeline.back_mut() {
            if last.tag == tag
                && last.fold_key == fold_key
                && last.location == location
                && last.created_at.elapsed() <= Duration::from_secs(12)
            {
                last.repeats = last.repeats.saturating_add(1);
                last.ts = ts;
                last.cpu_pct = last.cpu_pct.max(self.current.cpu_sys_pct);
                last.ram_mb = cur_ws_mb;
                last.cpu_delta = self.current.cpu_sys_pct - prev_cpu;
                last.ram_delta_mb += ram_delta_mb;
                last.details = details;
                last.hot_thread = hot;
                self.prev_timeline = Some(self.current.clone());
                return;
            }
        }

        while self.timeline.len() >= MAX_TIMELINE {
            self.timeline.pop_front();
        }
        self.timeline.push_back(TimelineRow {
            ts,
            tag,
            fold_key,
            repeats: 1,
            cpu_pct: self.current.cpu_sys_pct,
            cpu_delta,
            ram_mb: cur_ws_mb,
            ram_delta_mb,
            details,
            hot_thread: hot,
            location,
            created_at: Instant::now(),
        });
        self.prev_timeline = Some(self.current.clone());
    }

    fn render_markdown(&self, report_path: &Path) -> String {
        let mut out = String::with_capacity(16 * 1024);
        let now_str = Local::now().format("%H:%M:%S%.3f").to_string();
        let uptime_s = self.started_at.elapsed().as_secs();
        let up_h = uptime_s / 3600;
        let up_m = (uptime_s % 3600) / 60;
        let up_sec = uptime_s % 60;

        let (gui_view, gui_idle) = GUI_VIEW_CTX
            .get()
            .and_then(|m| m.try_lock().ok().map(|g| (g.0.clone(), g.1.clone())))
            .unwrap_or_else(|| ("-".to_string(), "-".to_string()));
        let gui_playing = GUI_PLAYING.load(Ordering::Relaxed);

        let base = self.baseline.as_ref().unwrap_or(&self.current);
        let cur_ws_mb = to_mb(self.current.ws_bytes);
        let base_ws_mb = to_mb(base.ws_bytes);
        let ws_delta_mb = cur_ws_mb - base_ws_mb;
        let peak_ws_mb = to_mb(self.current.peak_ws_bytes.max(self.current.ws_bytes));

        let cur_priv_mb = to_mb(self.current.priv_bytes);
        let base_priv_mb = to_mb(base.priv_bytes);
        let priv_delta_mb = cur_priv_mb - base_priv_mb;
        let peak_priv_mb = to_mb(self.peak_priv_bytes.max(self.current.priv_bytes));

        let ring_b = crate::recorder::diag::current_ring_buffer_bytes() as u64;
        let decoded_b = GUI_DECODED_MEM_BYTES.load(Ordering::Relaxed) as u64;
        let thumb_mem_b = GUI_THUMB_MEM_BYTES.load(Ordering::Relaxed) as u64;
        let thumb_disk_b = GUI_THUMB_DISK_BYTES.load(Ordering::Relaxed);
        let stems_b = crate::audio::current_stem_memory_bytes() as u64;
        let known_b = ring_b
            .saturating_add(decoded_b)
            .saturating_add(thumb_mem_b)
            .saturating_add(stems_b);
        let other_b = self.current.priv_bytes.saturating_sub(known_b);

        let dropped_frames = crate::recorder::diag::dropped_video_frames();
        let enc_p99_us = crate::recorder::diag::encoder_latency_p99_us();
        let telem_drops = crate::recorder::diag::telemetry_drops();
        let phase = crate::tracker::current_live_phase();
        let profile = if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        };

        out.push_str("# Clotch Live Probe (`clotch_live_probe.md`)\n\n");
        out.push_str(&format!(
            "- **Status:** `{}` | **PID:** `{}` | **Profile:** `{profile}` | **Cores:** `{}` | **Uptime:** `{up_h:02}:{up_m:02}:{up_sec:02}`\n",
            self.status_label,
            std::process::id(),
            self.logical_cores
        ));
        out.push_str(&format!(
            "- **Started:** `{}` | **Updated:** `{now_str}` | **File:** `{}`\n",
            self.started_local,
            report_path.display()
        ));
        out.push_str(&format!(
            "- **Live Context:** Game=`{}` | Phase=`{phase}` | UI=`{gui_view}` (`{gui_idle}`, playing=`{gui_playing}`) | Recorder=`{}` (`{}`, backend=`{}`, `{}@{}`, path=`{}`)\n",
            esc_inline(&self.recorder.active_game),
            esc_inline(&self.recorder.status),
            esc_inline(&self.recorder.target),
            esc_inline(&self.recorder.backend),
            esc_inline(&self.recorder.res),
            esc_inline(&self.recorder.fps),
            esc_inline(&self.recorder.path_mode)
        ));
        if !self.launch_args.is_empty() {
            out.push_str(&format!(
                "- **Args:** `{}`\n",
                esc_inline_max(&self.launch_args, 140)
            ));
        }

        out.push_str("\n## Active Health Verdict (Detected Issues)\n");
        let mut issues = Vec::new();
        if self.current.cpu_sys_pct >= 20.0 {
            issues.push(format!(
                "- `[HIGH SYSTEM CPU]` `{:.1}%` system (`{:.1}%` 1-core), top thread: `{}` (`{:.1}%`)",
                self.current.cpu_sys_pct,
                self.current.cpu_core_pct,
                esc_inline(&self.current.top_thread),
                self.current.top_thread_pct
            ));
        }
        if ws_delta_mb >= 64.0 || priv_delta_mb >= 96.0 {
            issues.push(format!(
                "- `[RAM GROWTH]` WorkingSet `{:+.1} MB` (`{cur_ws_mb:.1} MB`), Private `{:+.1} MB` (`{cur_priv_mb:.1} MB`) vs startup",
                ws_delta_mb, priv_delta_mb
            ));
        }
        if to_mb(other_b) >= 180.0 {
            issues.push(format!(
                "- `[UNACCOUNTED RAM]` `{:.1} MB` outside tracked caches (D3D11/DXGI/MFT/egui/allocator)",
                to_mb(other_b)
            ));
        }
        if dropped_frames > 0 {
            issues.push(format!(
                "- `[DROPPED VIDEO FRAMES]` `{dropped_frames}` frames dropped (`enc_p99={:.2}ms`)",
                enc_p99_us as f64 / 1000.0
            ));
        }
        if self.total_errors > 0 {
            issues.push(format!(
                "- `[ERRORS RECORDED]` `{}` total errors/warnings across `{}` distinct locations (see Section 5A)",
                self.total_errors,
                self.errors.len()
            ));
        }
        if self.total_suppressed > 0 {
            issues.push(format!(
                "- `[SUPPRESSED EVENTS]` `{}` game/highlight events filtered across `{}` rules (see Section 5B)",
                self.total_suppressed,
                self.suppressions.len()
            ));
        }
        if issues.is_empty() {
            out.push_str("- `[OK]` No active CPU/RAM anomaly or runtime error flagged right now.\n");
        } else {
            for item in issues {
                out.push_str(&item);
                out.push('\n');
            }
        }

        out.push_str("\n## 1. Real-Time Process CPU, RAM & Handles\n");
        out.push_str("| Metric | Current | Delta vs Start | Session Peak |\n|---|---:|---:|---:|\n");
        out.push_str(&format!(
            "| System CPU | `{:.1}%` | `—` | `{:.1}%` |\n",
            self.current.cpu_sys_pct, self.peak_cpu_sys
        ));
        out.push_str(&format!(
            "| 1-Core Equiv CPU | `{:.1}%` | `—` | `{:.1}%` |\n",
            self.current.cpu_core_pct, self.peak_cpu_core
        ));
        out.push_str(&format!(
            "| Working Set RAM | `{cur_ws_mb:.1} MB` | `{:+.1} MB` | `{peak_ws_mb:.1} MB` |\n",
            ws_delta_mb
        ));
        out.push_str(&format!(
            "| Private Commit RAM | `{cur_priv_mb:.1} MB` | `{:+.1} MB` | `{peak_priv_mb:.1} MB` |\n",
            priv_delta_mb
        ));
        out.push_str(&format!(
            "| Active Threads | `{}` | `{:+}` | `{}` |\n",
            self.current.threads,
            self.current.threads as isize - base.threads as isize,
            self.peak_threads
        ));
        out.push_str(&format!(
            "| Handles / GDI / USER | `{}` / `{}` / `{}` | `{:+}` handles | `{}` peak handles |\n",
            self.current.handles,
            self.current.gdi_objs,
            self.current.user_objs,
            self.current.handles as i64 - base.handles as i64,
            self.peak_handles
        ));

        out.push_str("\n## 2. Memory & Pipeline Breakdown\n");
        out.push_str("| Subsystem | Current | Share of Private | Details |\n|---|---:|---:|---|\n");
        let denom = (self.current.priv_bytes.max(1)) as f64;
        out.push_str(&format!(
            "| RingBuffer | `{:.1} MB` | `{:.1}%` | dropped=`{dropped_frames}`, enc_p99=`{:.2}ms`, telem_drops=`{telem_drops}` |\n",
            to_mb(ring_b),
            (ring_b as f64 * 100.0) / denom,
            enc_p99_us as f64 / 1000.0
        ));
        out.push_str(&format!(
            "| DecodedFrameCache | `{:.1} MB` | `{:.1}%` | editor decoded frames |\n",
            to_mb(decoded_b),
            (decoded_b as f64 * 100.0) / denom
        ));
        out.push_str(&format!(
            "| ThumbnailCache (Mem) | `{:.1} MB` | `{:.1}%` | disk=`{:.1} MB` |\n",
            to_mb(thumb_mem_b),
            (thumb_mem_b as f64 * 100.0) / denom,
            to_mb(thumb_disk_b)
        ));
        out.push_str(&format!(
            "| AudioStems | `{:.1} MB` | `{:.1}%` | audio capture ring |\n",
            to_mb(stems_b),
            (stems_b as f64 * 100.0) / denom
        ));
        out.push_str(&format!(
            "| Unaccounted / Runtime & GPU | `{:.1} MB` | `{:.1}%` | D3D11/DXGI/MFT/egui/allocator heap |\n",
            to_mb(other_b),
            (other_b as f64 * 100.0) / denom
        ));

        out.push_str("\n## 3. CPU Hotspots by Thread (Top 12)\n");
        out.push_str("| TID | Thread Name | Recent CPU (1-Core) | Peak CPU (1-Core) | Total CPU Time | State |\n|---:|---|---:|---:|---:|---|\n");
        let mut thread_rows: Vec<(u32, &ThreadTrack)> =
            self.threads.iter().map(|(&tid, t)| (tid, t)).collect();
        thread_rows.sort_by(|a, b| {
            b.1.alive
                .cmp(&a.1.alive)
                .then_with(|| {
                    b.1.recent_core_pct
                        .partial_cmp(&a.1.recent_core_pct)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| b.1.total_ticks.cmp(&a.1.total_ticks))
        });
        for (tid, t) in thread_rows.into_iter().take(12) {
            let total_ms = t.total_ticks / 10_000;
            let state = if !t.alive {
                "exited"
            } else if t.recent_core_pct >= 15.0 {
                "HOT"
            } else if t.recent_core_pct >= 2.0 {
                "active"
            } else {
                "idle"
            };
            out.push_str(&format!(
                "| `{tid}` | `{}` | `{:.1}%` | `{:.1}%` | `{total_ms} ms` | `{state}` |\n",
                esc_md_cell(&t.name, 36),
                t.recent_core_pct,
                t.peak_core_pct
            ));
        }

        out.push_str("\n## 4. Resource Spikes & Action Attribution (Latest 25)\n");
        if self.spikes.is_empty() {
            out.push_str("_No significant RAM/CPU spike recorded yet._\n");
        } else {
            out.push_str("| Time | Trigger / Attributed Cause | CPU (Before->After) | RAM (Before->After) | Hot Thread | Location |\n|---|---|---|---|---|---|\n");
            for s in self.spikes.iter().rev().take(25) {
                out.push_str(&format!(
                    "| `{}` | {} | `{:.1}% -> {:.1}% ({:+.1}%)` | `{:.1} -> {:.1} MB ({:+.1} MB)` | `{}` | `{}` |\n",
                    s.ts,
                    esc_md_cell(&s.cause, 72),
                    s.cpu_before,
                    s.cpu_after,
                    s.cpu_after - s.cpu_before,
                    s.ram_before_mb,
                    s.ram_after_mb,
                    s.ram_after_mb - s.ram_before_mb,
                    esc_md_cell(&s.hot_thread, 28),
                    esc_md_cell(&s.location, 48)
                ));
            }
        }

        out.push_str("\n## 5. Errors, Panics & Suppressed Events (Grouped)\n");
        out.push_str("### 5A. Errors, Warnings & Panics (Location & Reason)\n");
        if self.errors.is_empty() {
            out.push_str("_Zero errors/warnings recorded so far._\n");
        } else {
            out.push_str("| Count | Last Time | Sev | Category | Location | CPU / RAM | Message / Reason |\n|---:|---|---|---|---|---:|---|\n");
            let mut errs: Vec<&ErrorBucket> = self.errors.values().collect();
            errs.sort_by(|a, b| b.last_seq.cmp(&a.last_seq));
            for e in errs.into_iter().take(40) {
                out.push_str(&format!(
                    "| `×{}` | `{}` | `{}` | `{}` | `{}` | `{:.1}% / {:.0}MB` | {} |\n",
                    e.count,
                    e.last_ts,
                    e.severity.label(),
                    esc_md_cell(&e.category, 26),
                    esc_md_cell(&e.location, 44),
                    e.last_cpu,
                    e.last_ram_mb,
                    esc_md_cell(&e.sample_msg, 110)
                ));
            }
        }

        out.push_str("\n### 5B. Suppressed / Dropped Events (Why Events Didn't Fire)\n");
        if self.suppressions.is_empty() {
            out.push_str("_Zero suppressed events recorded so far._\n");
        } else {
            out.push_str("| Count | Last Time | Game | Kind | Source | Phase | Drop Reason | Location | Last Detail |\n|---:|---|---|---|---|---|---|---|---|\n");
            let mut sups: Vec<&SuppressBucket> = self.suppressions.values().collect();
            sups.sort_by(|a, b| b.last_seq.cmp(&a.last_seq));
            for s in sups.into_iter().take(40) {
                out.push_str(&format!(
                    "| `×{}` | `{}` | `{}` | `{}` | `{}` | `{}` | `{}` | `{}` | {} |\n",
                    s.count,
                    s.last_ts,
                    esc_md_cell(&s.game, 20),
                    esc_md_cell(&s.kind, 24),
                    esc_md_cell(&s.source, 18),
                    esc_md_cell(&s.phase, 14),
                    esc_md_cell(&s.reason, 28),
                    esc_md_cell(&s.location, 42),
                    esc_md_cell(&s.last_detail, 48)
                ));
            }
        }

        if !self.highlights.is_empty() {
            out.push_str("\n### 5C. Highlight Window Decisions\n");
            out.push_str("| Time | Game | Decision | Kind | Kills | Window | Reason | Location |\n|---|---|---|---|---:|---:|---|---|\n");
            for h in self.highlights.iter().rev() {
                out.push_str(&format!(
                    "| `{}` | `{}` | `{}` | `{}` | `{}` | `{}` | {} | `{}` |\n",
                    h.ts,
                    esc_md_cell(&h.game, 18),
                    esc_md_cell(&h.decision, 18),
                    esc_md_cell(&h.kind, 22),
                    h.kills,
                    h.window_id,
                    esc_md_cell(&h.reason, 48),
                    esc_md_cell(&h.location, 38)
                ));
            }
        }

        out.push_str("\n## 6. Event Bus & Clean Folded Activity Timeline\n");
        out.push_str("### 6A. Accepted Events Summary (`EventBus`)\n");
        if self.events.is_empty() {
            out.push_str("_No events emitted on bus yet._\n");
        } else {
            out.push_str("| Count | Last Time | Game | Kind | Source | Conf | Last Seq | Location | Last Payload |\n|---:|---|---|---|---|---|---:|---|---|\n");
            let mut evs: Vec<&EventBucket> = self.events.values().collect();
            evs.sort_by(|a, b| b.last_order.cmp(&a.last_order));
            for e in evs.into_iter().take(40) {
                out.push_str(&format!(
                    "| `×{}` | `{}` | `{}` | `{}` | `{}` | `{}` | `{}` | `{}` | {} |\n",
                    e.count,
                    e.last_ts,
                    esc_md_cell(&e.game, 18),
                    esc_md_cell(&e.kind, 26),
                    esc_md_cell(&e.source, 16),
                    esc_md_cell(&e.confidence, 10),
                    e.last_bus_seq,
                    esc_md_cell(&e.location, 40),
                    esc_md_cell(&e.last_payload, 64)
                ));
            }
        }

        out.push_str("\n### 6B. Clean Activity Timeline (Newest First — Consecutive Duplicates Folded)\n");
        if self.timeline.is_empty() {
            out.push_str("_Waiting for activity..._\n");
        } else {
            out.push_str("| Time | Tag | Repeat | CPU% (Δ) | RAM MB (Δ) | Details | Hot Thread | Location |\n|---|---|---:|---:|---:|---|---|---|\n");
            for r in self.timeline.iter().rev() {
                let rep = if r.repeats > 1 {
                    format!("`×{}`", r.repeats)
                } else {
                    "`1`".to_string()
                };
                out.push_str(&format!(
                    "| `{}` | `{}` | {rep} | `{:.1}% ({:+.1})` | `{:.1} ({:+.1})` | {} | `{}` | `{}` |\n",
                    r.ts,
                    r.tag,
                    r.cpu_pct,
                    r.cpu_delta,
                    r.ram_mb,
                    r.ram_delta_mb,
                    esc_md_cell(&r.details, 96),
                    esc_md_cell(&r.hot_thread, 26),
                    esc_md_cell(&r.location, 42)
                ));
            }
        }

        out
    }
}

fn write_markdown_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)
    {
        let _ = f.write_all(content.as_bytes());
    }
}

fn classify_diag_severity(category: &str, message: &str) -> Severity {
    let cat = category.to_ascii_uppercase();
    let low = message.to_ascii_lowercase();
    if cat.contains("PANIC") {
        return Severity::Panic;
    }
    if cat.contains("ERROR")
        || cat.contains("FAIL")
        || cat == "DXGI_PIPELINE_RETRY"
        || cat == "DXGI_DUPLICATOR_RETRY"
    {
        return Severity::Error;
    }
    if cat.contains("WARN")
        || cat.contains("FALLBACK")
        || cat.contains("STTS")
        || cat == "LOAD_GOVERNOR"
        || cat == "CFR_GRID_RESYNC"
        || cat == "PLANNER_SEQ_START_CLAMPED"
        || cat == "CAPTURE_HEALTH" && !low.contains("reason=duplicator_init")
        || low.contains("failed")
        || low.contains("error")
    {
        return Severity::Warn;
    }
    Severity::Info
}

fn summarize_json_payload(data: &Value) -> String {
    let Some(obj) = data.as_object() else {
        return match data {
            Value::Null => String::new(),
            other => esc_inline_max(&other.to_string(), 72),
        };
    };
    if obj.is_empty() {
        return String::new();
    }
    let priority_keys = [
        "message",
        "reason",
        "kind",
        "target",
        "recording",
        "path",
        "victim",
        "weapon",
        "headshot",
        "round",
        "kills",
        "count",
        "by_local",
        "hotkey",
        "window_title",
        "changed",
        "elapsed_ms",
        "output_bytes",
    ];
    let mut parts = Vec::new();
    for k in priority_keys {
        if let Some(v) = obj.get(k) {
            parts.push(format!("{k}={}", compact_json_val(v)));
            if parts.len() >= 5 {
                break;
            }
        }
    }
    if parts.is_empty() {
        for (k, v) in obj.iter().take(4) {
            parts.push(format!("{k}={}", compact_json_val(v)));
        }
    }
    parts.join(" ")
}

fn compact_json_val(v: &Value) -> String {
    match v {
        Value::String(s) => esc_inline_max(s, 38),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::Null => "null".to_string(),
        other => esc_inline_max(&other.to_string(), 32),
    }
}

fn extract_kv(msg: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=");
    let idx = msg.find(&needle)?;
    let rest = &msg[idx + needle.len()..];
    if let Some(stripped) = rest.strip_prefix('\'') {
        let end = stripped.find('\'')?;
        return Some(stripped[..end].to_string());
    }
    let end = rest.find(' ').unwrap_or(rest.len());
    Some(rest[..end].to_string())
}

fn normalize_reason(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(64));
    let mut digits = 0usize;
    for ch in raw.chars() {
        if ch.is_ascii_digit() {
            digits += 1;
            if digits <= 2 {
                out.push(ch);
            } else if digits == 3 {
                out.push('*');
            }
        } else {
            digits = 0;
            if out.len() < 64 {
                out.push(ch);
            } else {
                break;
            }
        }
    }
    out
}

fn format_location(loc: &Location<'_>) -> String {
    let raw = loc.file().replace('\\', "/");
    let clean = raw
        .split_once("/src/")
        .map(|(_, tail)| format!("src/{tail}"))
        .unwrap_or_else(|| {
            if raw.starts_with("src/") {
                raw
            } else {
                raw.rsplit('/').next().unwrap_or(&raw).to_string()
            }
        });
    format!("{clean}:{}", loc.line())
}

fn esc_inline(s: &str) -> String {
    s.replace(['\r', '\n', '`'], " ").trim().to_string()
}

fn esc_inline_max(s: &str, max_chars: usize) -> String {
    let clean = esc_inline(s);
    if clean.chars().count() <= max_chars {
        return clean;
    }
    let mut res: String = clean.chars().take(max_chars.saturating_sub(3)).collect();
    res.push_str("...");
    res
}

fn esc_md_cell(s: &str, max_chars: usize) -> String {
    let clean = s
        .replace(['\r', '\n'], " ")
        .replace('|', "\\|")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if clean.chars().count() <= max_chars {
        return clean;
    }
    let mut res: String = clean.chars().take(max_chars.saturating_sub(3)).collect();
    res.push_str("...");
    res
}

#[inline]
fn to_mb(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(windows)]
fn read_fast_mem_bytes() -> (u64, u64) {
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
            return (pmc.working_set_size as u64, pmc.private_usage as u64);
        }
    }
    (0, 0)
}

#[cfg(not(windows))]
fn read_fast_mem_bytes() -> (u64, u64) {
    (
        LATEST_WS_BYTES.load(Ordering::Relaxed),
        LATEST_PRIV_BYTES.load(Ordering::Relaxed),
    )
}

#[cfg(windows)]
struct WinProcSampler {
    logical_cores: usize,
    prev_wall: Instant,
    prev_proc_ticks: u64,
    first_threads: HashMap<u32, ThreadTrack>,
    last_thread_snap: Instant,
    cached_threads: usize,
    cached_top_thread: String,
    cached_top_pct: f32,
}

#[cfg(windows)]
impl WinProcSampler {
    fn new(logical_cores: usize) -> Self {
        let proc_ticks = query_process_cpu_ticks();
        let now = Instant::now();
        let past = now.checked_sub(Duration::from_secs(10)).unwrap_or(now);
        Self {
            logical_cores: logical_cores.max(1),
            prev_wall: now,
            prev_proc_ticks: proc_ticks,
            first_threads: HashMap::new(),
            last_thread_snap: past,
            cached_threads: 1,
            cached_top_thread: String::new(),
            cached_top_pct: 0.0,
        }
    }

    fn threads_snapshot_placeholder(&mut self) -> HashMap<u32, ThreadTrack> {
        std::mem::take(&mut self.first_threads)
    }

    fn sample(&mut self, threads_map: &mut HashMap<u32, ThreadTrack>) -> ProcSample {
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
        #[repr(C)]
        struct FileTime {
            low: u32,
            high: u32,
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
            fn GetCurrentProcess() -> isize;
            fn K32GetProcessMemoryInfo(
                process: isize,
                ppsmemcounters: *mut ProcessMemoryCountersEx,
                cb: u32,
            ) -> i32;
            fn GetProcessHandleCount(hProcess: isize, pdwHandleCount: *mut u32) -> i32;
            fn CreateToolhelp32Snapshot(dwFlags: u32, th32ProcessID: u32) -> isize;
            fn Thread32First(hSnapshot: isize, lpte: *mut ThreadEntry32) -> i32;
            fn Thread32Next(hSnapshot: isize, lpte: *mut ThreadEntry32) -> i32;
            fn OpenThread(dwDesiredAccess: u32, bInheritHandle: i32, dwThreadId: u32) -> isize;
            fn GetThreadTimes(
                hThread: isize,
                lpCreationTime: *mut FileTime,
                lpExitTime: *mut FileTime,
                lpKernelTime: *mut FileTime,
                lpUserTime: *mut FileTime,
            ) -> i32;
            fn CloseHandle(hObject: isize) -> i32;
        }
        #[link(name = "user32")]
        extern "system" {
            fn GetGuiResources(hProcess: isize, uiFlags: u32) -> u32;
        }

        let now = Instant::now();
        let wall_ticks = (now.saturating_duration_since(self.prev_wall).as_nanos() / 100) as f64;
        self.prev_wall = now;

        let cur_proc_ticks = query_process_cpu_ticks();
        let delta_proc_ticks = cur_proc_ticks.saturating_sub(self.prev_proc_ticks) as f64;
        self.prev_proc_ticks = cur_proc_ticks;

        let (cpu_core_pct, cpu_sys_pct) = if wall_ticks > 1000.0 {
            let core_pct = ((delta_proc_ticks * 100.0) / wall_ticks)
                .clamp(0.0, (self.logical_cores as f64) * 100.0) as f32;
            let sys_pct = (core_pct / self.logical_cores as f32).clamp(0.0, 100.0);
            (core_pct, sys_pct)
        } else {
            (0.0, 0.0)
        };

        let mut ws_bytes = 0u64;
        let mut priv_bytes = 0u64;
        let mut peak_ws_bytes = 0u64;
        let mut handles = 0u32;
        let mut gdi_objs = 0u32;
        let mut user_objs = 0u32;

        unsafe {
            let hproc = GetCurrentProcess();
            let mut pmc = std::mem::zeroed::<ProcessMemoryCountersEx>();
            pmc.cb = std::mem::size_of::<ProcessMemoryCountersEx>() as u32;
            if K32GetProcessMemoryInfo(hproc, &mut pmc, pmc.cb) != 0 {
                ws_bytes = pmc.working_set_size as u64;
                priv_bytes = pmc.private_usage as u64;
                peak_ws_bytes = pmc.peak_working_set_size as u64;
            }
            let _ = GetProcessHandleCount(hproc, &mut handles);
            gdi_objs = GetGuiResources(hproc, 0);
            user_objs = GetGuiResources(hproc, 1);
        }

        if !is_enabled() {
            threads_map.clear();
            return ProcSample {
                cpu_sys_pct,
                cpu_core_pct,
                ws_bytes,
                priv_bytes,
                peak_ws_bytes,
                threads: 0,
                handles,
                gdi_objs,
                user_objs,
                top_thread: String::new(),
                top_thread_pct: 0.0,
            };
        }

        let snap_threads = now.saturating_duration_since(self.last_thread_snap)
            >= Duration::from_millis(THREAD_SAMPLE_INTERVAL_MS);

        if snap_threads {
            let thread_wall_ticks =
                (now.saturating_duration_since(self.last_thread_snap).as_nanos() / 100) as f64;
            self.last_thread_snap = now;

            for t in threads_map.values_mut() {
                t.alive = false;
            }

            let cur_pid = std::process::id();
            let mut live_threads = 0usize;
            let mut top_thread = String::new();
            let mut top_thread_pct = 0.0f32;

            unsafe {
                let snap = CreateToolhelp32Snapshot(0x0000_0004, 0);
                if snap != -1 && snap != 0 {
                    let mut te = std::mem::zeroed::<ThreadEntry32>();
                    te.dw_size = std::mem::size_of::<ThreadEntry32>() as u32;
                    if Thread32First(snap, &mut te) != 0 {
                        loop {
                            if te.th32_owner_process_id == cur_pid {
                                live_threads += 1;
                                let tid = te.th32_thread_id;
                                let h_thread = OpenThread(0x0800, 0, tid);
                                let mut t_ticks = 0u64;
                                let mut name_opt: Option<String> = None;
                                if h_thread != 0 {
                                    let mut c = FileTime { low: 0, high: 0 };
                                    let mut e = FileTime { low: 0, high: 0 };
                                    let mut k = FileTime { low: 0, high: 0 };
                                    let mut u = FileTime { low: 0, high: 0 };
                                    if GetThreadTimes(h_thread, &mut c, &mut e, &mut k, &mut u) != 0 {
                                        t_ticks = filetime_u64(k.low, k.high)
                                            .saturating_add(filetime_u64(u.low, u.high));
                                    }
                                    let need_name = threads_map
                                        .get(&tid)
                                        .is_none_or(|st| !st.name_checked);
                                    if need_name {
                                        name_opt = query_thread_name(h_thread);
                                    }
                                    let _ = CloseHandle(h_thread);
                                }

                                let entry = threads_map.entry(tid).or_insert_with(|| ThreadTrack {
                                    name: name_opt.clone().unwrap_or_else(|| format!("#{tid}")),
                                    name_checked: true,
                                    prev_ticks: t_ticks,
                                    total_ticks: t_ticks,
                                    recent_core_pct: 0.0,
                                    peak_core_pct: 0.0,
                                    last_seen: now,
                                    alive: true,
                                });
                                entry.name_checked = true;
                                if let Some(n) = name_opt {
                                    if !n.is_empty() {
                                        entry.name = n;
                                    }
                                }
                                let delta = t_ticks.saturating_sub(entry.prev_ticks);
                                entry.prev_ticks = t_ticks;
                                entry.total_ticks = t_ticks;
                                entry.last_seen = now;
                                entry.alive = true;
                                let t_pct = if thread_wall_ticks > 1000.0 {
                                    ((delta as f64 * 100.0) / thread_wall_ticks).clamp(0.0, 100.0) as f32
                                } else {
                                    0.0
                                };
                                entry.recent_core_pct = t_pct;
                                entry.peak_core_pct = entry.peak_core_pct.max(t_pct);
                                if t_pct >= top_thread_pct {
                                    top_thread_pct = t_pct;
                                    top_thread = entry.name.clone();
                                }
                            }
                            if Thread32Next(snap, &mut te) == 0 {
                                break;
                            }
                        }
                    }
                    let _ = CloseHandle(snap);
                }
            }

            if threads_map.len() > 256 {
                threads_map.retain(|_, t| t.alive || now.saturating_duration_since(t.last_seen) < Duration::from_secs(30));
            }

            self.cached_threads = live_threads.max(1);
            self.cached_top_thread = top_thread;
            self.cached_top_pct = top_thread_pct;
        }

        ProcSample {
            cpu_sys_pct,
            cpu_core_pct,
            ws_bytes,
            priv_bytes,
            peak_ws_bytes,
            threads: self.cached_threads,
            handles,
            gdi_objs,
            user_objs,
            top_thread: self.cached_top_thread.clone(),
            top_thread_pct: self.cached_top_pct,
        }
    }
}

#[cfg(windows)]
fn filetime_u64(low: u32, high: u32) -> u64 {
    ((high as u64) << 32) | (low as u64)
}

#[cfg(windows)]
fn query_process_cpu_ticks() -> u64 {
    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn GetProcessTimes(
            hProcess: isize,
            lpCreationTime: *mut FileTime,
            lpExitTime: *mut FileTime,
            lpKernelTime: *mut FileTime,
            lpUserTime: *mut FileTime,
        ) -> i32;
    }
    unsafe {
        let mut c = FileTime { low: 0, high: 0 };
        let mut e = FileTime { low: 0, high: 0 };
        let mut k = FileTime { low: 0, high: 0 };
        let mut u = FileTime { low: 0, high: 0 };
        if GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) != 0 {
            return filetime_u64(k.low, k.high).saturating_add(filetime_u64(u.low, u.high));
        }
    }
    0
}

#[cfg(windows)]
fn query_thread_name(h_thread: isize) -> Option<String> {
    type GetThreadDescFn = unsafe extern "system" fn(isize, *mut *mut u16) -> i32;
    static FN_PTR: OnceLock<Option<GetThreadDescFn>> = OnceLock::new();

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(lpModuleName: *const u16) -> isize;
        fn GetProcAddress(hModule: isize, lpProcName: *const u8) -> *const std::ffi::c_void;
        fn LocalFree(hMem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    }

    let func = *FN_PTR.get_or_init(|| unsafe {
        let k32_w: Vec<u16> = "kernel32.dll\0".encode_utf16().collect();
        let hmod = GetModuleHandleW(k32_w.as_ptr());
        if hmod == 0 {
            return None;
        }
        let proc_ptr = GetProcAddress(hmod, b"GetThreadDescription\0".as_ptr());
        if proc_ptr.is_null() {
            None
        } else {
            Some(std::mem::transmute::<*const std::ffi::c_void, GetThreadDescFn>(proc_ptr))
        }
    });

    let func = func?;
    unsafe {
        let mut ptr: *mut u16 = std::ptr::null_mut();
        if func(h_thread, &mut ptr) >= 0 && !ptr.is_null() {
            let mut len = 0usize;
            while len < 128 && *ptr.add(len) != 0 {
                len += 1;
            }
            let name = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
            let _ = LocalFree(ptr as *mut std::ffi::c_void);
            if !name.trim().is_empty() {
                return Some(name);
            }
        }
    }
    None
}

#[cfg(not(windows))]
struct WinProcSampler;

#[cfg(not(windows))]
impl WinProcSampler {
    fn new(_logical_cores: usize) -> Self {
        Self
    }

    fn threads_snapshot_placeholder(&mut self) -> HashMap<u32, ThreadTrack> {
        HashMap::new()
    }

    fn sample(&mut self, _threads_map: &mut HashMap<u32, ThreadTrack>) -> ProcSample {
        ProcSample::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_errors_suppressions_and_folds_timeline_without_spam() {
        let mut st = ProbeState::new(
            "heavi.exe".to_string(),
            6,
            ProcSample {
                cpu_sys_pct: 2.0,
                cpu_core_pct: 12.0,
                ws_bytes: 120 * 1024 * 1024,
                priv_bytes: 140 * 1024 * 1024,
                peak_ws_bytes: 120 * 1024 * 1024,
                threads: 10,
                handles: 300,
                gdi_objs: 20,
                user_objs: 15,
                top_thread: "main".to_string(),
                top_thread_pct: 4.0,
            },
            HashMap::new(),
        );

        st.handle_msg(ProbeMsg::Action {
            ts: "05:00:00.100".to_string(),
            kind: "ui.navigate".to_string(),
            detail: "Editor".to_string(),
            loc: "src/gui/mod.rs:732".to_string(),
            ws_bytes: 125 * 1024 * 1024,
            priv_bytes: 145 * 1024 * 1024,
        });

        st.apply_sample(ProcSample {
            cpu_sys_pct: 32.5,
            cpu_core_pct: 95.0,
            ws_bytes: 280 * 1024 * 1024,
            priv_bytes: 310 * 1024 * 1024,
            peak_ws_bytes: 280 * 1024 * 1024,
            threads: 14,
            handles: 340,
            gdi_objs: 22,
            user_objs: 16,
            top_thread: "clotch-video-prev".to_string(),
            top_thread_pct: 72.0,
        });
        assert_eq!(st.spikes.len(), 1);
        assert!(st.spikes[0].cause.contains("ui.navigate: Editor"));

        for i in 0..10 {
            st.handle_msg(ProbeMsg::Error {
                ts: format!("05:00:01.{i:03}"),
                sev: Severity::Error,
                category: "RECORDER_ERROR".to_string(),
                reason: format!("code=save_busy attempt={}", 100 + i),
                loc: "src/recorder/engine/saver.rs:509".to_string(),
                ws_bytes: 280 * 1024 * 1024,
                priv_bytes: 310 * 1024 * 1024,
            });
            st.handle_msg(ProbeMsg::Suppression {
                ts: format!("05:00:02.{i:03}"),
                game: "valorant".to_string(),
                kind: "player.kill".to_string(),
                source: "log".to_string(),
                reason: "non_local_attribution".to_string(),
                phase: "IN_ROUND".to_string(),
                details: "by_local=false".to_string(),
                loc: "src/games/event_mapping/combat.rs:550".to_string(),
            });
        }

        assert_eq!(st.errors.len(), 1);
        assert_eq!(st.suppressions.len(), 1);
        assert_eq!(st.errors.values().next().unwrap().count, 10);
        assert_eq!(st.suppressions.values().next().unwrap().count, 10);

        let md = st.render_markdown(Path::new("clotch_live_probe.md"));
        assert!(md.contains("Active Health Verdict"));
        assert!(md.contains("src/recorder/engine/saver.rs:509"));
        assert!(md.contains("src/games/event_mapping/combat.rs:550"));
        assert!(md.contains("clotch-video-prev"));
        assert!(md.contains("×10"));
    }
}
