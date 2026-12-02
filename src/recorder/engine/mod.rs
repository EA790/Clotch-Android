use serde_json::json;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

pub(crate) use crate::tracker::{Event, EventSink};

pub type EditorEventHook = fn(&Event, &Option<EventSink>);

static EDITOR_EVENT_HOOK: std::sync::RwLock<Option<EditorEventHook>> = std::sync::RwLock::new(None);

pub fn register_editor_event_handler(handler: EditorEventHook) {
    if let Ok(mut guard) = EDITOR_EVENT_HOOK.write() {
        *guard = Some(handler);
    }
}


pub mod governor;
pub use governor::*;

pub mod priority;

pub mod diag;

pub mod mf_runtime;
pub use mf_runtime::*;

pub mod config;

pub mod hardware;

pub mod linux_support;

pub mod storage;

#[cfg(test)]
mod config_hw_tests {
    use super::config::*;
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};
    use std::sync::MutexGuard;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct EnvGuard {
        _lock: MutexGuard<'static, ()>,
        saved: Vec<(&'static str, Option<OsString>)>,
        prev_diag_enabled: bool,
    }

    impl EnvGuard {
        fn new(vars: &[(&'static str, Option<&Path>)], raw_vars: &[(&'static str, Option<&str>)]) -> Self {
            let lock = crate::clips::metadata::CACHE_ENV_TEST_LOCK
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let prev_diag_enabled = super::super::diag::is_diagnostics_enabled();
            let mut saved = Vec::new();
            for &(k, v) in vars {
                saved.push((k, std::env::var_os(k)));
                match v {
                    Some(p) => std::env::set_var(k, p),
                    None => std::env::remove_var(k),
                }
            }
            for &(k, v) in raw_vars {
                saved.push((k, std::env::var_os(k)));
                match v {
                    Some(s) => std::env::set_var(k, s),
                    None => std::env::remove_var(k),
                }
            }
            Self {
                _lock: lock,
                saved,
                prev_diag_enabled,
            }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (k, v) in self.saved.drain(..).rev() {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
            super::super::diag::set_diagnostics_enabled(self.prev_diag_enabled);
        }
    }

    fn unique_temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "clotch_cfg_test_{}_{}_{}",
            name,
            std::process::id(),
            nanos
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    fn isolated_env(tmp: &Path) -> (EnvGuard, PathBuf) {
        #[cfg(not(windows))]
        {
            let xdg = tmp.join("xdg");
            let home = tmp.join("home");
            let cfg_dir = xdg.join("clotch");
            std::fs::create_dir_all(&cfg_dir).unwrap();
            std::fs::create_dir_all(&home).unwrap();
            let guard = EnvGuard::new(
                &[
                    ("XDG_CONFIG_HOME", Some(&xdg)),
                    ("HOME", Some(&home)),
                    ("APPDATA", None),
                    ("LOCALAPPDATA", None),
                ],
                &[],
            );
            (guard, cfg_dir)
        }
        #[cfg(windows)]
        {
            let appdata = tmp.join("appdata");
            let local_appdata = tmp.join("localappdata");
            let cfg_dir = appdata.join("Clotch");
            let data_dir = local_appdata.join("Clotch");
            let live_path = data_dir.join("live_game_state.json");
            std::fs::create_dir_all(&cfg_dir).unwrap();
            std::fs::create_dir_all(&data_dir).unwrap();
            let guard = EnvGuard::new(
                &[
                    ("APPDATA", Some(&appdata)),
                    ("LOCALAPPDATA", Some(&local_appdata)),
                    ("CLOTCH_DATA_DIR", Some(&data_dir)),
                    ("CLOTCH_CACHE_DIR", Some(&data_dir)),
                    ("CLOTCH_LIVE_STATE_PATH", Some(&live_path)),
                    ("XDG_CONFIG_HOME", None),
                    ("HOME", None),
                ],
                &[],
            );
            (guard, cfg_dir)
        }
    }

    #[test]
    fn parse_duration_secs_cases() {
        assert_eq!(parse_duration_secs("90"), Some(90));
        assert_eq!(parse_duration_secs("1:30"), Some(90));
        assert_eq!(parse_duration_secs("1h30m"), Some(5400));
        assert_eq!(parse_duration_secs("1h 30m"), Some(5400));
        assert_eq!(parse_duration_secs("90s"), Some(90));
        assert_eq!(parse_duration_secs("1.5m"), Some(90));

        assert_eq!(parse_duration_secs("1 30"), None);
        assert_eq!(parse_duration_secs("-5"), None);
        assert_eq!(parse_duration_secs("inf"), None);
        assert_eq!(parse_duration_secs("nan"), None);
        assert_eq!(parse_duration_secs("99999999999999999h"), None);
    }

    #[test]
    fn test_legacy_low_end_keys_ignored_and_omitted_on_save() {
        let tmp = unique_temp_dir("low_end_rt");
        let (_guard, cfg_dir) = isolated_env(&tmp);
        let cfg_path = cfg_dir.join("clotch_config.toml");
        std::fs::write(
            &cfg_path,
            "width = 1920\nheight = 1080\nquality = \"high\"\nfps = 60\nlow_end_mode = true\neco_mode = true\npotato_mode = true\n",
        )
        .unwrap();

        let loaded = RecorderConfig::load();
        assert_eq!(loaded.width, 1920);
        assert_eq!(loaded.height, 1080);
        assert_eq!(loaded.quality, Quality::High);
        assert_eq!(loaded.fps, Fps::Fps60);

        let saved_path = loaded.save_to_disk().unwrap();
        let saved = std::fs::read_to_string(&saved_path).unwrap();
        assert!(saved.contains("width = 1920"));
        assert!(saved.contains("height = 1080"));
        assert!(saved.contains("quality = \"high\""));
        assert!(!saved.contains("low_end_mode"));
        assert!(!saved.contains("eco_mode"));
        assert!(!saved.contains("potato_mode"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_buffer_duration_config() {
        let tmp = unique_temp_dir("buf_600");
        let (_guard, cfg_dir) = isolated_env(&tmp);
        let cfg_path = cfg_dir.join("clotch_config.toml");
        std::fs::write(&cfg_path, "buffer_duration_secs = 600\n").unwrap();

        let loaded = RecorderConfig::load();
        assert_eq!(loaded.buffer_duration_secs, 600);
        let saved_path = loaded.save_to_disk().unwrap();
        let saved = std::fs::read_to_string(&saved_path).unwrap();
        assert!(saved.contains("buffer_duration_secs = 600"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_consecutive_saves() {
        let tmp = unique_temp_dir("round_trip");
        let (_guard, cfg_dir) = isolated_env(&tmp);
        let cfg_path = cfg_dir.join("clotch_config.toml");
        let initial = "\
width = 1920
height = 1080
quality = \"high\"
fps = 60

[foreign_plugin] # trailing comment
fps = 12
custom_flag = \"keep_me\"
";
        std::fs::write(&cfg_path, initial).unwrap();

        let loaded = RecorderConfig::load();
        let p1 = loaded.save_to_disk().unwrap();
        let bytes1 = std::fs::read(&p1).unwrap();
        let p2 = loaded.save_to_disk().unwrap();
        let bytes2 = std::fs::read(&p2).unwrap();
        assert_eq!(bytes1, bytes2);

        let saved = String::from_utf8(bytes1).unwrap();
        let first_sec = saved.find('[').unwrap();
        let fps_pos = saved.find("fps = ").unwrap();
        assert!(fps_pos < first_sec);
        assert!(saved.contains("[foreign_plugin] # trailing comment"));
        assert!(saved.contains("custom_flag = \"keep_me\""));
        assert!(saved.contains("fps = 12"));

        let mut tmp_name = p1.file_name().unwrap().to_os_string();
        tmp_name.push(".tmp");
        assert!(!p1.with_file_name(tmp_name).exists());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_keybinds_override() {
        let tmp = unique_temp_dir("keybind_prio");
        let (_guard, cfg_dir) = isolated_env(&tmp);
        std::fs::write(cfg_dir.join("keybinds.toml"), "hotkey_replay = \"F1\"\n").unwrap();
        std::fs::write(cfg_dir.join("clotch_config.toml"), "hotkey_replay = \"F2\"\n").unwrap();

        let loaded = RecorderConfig::load();
        assert_eq!(loaded.keybinds.replay_clip.label, "F2");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_sort_candidates() {
        let primary = PathBuf::from("/home/u/.config/clotch/clotch_config.toml");
        let candidates = vec![
            PathBuf::from("/home/u/.config/clotch/clotch_config.toml"),
            PathBuf::from("/home/u/.config/clotch/keybinds.toml"),
            PathBuf::from("/exe/clotch_config.toml"),
        ];
        let ordered = sort_config_candidates(candidates, &primary);
        assert_eq!(
            ordered,
            vec![
                PathBuf::from("/exe/clotch_config.toml"),
                PathBuf::from("/home/u/.config/clotch/keybinds.toml"),
                PathBuf::from("/home/u/.config/clotch/clotch_config.toml"),
            ]
        );
    }
}

pub mod buffer;

pub mod encoder;

pub mod capture;
pub mod geometry;

pub use crate::audio as audio;

pub use super::formats::discord_compress;

#[allow(unused_imports)]
pub use audio::{list_input_devices, AudioInputDeviceInfo};
pub use config::{
    default_event_timing_rules, parse_duration_secs, parse_resolution_pair, AudioMode,
    CapturePolicy, Container, EventKindTimingRule, Fps, Keybind, KeybindsConfig, Quality,
    RecorderConfig, StorageConfig, StorageMode,
};
pub use discord_compress::{
    make_it_for_discord, DiscordCompressOptions, DiscordCompressResult, DEFAULT_DISCORD_TARGET_MB,
};
pub use capture::{is_clotch_self_title, is_known_game_executable, is_minecraft_java_process};
pub use hardware::SystemHardwareProfile;
pub use storage::StorageManager;

pub mod telemetry;

pub mod planner;
pub use planner::*;

pub mod worker;
pub use worker::RwLockOptStringExt;
pub mod saver;
pub use saver::{last_saved_clip, make_it_for_discord_async, play_manual_clip_sound};
pub(crate) use saver::{queue_or_save_window, spawn_save_now, spawn_save_with_snapshot, start_direct_clip};
pub(crate) use worker::{spawn_capture_workers, stop_capture};

pub(crate) struct ActiveSaveGuard(pub(crate) Arc<AtomicUsize>);

impl Drop for ActiveSaveGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) struct SessionState {
    pub(crate) active_game: Option<String>,
    pub(crate) active_pid: Option<u32>,
    pub(crate) last_pushed_pid: Option<u32>,
    pub(crate) shared_target_pid: Arc<AtomicUsize>,
    pub(crate) shared_audio_mode: Arc<AtomicUsize>,
    pub(crate) shared_audio_kbps: Arc<AtomicUsize>,
    pub(crate) shared_mic_muted: Arc<AtomicBool>,
    pub(crate) shared_separate_tracks: Arc<AtomicBool>,
    pub(crate) shared_mic_device: Arc<RwLock<Option<String>>>,
    pub(crate) shared_game_name: Arc<RwLock<Option<String>>>,
    pub(crate) captured_hwnd: Arc<AtomicUsize>,
    pub(crate) reset_capture_signal: Arc<AtomicBool>,
    pub(crate) shared_capture_paused: Arc<AtomicBool>,
    pub(crate) shared_paused_qpc: Arc<AtomicI64>,
    pub(crate) pause_enter_qpc: Option<i64>,
    pub(crate) total_paused_qpc: i64,
    pub(crate) flush_signal: Arc<AtomicBool>,
    pub(crate) flush_done: Arc<AtomicBool>,
    pub(crate) video_thread_alive: Arc<AtomicBool>,
    pub(crate) last_ensure_check: Instant,
    pub(crate) capture_cancel: Option<CancellationToken>,
    pub(crate) video_thread: Option<std::thread::JoinHandle<()>>,
    pub(crate) audio_thread: Option<std::thread::JoinHandle<()>>,
    pub(crate) planner: ClipPlanner,
    pub(crate) queued_saves: std::collections::VecDeque<ClipWindow>,
    pub(crate) active_save_count: Arc<AtomicUsize>,
    pub(crate) tracked_tasks: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    pub(crate) last_saved_seq: Arc<Mutex<Option<(std::path::PathBuf, u64)>>>,
    pub(crate) saved_window_paths: Arc<Mutex<HashMap<u64, std::path::PathBuf>>>,
    pub(crate) last_video_sig: (u32, u32, u32, config::Quality),
    pub(crate) direct_clip_until: Option<Instant>,
    pub(crate) clip_viewer_active: bool,
}

pub(crate) const MAX_SAVES: u32 = 2;
pub(crate) const MAX_QUEUED_SAVES: usize = 32;

pub(crate) fn apply_bitrate_buffer_limits(
    buffer: &buffer::RingBuffer<buffer::CompressedPacket>,
    cfg: &RecorderConfig,
) {
    let clamped_secs = cfg.buffer_duration_secs.clamp(5, 7200);
    let video_bitrate_bps = (cfg
        .quality
        .bitrate_kbps_for(cfg.fps.as_u32(), cfg.width, cfg.height) as u64)
        .saturating_mul(1000);
    let audio_tracks = if cfg.separate_audio_tracks { 10 } else { 1 };
    buffer.set_limits_for_bitrate(
        Duration::from_secs(clamped_secs),
        video_bitrate_bps,
        cfg.audio_bitrate_kbps,
        audio_tracks,
    );
    let spill_budget = buffer::spill_budget_bytes();
    let (clip_ms, clamped) = buffer.validate_retention_for_budget(
        cfg.pre_roll_secs.saturating_mul(1000),
        cfg.max_clip_duration_ms(),
        video_bitrate_bps,
        spill_budget,
    );
    buffer.apply_retention_budget(clip_ms, clamped, video_bitrate_bps, spill_budget);
}

pub(crate) fn push_tracked_task(
    tracked: &Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    handle: tokio::task::JoinHandle<()>,
) {
    let mut guard = match tracked.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    guard.retain(|h| !h.is_finished());
    guard.push(handle);
}

pub struct Recorder {
    config: Arc<RwLock<RecorderConfig>>,
    buffer: buffer::RingBuffer<buffer::CompressedPacket>,
    codec_info: Arc<Mutex<Option<encoder::CodecContextInfo>>>,
    sink: Option<EventSink>,
    cancel_token: CancellationToken,
    tracked_tasks: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    all_mf_threads_exited: Arc<AtomicBool>,
    task_handle: Option<tokio::task::JoinHandle<()>>,
}

impl Recorder {
    pub fn new(config: RecorderConfig, event_rx: broadcast::Receiver<Event>) -> Self {
        Self::with_sink_internal(config, event_rx, None)
    }

    pub fn with_sink(
        config: RecorderConfig,
        event_rx: broadcast::Receiver<Event>,
        sink: EventSink,
    ) -> Self {
        Self::with_sink_internal(config, event_rx, Some(sink))
    }

    fn with_sink_internal(
        config: RecorderConfig,
        event_rx: broadcast::Receiver<Event>,
        sink: Option<EventSink>,
    ) -> Self {
        let _ = StorageManager::resolve_clip_dir(&config.storage, None);
        StorageManager::purge_cache_dir();
        StorageManager::purge_stale_tmp_files(&config.storage);
        StorageManager::purge_part_files_on_startup(&config.storage);

        let safe_buf_secs = config.buffer_duration_secs.clamp(5, 7200);
        let max_duration = Duration::from_secs(safe_buf_secs);
        let video_cap = (config.fps.as_u32() as u64 * safe_buf_secs).min(32_768) as usize;
        let audio_cap = (safe_buf_secs * 48).min(16_384) as usize;
        let ring_buf =
            buffer::RingBuffer::new_with_capacities(max_duration, video_cap, audio_cap);
        apply_bitrate_buffer_limits(&ring_buf, &config);
        let config_arc = Arc::new(RwLock::new(config));
        let codec_info_arc = Arc::new(Mutex::new(None));
        let cancel_token = CancellationToken::new();
        let tracked_tasks = Arc::new(Mutex::new(Vec::new()));
        let all_mf_threads_exited = Arc::new(AtomicBool::new(false));

        let cfg_clone = config_arc.clone();
        let buf_clone = ring_buf.clone();
        let c_info_clone = codec_info_arc.clone();
        let sink_clone = sink.clone();
        let cancel_clone = cancel_token.clone();
        let tracked_clone = tracked_tasks.clone();
        let exited_clone = all_mf_threads_exited.clone();

        let handle = tokio::spawn(async move {
            run_event_loop(
                cfg_clone,
                buf_clone,
                c_info_clone,
                sink_clone,
                event_rx,
                cancel_clone,
                tracked_clone,
                exited_clone,
            )
            .await;
        });

        Self {
            config: config_arc,
            buffer: ring_buf,
            codec_info: codec_info_arc,
            sink,
            cancel_token,
            tracked_tasks,
            all_mf_threads_exited,
            task_handle: Some(handle),
        }
    }

    pub fn ring_buffer(&self) -> buffer::RingBuffer<buffer::CompressedPacket> {
        self.buffer.clone()
    }

    pub fn update_config(&self, new_config: RecorderConfig) {
        let mut cfg = match self.config.write() {
            Ok(g) => g,
            Err(poison) => poison.into_inner(),
        };
        config::sync_runtime_filter_switches(&new_config);
        apply_bitrate_buffer_limits(&self.buffer, &new_config);
        *cfg = new_config;
    }

    pub async fn reload_config(&self, new_config: RecorderConfig) {
        self.update_config(new_config);
    }

    pub fn set_mic_muted(&self, muted: bool) {
        if let Ok(mut cfg) = self.config.write() {
            cfg.mic_muted = muted;
        }
    }

    pub fn is_mic_muted(&self) -> bool {
        self.config.read().map(|c| c.mic_muted).unwrap_or(false)
    }

    pub fn share_anonymous_stats(&self) -> bool {
        self.config
            .read()
            .map(|c| c.share_anonymous_stats)
            .unwrap_or(false)
    }

    pub fn set_share_anonymous_stats(&self, enabled: bool) {
        if let Ok(mut cfg) = self.config.write() {
            cfg.share_anonymous_stats = enabled;
        }
        let _ = crate::stats::persist_share_anonymous_stats(enabled);
        if let Some(ref s) = self.sink {
            s.emit(
                "settings.privacy.share_anonymous_stats",
                None,
                json!({
                    "path": crate::stats::PRIVACY_SETTING_PATH,
                    "share_anonymous_stats": enabled,
                    "enabled": enabled,
                    "status": if enabled { "On" } else { "Off" },
                }),
            );
        }
    }

    pub fn current_config(&self) -> RecorderConfig {
        lock_config(&self.config)
    }

    pub fn shared_config(&self) -> Arc<RwLock<RecorderConfig>> {
        self.config.clone()
    }

    pub fn list_microphones() -> Vec<audio::AudioInputDeviceInfo> {
        audio::list_input_devices()
    }

    pub async fn make_it_for_discord(
        &self,
        input_path: impl Into<std::path::PathBuf>,
        target_mb: Option<f64>,
    ) -> Result<DiscordCompressResult, String> {
        let in_path = input_path.into();
        let opts = DiscordCompressOptions {
            target_mb: target_mb.unwrap_or(DEFAULT_DISCORD_TARGET_MB),
            output_path: None,
            max_fps: None,
            prefer_hardware: true,
            ..Default::default()
        };
        let sink_clone = self.sink.clone();
        make_it_for_discord_async(in_path, opts, sink_clone).await
    }

    pub async fn shutdown(mut self) {
        self.cancel_token.cancel();
        let mut event_loop_clean = true;
        if let Some(handle) = self.task_handle.take() {
            if tokio::time::timeout(Duration::from_millis(4000), handle)
                .await
                .is_err()
            {
                event_loop_clean = false;
            }
        }
        let pending_tasks: Vec<tokio::task::JoinHandle<()>> = {
            let mut guard = match self.tracked_tasks.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            std::mem::take(&mut *guard)
        };
        let mut all_bg_joined = true;
        let bg_deadline = Instant::now() + Duration::from_millis(3000);
        for h in pending_tasks {
            if h.is_finished() {
                continue;
            }
            let rem = bg_deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() || tokio::time::timeout(rem, h).await.is_err() {
                all_bg_joined = false;
            }
        }
        self.buffer.clear();
        let capture_clean = self.all_mf_threads_exited.load(Ordering::Acquire);
        if !(event_loop_clean && capture_clean && all_bg_joined) {
            diag::log_line(
                "MF_SHUTDOWN_FORCED",
                &format!(
                    "event_loop_clean={} capture_clean={} all_bg_joined={}",
                    event_loop_clean, capture_clean, all_bg_joined
                ),
            );
        }
        shutdown_media_foundation();
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.cancel_token.cancel();
    }
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn extract_clean_window_app_name(raw_title: &str) -> String {
    let trimmed = raw_title.trim();
    if trimmed.is_empty() || capture::is_clotch_self_title(trimmed) {
        return "Desktop".to_string();
    }
    let lower = trimmed.to_lowercase();
    if lower.contains("minecraft") || lower.contains("lunar client") || lower.contains("badlion") || lower.contains("feather client") {
        return "Minecraft".to_string();
    }
    if lower.contains("discord") || lower.contains("vesktop") {
        return "Discord".to_string();
    }
    if lower.contains("teamspeak") {
        return "TeamSpeak".to_string();
    }
    if lower.contains("telegram") {
        return "Telegram".to_string();
    }
    if lower.contains("whatsapp") {
        return "WhatsApp".to_string();
    }
    if lower.contains("youtube") {
        return "YouTube".to_string();
    }
    if lower.contains("twitch") {
        return "Twitch".to_string();
    }
    if lower.contains("spotify") {
        return "Spotify".to_string();
    }
    if lower.contains("netflix") {
        return "Netflix".to_string();
    }
    if lower.contains("roblox") {
        return "Roblox".to_string();
    }
    if lower.contains("grand theft auto") || lower.contains("gta v") || lower.contains("fivem") {
        return "GTA_V".to_string();
    }
    if lower.contains("elden ring") {
        return "Elden_Ring".to_string();
    }
    if lower.contains("cyberpunk") {
        return "Cyberpunk_2077".to_string();
    }
    if lower.contains("fc 27") || lower.contains("fc27") {
        return "FC27".to_string();
    }
    if lower.contains("fc 26") || lower.contains("fc26") {
        return "FC26".to_string();
    }
    if lower.contains("efootball") {
        return "eFootball".to_string();
    }
    if lower.contains("ea sports fc") || lower.contains("fifa") {
        return "EA_Sports_FC".to_string();
    }
    let separators = [" - ", " \u{2014} ", " \u{2013} ", " | "];
    let candidate = separators
        .iter()
        .filter_map(|sep| trimmed.rsplit_once(sep))
        .max_by_key(|(before, _)| before.len())
        .map(|(_, after)| after.trim())
        .unwrap_or(trimmed);
    let base = if candidate.is_empty() { trimmed } else { candidate };
    let clean = storage::StorageManager::sanitize_folder_name(base);
    if clean.is_empty() || clean == "UnknownGame" {
        "Game_Clip".to_string()
    } else {
        clean
    }
}

pub(crate) fn lock_config(arc: &Arc<RwLock<RecorderConfig>>) -> RecorderConfig {
    match arc.read() {
        Ok(g) => g.clone(),
        Err(poison) => poison.into_inner().clone(),
    }
}

pub(crate) fn emit_error(sink: &Option<EventSink>, kind: &str, msg: &str) {
    diag::log_line("RECORDER_ERROR", &format!("code={kind} message={msg}"));
    if let Some(ref s) = sink {
        s.emit(
            "recorder.error",
            None,
            json!({ "error": kind, "code": kind, "message": msg }),
        );
    }
}

async fn run_event_loop(
    config: Arc<RwLock<RecorderConfig>>,
    buffer: buffer::RingBuffer<buffer::CompressedPacket>,
    codec_info: Arc<Mutex<Option<encoder::CodecContextInfo>>>,
    sink: Option<EventSink>,
    mut event_rx: broadcast::Receiver<Event>,
    cancel_token: CancellationToken,
    tracked_tasks: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    all_mf_threads_exited: Arc<AtomicBool>,
) {
    let init_cfg = lock_config(&config);
    crate::tracker::set_experimental_hud_pixel_enabled(init_cfg.auto_clip_visual_detection);
    let mut init_planner = ClipPlanner::new(init_cfg.clone());
    init_planner.set_effective_retention_ms(buffer.effective_retention_ms());
    let mut state = SessionState {
        active_game: None,
        active_pid: None,
        last_pushed_pid: None,
        shared_target_pid: Arc::new(AtomicUsize::new(0)),
        shared_audio_mode: Arc::new(AtomicUsize::new(init_cfg.audio.to_usize())),
        shared_audio_kbps: Arc::new(AtomicUsize::new(init_cfg.audio_bitrate_kbps as usize)),
        shared_mic_muted: Arc::new(AtomicBool::new(init_cfg.mic_muted)),
        shared_separate_tracks: Arc::new(AtomicBool::new(init_cfg.separate_audio_tracks)),
        shared_mic_device: Arc::new(RwLock::new(init_cfg.mic_device.clone())),
        shared_game_name: Arc::new(RwLock::new(None)),
        captured_hwnd: Arc::new(AtomicUsize::new(0)),
        reset_capture_signal: Arc::new(AtomicBool::new(false)),
        shared_capture_paused: Arc::new(AtomicBool::new(false)),
        shared_paused_qpc: Arc::new(AtomicI64::new(0)),
        pause_enter_qpc: None,
        total_paused_qpc: 0,
        flush_signal: Arc::new(AtomicBool::new(false)),
        flush_done: Arc::new(AtomicBool::new(false)),
        video_thread_alive: Arc::new(AtomicBool::new(false)),
        last_ensure_check: Instant::now() - Duration::from_secs(2),
        capture_cancel: None,
        video_thread: None,
        audio_thread: None,
        planner: init_planner,
        queued_saves: std::collections::VecDeque::new(),
        active_save_count: Arc::new(AtomicUsize::new(0)),
        tracked_tasks,
        last_saved_seq: Arc::new(Mutex::new(None)),
        saved_window_paths: Arc::new(Mutex::new(HashMap::new())),
        last_video_sig: (init_cfg.width, init_cfg.height, init_cfg.fps.as_u32(), init_cfg.quality),
        direct_clip_until: None,
        clip_viewer_active: false,
    };

    let save_tasks = Arc::new(tokio::sync::Semaphore::new(MAX_SAVES as usize));

    if init_cfg.capture_policy == config::CapturePolicy::DesktopAlways {
        ensure_capture(
            &mut state,
            &config,
            &buffer,
            &codec_info,
            &sink,
            &cancel_token,
            "Desktop".to_string(),
            None,
        )
        .await;
    } else if let Some(ref s) = sink {
        s.emit(
            "recorder.status",
            None,
            json!({
                "recording": false,
                "target": "Idle",
            }),
        );
    }

    loop {
        let now_inst = Instant::now();
        let mut wake_at = if !state.queued_saves.is_empty() {
            now_inst + Duration::from_millis(100)
        } else if state.active_game.is_some()
            || (!state.clip_viewer_active
                && config
                    .read()
                    .map(|c| c.capture_policy == config::CapturePolicy::DesktopAlways)
                    .unwrap_or(false))
        {
            now_inst + Duration::from_secs(2)
        } else {
            now_inst + Duration::from_secs(60)
        };
        if let Some(dl) = state.planner.next_deadline_instant() {
            wake_at = wake_at.min(dl);
        }
        if let Some(until) = state.direct_clip_until {
            wake_at = wake_at.min(until);
        }
        tokio::select! {
            _ = cancel_token.cancelled() => {
                let capture_joined = stop_capture(&mut state).await;
                all_mf_threads_exited.store(capture_joined, Ordering::Release);
                state.planner.config = lock_config(&config);
                state.planner.set_effective_retention_ms(buffer.effective_retention_ms());
                for win in state.planner.flush_all() {
                    queue_or_save_window(
                        win,
                        &mut state,
                        &config,
                        &buffer,
                        &codec_info,
                        &sink,
                        &save_tasks,
                    )
                    .await;
                }
                while let Some(queued_win) = state.queued_saves.pop_front() {
                    spawn_save_now(
                        queued_win,
                        &mut state,
                        &config,
                        &buffer,
                        &codec_info,
                        &sink,
                        &save_tasks,
                    )
                    .await;
                }
                break;
            }
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(wake_at)) => {
                let now = Instant::now();
                if let Some(until) = state.direct_clip_until {
                    if now >= until {
                        state.direct_clip_until = None;
                    }
                }
                state.planner.config = lock_config(&config);
                state.planner.set_effective_retention_ms(buffer.effective_retention_ms());
                let expired_windows = state.planner.advance_to_ms(now_ms());
                for win in expired_windows {
                    queue_or_save_window(
                        win,
                        &mut state,
                        &config,
                        &buffer,
                        &codec_info,
                        &sink,
                        &save_tasks,
                    )
                    .await;
                }
                if state.active_save_count.load(Ordering::Acquire) == 0 {
                    if let Some(queued_win) = state.queued_saves.pop_front() {
                        spawn_save_now(
                            queued_win,
                            &mut state,
                            &config,
                            &buffer,
                            &codec_info,
                            &sink,
                            &save_tasks,
                        )
                        .await;
                    }
                }
                let desktop_always = config
                    .read()
                    .map(|c| c.capture_policy == config::CapturePolicy::DesktopAlways)
                    .unwrap_or(false);
                let should_capture_idle = (desktop_always && !state.clip_viewer_active)
                    || state.direct_clip_until.is_some();
                if state.active_game.is_some() || should_capture_idle {
                    if state.last_ensure_check.elapsed() >= Duration::from_secs(1) {
                        state.last_ensure_check = Instant::now();
                        sync_idle_desktop_capture(
                            &mut state,
                            &config,
                            &buffer,
                            &codec_info,
                            &sink,
                            &cancel_token,
                            false,
                        )
                        .await;
                    }
                } else {
                    sync_idle_desktop_capture(
                        &mut state,
                        &config,
                        &buffer,
                        &codec_info,
                        &sink,
                        &cancel_token,
                        false,
                    )
                    .await;
                }
            }
            res = event_rx.recv() => {
                match res {
                    Ok(event) => {
                        handle_event(
                            &event,
                            &mut state,
                            &config,
                            &buffer,
                            &codec_info,
                            &sink,
                            &cancel_token,
                            &save_tasks,
                        ).await;
                    }
                    Err(broadcast::error::RecvError::Lagged(missed)) => {
                        emit_error(&sink, "event_bus_lagged", &format!("missed {missed} events"));
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        let capture_joined = stop_capture(&mut state).await;
                        all_mf_threads_exited.store(capture_joined, Ordering::Release);
                        buffer.clear();
                        break;
                    }
                }
            }
        }
    }
}

async fn ensure_capture(
    state: &mut SessionState,
    config: &Arc<RwLock<RecorderConfig>>,
    buffer: &buffer::RingBuffer<buffer::CompressedPacket>,
    codec_info: &Arc<Mutex<Option<encoder::CodecContextInfo>>>,
    sink: &Option<EventSink>,
    parent_cancel: &CancellationToken,
    game_name: String,
    target_pid: Option<u32>,
) {
    if state.last_pushed_pid != target_pid {
        state.last_pushed_pid = target_pid;
        state
            .shared_target_pid
            .store(target_pid.unwrap_or(0) as usize, Ordering::Release);
    }
    if let Ok(cfg_g) = config.try_read() {
        state
            .shared_audio_mode
            .store(cfg_g.audio.to_usize(), Ordering::Relaxed);
        state
            .shared_audio_kbps
            .store(cfg_g.audio_bitrate_kbps as usize, Ordering::Relaxed);
        state
            .shared_mic_muted
            .store(cfg_g.mic_muted, Ordering::Relaxed);
        state
            .shared_separate_tracks
            .store(cfg_g.separate_audio_tracks, Ordering::Relaxed);
        if let Ok(mut md) = state.shared_mic_device.try_write() {
            if *md != cfg_g.mic_device {
                *md = cfg_g.mic_device.clone();
            }
        }
    }
    if let Ok(mut g) = state.shared_game_name.write() {
        if game_name.eq_ignore_ascii_case("desktop") {
            *g = None;
        } else {
            *g = Some(game_name.clone());
        }
    }

    let video_dead = match &state.video_thread {
        Some(h) => h.is_finished(),
        None => true,
    };
    let audio_enabled = state.shared_audio_mode.load(Ordering::Relaxed) != AudioMode::None.to_usize();
    let audio_dead = if cfg!(windows) && audio_enabled {
        match &state.audio_thread {
            Some(h) => h.is_finished(),
            None => true,
        }
    } else {
        false
    };

    if video_dead || audio_dead {
        if state.capture_cancel.is_some() || state.video_thread.is_some() || state.audio_thread.is_some() {
            stop_capture(state).await;
        }
        let token = parent_cancel.child_token();
        let target_label = game_name.clone();
        state.total_paused_qpc = 0;
        state.shared_paused_qpc.store(0, Ordering::Release);
        buffer.set_pause_offset_ms(0);
        state.pause_enter_qpc = if state.shared_capture_paused.load(Ordering::Acquire) {
            Some(capture::query_qpc())
        } else {
            None
        };
        let (v_handle, a_handle) = spawn_capture_workers(
            config.clone(),
            buffer.clone(),
            codec_info.clone(),
            sink.clone(),
            token.clone(),
            Some(game_name),
            target_pid,
            state.shared_target_pid.clone(),
            state.shared_audio_mode.clone(),
            state.shared_audio_kbps.clone(),
            state.shared_mic_muted.clone(),
            state.shared_separate_tracks.clone(),
            state.shared_mic_device.clone(),
            state.shared_game_name.clone(),
            state.captured_hwnd.clone(),
            state.reset_capture_signal.clone(),
            state.shared_capture_paused.clone(),
            state.shared_paused_qpc.clone(),
            state.flush_signal.clone(),
            state.flush_done.clone(),
            state.video_thread_alive.clone(),
        );
        state.capture_cancel = Some(token);
        state.video_thread = v_handle;
        state.audio_thread = a_handle;
        let is_paused = state.shared_capture_paused.load(Ordering::Acquire);
        if let Some(ref s) = sink {
            s.emit(
                "recorder.status",
                None,
                json!({
                    "recording": !is_paused,
                    "target": if is_paused { "Paused (Clip Viewer)" } else { target_label.as_str() },
                    "pid": if is_paused { None } else { target_pid },
                }),
            );
        }
    }
}

async fn sync_idle_desktop_capture(
    state: &mut SessionState,
    config: &Arc<RwLock<RecorderConfig>>,
    buffer: &buffer::RingBuffer<buffer::CompressedPacket>,
    codec_info: &Arc<Mutex<Option<encoder::CodecContextInfo>>>,
    sink: &Option<EventSink>,
    parent_cancel: &CancellationToken,
    emit_when_active: bool,
) {
    let desktop_always = lock_config(config).capture_policy == config::CapturePolicy::DesktopAlways;
    let game_or_direct = state.active_game.is_some() || state.direct_clip_until.is_some();
    let warm_running = state.capture_cancel.is_some()
        || state.video_thread.is_some()
        || state.audio_thread.is_some();
    let paused_for_viewer = !game_or_direct && desktop_always && state.clip_viewer_active;
    let keep_warm = game_or_direct
        || (desktop_always && (!state.clip_viewer_active || warm_running));
    let was_paused = state.shared_capture_paused.load(Ordering::Acquire);
    if paused_for_viewer != was_paused {
        let cur_qpc = capture::query_qpc();
        if paused_for_viewer {
            state.pause_enter_qpc = Some(cur_qpc);
        } else if let Some(enter_qpc) = state.pause_enter_qpc.take() {
            let delta = cur_qpc.saturating_sub(enter_qpc).max(0);
            state.total_paused_qpc = state.total_paused_qpc.saturating_add(delta);
            state
                .shared_paused_qpc
                .store(state.total_paused_qpc, Ordering::Release);
            let qpc_freq = capture::query_qpc_freq().max(1) as u128;
            let pts_off =
                ((state.total_paused_qpc.max(0) as u128).saturating_mul(1000) / qpc_freq) as u64;
            buffer.set_pause_offset_ms(pts_off);
        }
    }
    state
        .shared_capture_paused
        .store(paused_for_viewer, Ordering::Release);
    if keep_warm {
        let game_label = state
            .active_game
            .clone()
            .unwrap_or_else(|| "Desktop".to_string());
        let pid = state.active_pid;
        ensure_capture(
            state,
            config,
            buffer,
            codec_info,
            sink,
            parent_cancel,
            game_label.clone(),
            pid,
        )
        .await;
        if emit_when_active {
            if let Some(ref s) = sink {
                s.emit(
                    "recorder.status",
                    None,
                    json!({
                        "recording": !paused_for_viewer,
                        "target": if paused_for_viewer {
                            "Paused (Clip Viewer)"
                        } else {
                            game_label.as_str()
                        },
                        "pid": if paused_for_viewer { None } else { pid },
                    }),
                );
            }
        }
    } else if warm_running {
        let _ = stop_capture(state).await;
        let has_pending_save = state.active_save_count.load(Ordering::Acquire) > 0
            || !state.queued_saves.is_empty()
            || state.planner.open_window.is_some();
        if !has_pending_save {
            buffer.clear();
        }
        if let Some(ref s) = sink {
            s.emit(
                "recorder.status",
                None,
                json!({
                    "recording": false,
                    "target": "Idle",
                }),
            );
        }
    }
}

fn apply_pending_upgrades(state: &mut SessionState, sink: &Option<EventSink>) {
    let upgrades = state.planner.take_metadata_upgrades();
    if upgrades.is_empty() {
        return;
    }
    let paths_map = match state.saved_window_paths.lock() {
        Ok(g) => g.clone(),
        Err(p) => p.into_inner().clone(),
    };
    for upg in upgrades {
        if let Some(clip_path) = paths_map.get(&upg.window_id) {
            let _ = saver::apply_clip_metadata_upgrade(clip_path, &upg, sink);
        }
    }
}

fn resolve_live_event_for_planning(event: &Event, cfg: &RecorderConfig) -> Event {
    let resolved_ms = telemetry::resolve_event_occurrence_ms_with_config(event, cfg);
    let already_compensated = event
        .data
        .get("latency_compensated")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        || event
            .data
            .get("pts_is_capture_time")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
    let mut out = event.clone();
    out.at_ms = resolved_ms;
    if let Some(obj) = out.data.as_object_mut() {
        if event.at_ms > 0 && resolved_ms != event.at_ms && !obj.contains_key("raw_arrival_ms") {
            obj.insert("raw_arrival_ms".to_string(), serde_json::json!(event.at_ms));
        }
        if !already_compensated {
            if let Some(seq_ms) = obj.get("sequence_start_ms").and_then(|v| v.as_u64()).filter(|&v| v > 0 && v <= event.at_ms) {
                let delta = event.at_ms.saturating_sub(resolved_ms);
                let shifted = seq_ms.saturating_sub(delta).min(resolved_ms);
                obj.insert("sequence_start_ms".to_string(), serde_json::json!(shifted));
            }
        }
        obj.insert("latency_compensated".to_string(), serde_json::json!(true));
    }
    out
}

fn should_adopt_updated_pid(
    switched_game: bool,
    cur_pid: Option<u32>,
    new_pid: Option<u32>,
    cur_hwnd_valid: bool,
    cur_pid_has_window: bool,
    new_pid_has_window: bool,
    is_pid_update_event: bool,
) -> bool {
    let Some(np) = new_pid else {
        return false;
    };
    if switched_game || cur_pid.is_none() {
        return true;
    }
    if cur_pid == Some(np) {
        return false;
    }
    if !cur_hwnd_valid || !cur_pid_has_window {
        return new_pid_has_window || !cur_hwnd_valid;
    }
    is_pid_update_event && new_pid_has_window
}

fn should_force_capture_hwnd_reset(cur_pid_valid: bool, switched_game: bool, switched_pid: bool) -> bool {
    switched_game || switched_pid || !cur_pid_valid
}

async fn handle_event(
    event: &Event,
    state: &mut SessionState,
    config: &Arc<RwLock<RecorderConfig>>,
    buffer: &buffer::RingBuffer<buffer::CompressedPacket>,
    codec_info: &Arc<Mutex<Option<encoder::CodecContextInfo>>>,
    sink: &Option<EventSink>,
    parent_cancel: &CancellationToken,
    save_tasks: &Arc<tokio::sync::Semaphore>,
) {
    let cfg_snap = lock_config(config);
    let resolved_event_owned = resolve_live_event_for_planning(event, &cfg_snap);
    let event = &resolved_event_owned;
    let _ = telemetry::record_event_with_config(event, None, Some(&cfg_snap));
    match event.kind.as_str() {
        k if k.starts_with("stats.") => {
            return;
        }
        "round.start" | "round.freezetime" | "round.over" | "round.end" | "match.end" | "match.leave" => {
            if matches!(event.kind.as_str(), "match.end" | "match.leave") {
                crate::tracker::clear_live_phase();
            } else if event.kind == "round.start" && !event.game.is_empty() {
                crate::tracker::set_live_phase(&event.game, "INGAME", event.pid);
            }
            if let Some(ref active) = state.active_game {
                if !event.game.is_empty()
                    && !event.game.eq_ignore_ascii_case("system")
                    && crate::games::definitions::canonical_game_key(active)
                        != crate::games::definitions::canonical_game_key(event.game.as_ref())
                {
                    diag::log_event_suppression(
                        &event.game,
                        &event.kind,
                        &event.source,
                        "active_game_mismatch",
                        &crate::tracker::current_live_phase(),
                        &format!("active_game={active}"),
                    );
                    return;
                }
            }
            state.planner.config = lock_config(config);
            let flushed = state.planner.ingest_event(event);
            for win in flushed {
                queue_or_save_window(
                    win,
                    state,
                    config,
                    buffer,
                    codec_info,
                    sink,
                    save_tasks,
                )
                .await;
            }
            if let Ok(mut g) = state.last_saved_seq.lock() {
                *g = None;
            }
            return;
        }
        "player.death" => {
            if let Some(ref active) = state.active_game {
                if !event.game.is_empty()
                    && !event.game.eq_ignore_ascii_case("system")
                    && crate::games::definitions::canonical_game_key(active)
                        != crate::games::definitions::canonical_game_key(event.game.as_ref())
                {
                    diag::log_event_suppression(
                        &event.game,
                        &event.kind,
                        &event.source,
                        "active_game_mismatch",
                        &crate::tracker::current_live_phase(),
                        &format!("active_game={active}"),
                    );
                    return;
                }
            }
            state.planner.config = lock_config(config);
            let _ = state.planner.ingest_event(event);
            if let Ok(mut g) = state.last_saved_seq.lock() {
                *g = None;
            }
            return;
        }
        "match.map_load" | "presence.update" => {
            let has_real_game = !event.game.is_empty()
                && !event.game.eq_ignore_ascii_case("system")
                && !event.game.eq_ignore_ascii_case("desktop");
            if has_real_game {
                if let Some(ls) = event
                    .data
                    .get("session_loop_state")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    crate::tracker::set_live_phase(&event.game, ls, event.pid);
                } else if event.kind == "match.map_load" {
                    crate::tracker::set_live_phase(&event.game, "INGAME", event.pid);
                }
            }
            let has_map_payload = event
                .data
                .get("map")
                .and_then(|v| v.as_str())
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);
            if let Some(ref active) = state.active_game {
                if has_real_game
                    && crate::games::definitions::canonical_game_key(active)
                        != crate::games::definitions::canonical_game_key(event.game.as_ref())
                {
                    if event.kind == "match.map_load" && has_map_payload {
                        if let Ok(mut g) = state.last_saved_seq.lock() {
                            *g = None;
                        }
                        state.active_game = Some(event.game.to_string());
                    } else {
                        diag::log_event_suppression(
                            &event.game,
                            &event.kind,
                            &event.source,
                            "active_game_mismatch",
                            &crate::tracker::current_live_phase(),
                            &format!("active_game={active}"),
                        );
                        return;
                    }
                }
            } else if has_real_game && has_map_payload {
                state.active_game = Some(event.game.to_string());
            }
            state.planner.config = lock_config(config);
            let flushed = state.planner.ingest_event(event);
            for win in flushed {
                queue_or_save_window(
                    win,
                    state,
                    config,
                    buffer,
                    codec_info,
                    sink,
                    save_tasks,
                )
                .await;
            }
        }
        "game.started" | "game.pid_updated" | "match.start" => {
            let pid = event.pid.or_else(|| {
                event
                    .data
                    .get("pid")
                    .and_then(|v| v.as_u64())
                    .map(|p| p as u32)
            });
            let new_game = event.game.to_string();
            let new_key = crate::games::definitions::canonical_game_key(&new_game);
            let prev_key = state
                .active_game
                .as_deref()
                .map(crate::games::definitions::canonical_game_key);
            let switched_game = prev_key.as_deref().map_or(true, |pk| pk != new_key);
            let cur_hwnd = state.captured_hwnd.load(Ordering::Acquire);
            let window_missing = cur_hwnd == 0 || cur_hwnd == usize::MAX;
            #[cfg(windows)]
            let (cur_hwnd_valid, cur_pid_has_window, new_pid_has_window) = {
                let hvalid = !window_missing
                    && capture::is_valid_game_window(windows::Win32::Foundation::HWND(
                        cur_hwnd as *mut _,
                    ));
                let cur_win = state
                    .active_pid
                    .filter(|&p| p != 0)
                    .and_then(capture::find_window_by_pid)
                    .is_some();
                let new_win = pid
                    .filter(|&p| p != 0)
                    .and_then(capture::find_window_by_pid)
                    .is_some();
                (hvalid, cur_win, new_win)
            };
            #[cfg(not(windows))]
            let (cur_hwnd_valid, cur_pid_has_window, new_pid_has_window) =
                (!window_missing, state.active_pid.is_some(), pid.is_some());
            let adopt_new_pid = should_adopt_updated_pid(
                switched_game,
                state.active_pid,
                pid,
                cur_hwnd_valid,
                cur_pid_has_window,
                new_pid_has_window,
                event.kind == "game.pid_updated",
            );
            let switched_pid = !switched_game && adopt_new_pid;

            state.planner.config = lock_config(config);
            if switched_game && prev_key.is_some() {
                let flushed = state.planner.flush_all();
                for mut prev_h in flushed {
                    prev_h.recompute_bounds_with_retention(
                        &state.planner.config,
                        false,
                        state.planner.effective_retention_ms,
                    );
                    let game_only_snap = prev_h.primary_highlight
                        != crate::clips::CanonicalHighlightKind::Manual
                        && !prev_h.manual_attached
                        && !crate::clips::is_non_game_app_label(&prev_h.game);
                    let pts_off = buffer.pause_offset_ms();
                    let pre_snap = buffer.snapshot_window(
                        prev_h.window_start_ms.saturating_sub(pts_off),
                        prev_h.window_end_ms.saturating_sub(pts_off),
                        game_only_snap,
                    );
                    spawn_save_with_snapshot(
                        prev_h,
                        Some(pre_snap),
                        state,
                        config,
                        buffer,
                        codec_info,
                        sink,
                        save_tasks,
                    )
                    .await;
                }
                if let Ok(mut g) = state.last_saved_seq.lock() {
                    *g = None;
                }
            }

            if !new_game.is_empty() && !new_game.eq_ignore_ascii_case("desktop") {
                crate::tracker::set_live_phase(
                    &new_game,
                    if event.kind == "match.start" { "INGAME" } else { "LIVE" },
                    if adopt_new_pid { pid } else { state.active_pid },
                );
            }
            let _ = state.planner.ingest_event(event);
            if switched_game {
                state.active_game = Some(new_game.clone());
            }
            if adopt_new_pid {
                state.active_pid = pid;
            }
            if should_force_capture_hwnd_reset(cur_hwnd_valid || cur_pid_has_window, switched_game, switched_pid) {
                state.captured_hwnd.store(0, Ordering::Release);
                state.reset_capture_signal.store(true, Ordering::Release);
            }
            ensure_capture(
                state,
                config,
                buffer,
                codec_info,
                sink,
                parent_cancel,
                new_game.clone(),
                state.active_pid,
            )
            .await;
            if let Some(ref s) = sink {
                s.emit(
                    "recorder.status",
                    None,
                    json!({
                        "recording": true,
                        "target": new_game,
                        "pid": state.active_pid,
                    }),
                );
            }
        }
        "game.stopped" => {
            if let Some(ref current) = state.active_game {
                if crate::games::definitions::canonical_game_key(event.game.as_ref()) != crate::games::definitions::canonical_game_key(current.as_str()) {
                    diag::log_event_suppression(
                        &event.game,
                        &event.kind,
                        &event.source,
                        "active_game_mismatch",
                        &crate::tracker::current_live_phase(),
                        &format!("active_game={current}"),
                    );
                    return;
                }
            }
            crate::tracker::clear_live_phase();
            state.active_pid = None;
            state.last_pushed_pid = None;
            state.shared_target_pid.store(0, Ordering::Release);

            state.planner.config = lock_config(config);
            let flushed = state.planner.ingest_event(event);
            for mut h in flushed {
                h.recompute_bounds_with_retention(
                    &state.planner.config,
                    false,
                    state.planner.effective_retention_ms,
                );
                let game_only_snap = h.primary_highlight
                    != crate::clips::CanonicalHighlightKind::Manual
                    && !h.manual_attached
                    && !crate::clips::is_non_game_app_label(&h.game);
                let pts_off = buffer.pause_offset_ms();
                let pre_snap = buffer.snapshot_window(
                    h.window_start_ms.saturating_sub(pts_off),
                    h.window_end_ms.saturating_sub(pts_off),
                    game_only_snap,
                );
                spawn_save_with_snapshot(
                    h,
                    Some(pre_snap),
                    state,
                    config,
                    buffer,
                    codec_info,
                    sink,
                    save_tasks,
                )
                .await;
            }
            state.active_game = None;
            state.planner.active_game = None;
            if let Ok(mut g) = state.last_saved_seq.lock() {
                *g = None;
            }
            state.captured_hwnd.store(0, Ordering::Release);
            state.reset_capture_signal.store(true, Ordering::Release);
            sync_idle_desktop_capture(
                state,
                config,
                buffer,
                codec_info,
                sink,
                parent_cancel,
                true,
            )
            .await;
        }
        "manual.direct_clip" => {
            let cfg = lock_config(config);
            let ev_at_ms = if event.at_ms > 0 { event.at_ms } else { now_ms() };
            let ret_ms = buffer.effective_retention_ms();
            let direct_ms = cfg
                .direct_clip_duration_secs
                .clamp(3, 3600)
                .saturating_mul(1000)
                .min(ret_ms.max(5_000));
            let since_ms = ev_at_ms.saturating_sub(direct_ms);
            let fg_title = event
                .data
                .get("window_title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let (v_check, _, detected_ctx) = buffer.snapshot_smart_manual(Some(since_ms));
            if !v_check.is_empty() {
                let resolved_game = match detected_ctx {
                    buffer::CaptureContext::Game => state
                        .active_game
                        .clone()
                        .unwrap_or_else(|| extract_clean_window_app_name(fg_title)),
                    buffer::CaptureContext::Social => "Discord".to_string(),
                    buffer::CaptureContext::Media => {
                        let low = fg_title.to_lowercase();
                        if low.contains("youtube") {
                            "YouTube".to_string()
                        } else if low.contains("spotify") {
                            "Spotify".to_string()
                        } else {
                            "Media_Clip".to_string()
                        }
                    }
                    buffer::CaptureContext::Desktop => {
                        if !fg_title.is_empty() {
                            extract_clean_window_app_name(fg_title)
                        } else {
                            state.active_game.clone().unwrap_or_else(|| "Desktop".to_string())
                        }
                    }
                };
                let is_non_game_target = crate::clips::is_non_game_app_label(&resolved_game);
                let win = ClipWindow {
                    window_id: next_window_id(),
                    state: WindowState::Open,
                    game: resolved_game,
                    primary_highlight: crate::clips::CanonicalHighlightKind::Manual,
                    event_kind: "manual".to_string(),
                    tags: vec!["manual".to_string()],
                    first_event_ms: ev_at_ms,
                    last_event_ms: ev_at_ms,
                    window_start_ms: since_ms,
                    window_end_ms: ev_at_ms,
                    first_instant: Instant::now(),
                    deadline: Instant::now(),
                    priority_rank: crate::clips::CanonicalHighlightKind::Manual.priority_rank(),
                    map_name: if is_non_game_target { String::new() } else { state.planner.active_map.clone() },
                    mode_name: if is_non_game_target { "Manual Capture".to_string() } else { state.planner.active_mode.clone() },
                    weapon_name: String::new(),
                    kill_count: 0,
                    events: vec![crate::clips::ClipEventMarker::new("manual", ev_at_ms, 0)],
                    supersede_clip_path: None,
                    manual_attached: true,
                    event_kinds: Vec::new(),
                    streak_id: None,
                    zero_pre_roll: false,
                };
                queue_or_save_window(
                    win,
                    state,
                    config,
                    buffer,
                    codec_info,
                    sink,
                    save_tasks,
                )
                .await;
            } else {
                let direct_secs = cfg.direct_clip_duration_secs.clamp(3, 3600);
                state.direct_clip_until = Some(Instant::now() + Duration::from_secs(direct_secs + 2));
                let target_lbl = state
                    .active_game
                    .clone()
                    .unwrap_or_else(|| "Desktop".to_string());
                ensure_capture(
                    state,
                    config,
                    buffer,
                    codec_info,
                    sink,
                    parent_cancel,
                    target_lbl,
                    state.active_pid,
                )
                .await;
                start_direct_clip(
                    event,
                    state.active_game.clone(),
                    config,
                    buffer,
                    codec_info,
                    &state.flush_signal,
                    &state.flush_done,
                    &state.video_thread_alive,
                    sink,
                );
            }
        }
        "manual.clip" | "replay.hotkey" => {
            let cfg = lock_config(config);
            let ev_at_ms = if event.at_ms > 0 { event.at_ms } else { now_ms() };
            let ret_ms = buffer.effective_retention_ms();
            let replay_window_ms = cfg
                .buffer_duration_secs
                .clamp(5, 7200)
                .saturating_mul(1000)
                .min(ret_ms.max(5_000));
            let lookback_ms = event
                .data
                .get("lookback_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(replay_window_ms);

            state.planner.prune_recent_events(ev_at_ms, lookback_ms);

            let fg_title = event
                .data
                .get("window_title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();

            let fallback_since_ms = ev_at_ms.saturating_sub(replay_window_ms);
            let (ctx_v, _, detected_ctx) = buffer.snapshot_smart_manual(Some(fallback_since_ms));
            let clean_fg_label = if fg_title.is_empty() {
                String::new()
            } else {
                extract_clean_window_app_name(fg_title)
            };
            let is_desktop_non_game = detected_ctx == buffer::CaptureContext::Desktop
                && !ctx_v.is_empty()
                && !clean_fg_label.is_empty()
                && state
                    .active_game
                    .as_deref()
                    .map_or(true, |ag| !clean_fg_label.eq_ignore_ascii_case(ag));
            let is_fg_non_game = matches!(
                detected_ctx,
                buffer::CaptureContext::Social | buffer::CaptureContext::Media
            ) || is_desktop_non_game
                || (!fg_title.is_empty()
                    && crate::clips::is_non_game_app_label(&clean_fg_label));

            if !is_fg_non_game {
                if let Some(mut open) = state.planner.open_window.take() {
                    state.planner.open_window_locked = false;
                    open.manual_attached = true;
                    open.last_event_ms = open.last_event_ms.max(ev_at_ms);
                    open.events.push(crate::clips::ClipEventMarker::new(
                        "manual",
                        ev_at_ms,
                        open.window_start_ms,
                    ));
                    open.recompute_bounds_with_retention(
                        &cfg,
                        false,
                        state.planner.effective_retention_ms,
                    );
                    queue_or_save_window(
                        open,
                        state,
                        config,
                        buffer,
                        codec_info,
                        sink,
                        save_tasks,
                    )
                    .await;
                    return;
                }
            }

            let mut lookback_markers: Vec<crate::clips::ClipEventMarker> = state
                .planner
                .recent_events
                .iter()
                .map(|ev| crate::clips::ClipEventMarker::new(ev.kind.clone(), ev.at_ms, 0))
                .collect();
            if lookback_markers.is_empty() {
                if let Some(arr) = event.data.get("context_events").and_then(|v| v.as_array()) {
                    for item in arr {
                        let k = item.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                        let ts = item.get("t_ms").and_then(|v| v.as_u64()).unwrap_or(ev_at_ms);
                        if !k.is_empty() && ev_at_ms.saturating_sub(ts) <= lookback_ms {
                            lookback_markers.push(crate::clips::ClipEventMarker::new(k, ts, 0));
                        }
                    }
                }
            }

            if is_fg_non_game {
                lookback_markers.clear();
            }
            let resolved_game = match detected_ctx {
                buffer::CaptureContext::Game => state
                    .active_game
                    .clone()
                    .unwrap_or_else(|| extract_clean_window_app_name(fg_title)),
                buffer::CaptureContext::Social => {
                    let low = fg_title.to_lowercase();
                    if low.contains("teamspeak") {
                        "TeamSpeak".to_string()
                    } else if low.contains("telegram") {
                        "Telegram".to_string()
                    } else if low.contains("whatsapp") {
                        "WhatsApp".to_string()
                    } else {
                        "Discord".to_string()
                    }
                }
                buffer::CaptureContext::Media => {
                    let low = fg_title.to_lowercase();
                    if low.contains("youtube") {
                        "YouTube".to_string()
                    } else if low.contains("twitch") {
                        "Twitch".to_string()
                    } else if low.contains("spotify") {
                        "Spotify".to_string()
                    } else if low.contains("netflix") {
                        "Netflix".to_string()
                    } else {
                        "Media_Clip".to_string()
                    }
                }
                buffer::CaptureContext::Desktop => {
                    if !fg_title.is_empty() {
                        extract_clean_window_app_name(fg_title)
                    } else if ctx_v.is_empty() {
                        state.active_game.clone().unwrap_or_else(|| "Desktop".to_string())
                    } else {
                        "Desktop".to_string()
                    }
                }
            };

            let prev_saved = state
                .last_saved_seq
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .and_then(|(p, saved_seq_ms)| {
                    if ev_at_ms.saturating_sub(saved_seq_ms) <= lookback_ms {
                        Some(p)
                    } else {
                        None
                    }
                });

            let mut win = if !lookback_markers.is_empty() {
                let first_ms = lookback_markers
                    .iter()
                    .map(|m| m.t_ms)
                    .min()
                    .unwrap_or(ev_at_ms);
                let last_ms = lookback_markers
                    .iter()
                    .map(|m| m.t_ms)
                    .max()
                    .unwrap_or(ev_at_ms)
                    .max(ev_at_ms);
                let primary = lookback_markers
                    .iter()
                    .map(|m| m.canonical_kind())
                    .max()
                    .unwrap_or(crate::clips::CanonicalHighlightKind::Manual);
                let kills = lookback_markers
                    .iter()
                    .filter(|m| {
                        matches!(
                            m.kind.as_str(),
                            "player.kill" | "kill" | "workshop.kill" | "champion_kill" | "player.knockdown"
                        )
                    })
                    .count() as u32;
                lookback_markers.push(crate::clips::ClipEventMarker::new("manual", ev_at_ms, 0));
                ClipWindow {
                    window_id: next_window_id(),
                    state: WindowState::Open,
                    game: resolved_game,
                    primary_highlight: primary,
                    event_kind: primary.as_event_kind().to_string(),
                    tags: Vec::new(),
                    first_event_ms: first_ms,
                    last_event_ms: last_ms,
                    window_start_ms: 0,
                    window_end_ms: 0,
                    first_instant: Instant::now(),
                    deadline: Instant::now(),
                    priority_rank: primary.priority_rank(),
                    map_name: state.planner.active_map.clone(),
                    mode_name: state.planner.active_mode.clone(),
                    weapon_name: String::new(),
                    kill_count: kills,
                    events: lookback_markers,
                    supersede_clip_path: prev_saved,
                    manual_attached: true,
                    event_kinds: Vec::new(),
                    streak_id: None,
                    zero_pre_roll: false,
                }
            } else {
                let is_non_game_target = is_fg_non_game || crate::clips::is_non_game_app_label(&resolved_game);
                ClipWindow {
                    window_id: next_window_id(),
                    state: WindowState::Open,
                    game: resolved_game,
                    primary_highlight: crate::clips::CanonicalHighlightKind::Manual,
                    event_kind: "manual".to_string(),
                    tags: vec!["manual".to_string()],
                    first_event_ms: ev_at_ms,
                    last_event_ms: ev_at_ms,
                    window_start_ms: ev_at_ms.saturating_sub(replay_window_ms),
                    window_end_ms: ev_at_ms,
                    first_instant: Instant::now(),
                    deadline: Instant::now(),
                    priority_rank: crate::clips::CanonicalHighlightKind::Manual.priority_rank(),
                    map_name: if is_non_game_target { String::new() } else { state.planner.active_map.clone() },
                    mode_name: if is_non_game_target { "Manual Capture".to_string() } else { state.planner.active_mode.clone() },
                    weapon_name: String::new(),
                    kill_count: 0,
                    events: vec![crate::clips::ClipEventMarker::new("manual", ev_at_ms, 0)],
                    supersede_clip_path: None,
                    manual_attached: true,
                    event_kinds: Vec::new(),
                    streak_id: None,
                    zero_pre_roll: false,
                }
            };
            win.recompute_bounds_with_retention(
                &cfg,
                false,
                state.planner.effective_retention_ms,
            );
            let min_start = win.window_end_ms.saturating_sub(ret_ms.max(5_000));
            if win.window_start_ms < min_start {
                win.window_start_ms = min_start;
                for ev in &mut win.events {
                    ev.relative_t_ms = ev.t_ms.saturating_sub(win.window_start_ms);
                }
            }
            let (v_check, _, _) = buffer.snapshot_smart_manual(Some(win.window_start_ms));
            if !v_check.is_empty() {
                queue_or_save_window(
                    win,
                    state,
                    config,
                    buffer,
                    codec_info,
                    sink,
                    save_tasks,
                )
                .await;
            } else if state.active_game.is_none() {
                let direct_secs = cfg.direct_clip_duration_secs.clamp(3, 3600);
                state.direct_clip_until =
                    Some(Instant::now() + Duration::from_secs(direct_secs + 2));
                ensure_capture(
                    state,
                    config,
                    buffer,
                    codec_info,
                    sink,
                    parent_cancel,
                    "Desktop".to_string(),
                    None,
                )
                .await;
                start_direct_clip(
                    event,
                    None,
                    config,
                    buffer,
                    codec_info,
                    &state.flush_signal,
                    &state.flush_done,
                    &state.video_thread_alive,
                    sink,
                );
            } else {
                emit_error(
                    sink,
                    "buffer_empty_during_game",
                    "ring buffer empty, check focus detection",
                );
            }
        }
        _ if is_qualifying_highlight_event(event) => {
            let has_real_game = !event.game.is_empty()
                && !event.game.eq_ignore_ascii_case("system")
                && !event.game.eq_ignore_ascii_case("desktop");
            let game_mismatch = state
                .active_game
                .as_deref()
                .map_or(true, |active| {
                    crate::games::definitions::canonical_game_key(active)
                        != crate::games::definitions::canonical_game_key(event.game.as_ref())
                });
            if has_real_game && game_mismatch {
                let inferred_game = event.game.to_string();
                state.active_game = Some(inferred_game.clone());
                if event.pid.is_some() {
                    state.active_pid = event.pid;
                }
                ensure_capture(
                    state,
                    config,
                    buffer,
                    codec_info,
                    sink,
                    parent_cancel,
                    inferred_game,
                    state.active_pid,
                )
                .await;
            }

            let cfg = lock_config(config);
            if cfg.diagnostics_enabled {
                let ev_cnt = event
                    .data
                    .get("count")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(1);
                diag::log_line(
                    "EVT_QUALIFY",
                    &format!(
                        "game={} kind={} confidence={:?} source={} count={}",
                        event.game, event.kind, event.confidence, event.source, ev_cnt
                    ),
                );
            }
            state.planner.config = cfg;
            let emitted = state.planner.ingest_event(event);
            apply_pending_upgrades(state, sink);
            for win in emitted {
                queue_or_save_window(
                    win,
                    state,
                    config,
                    buffer,
                    codec_info,
                    sink,
                    save_tasks,
                )
                .await;
            }
        }
        "discord.compress" | "clip.make_for_discord" | "manual.discord_clip" => {
            let explicit_path = event
                .data
                .get("path")
                .or_else(|| event.data.get("input_path"))
                .and_then(|v| v.as_str())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(std::path::PathBuf::from);

            let Some(target_video) = explicit_path.or_else(last_saved_clip) else {
                emit_error(
                    sink,
                    "discord_no_clip_found",
                    "no video path provided and no recent clip available to compress for Discord",
                );
                return;
            };

            let target_mb = event
                .data
                .get("target_mb")
                .and_then(|v| v.as_f64())
                .unwrap_or(DEFAULT_DISCORD_TARGET_MB);

            let output_path = event
                .data
                .get("output_path")
                .and_then(|v| v.as_str())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(std::path::PathBuf::from);

            let opts = DiscordCompressOptions {
                target_mb,
                output_path,
                max_fps: None,
                prefer_hardware: true,
                game_session_active: state.active_game.is_some(),
                ..Default::default()
            };

            let s = sink.clone();
            let sem = save_tasks.clone();
            let cancel_child = parent_cancel.child_token();
            let handle = tokio::spawn(async move {
                if cancel_child.is_cancelled() {
                    return;
                }
                let Ok(_permit) = sem.acquire_owned().await else {
                    return;
                };
                if cancel_child.is_cancelled() {
                    return;
                }
                let _ = make_it_for_discord_async(target_video, opts, s).await;
            });
            push_tracked_task(&state.tracked_tasks, handle);
        }
        "audio.toggle_mic_mute" | "mic.toggle_mute" | "hotkey.mic_mute" => {
            let new_muted = !state.shared_mic_muted.load(Ordering::Acquire);
            state.shared_mic_muted.store(new_muted, Ordering::Release);
            if let Ok(mut cfg_g) = config.write() {
                cfg_g.mic_muted = new_muted;
            }
            if let Some(ref s) = sink {
                s.emit(
                    "audio.mic_mute_changed",
                    None,
                    json!({
                        "muted": new_muted,
                    }),
                );
            }
        }
        "audio.set_mic_mute" => {
            let new_muted = event
                .data
                .get("muted")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            state.shared_mic_muted.store(new_muted, Ordering::Release);
            if let Ok(mut cfg_g) = config.write() {
                cfg_g.mic_muted = new_muted;
            }
            if let Some(ref s) = sink {
                s.emit(
                    "audio.mic_mute_changed",
                    None,
                    json!({
                        "muted": new_muted,
                    }),
                );
            }
        }
        "audio.set_mic_device" => {
            let dev_opt = event
                .data
                .get("device")
                .and_then(|v| v.as_str())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("default"))
                .map(|s| s.to_string());
            if let Ok(mut md) = state.shared_mic_device.write() {
                *md = dev_opt.clone();
            }
            if let Ok(mut cfg_g) = config.write() {
                cfg_g.mic_device = dev_opt.clone();
            }
            if let Some(ref s) = sink {
                s.emit(
                    "audio.mic_device_changed",
                    None,
                    json!({
                        "device": dev_opt.unwrap_or_else(|| "default".to_string()),
                    }),
                );
            }
        }
        "settings.privacy.share_anonymous_stats"
        | "privacy.share_anonymous_stats"
        | "telemetry.set_enabled"
        | "analytics.set_enabled" => {
            if let Some(en) = crate::stats::parse_privacy_toggle_event_value(&event.data) {
                if let Ok(mut cfg_g) = config.write() {
                    cfg_g.share_anonymous_stats = en;
                }
                let _ = crate::stats::persist_share_anonymous_stats(en);
                if let Some(ref s) = sink {
                    s.emit(
                        "settings.privacy.updated",
                        None,
                        json!({
                            "path": crate::stats::PRIVACY_SETTING_PATH,
                            "share_anonymous_stats": en,
                            "enabled": en,
                            "status": if en { "On" } else { "Off" },
                        }),
                    );
                }
            }
        }
        "ui.clip_viewer_state" => {
            let active = event
                .data
                .get("active")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if state.clip_viewer_active != active {
                state.clip_viewer_active = active;
                sync_idle_desktop_capture(
                    state,
                    config,
                    buffer,
                    codec_info,
                    sink,
                    parent_cancel,
                    true,
                )
                .await;
            }
        }
        "settings.updated" | "recorder.reload_config" => {
            let cfg_snap = lock_config(config);
            crate::tracker::set_experimental_hud_pixel_enabled(cfg_snap.auto_clip_visual_detection);
            apply_bitrate_buffer_limits(buffer, &cfg_snap);
            state.planner.set_effective_retention_ms(buffer.effective_retention_ms());
            state.planner.config = cfg_snap.clone();
            state
                .shared_audio_mode
                .store(cfg_snap.audio.to_usize(), Ordering::Release);
            state
                .shared_audio_kbps
                .store(cfg_snap.audio_bitrate_kbps as usize, Ordering::Release);
            state
                .shared_mic_muted
                .store(cfg_snap.mic_muted, Ordering::Release);
            state
                .shared_separate_tracks
                .store(cfg_snap.separate_audio_tracks, Ordering::Release);
            if let Ok(mut md) = state.shared_mic_device.write() {
                *md = cfg_snap.mic_device.clone();
            }
            let new_sig = (cfg_snap.width, cfg_snap.height, cfg_snap.fps.as_u32(), cfg_snap.quality);
            if new_sig != state.last_video_sig {
                state.last_video_sig = new_sig;
                state.reset_capture_signal.store(true, Ordering::Release);
            }
            sync_idle_desktop_capture(
                state,
                config,
                buffer,
                codec_info,
                sink,
                parent_cancel,
                true,
            )
            .await;
        }
        other_kind if other_kind.starts_with("editor.") => {
            let hook_opt = EDITOR_EVENT_HOOK.read().ok().and_then(|g| *g);
            if let Some(handler) = hook_opt {
                handler(event, sink);
            }
        }
        _ => {
            let rule = telemetry::clip_rule_for_event(&event.game, &event.kind);
            if rule.opens_clip {
                let phase = crate::tracker::current_live_phase();
                diag::log_line(
                    "EVT_REJECTED",
                    &format!(
                        "game={} kind={} source={} confidence={:?} by_local={:?} hud_enabled={} phase={}",
                        event.game,
                        event.kind,
                        event.source,
                        event.confidence,
                        event.data.get("by_local"),
                        crate::tracker::is_experimental_hud_pixel_enabled(),
                        phase
                    ),
                );
                diag::log_event_suppression(
                    &event.game,
                    &event.kind,
                    &event.source,
                    "qualify_or_route_rejected",
                    &phase,
                    &format!(
                        "confidence={:?} by_local={:?}",
                        event.confidence,
                        event.data.get("by_local")
                    ),
                );
            }
        }
    }
}

pub use super::formats::format_clip_filename;

#[cfg(test)]
mod tests {
    use super::buffer::{AudioStemPackets, CaptureContext, CompressedPacket, PacketKind, RingBuffer};
    use super::config::{RecorderConfig, Quality};
    use super::encoder::{CodecContextInfo, EncoderPipeline};
    use bytes::Bytes;
    use std::io::Cursor;
    use std::sync::Arc;
    use std::time::Duration;

    pub(crate) fn make_video_pkt(pts_ms: u64, is_keyframe: bool) -> Arc<CompressedPacket> {
        let mut avcc = Vec::with_capacity(16);
        let nal_type: u8 = if is_keyframe { 0x65 } else { 0x41 };
        let payload = [nal_type, 0x88, 0x84, 0x21, 0xA0];
        avcc.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        avcc.extend_from_slice(&payload);
        Arc::new(CompressedPacket {
            kind: PacketKind::Video,
            pts_ms,
            pts: pts_ms as i64,
            dts: pts_ms as i64,
            duration: 16,
            is_keyframe,
            data: Bytes::from(avcc),
            stems: None,
        })
    }

    pub(crate) fn make_audio_pkt(pts_ms: u64, with_stems: bool) -> Arc<CompressedPacket> {
        let raw_aac = Bytes::from_static(&[0x21, 0x10, 0x04, 0x60, 0x8C, 0x1C]);
        let stems = if with_stems {
            Some(Arc::new(AudioStemPackets {
                game: raw_aac.clone(),
                discord: raw_aac.clone(),
                mic: raw_aac.clone(),
                other: raw_aac.clone(),
                dynamic_stems: Vec::new(),
            }))
        } else {
            None
        };
        Arc::new(CompressedPacket {
            kind: PacketKind::Audio,
            pts_ms,
            pts: pts_ms as i64,
            dts: pts_ms as i64,
            duration: 1024,
            is_keyframe: true,
            data: raw_aac,
            stems,
        })
    }

    #[test]
    fn test_default_config_stems() {
        let cfg = RecorderConfig::default();
        assert!(cfg.separate_audio_tracks);
        assert_eq!(cfg.width, 1920);
        assert_eq!(cfg.height, 1080);
        assert_eq!(cfg.quality, Quality::High);
        assert_eq!(cfg.fps.as_u32(), 60);
    }

    #[test]
    fn test_ring_snapshots() {
        let buf = RingBuffer::new(Duration::from_secs(30), 1800);
        buf.set_active_context(CaptureContext::Game);
        buf.push_video(1000, make_video_pkt(1000, true));
        buf.push_video(1016, make_video_pkt(1016, false));
        buf.push_audio(1000, make_audio_pkt(1000, false));

        buf.set_active_context(CaptureContext::Desktop);
        buf.push_video(2000, make_video_pkt(2000, true));
        buf.push_video(2016, make_video_pkt(2016, false));
        buf.push_audio(2000, make_audio_pkt(2000, false));

        let (game_v, game_a) = buf.snapshot_game_only_since(Some(1000));
        assert_eq!(game_v.len(), 2);
        assert_eq!(game_a.len(), 1);

        let (empty_game_v, _) = buf.snapshot_game_only_since(Some(1900));
        assert!(empty_game_v.is_empty());

        let (smart_v, smart_a, ctx) = buf.snapshot_smart_manual(Some(1900));
        assert_eq!(ctx, CaptureContext::Desktop);
        assert_eq!(smart_v.len(), 2);
        assert_eq!(smart_a.len(), 1);
    }

    #[test]
    fn test_av_sync_gaps() {
        let mut v_pkts = Vec::new();
        let mut a_pkts = Vec::new();

        for i in 0..60u64 {
            let pts = 1000 + i * 16;
            v_pkts.push(make_video_pkt(pts, i % 30 == 0));
        }
        for i in 0..60u64 {
            let pts = 2500 + i * 16;
            v_pkts.push(make_video_pkt(pts, i % 30 == 0));
        }

        let video_end_pts = v_pkts.last().map(|p| p.pts_ms).unwrap_or(0) + 16;
        let mut a_pts = 1000u64;
        let mut a_idx = 0u64;
        while a_pts < video_end_pts {
            a_pkts.push(make_audio_pkt(a_pts, true));
            a_idx += 1;
            a_pts = 1000 + (a_idx * 1024 * 1000) / 48_000;
        }

        let tmp_dir = std::env::temp_dir().join("clotch_mux_unit_test");
        let _ = std::fs::create_dir_all(&tmp_dir);
        let out_path = tmp_dir.join("gap_sync_test.mp4");
        let _ = std::fs::remove_file(&out_path);

        let cfg = RecorderConfig::default();
        let info = CodecContextInfo {
            width: 1280,
            height: 720,
            fps: 60,
            sps: vec![0x67, 0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x83, 0x19, 0x60],
            pps: vec![0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0],
        };

        let res = EncoderPipeline::mux_clip(&v_pkts, &a_pkts, &out_path, &cfg, &info);
        assert!(res.is_ok(), "mux_clip failed: {:?}", res.err());
        assert!(out_path.is_file());
        assert!(!out_path.with_extension("mp4.tmp").exists());

        let bytes = std::fs::read(&out_path).unwrap_or_default();
        let size = bytes.len() as u64;
        let reader = mp4::Mp4Reader::read_header(Cursor::new(bytes), size);
        assert!(reader.is_ok());
        if let Ok(mp4) = reader {
            let v_dur_ms = mp4
                .tracks()
                .get(&1)
                .map(|t| t.duration().as_millis() as i64)
                .unwrap_or(0);
            let a_dur_ms = mp4
                .tracks()
                .get(&2)
                .map(|t| t.duration().as_millis() as i64)
                .unwrap_or(0);
            let drift_ms = (v_dur_ms - a_dur_ms).abs();
            assert!(
                drift_ms < 25,
                "A/V sync drift across 540ms frame gap was {drift_ms}ms (v={v_dur_ms}ms, a={a_dur_ms}ms)"
            );
        }
        let _ = std::fs::remove_file(&out_path);
    }
    #[test]
    fn test_container_headers() {
        let v_pkts = vec![make_video_pkt(1000, true), make_video_pkt(1016, false)];
        let a_pkts = vec![make_audio_pkt(1000, false)];
        let info = CodecContextInfo {
            width: 1280,
            height: 720,
            fps: 60,
            sps: vec![0x67, 0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x83, 0x19, 0x60],
            pps: vec![0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0],
        };
        let dir = std::env::temp_dir().join("clotch_container_mux_test");
        let _ = std::fs::create_dir_all(&dir);

        let mut mkv_cfg = RecorderConfig::default();
        mkv_cfg.container = super::config::Container::Mkv;
        let mkv_path = dir.join("container_test.mkv");
        EncoderPipeline::mux_clip(&v_pkts, &a_pkts, &mkv_path, &mkv_cfg, &info).unwrap();
        let mkv_bytes = std::fs::read(&mkv_path).unwrap();
        assert!(mkv_bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]));

        let mut mp4_cfg = RecorderConfig::default();
        mp4_cfg.container = super::config::Container::Mp4;
        let mp4_path = dir.join("container_test.mp4");
        EncoderPipeline::mux_clip(&v_pkts, &a_pkts, &mp4_path, &mp4_cfg, &info).unwrap();
        let mp4_bytes = std::fs::read(&mp4_path).unwrap();
        assert_eq!(&mp4_bytes[4..8], b"ftyp");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_game_detection() {
        assert!(!super::capture::is_known_game_executable("javaw.exe"));
        assert!(!super::capture::is_known_game_executable("java.exe"));
        assert!(super::capture::is_minecraft_java_process(
            "javaw.exe",
            r"C:\Program Files\Java\bin\javaw.exe -Xmx4G net.minecraft.client.main.Main",
            "Java Application"
        ));
        assert!(super::capture::is_minecraft_java_process(
            "java.exe",
            "java -jar launcher.jar",
            "Minecraft 1.21.4 - Singleplayer"
        ));
        assert!(!super::capture::is_minecraft_java_process(
            "javaw.exe",
            "javaw -jar intellij.jar",
            "IntelliJ IDEA"
        ));
        assert_eq!(super::extract_clean_window_app_name("Clotch"), "Desktop");
        assert_eq!(super::extract_clean_window_app_name("Clotch — Settings"), "Desktop");
    }

    fn make_synthetic_event(
        seq: u64,
        game: &str,
        kind: &str,
        at_ms: u64,
        data: serde_json::Value,
    ) -> crate::tracker::Event {
        crate::tracker::Event {
            seq,
            dedup_key: Some(format!("{game}:{kind}:{seq}:{at_ms}")),
            at_ms,
            game: Arc::from(game),
            source: Arc::from("synthetic_test"),
            kind: kind.to_string(),
            game_time: Some(at_ms as f64 / 1000.0),
            confidence: crate::tracker::Confidence::Confirmed,
            data,
            pid: Some(4242),
        }
    }

    #[test]
    fn test_ace_clip_window() {
        let cfg = RecorderConfig::default();
        let mut planner = super::ClipPlanner::new(cfg.clone());
        let mut combat = crate::games::event_mapping::CombatHighlightTracker::for_game("valorant");
        combat.current_map = "Ascent".to_string();
        combat.current_mode = "Competitive".to_string();

        let kill_times_ms = [10_000u64, 24_000, 39_000, 55_000, 72_000];
        let mut seq = 1u64;
        for (idx, &t_ms) in kill_times_ms.iter().enumerate() {
            let emitted = combat.record_kill_at_epoch(idx == 0 || idx == 4, "log", t_ms);
            for ev in emitted {
                let bus_ev = make_synthetic_event(seq, "valorant", &ev.kind, t_ms, ev.data);
                seq += 1;
                let closed = planner.ingest_event(&bus_ev);
                assert!(
                    closed.is_empty(),
                    "window must stay open across long-round Ace sequence"
                );
            }
        }

        let finalized = planner.flush_all();
        assert_eq!(finalized.len(), 1, "five kills across a long round must yield exactly one clip");
        let clip_win = &finalized[0];
        assert_eq!(clip_win.primary_highlight, crate::clips::CanonicalHighlightKind::Ace);
        assert_eq!(clip_win.kill_count, 5);
        assert_eq!(clip_win.first_event_ms, 10_000);
        assert_eq!(clip_win.last_event_ms, 72_000);
        assert_eq!(
            clip_win.window_start_ms,
            10_000u64.saturating_sub(cfg.pre_roll_ms_for("ace"))
        );
        assert_eq!(
            clip_win.window_end_ms,
            72_000u64.saturating_add(cfg.post_roll_ms_for("ace"))
        );
        let fname = clip_win.format_filename(super::config::Container::Mp4);
        assert_eq!(fname, "Val_ace_10000.mp4");
        assert!(clip_win.tags.iter().any(|t| t == "ace"));
        assert!(clip_win.tags.iter().any(|t| t == "highlight"));
        assert!(clip_win.events.len() >= 5);
        for pair in clip_win.events.windows(2) {
            assert!(pair[0].t_ms <= pair[1].t_ms);
            assert!(pair[0].relative_t_ms <= pair[1].relative_t_ms);
        }

        let _env_guard = crate::clips::metadata::CACHE_ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tmp_dir = std::env::temp_dir().join(format!(
            "clotch_ace_highlight_test_{}_{}",
            std::process::id(),
            nanos
        ));
        let tmp_cache = tmp_dir.join("cache");
        let _ = std::fs::create_dir_all(&tmp_cache);
        let prev_cache_env = std::env::var_os("CLOTCH_CACHE_DIR");
        struct CacheDirGuard(Option<std::ffi::OsString>);
        impl Drop for CacheDirGuard {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(v) => std::env::set_var("CLOTCH_CACHE_DIR", v),
                    None => std::env::remove_var("CLOTCH_CACHE_DIR"),
                }
            }
        }
        let _cache_env_restore = CacheDirGuard(prev_cache_env);
        std::env::set_var("CLOTCH_CACHE_DIR", &tmp_cache);
        let video_path = tmp_dir.join(&fname);
        std::fs::write(&video_path, b"synthetic_mp4").unwrap();
        let sidecar = crate::clips::ClipSidecarMeta {
            display_title: "Valorant ace".to_string(),
            game: "Valorant".to_string(),
            tag: "ace".to_string(),
            event_kind: "player.ace".to_string(),
            primary_highlight: Some(clip_win.primary_highlight),
            tags: clip_win.tags.clone(),
            events: clip_win.events.clone(),
            kills: Some(5),
            ..Default::default()
        };
        crate::clips::save_clip_sidecar(&video_path, &sidecar).unwrap();
        let mut idx_map = std::collections::HashMap::new();
        let item = crate::clips::build_clip_item_from_path(
            &video_path,
            &tmp_cache,
            &mut idx_map,
        )
        .unwrap();
        assert_eq!(item.tag, "ace");
        assert_eq!(item.primary_highlight, crate::clips::CanonicalHighlightKind::Ace);
        assert!(crate::clips::is_highlight_clip_item(&item));
        assert_eq!(item.events.len(), clip_win.events.len());
        drop(_cache_env_restore);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_clutch_delayed_kill() {
        let cfg = RecorderConfig::default();
        let mut planner = super::ClipPlanner::new(cfg.clone());
        let mut combat = crate::games::event_mapping::CombatHighlightTracker::for_game("cs2");

        let mut seq = 1u64;
        for &t_ms in &[20_000u64, 24_000, 46_000] {
            for ev in combat.record_kill_at_epoch(false, "log", t_ms) {
                let bus_ev = make_synthetic_event(seq, "cs2", &ev.kind, t_ms, ev.data);
                seq += 1;
                assert!(planner.ingest_event(&bus_ev).is_empty());
            }
        }
        combat.teammates_alive_at_win = 0;
        let mut closed_events = Vec::new();
        for ev in combat.record_round_end(Some("5"), Some(true)) {
            let bus_ev = make_synthetic_event(seq, "cs2", &ev.kind, 46_500, ev.data);
            seq += 1;
            closed_events.extend(planner.ingest_event(&bus_ev));
        }

        let mut finalized = planner.flush_all();
        finalized.extend(closed_events);
        assert_eq!(finalized.len(), 1, "clutch with delayed final kill must not split across two clips");
        let clip_win = &finalized[0];
        assert_eq!(clip_win.primary_highlight, crate::clips::CanonicalHighlightKind::Clutch);
        assert_eq!(clip_win.first_event_ms, 20_000);
        assert_eq!(clip_win.last_event_ms, 46_500);
        assert_eq!(
            clip_win.window_start_ms,
            20_000u64.saturating_sub(cfg.pre_roll_ms_for("clutch"))
        );
        assert_eq!(
            clip_win.window_end_ms,
            46_500u64.saturating_add(cfg.post_roll_ms_for("clutch"))
        );
        assert_eq!(
            clip_win.format_filename(super::config::Container::Mp4),
            "CS2_clutch_20000.mp4"
        );
    }

    #[test]
    fn test_window_merge_gap() {
        let cfg = RecorderConfig::default();
        let kill_merge_gap = cfg.merge_gap_ms_for("kill");

        let mut planner_merged = super::ClipPlanner::new(cfg.clone());
        let e1 = make_synthetic_event(1, "cs2", "player.kill", 15_000, serde_json::json!({ "count": 1, "by_local": true }));
        let e2 = make_synthetic_event(2, "cs2", "player.kill", 15_000 + kill_merge_gap - 3_000, serde_json::json!({ "count": 1, "by_local": true }));
        assert!(planner_merged.ingest_event(&e1).is_empty());
        assert!(planner_merged.ingest_event(&e2).is_empty());
        let merged_clips = planner_merged.flush_all();
        assert_eq!(merged_clips.len(), 1, "events closer than merge_gap must join the same clip");
        assert_eq!(merged_clips[0].primary_highlight, crate::clips::CanonicalHighlightKind::Multikill);
        assert_eq!(merged_clips[0].first_event_ms, 15_000);
        assert_eq!(merged_clips[0].last_event_ms, 15_000 + kill_merge_gap - 3_000);

        let mut planner_split = super::ClipPlanner::new(cfg.clone());
        let s1 = make_synthetic_event(1, "cs2", "player.kill", 15_000, serde_json::json!({ "count": 1, "by_local": true }));
        let s2 = make_synthetic_event(2, "cs2", "player.kill", 15_000 + kill_merge_gap + 10_000, serde_json::json!({ "count": 1, "by_local": true }));
        assert!(planner_split.ingest_event(&s1).is_empty());
        let emitted_on_s2 = planner_split.ingest_event(&s2);
        assert_eq!(emitted_on_s2.len(), 1, "first window must close when gap exceeds merge_gap");
        let split_clips = planner_split.flush_all();
        assert_eq!(split_clips.len(), 1);
        assert_eq!(planner_split.completed_windows.len(), 2, "sequences separated by more than merge_gap must yield two clips");
        assert_eq!(planner_split.completed_windows[0].first_event_ms, 15_000);
        assert_eq!(
            planner_split.completed_windows[1].first_event_ms,
            15_000 + kill_merge_gap + 10_000
        );
    }

    #[test]
    fn test_manual_save_fallback() {
        let cfg = RecorderConfig::default();

        let mut planner_open = super::ClipPlanner::new(cfg.clone());
        let goal_ev = make_synthetic_event(1, "fc26", "sport.goal", 30_000, serde_json::json!({ "goals": 1, "by_local": true }));
        let manual_during_open = make_synthetic_event(2, "system", "manual.clip", 33_000, serde_json::json!({ "hotkey": "F8" }));
        assert!(planner_open.ingest_event(&goal_ev).is_empty());
        let open_saved = planner_open.ingest_event(&manual_during_open);
        assert_eq!(open_saved.len(), 1);
        assert!(planner_open.flush_all().is_empty(), "attached open window must not duplicate on flush");
        assert_eq!(open_saved[0].primary_highlight, crate::clips::CanonicalHighlightKind::Goal);
        assert_eq!(open_saved[0].format_filename(super::config::Container::Mp4), "FC26_goal_30000.mp4");
        assert!(!open_saved[0].format_filename(super::config::Container::Mp4).to_lowercase().contains("replay"));

        let mut planner_lookback = super::ClipPlanner::new(cfg.clone());
        let kill_ev = make_synthetic_event(1, "valorant", "player.kill", 50_000, serde_json::json!({ "count": 1, "by_local": true }));
        let _ = planner_lookback.ingest_event(&kill_ev);
        let _ = planner_lookback.advance_to_ms(76_000);
        let manual_in_lookback = make_synthetic_event(
            2,
            "system",
            "manual.clip",
            77_000,
            serde_json::json!({ "hotkey": "F8", "lookback_ms": 30_000 }),
        );
        let lookback_saved = planner_lookback.ingest_event(&manual_in_lookback);
        assert_eq!(lookback_saved.len(), 1);
        assert_eq!(lookback_saved[0].primary_highlight, crate::clips::CanonicalHighlightKind::Kill);
        assert_eq!(lookback_saved[0].format_filename(super::config::Container::Mp4), "Val_kill_50000.mp4");

        let mut planner_manual_only = super::ClipPlanner::new(cfg);
        let manual_alone = make_synthetic_event(1, "cs2", "manual.clip", 90_000, serde_json::json!({ "hotkey": "F8" }));
        let manual_saved = planner_manual_only.ingest_event(&manual_alone);
        assert_eq!(manual_saved.len(), 1);
        assert_eq!(manual_saved[0].primary_highlight, crate::clips::CanonicalHighlightKind::Manual);
        assert_eq!(manual_saved[0].format_filename(super::config::Container::Mp4), "CS2_manual_90000.mp4");
        assert_eq!(manual_saved[0].tags, vec!["manual".to_string()]);
    }

    #[test]
    fn test_save_queue_overlap() {
        let cfg = RecorderConfig::default();
        let mut planner = super::ClipPlanner::new(cfg);
        planner.set_save_in_progress(true);

        let k1 = make_synthetic_event(1, "valorant", "player.kill", 10_000, serde_json::json!({ "count": 1, "by_local": true }));
        let k2 = make_synthetic_event(2, "valorant", "player.multikill", 14_000, serde_json::json!({ "count": 2, "sequence_start_ms": 10_000, "by_local": true }));
        assert!(planner.ingest_event(&k1).is_empty());
        assert!(planner.ingest_event(&k2).is_empty());

        let k3 = make_synthetic_event(3, "valorant", "player.ace", 60_000, serde_json::json!({ "count": 5, "by_local": true }));
        assert!(planner.ingest_event(&k3).is_empty());
        assert_eq!(
            planner.queued_windows.len(),
            1,
            "first window must be queued while save is in progress"
        );

        let manual_ev = make_synthetic_event(4, "valorant", "manual.clip", 63_000, serde_json::json!({ "hotkey": "F8" }));
        assert!(planner.ingest_event(&manual_ev).is_empty());
        assert_eq!(
            planner.queued_windows.len(),
            2,
            "second window triggered during active save must also be queued without dropping"
        );

        let drained = planner.set_save_in_progress(false);
        assert_eq!(drained.len(), 2, "all queued triggers must drain when active save finishes");
        assert_eq!(drained[0].primary_highlight, crate::clips::CanonicalHighlightKind::Multikill);
        assert_eq!(drained[1].primary_highlight, crate::clips::CanonicalHighlightKind::Ace);
    }

    #[test]
    fn test_event_burst_latency() {
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        super::diag::HitchProbe::reset();
        super::diag::HitchProbe::set_enabled(true);

        let ring = Arc::new(super::buffer::RingBuffer::new_with_capacities(
            Duration::from_secs(30),
            2048,
            1024,
        ));
        ring.set_active_context(super::buffer::CaptureContext::Game);

        let ring_reader = Arc::clone(&ring);
        let burst_handle = std::thread::Builder::new()
            .name("clotch-test-planner".into())
            .spawn(move || {
            let cfg = RecorderConfig::default();
            let mut planner = super::ClipPlanner::new(cfg);
            for b in 0..40u64 {
                let ev_ts = 1_000 + b * 250;
                let bus_ev = make_synthetic_event(
                    b + 1,
                    "valorant",
                    if b % 5 == 4 { "player.ace" } else { "player.kill" },
                    ev_ts,
                    serde_json::json!({ "map": "Ascent", "weapon": "Vandal", "by_local": true, "count": 5 }),
                );
                let _ = planner.ingest_event(&bus_ev);
                let (v, a) = ring_reader.snapshot_window(ev_ts.saturating_sub(5_000), ev_ts + 2_000, true);
                std::hint::black_box((v.len(), a.len()));
            }
        });

        let payload = bytes::Bytes::from(vec![0x42u8; 4096]);
        let mut max_push_us = 0u128;
        for i in 0..600u64 {
            let ts_ms = 1_000 + i * 16;
            let pkt = Arc::new(super::buffer::CompressedPacket {
                kind: super::buffer::PacketKind::Video,
                pts_ms: ts_ms,
                pts: (ts_ms as i64) * 90,
                dts: (ts_ms as i64) * 90,
                duration: 1500,
                is_keyframe: i % 60 == 0,
                data: payload.clone(),
                stems: None,
            });
            let t0 = Instant::now();
            ring.push_video(ts_ms, pkt);
            let elapsed_us = t0.elapsed().as_micros();
            if elapsed_us > max_push_us {
                max_push_us = elapsed_us;
            }
        }

        burst_handle.unwrap().join().unwrap();
        super::diag::HitchProbe::set_enabled(false);
        assert!(
            max_push_us < 15_000,
            "expected bounded push latency under concurrent event bursts, got {max_push_us}us"
        );
    }

    #[test]
    fn test_e1_to_e4_scenario_kill_accounting_and_classification() {
        let cfg = RecorderConfig::default();

        let mut acc_lol = super::HighlightAccumulator::default();
        let mut lol_markers = Vec::new();
        for i in 0..3u64 {
            let t = 10_000 + i * 2_000;
            let ck = make_synthetic_event(i * 2 + 1, "lol", "champion_kill", t, serde_json::json!({}));
            let pk = make_synthetic_event(i * 2 + 2, "lol", "player.kill", t, serde_json::json!({}));
            acc_lol.record_event("lol", &ck, t, None);
            acc_lol.record_event("lol", &pk, t, None);
            lol_markers.push(crate::clips::ClipEventMarker::new("champion_kill", t, 10_000));
            lol_markers.push(crate::clips::ClipEventMarker::new("player.kill", t, 10_000));
        }
        assert_eq!(acc_lol.kills, 3);
        assert_eq!(
            crate::clips::classify_window_for_game("lol", &lol_markers, acc_lol.kills, acc_lol.inferred_only),
            crate::clips::CanonicalHighlightKind::Multikill
        );

        let mut acc_ow = super::HighlightAccumulator::default();
        for i in 0..3u64 {
            let t = 20_000 + i * 1_500;
            let wk = make_synthetic_event(i * 2 + 1, "overwatch2", "workshop.kill", t, serde_json::json!({}));
            let pk = make_synthetic_event(i * 2 + 2, "overwatch2", "player.kill", t, serde_json::json!({}));
            acc_ow.record_event("overwatch2", &wk, t, None);
            acc_ow.record_event("overwatch2", &pk, t, None);
        }
        assert_eq!(acc_ow.kills, 3);

        let mut acc_apex = super::HighlightAccumulator::default();
        for i in 0..3u64 {
            let t = 30_000 + i * 1_500;
            let kd = make_synthetic_event(i * 2 + 1, "apex_legends", "player.knockdown", t, serde_json::json!({ "knockdown": true }));
            let pk = make_synthetic_event(i * 2 + 2, "apex_legends", "player.kill", t, serde_json::json!({}));
            acc_apex.record_event("apex_legends", &kd, t, None);
            acc_apex.record_event("apex_legends", &pk, t, None);
        }
        assert_eq!(acc_apex.kills, 3);

        let mut arc = crate::games::event_mapping::ArcRaidersTracker::new();
        let mut acc_arc = super::HighlightAccumulator::default();
        let mut arc_markers = Vec::new();
        for i in 0..3u64 {
            let t = 40_000 + i * 1_500;
            for ev in arc.ingest_line("RaiderDowned") {
                let bus_ev = make_synthetic_event(i * 10 + 1, "arc_raiders", &ev.kind, t, ev.data);
                acc_arc.record_event("arc_raiders", &bus_ev, t, None);
                arc_markers.push(crate::clips::ClipEventMarker::new(&ev.kind, t, 40_000));
            }
            for ev in arc.ingest_line("RaiderEliminated") {
                let bus_ev = make_synthetic_event(i * 10 + 2, "arc_raiders", &ev.kind, t + 200, ev.data);
                acc_arc.record_event("arc_raiders", &bus_ev, t + 200, None);
                arc_markers.push(crate::clips::ClipEventMarker::new(&ev.kind, t + 200, 40_000));
            }
        }
        for i in 0..2u64 {
            for ev in arc.ingest_line("ArcDestroyed") {
                assert_ne!(ev.kind, "player.kill");
                let bus_ev = make_synthetic_event(100 + i, "arc_raiders", &ev.kind, 45_000 + i * 200, ev.data);
                acc_arc.record_event("arc_raiders", &bus_ev, 45_000 + i * 200, None);
            }
        }
        assert_eq!(acc_arc.kills, 3);
        assert_eq!(
            crate::clips::classify_window_for_game("arc_raiders", &arc_markers, acc_arc.kills, acc_arc.inferred_only),
            crate::clips::CanonicalHighlightKind::Multikill
        );

        let mut cod = crate::games::event_mapping::CallOfDutyTracker::new();
        let cod_evs = cod.ingest_line("FuryKill");
        assert!(cod_evs.iter().any(|e| e.kind == "player.multikill" && e.data["count"] == serde_json::json!(4)));
        assert!(!cod_evs.iter().any(|e| e.kind == "player.ace"));
        let cod_markers = vec![crate::clips::ClipEventMarker::new("player.multikill", 50_000, 50_000)];
        assert_eq!(
            crate::clips::classify_window_for_game("warzone", &cod_markers, 4, false),
            crate::clips::CanonicalHighlightKind::Multikill
        );

        let mut acc_cs2 = super::HighlightAccumulator::default();
        for i in 0..3u64 {
            let pk = make_synthetic_event(i + 1, "cs2", "player.kill", 60_000 + i * 1_000, serde_json::json!({}));
            acc_cs2.record_event("cs2", &pk, 60_000 + i * 1_000, None);
        }
        assert_eq!(acc_cs2.kills, 3);
        acc_cs2.reset();
        for i in 0..2u64 {
            let pk = make_synthetic_event(10 + i, "cs2", "player.kill", 90_000 + i * 1_000, serde_json::json!({}));
            acc_cs2.record_event("cs2", &pk, 90_000 + i * 1_000, None);
        }
        assert_eq!(acc_cs2.kills, 2);

        let cs2_obj_markers = vec![
            crate::clips::ClipEventMarker::new("player.kill", 10_000, 10_000),
            crate::clips::ClipEventMarker::new("player.kill", 11_000, 10_000),
            crate::clips::ClipEventMarker::new("player.kill", 12_000, 10_000),
            crate::clips::ClipEventMarker::new("bomb.planted", 13_000, 10_000),
            crate::clips::ClipEventMarker::new("player.mvp", 14_000, 10_000),
        ];
        assert_ne!(
            crate::clips::classify_window_for_game("cs2", &cs2_obj_markers, 3, false),
            crate::clips::CanonicalHighlightKind::Ace
        );
        let sidecar = crate::clips::ClipSidecarMeta {
            game: "cs2".to_string(),
            events: cs2_obj_markers,
            ..Default::default()
        };
        assert_ne!(sidecar.highest_highlight_kind(), crate::clips::CanonicalHighlightKind::Ace);

        let cs2_5 = vec![
            crate::clips::ClipEventMarker::new("player.kill", 10_000, 10_000),
            crate::clips::ClipEventMarker::new("player.kill", 11_000, 10_000),
            crate::clips::ClipEventMarker::new("player.kill", 12_000, 10_000),
            crate::clips::ClipEventMarker::new("player.kill", 13_000, 10_000),
            crate::clips::ClipEventMarker::new("player.kill", 14_000, 10_000),
        ];
        assert_eq!(
            crate::clips::classify_window_for_game("cs2", &cs2_5, 5, false),
            crate::clips::CanonicalHighlightKind::Ace
        );
        assert_eq!(
            crate::clips::classify_window_for_game("valorant", &cs2_5, 5, false),
            crate::clips::CanonicalHighlightKind::Ace
        );
        let mut val_combat = crate::games::event_mapping::CombatHighlightTracker::for_game("valorant");
        for i in 0..2 {
            val_combat.last_kill_at = None;
            let _ = val_combat.record_kill(false, "log", std::time::Instant::now() + std::time::Duration::from_secs(i));
        }
        let val_rend = val_combat.record_round_end(Some("1"), None);
        assert!(!val_rend.iter().any(|e| e.kind == "player.clutch"));

        let mut ft1 = crate::games::event_mapping::FootballTracker::new(crate::games::event_mapping::FootballTitle::Fc26);
        for scorer in ["PlayerA", "PlayerB", "PlayerC"] {
            let evs = ft1.ingest_line(&format!("GoalScored scorer={scorer}"));
            assert!(!evs.iter().any(|e| e.kind == "sport.hat_trick" || e.kind == "player.ace"));
        }
        let mut ft2 = crate::games::event_mapping::FootballTracker::new(crate::games::event_mapping::FootballTitle::Fc26);
        let mut got_hat = false;
        for _ in 0..3 {
            let evs = ft2.ingest_line("GoalScored scorer=PlayerA");
            if evs.iter().any(|e| e.kind == "sport.hat_trick") {
                got_hat = true;
            }
        }
        assert!(got_hat);

        let mut acc_hud = super::HighlightAccumulator::default();
        let mut hud_markers = Vec::new();
        for i in 0..5u64 {
            let t = 70_000 + i * 4_000;
            let mut ev = make_synthetic_event(i + 1, "battlefield", "player.kill", t, serde_json::json!({}));
            ev.confidence = crate::tracker::Confidence::Inferred;
            acc_hud.record_event("battlefield", &ev, t, None);
            hud_markers.push(crate::clips::ClipEventMarker::new("player.kill", t, 70_000));
        }
        assert!(acc_hud.inferred_only);
        assert_eq!(
            crate::clips::classify_window_for_game("battlefield", &hud_markers, acc_hud.kills, acc_hud.inferred_only),
            crate::clips::CanonicalHighlightKind::Multikill
        );

        let mut san_kills = Some(3u32);
        let mut san_tag = "multikill".to_string();
        let mut san_prim = crate::clips::CanonicalHighlightKind::Multikill;
        let mut san_title = "CS2 multikill".to_string();
        let mut san_map = String::new();
        let mut san_mode = String::new();
        let mut san_weapon = String::new();
        let san_events = vec![
            crate::clips::ClipEventMarker::new("player.kill", 10_000, 10_000),
            crate::clips::ClipEventMarker::new("player.multikill", 10_000, 10_000),
        ];
        crate::clips::sanitize_clip_metadata_fields(
            "cs2",
            &mut san_map,
            &mut san_mode,
            &mut san_weapon,
            &mut san_kills,
            &mut san_tag,
            &mut san_prim,
            &mut san_title,
            &san_events,
        );
        assert_eq!(san_kills, Some(3));
        assert_eq!(san_prim, crate::clips::CanonicalHighlightKind::Multikill);

        let _ = cfg;
    }

    #[tokio::test]
    async fn test_handle_event_round_freezetime_and_over_reset_accumulator() {
        let cfg = Arc::new(std::sync::RwLock::new(RecorderConfig::default()));
        let ring = super::buffer::RingBuffer::new_with_capacities(Duration::from_secs(30), 256, 256);
        let codec_info = Arc::new(std::sync::Mutex::new(None));
        let cancel = tokio_util::sync::CancellationToken::new();
        let sem = Arc::new(tokio::sync::Semaphore::new(4));
        let mut planner = super::ClipPlanner::new(RecorderConfig::default());
        planner.active_game = Some("cs2".to_string());
        let mut state = super::SessionState {
            active_game: Some("cs2".to_string()),
            active_pid: Some(1234),
            last_pushed_pid: Some(1234),
            shared_target_pid: Arc::new(std::sync::atomic::AtomicUsize::new(1234)),
            shared_audio_mode: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            shared_audio_kbps: Arc::new(std::sync::atomic::AtomicUsize::new(160)),
            shared_mic_muted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            shared_separate_tracks: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            shared_mic_device: Arc::new(std::sync::RwLock::new(None)),
            shared_game_name: Arc::new(std::sync::RwLock::new(Some("cs2".to_string()))),
            captured_hwnd: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            reset_capture_signal: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            shared_capture_paused: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            shared_paused_qpc: Arc::new(std::sync::atomic::AtomicI64::new(0)),
            pause_enter_qpc: None,
            total_paused_qpc: 0,
            flush_signal: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            flush_done: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            video_thread_alive: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            last_ensure_check: std::time::Instant::now(),
            capture_cancel: None,
            video_thread: None,
            audio_thread: None,
            planner,
            queued_saves: std::collections::VecDeque::new(),
            active_save_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            tracked_tasks: Arc::new(std::sync::Mutex::new(Vec::new())),
            last_saved_seq: Arc::new(std::sync::Mutex::new(None)),
            saved_window_paths: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            last_video_sig: (1920, 1080, 60, Quality::High),
            direct_clip_until: None,
            clip_viewer_active: false,
        };

        for i in 0..3u64 {
            let ev = make_synthetic_event(i + 1, "cs2", "player.kill", 10_000 + i * 1_000, serde_json::json!({ "by_local": true }));
            super::handle_event(&ev, &mut state, &cfg, &ring, &codec_info, &None, &cancel, &sem).await;
        }
        assert_eq!(state.planner.accumulator.kills, 3);

        let r_over = make_synthetic_event(10, "cs2", "round.over", 15_000, serde_json::json!({}));
        super::handle_event(&r_over, &mut state, &cfg, &ring, &codec_info, &None, &cancel, &sem).await;
        assert_eq!(state.planner.accumulator.kills, 0);

        for i in 0..2u64 {
            let ev = make_synthetic_event(20 + i, "cs2", "player.kill", 20_000 + i * 1_000, serde_json::json!({ "by_local": true }));
            super::handle_event(&ev, &mut state, &cfg, &ring, &codec_info, &None, &cancel, &sem).await;
        }
        assert_eq!(state.planner.accumulator.kills, 2);
        assert_ne!(
            state.planner.open_window.as_ref().map(|w| w.primary_highlight),
            Some(crate::clips::CanonicalHighlightKind::Ace)
        );

        let viewer_pause = make_synthetic_event(30, "system", "ui.clip_viewer_state", 25_000, serde_json::json!({ "active": true }));
        super::handle_event(&viewer_pause, &mut state, &cfg, &ring, &codec_info, &None, &cancel, &sem).await;
        assert!(state.clip_viewer_active);

        let viewer_resume = make_synthetic_event(31, "system", "ui.clip_viewer_state", 26_000, serde_json::json!({ "active": false }));
        super::handle_event(&viewer_resume, &mut state, &cfg, &ring, &codec_info, &None, &cancel, &sem).await;
        assert!(!state.clip_viewer_active);
        let _ = super::stop_capture(&mut state).await;
        cancel.cancel();
        assert!(state.capture_cancel.is_none());
    }

    #[test]
    fn test_ring_buffer_retains_90s_at_high_bitrate_audit_004() {
        let rb = super::buffer::RingBuffer::new(Duration::from_secs(90), 512);
        let v_chunk = bytes::Bytes::from(vec![0xAAu8; 250_000]);
        let a_chunk = bytes::Bytes::from(vec![0x55u8; 12_000]);
        for step in 0..900u64 {
            let ts = step * 100;
            rb.set_active_context(super::buffer::CaptureContext::Game);
            rb.push_video(
                ts,
                Arc::new(super::buffer::CompressedPacket {
                    kind: super::buffer::PacketKind::Video,
                    pts_ms: ts,
                    pts: (ts as i64) * 90,
                    dts: (ts as i64) * 90,
                    duration: 9_000,
                    is_keyframe: step % 10 == 0,
                    data: v_chunk.clone(),
                    stems: None,
                }),
            );
            rb.push_audio(
                ts,
                Arc::new(super::buffer::CompressedPacket {
                    kind: super::buffer::PacketKind::Audio,
                    pts_ms: ts,
                    pts: (ts as i64) * 48,
                    dts: (ts as i64) * 48,
                    duration: 4_800,
                    is_keyframe: true,
                    data: a_chunk.clone(),
                    stems: None,
                }),
            );
        }
        let (v_pkts, a_pkts) = rb.snapshot_window(0, 90_000, true);
        assert!(!v_pkts.is_empty());
        assert!(!a_pkts.is_empty());
        let v_span_ms = v_pkts.last().unwrap().pts_ms.saturating_sub(v_pkts.first().unwrap().pts_ms);
        let a_span_ms = a_pkts.last().unwrap().pts_ms.saturating_sub(a_pkts.first().unwrap().pts_ms);
        assert!(v_span_ms >= 88_000, "expected >=88s video retained, got {v_span_ms}ms");
        assert!(a_span_ms >= 88_000, "expected >=88s audio retained, got {a_span_ms}ms");
    }

    #[test]
    fn test_capture_policy_game_only_roundtrip_audit_012() {
        let p = super::config::CapturePolicy::GameOnly;
        assert_eq!(
            super::config::CapturePolicy::parse_str(p.as_str()),
            Some(super::config::CapturePolicy::GameOnly)
        );
        assert_eq!(
            super::config::CapturePolicy::parse_str("game_only_explicit"),
            Some(super::config::CapturePolicy::GameOnly)
        );
    }

    #[test]
    fn test_apply_bitrate_buffer_limits_enforces_spill_budget_and_clamps_retention() {
        let mut cfg = RecorderConfig::default();
        cfg.width = 3840;
        cfg.height = 2160;
        cfg.fps = super::config::Fps::Fps120;
        cfg.quality = Quality::Lossless;
        cfg.buffer_duration_secs = 180;
        cfg.max_clip_duration_secs = 120;
        cfg.pre_roll_secs = 14;

        let rb = RingBuffer::new(Duration::from_secs(180), 512);
        super::apply_bitrate_buffer_limits(&rb, &cfg);

        assert!(rb.effective_retention_ms() < 30_000);
        assert!(rb.max_clip_duration_ms() < 120_000);

        let mut cfg_mid = RecorderConfig::default();
        cfg_mid.width = 2560;
        cfg_mid.height = 1440;
        cfg_mid.fps = super::config::Fps::Fps60;
        cfg_mid.quality = Quality::High;
        cfg_mid.buffer_duration_secs = 90;
        cfg_mid.max_clip_duration_secs = 75;
        cfg_mid.pre_roll_secs = 10;

        let rb_mid = RingBuffer::new(Duration::from_secs(90), 512);
        super::apply_bitrate_buffer_limits(&rb_mid, &cfg_mid);
        let bps_mid = (cfg_mid
            .quality
            .bitrate_kbps_for(cfg_mid.fps.as_u32(), cfg_mid.width, cfg_mid.height) as u64)
            .saturating_mul(1000);
        let (no_spill_ms, _) = rb_mid.validate_retention_for_budget(
            10_000,
            75_000,
            bps_mid,
            0,
        );
        assert!(rb_mid.max_clip_duration_ms() > no_spill_ms);
        assert_eq!(rb_mid.max_clip_duration_ms(), 75_000);
        assert_eq!(rb_mid.effective_retention_ms(), 90_000);
    }

}
#[cfg(test)]
mod heavi_defect_fix_tests {
    use super::encoder::{CodecContextInfo, EncoderPipeline};
    use super::tests::{make_audio_pkt, make_video_pkt};
    use super::*;
    use std::io::Cursor;

    #[test]
    fn test_t11_effective_hud_hz_all_tiers() {
        assert_eq!(effective_hud_hz(10, 0), 10);
        assert_eq!(effective_hud_hz(10, 1), 5);
        assert_eq!(effective_hud_hz(10, 2), 2);
        assert_eq!(effective_hud_hz(10, 3), 1);
        assert_eq!(effective_hud_hz(10, 4), 1);
        assert_eq!(effective_hud_hz(60, 1), 30);
        assert_eq!(effective_hud_hz(60, 2), 15);
        assert_eq!(effective_hud_hz(60, 3), 6);
        assert_eq!(effective_hud_hz(0, 0), 0);
    }

    #[test]
    fn test_t12_by_local_none_rejected_from_clip_window() {
        let ev_none = Event {
            seq: 1,
            dedup_key: None,
            at_ms: 10_000,
            game: Arc::from("valorant"),
            source: Arc::from("log"),
            kind: "player.kill".to_string(),
            game_time: None,
            confidence: crate::tracker::Confidence::Confirmed,
            data: json!({ "weapon": "Vandal" }),
            pid: Some(100),
        };
        assert!(!is_qualifying_highlight_event(&ev_none));
        assert_eq!(qualify_highlight_event(&ev_none), None);

        let ev_true = Event {
            data: json!({ "by_local": true }),
            ..ev_none.clone()
        };
        assert!(is_qualifying_highlight_event(&ev_true));
        assert_eq!(
            qualify_highlight_event(&ev_true),
            Some(crate::tracker::Confidence::Confirmed)
        );

        let ev_false = Event {
            data: json!({ "by_local": false }),
            ..ev_none.clone()
        };
        assert!(!is_qualifying_highlight_event(&ev_false));
        assert_eq!(qualify_highlight_event(&ev_false), None);

        let mut planner = ClipPlanner::new(RecorderConfig::default());
        let _ = planner.ingest_event(&ev_none);
        assert!(planner.flush_all().is_empty());
        let _ = planner.ingest_event(&ev_true);
        let wins = planner.flush_all();
        assert_eq!(wins.len(), 1);
        assert_eq!(wins[0].kill_count, 1);
    }

    #[test]
    fn test_t21_load_governor_proactive_stages_and_hysteresis() {
        let mut gov = LoadGovernor::new();
        assert_eq!(gov.tier(), 0);
        assert_eq!(gov.cadence_fps(60), 60);

        for _ in 0..2 {
            assert_eq!(gov.record_cpu_sample(85.0, 1.0), None);
        }
        assert_eq!(gov.tier(), 0);
        assert_eq!(gov.record_cpu_sample(85.0, 1.0), Some(1));
        assert_eq!(gov.cadence_fps(60), 60);

        for _ in 0..6 {
            let _ = gov.record_cpu_sample(95.0, 1.0);
        }
        assert_eq!(gov.tier(), 2);
        assert_eq!(gov.cadence_fps(60), 60);

        for _ in 0..8 {
            let _ = gov.record_cpu_sample(99.0, 1.0);
        }
        assert_eq!(gov.tier(), 3);
        assert_eq!(gov.cadence_fps(60), 30);
        assert_eq!(gov.cadence_fps(24), 24);

        for _ in 0..4 {
            let _ = gov.record_cpu_sample(30.0, 1.0);
        }
        assert_eq!(gov.tier(), 3);
        for _ in 0..3 {
            let _ = gov.record_cpu_sample(30.0, 1.0);
        }
        assert!(gov.tier() < 3);
    }

    #[test]
    fn test_t22_adaptive_frame_wait_ms() {
        assert_eq!(compute_frame_wait_ms(0), 2);
        assert_eq!(compute_frame_wait_ms(1), 4);
        assert_eq!(compute_frame_wait_ms(2), 8);
        assert_eq!(compute_frame_wait_ms(3), 16);
        assert_eq!(compute_frame_wait_ms(5), 16);
    }

    #[test]
    fn test_t23_zerocopy_downgrade_guard_and_cap() {
        assert!(should_allow_zerocopy_downgrade(0, 0));
        assert!(should_allow_zerocopy_downgrade(1, 1));
        assert!(!should_allow_zerocopy_downgrade(0, 2));
        assert!(!should_allow_zerocopy_downgrade(2, 0));
        assert!(!should_allow_zerocopy_downgrade(3, 0));
    }

    #[test]
    fn test_t24_dynamic_discontinuity_ms() {
        assert_eq!(buffer::discontinuity_ms(0), 250);
        assert_eq!(buffer::discontinuity_ms(1), 250);
        assert_eq!(buffer::discontinuity_ms(2), 250);
        assert_eq!(buffer::discontinuity_ms(3), 250);
    }

    #[test]
    fn test_t33_highlight_accumulator_round_and_map_hard_reset() {
        let mut acc = HighlightAccumulator::default();
        let make_ev = |round: u64, map: &str, t: u64| Event {
            seq: t,
            dedup_key: None,
            at_ms: t,
            game: Arc::from("cs2"),
            source: Arc::from("gsi"),
            kind: "player.kill".to_string(),
            game_time: None,
            confidence: crate::tracker::Confidence::Confirmed,
            data: json!({ "round": round, "map": map, "by_local": true }),
            pid: Some(1),
        };
        acc.record_event("cs2", &make_ev(1, "de_mirage", 10_000), 10_000, None);
        acc.record_event("cs2", &make_ev(1, "de_mirage", 11_000), 11_000, None);
        assert_eq!(acc.kills, 2);

        acc.record_event("cs2", &make_ev(2, "de_mirage", 12_000), 12_000, None);
        assert_eq!(acc.kills, 1);

        acc.record_event("cs2", &make_ev(2, "de_inferno", 13_000), 13_000, None);
        assert_eq!(acc.kills, 1);
    }

    #[test]
    fn test_integration_cs2_and_dota2_events_pass_planner_with_by_local() {
        use crate::games::event_mapping::{DotaTracker, Snap, Tracker};

        let mut cs2 = Tracker::default();
        let base = json!({
            "provider": { "steamid": "76561198000000001" },
            "auth": { "token": "t" },
            "map": { "name": "de_mirage", "mode": "competitive", "phase": "live", "round": 1,
                     "team_ct": { "score": 0 }, "team_t": { "score": 0 } },
            "round": { "phase": "live", "bomb": "" },
            "player": { "steamid": "76561198000000001", "team": "CT", "activity": "playing",
                "state": { "health": 100, "flashed": 0, "round_kills": 0, "round_killhs": 0 },
                "match_stats": { "kills": 0, "deaths": 0, "assists": 0, "mvps": 0 },
                "weapons": { "weapon_0": { "name": "weapon_ak47", "state": "active" } } }
        });
        let _ = cs2.ingest(Snap::from_payload(&base));

        let mut cs2_planner = ClipPlanner::new(RecorderConfig::default());
        let mut seq = 1u64;
        for k in 1..=5 {
            let mut step = base.clone();
            step["player"]["state"]["round_kills"] = json!(k);
            step["player"]["state"]["round_killhs"] = json!(k);
            step["player"]["match_stats"]["kills"] = json!(k);
            if k == 3 {
                step["round"]["bomb"] = json!("planted");
            }
            if k == 5 {
                step["round"]["bomb"] = json!("defused");
                step["round"]["phase"] = json!("over");
                step["round"]["win_team"] = json!("CT");
                step["player"]["state"]["health"] = json!(20);
            }
            for em in cs2.ingest(Snap::from_payload(&step)) {
                let ev = Event {
                    seq,
                    dedup_key: em.dedup_key,
                    at_ms: 100_000 + seq * 500,
                    game: Arc::from("cs2"),
                    source: Arc::from("gsi"),
                    kind: em.kind.clone(),
                    game_time: None,
                    confidence: em.confidence,
                    data: em.data,
                    pid: Some(10),
                };
                seq += 1;
                if matches!(
                    ev.kind.as_str(),
                    "player.kill" | "player.multikill" | "player.ace" | "player.clutch" | "player.round_multikill_win"
                ) {
                    assert!(
                        is_qualifying_highlight_event(&ev),
                        "CS2 event '{}' rejected by qualify_highlight_event",
                        ev.kind
                    );
                }
                if matches!(ev.kind.as_str(), "bomb.planted" | "bomb.defused" | "player.mvp") {
                    assert!(
                        !is_qualifying_highlight_event(&ev),
                        "CS2 non-clip event '{}' unexpectedly opened clip",
                        ev.kind
                    );
                }
                let _ = cs2_planner.ingest_event(&ev);
            }
        }
        let cs2_wins = cs2_planner.flush_all();
        assert!(!cs2_wins.is_empty());

        let mut dota = DotaTracker::default();
        let s1 = json!({
            "map": { "name": "dota", "game_state": "DOTA_GAMERULES_STATE_GAME_IN_PROGRESS", "clock_time": 100.0 },
            "player": { "kills": 0, "deaths": 0, "assists": 0, "team_name": "radiant" },
            "hero": { "name": "npc_dota_hero_juggernaut", "level": 6 }
        });
        let s2 = json!({
            "map": { "name": "dota", "game_state": "DOTA_GAMERULES_STATE_GAME_IN_PROGRESS", "clock_time": 105.0 },
            "player": { "kills": 5, "deaths": 0, "assists": 1, "team_name": "radiant" },
            "hero": { "name": "npc_dota_hero_juggernaut", "level": 7 }
        });
        let _ = dota.ingest(&s1);
        let mut dota_planner = ClipPlanner::new(RecorderConfig::default());
        for em in dota.ingest(&s2) {
            let ev = Event {
                seq,
                dedup_key: em.dedup_key,
                at_ms: 200_000 + seq * 500,
                game: Arc::from("dota2"),
                source: Arc::from("dota2_gsi"),
                kind: em.kind.clone(),
                game_time: Some(105.0),
                confidence: em.confidence,
                data: em.data,
                pid: Some(20),
            };
            seq += 1;
            if matches!(ev.kind.as_str(), "player.kill" | "player.multikill" | "player.ace") {
                assert_eq!(
                    qualify_highlight_event(&ev),
                    Some(crate::tracker::Confidence::Confirmed),
                    "Dota 2 event '{}' rejected",
                    ev.kind
                );
            }
            let _ = dota_planner.ingest_event(&ev);
        }
        let dota_wins = dota_planner.flush_all();
        assert_eq!(dota_wins.len(), 1);
        assert_eq!(dota_wins[0].primary_highlight, crate::clips::CanonicalHighlightKind::Ace);
    }

    #[test]
    fn test_integration_battlefield_and_valorant_log_hud_independence_and_nv12_dispatch() {
        use crate::games::definitions::AutomationTier;
        use crate::games::registry::automation_tier_for_game;

        assert_eq!(automation_tier_for_game("battlefield"), AutomationTier::VisualHud);
        assert_eq!(automation_tier_for_game("valorant"), AutomationTier::HybridHud);

        crate::tracker::set_experimental_hud_pixel_enabled(false);

        let val_log_ev = Event {
            seq: 1,
            dedup_key: None,
            at_ms: 50_000,
            game: Arc::from("valorant"),
            source: Arc::from("valorant_shooter_log"),
            kind: "player.kill".to_string(),
            game_time: None,
            confidence: crate::tracker::Confidence::Confirmed,
            data: json!({ "via": "log", "by_local": true }),
            pid: Some(1),
        };
        assert_eq!(
            qualify_highlight_event(&val_log_ev),
            Some(crate::tracker::Confidence::Confirmed)
        );

        let val_hud_ev = Event {
            seq: 2,
            dedup_key: None,
            at_ms: 51_000,
            game: Arc::from("valorant"),
            source: Arc::from("valorant_hud"),
            kind: "player.kill".to_string(),
            game_time: None,
            confidence: crate::tracker::Confidence::Inferred,
            data: json!({ "via": "hud_banner", "by_local": true }),
            pid: Some(1),
        };
        assert!(qualify_highlight_event(&val_hud_ev).is_none());

        let bf_hud_ev = Event {
            seq: 3,
            dedup_key: None,
            at_ms: 52_000,
            game: Arc::from("battlefield"),
            source: Arc::from("bf_hud"),
            kind: "player.kill".to_string(),
            game_time: None,
            confidence: crate::tracker::Confidence::Inferred,
            data: json!({ "via": "hud_detector", "by_local": true }),
            pid: Some(2),
        };
        assert!(qualify_highlight_event(&bf_hud_ev).is_some());

        crate::tracker::set_experimental_hud_pixel_enabled(true);
        assert!(qualify_highlight_event(&val_hud_ev).is_some());

        let w = 640usize;
        let h = 360usize;
        let mut nv12 = vec![24u8; (w * h * 3) / 2];
        for y in (h / 3)..((h * 5) / 6) {
            for x in (w / 3)..((w * 2) / 3) {
                nv12[y * w + x] = if (x + y) % 2 == 0 { 235 } else { 80 };
            }
        }
        let uv_offset = w * h;
        for i in 0..(w * h / 2) {
            nv12[uv_offset + i] = if i % 2 == 0 { 110 } else { 196 };
        }
        super::capture::dispatch_hud_sample(&nv12, w as u32, h as u32, w);
        let sampled = crate::games::adapters::read_shared_nv12_hud_metrics(0.50, 0.745);
        assert!(sampled.is_some());
        assert!(sampled.unwrap().center_luma > 50.0);
    }

    #[test]
    fn test_integration_muxer_no_silence_injection_on_normal_30_to_60ms_audio_jitter() {
        let dir = std::env::temp_dir().join(format!(
            "clotch_mux_jitter_test_{}_{}",
            std::process::id(),
            super::now_ms()
        ));
        let _ = std::fs::create_dir_all(&dir);

        let mut v_pkts = Vec::new();
        for i in 0..60u64 {
            let pts_ms = 10_000 + i * 33;
            v_pkts.push(make_video_pkt(pts_ms, i % 30 == 0));
        }

        let mut a_pkts = Vec::new();
        for i in 0..40u64 {
            let nominal_ms = (i * 1024) / 48;
            let jitter_ms = match i % 4 {
                0 => 0,
                1 => 35,
                2 => 55,
                _ => 30,
            };
            a_pkts.push(make_audio_pkt(10_000 + nominal_ms + jitter_ms, false));
        }

        let info = CodecContextInfo {
            width: 1280,
            height: 720,
            fps: 30,
            sps: vec![
                0x67, 0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB, 0x01, 0x10, 0x00,
                0x00, 0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x83, 0x19, 0x60,
            ],
            pps: vec![0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0],
        };

        let mut mp4_cfg = RecorderConfig::default();
        mp4_cfg.separate_audio_tracks = false;
        mp4_cfg.container = super::config::Container::Mp4;
        let mp4_path = dir.join("jitter_test.mp4");
        EncoderPipeline::mux_clip(&v_pkts, &a_pkts, &mp4_path, &mp4_cfg, &info).unwrap();

        let mp4_bytes = std::fs::read(&mp4_path).unwrap();
        let mp4_size = mp4_bytes.len() as u64;
        let mp4_reader = mp4::Mp4Reader::read_header(Cursor::new(mp4_bytes), mp4_size).unwrap();
        let audio_track = mp4_reader.tracks().get(&2).expect("mp4 audio track");
        assert_eq!(audio_track.sample_count(), a_pkts.len() as u32);

        let mut mkv_cfg = RecorderConfig::default();
        mkv_cfg.separate_audio_tracks = false;
        mkv_cfg.container = super::config::Container::Mkv;
        let mkv_path = dir.join("jitter_test.mkv");
        EncoderPipeline::mux_mkv_clip(&v_pkts, &a_pkts, &mkv_path, &mkv_cfg, &info).unwrap();
        let mkv_bytes = std::fs::read(&mkv_path).unwrap();
        assert!(mkv_bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]));
        let audio_payload = [0x21u8, 0x10, 0x04, 0x60, 0x8C, 0x1C];
        let matched_audio_blocks = mkv_bytes
            .windows(audio_payload.len())
            .filter(|w| *w == audio_payload)
            .count();
        assert_eq!(matched_audio_blocks, a_pkts.len());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_live_event_latency_resolution_and_no_double_comp() {
        let mut cfg = RecorderConfig::default();
        cfg.source_latency_hud_ms = 700;
        cfg.source_latency_sports_hud_ms = 3_500;
        cfg.source_latency_log_ms = 350;
        cfg.source_latency_poll_ms = 250;

        let log_ev = Event {
            seq: 1,
            dedup_key: None,
            at_ms: 50_000,
            game: Arc::from("valorant"),
            source: Arc::from("valorant_log"),
            kind: "player.kill".to_string(),
            game_time: None,
            confidence: crate::tracker::Confidence::Confirmed,
            data: json!({ "by_local": true, "via": "log" }),
            pid: Some(1234),
        };
        let resolved_log = resolve_live_event_for_planning(&log_ev, &cfg);
        assert_eq!(resolved_log.at_ms, 49_650);
        assert_eq!(resolved_log.data["latency_compensated"], json!(true));
        assert_eq!(resolved_log.data["raw_arrival_ms"], json!(50_000));

        let mut planner = ClipPlanner::new(cfg.clone());
        let _ = planner.ingest_event(&resolved_log);
        let wins = planner.flush_all();
        assert_eq!(wins.len(), 1);
        assert_eq!(wins[0].first_event_ms, 49_650);

        let rl_hud = Event {
            seq: 2,
            dedup_key: None,
            at_ms: 80_000,
            game: Arc::from("rocket_league"),
            source: Arc::from("rl_hud"),
            kind: "sport.goal".to_string(),
            game_time: None,
            confidence: crate::tracker::Confidence::Inferred,
            data: json!({
                "by_local": true,
                "via": "hud_goal_banner",
                "occurred_at_ms": 79_200,
                "latency_compensated": false
            }),
            pid: Some(5678),
        };
        let resolved_rl = resolve_live_event_for_planning(&rl_hud, &cfg);
        assert_eq!(resolved_rl.at_ms, 75_700);
        assert_eq!(resolved_rl.data["latency_compensated"], json!(true));

        let mut planner_rl = ClipPlanner::new(cfg.clone());
        let _ = planner_rl.ingest_event(&resolved_rl);
        let rl_wins = planner_rl.flush_all();
        assert_eq!(rl_wins[0].first_event_ms, 75_700);

        let hud_pts_ev = Event {
            seq: 3,
            dedup_key: None,
            at_ms: 91_200,
            game: Arc::from("valorant"),
            source: Arc::from("valorant_hud"),
            kind: "player.kill".to_string(),
            game_time: None,
            confidence: crate::tracker::Confidence::Inferred,
            data: json!({
                "by_local": true,
                "via": "hud_banner",
                "occurred_at_ms": 90_000,
                "first_frame_pts_ms": 90_000,
                "pts_is_capture_time": true,
                "latency_compensated": false
            }),
            pid: Some(1234),
        };
        let resolved_pts = resolve_live_event_for_planning(&hud_pts_ev, &cfg);
        assert_eq!(resolved_pts.at_ms, 90_000);
        assert_eq!(resolved_pts.data["latency_compensated"], json!(true));
    }

    #[test]
    fn test_pid_upgrade_vs_helper_protection() {
        assert!(should_adopt_updated_pid(
            false,
            Some(1001),
            Some(2002),
            false,
            false,
            true,
            true,
        ));
        assert!(should_adopt_updated_pid(
            false,
            Some(1001),
            Some(2002),
            true,
            true,
            true,
            true,
        ));
        assert!(!should_adopt_updated_pid(
            false,
            Some(2002),
            Some(3003),
            true,
            true,
            false,
            true,
        ));
        assert!(!should_adopt_updated_pid(
            false,
            Some(2002),
            Some(3003),
            true,
            true,
            true,
            false,
        ));
        assert!(should_adopt_updated_pid(
            true,
            Some(2002),
            Some(3003),
            true,
            true,
            false,
            false,
        ));
    }

    #[test]
    fn test_replay_capture_context_and_event_pipeline_invariants() {
        let ndjson_raw = include_str!("../../../tests/fixtures/valorant_s11912_replay.ndjson");
        let cfg = RecorderConfig::default();
        let mut planner = ClipPlanner::new(cfg.clone());
        let bus = crate::tracker::EventReader::new(64);
        let sink_log = bus.sink("valorant", "valorant");
        let sink_hud = bus.sink("valorant", "valorant_hud");
        let mut rx = bus.subscribe();

        assert_eq!(
            capture::classify_executable_context("discord.exe", 9001, Some(23012), Some("valorant")),
            buffer::CaptureContext::Social
        );
        assert_eq!(
            capture::classify_executable_context("msedge.exe", 9002, Some(23012), Some("valorant")),
            buffer::CaptureContext::Media
        );
        assert_eq!(
            capture::classify_executable_context("explorer.exe", 9003, Some(23012), Some("valorant")),
            buffer::CaptureContext::Desktop
        );

        let mut kill_ts = 100_000u64;
        for line in ndjson_raw.lines() {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
                if v.get("kind").and_then(|k| k.as_str()) == Some("player.kill") {
                    kill_ts = v["occurred_at_ms"].as_u64().unwrap_or(100_000);
                    break;
                }
            }
        }
        sink_hud.emit_detailed(
            "player.kill",
            None,
            crate::tracker::Confidence::Inferred,
            None,
            json!({ "via": "hud_banner", "by_local": true, "at_ms": kill_ts, "occurred_at_ms": kill_ts, "latency_compensated": false }),
        );
        sink_log.emit_detailed(
            "player.kill",
            None,
            crate::tracker::Confidence::Confirmed,
            None,
            json!({ "via": "log", "by_local": true, "weapon": "Vandal", "headshot": true, "at_ms": kill_ts + 450 }),
        );

        let ev_hud = rx.try_recv().expect("hud event on bus");
        let ev_log = rx.try_recv().expect("confirmed upgrade event on bus");
        let resolved_hud = resolve_live_event_for_planning(&ev_hud, &cfg);
        let resolved_log = resolve_live_event_for_planning(&ev_log, &cfg);
        assert!(planner.ingest_event(&resolved_hud).is_empty());
        assert!(planner.ingest_event(&resolved_log).is_empty());
        let wins = planner.flush_all();
        assert_eq!(wins.len(), 1);
        assert_eq!(wins[0].kill_count, 1);
        assert_eq!(wins[0].weapon_name, "Vandal");
    }
}
