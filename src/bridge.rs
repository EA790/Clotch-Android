#![allow(dead_code, unused_imports)]
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::stats::{self, PRIVACY_SETTING_PATH};
use crate::audio::AudioInputDeviceInfo;
use crate::integrations::discord;
use crate::editor::{
    self, AudioStemMixConfig, AudioTrackRole, ClipMetadata, CutMode, EditJob, EditResult,
    ResolutionPreset, SplitResult, StemExportResult, VideoPreviewSession,
};
use crate::stats::{
    resolve_local_match_stats_path, LocalMatchStatsStore, MatchStatsRecord,
    MonthlyStatsSummary,
};
use crate::tracker::EventSink;

pub use crate::core::identity::LocalLauncherIdentity;

pub use crate::core::config::SettingsError;
pub use crate::stats::YearWrappedSummary;
pub use crate::tracker::LiveGameStateSnapshot;

pub fn role_column_label_for_game(game: &str) -> &'static str {
    match game.trim().to_lowercase().as_str() {
        "valorant" => "TOP AGENT",
        "lol" | "league_of_legends" | "league of legends" => "TOP CHAMPION",
        "dota2" | "dota 2" | "overwatch2" | "overwatch 2" | "marvel_rivals" | "marvel rivals" => "TOP HERO",
        "apex_legends" | "apex legends" => "TOP LEGEND",
        "rainbow_six_siege" | "rainbow six siege" => "TOP OPERATOR",
        "cs2" | "counter-strike 2" => "PRIMARY SIDE / ROLE",
        "rocket_league" | "rocket league" => "SIGNATURE CAR",
        "fc26" | "fc27" | "efootball" | "ea sports fc" => "FAVORITE CLUB",
        _ => "PRIMARY AGENT / HERO",
    }
}
use crate::recorder::config::{
    parse_resolution_pair, AudioMode, Container, Fps, Keybind, KeybindsConfig, Quality,
    RecorderConfig, StorageMode,
};
use crate::recorder::{self, DiscordCompressOptions, DiscordCompressResult, StorageManager};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrivacySettings {
    pub setting_path: String,
    pub share_anonymous_stats: bool,
}

impl Default for PrivacySettings {
    fn default() -> Self {
        Self {
            setting_path: PRIVACY_SETTING_PATH.to_string(),
            share_anonymous_stats: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureSettings {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub quality: String,
    pub container: String,
    pub auto_clip_visual_detection: bool,
    pub buffer_duration_secs: u64,
    pub direct_clip_duration_secs: u64,
    pub pre_roll_secs: u64,
    pub post_roll_secs: u64,
    pub min_free_gb: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioSettings {
    pub mode: String,
    pub bitrate_kbps: u32,
    pub mic_device: String,
    pub mic_muted: bool,
    pub separate_audio_tracks: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppSettings {
    pub capture: CaptureSettings,
    pub audio: AudioSettings,
    pub keybinds: KeybindsConfig,
    pub discord_rich_presence: bool,
    pub privacy: PrivacySettings,
}

impl AppSettings {
    pub fn from_recorder_config(cfg: &RecorderConfig) -> Self {
        let quality = match cfg.quality {
            Quality::Low => "low",
            Quality::Medium => "medium",
            Quality::High => "high",
            Quality::Lossless => "lossless",
        }
        .to_string();

        let mode = match cfg.audio {
            AudioMode::None => "none",
            AudioMode::SystemOnly => "system_only",
            AudioMode::MicOnly => "mic_only",
            AudioMode::Both => "both",
        }
        .to_string();

        let mic_device = cfg
            .mic_device
            .clone()
            .unwrap_or_else(|| "default".to_string());

        Self {
            capture: CaptureSettings {
                width: cfg.width,
                height: cfg.height,
                fps: cfg.fps.as_u32(),
                quality,
                container: cfg.container.extension().to_uppercase(),
                auto_clip_visual_detection: cfg.auto_clip_visual_detection,
                buffer_duration_secs: cfg.buffer_duration_secs,
                direct_clip_duration_secs: cfg.direct_clip_duration_secs,
                pre_roll_secs: cfg.pre_roll_secs,
                post_roll_secs: cfg.post_roll_secs,
                min_free_gb: cfg.storage.min_free_gb,
            },
            audio: AudioSettings {
                mode,
                bitrate_kbps: cfg.audio_bitrate_kbps,
                mic_device,
                mic_muted: cfg.mic_muted,
                separate_audio_tracks: cfg.separate_audio_tracks,
            },
            keybinds: cfg.keybinds.clone(),
            discord_rich_presence: crate::integrations::discord::is_discord_rpc_enabled(),
            privacy: PrivacySettings {
                setting_path: PRIVACY_SETTING_PATH.to_string(),
                share_anonymous_stats: cfg.share_anonymous_stats,
            },
        }
    }
}

/// Free bytes on the filesystem that contains `path`.
///
/// `statvfs` reports the whole filesystem, so a folder inside app storage
/// answers for all of `/data` - which is the space the app can really use, and
/// what the settings row is asking about.
fn free_space_bytes(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::raw::{c_char, c_int, c_ulong};

        // Declared here rather than adding a libc crate for one call. The
        // layout matches 64-bit Linux and Android, and 32-bit with 64-bit
        // off_t (which is what both use now).
        #[repr(C)]
        struct StatVfs {
            f_bsize: c_ulong,
            f_frsize: c_ulong,
            f_blocks: u64,
            f_bfree: u64,
            f_bavail: u64,
            f_files: u64,
            f_ffree: u64,
            f_favail: u64,
            f_fsid: c_ulong,
            f_flag: c_ulong,
            f_namemax: c_ulong,
            f_spare: [c_int; 6],
        }

        extern "C" {
            fn statvfs(path: *const c_char, buf: *mut StatVfs) -> c_int;
        }

        let c_path = CString::new(path.as_os_str().to_str()?.as_bytes()).ok()?;
        let mut buf = StatVfs {
            f_bsize: 0,
            f_frsize: 0,
            f_blocks: 0,
            f_bfree: 0,
            f_bavail: 0,
            f_files: 0,
            f_ffree: 0,
            f_favail: 0,
            f_fsid: 0,
            f_flag: 0,
            f_namemax: 0,
            f_spare: [0; 6],
        };
        // SAFETY: `c_path` is NUL-terminated and `buf` is an owned struct that
        // outlives the call.
        if unsafe { statvfs(c_path.as_ptr(), &mut buf) } != 0 {
            return None;
        }
        let block = if buf.f_frsize > 0 { buf.f_frsize } else { buf.f_bsize };
        // `f_bavail`, not `f_bfree`: the latter includes blocks reserved for
        // root, which the app can never use.
        Some(buf.f_bavail.saturating_mul(block as u64))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide.push(0);
        let mut free_bytes = 0u64;
        let ok = unsafe {
            GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut free_bytes), None, None)
        };
        ok.ok().map(|_| free_bytes)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

#[derive(Clone)]
pub struct UiBridge {
    config: Arc<RwLock<RecorderConfig>>,
    sink: Option<EventSink>,
    stats_store: Arc<RwLock<LocalMatchStatsStore>>,
    stats_ingest_tx: crossbeam_channel::Sender<crate::tracker::Event>,
    discord_cancel_flag: Arc<std::sync::atomic::AtomicBool>,
    identities_cache: Arc<RwLock<Vec<LocalLauncherIdentity>>>,
}

impl UiBridge {
    pub fn new(config: RecorderConfig, sink: Option<EventSink>) -> Self {
        Self::from_shared(Arc::new(RwLock::new(config)), sink)
    }

    pub fn from_shared(config: Arc<RwLock<RecorderConfig>>, sink: Option<EventSink>) -> Self {
        let stats_path = resolve_local_match_stats_path();
        let stats_store = Arc::new(RwLock::new(LocalMatchStatsStore::load_or_default(stats_path)));
        let (stats_tx, stats_rx) = crossbeam_channel::bounded::<crate::tracker::Event>(2048);
        let store_for_worker = Arc::clone(&stats_store);
        let _ = std::thread::Builder::new()
            .name("clotch-stats-ingest".into())
            .spawn(move || {
                while let Ok(ev) = stats_rx.recv() {
                    if let Ok(mut guard) = store_for_worker.write() {
                        let _ = guard.ingest_event(&ev);
                    }
                }
            });
        Self {
            config,
            sink,
            stats_store,
            stats_ingest_tx: stats_tx,
            discord_cancel_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            identities_cache: Arc::new(RwLock::new(Vec::new())),
        }
    }

    pub fn enqueue_stats_event_nonblocking(&self, ev: crate::tracker::Event) -> bool {
        self.stats_ingest_tx.try_send(ev).is_ok()
    }

    pub fn sink(&self) -> Option<EventSink> {
        self.sink.clone()
    }

    pub fn recorder_config(&self) -> RecorderConfig {
        match self.config.read() {
            Ok(g) => g.clone(),
            Err(poison) => poison.into_inner().clone(),
        }
    }

    pub fn settings_snapshot(&self) -> AppSettings {
        let cfg = self.recorder_config();
        AppSettings::from_recorder_config(&cfg)
    }

    pub fn update_and_save_config<F>(&self, mutator: F) -> Result<PathBuf, String>
    where
        F: FnOnce(&mut RecorderConfig),
    {
        let (prev_cfg, snapshot) = {
            let mut guard = match self.config.write() {
                Ok(g) => g,
                Err(poison) => poison.into_inner(),
            };
            let prev = guard.clone();
            mutator(&mut guard);
            (prev, guard.clone())
        };
        let saved_path = match snapshot.save_to_disk() {
            Ok(p) => {
                if let Ok(txt) = std::fs::read_to_string(&p) {
                    crate::core::config::sync_unified_config_mirrors(&txt);
                }
                crate::dev_probe::record_action(
                    "ui.config_saved",
                    &format!(
                        "{}x{} @{}fps {:?} buf={}s gop={}s audio={:?}",
                        snapshot.width,
                        snapshot.height,
                        snapshot.fps.as_u32(),
                        snapshot.quality,
                        snapshot.buffer_duration_secs,
                        snapshot.gop_secs,
                        snapshot.audio
                    ),
                );
                p
            }
            Err(e) => {
                crate::dev_probe::record_error("CONFIG_SAVE", &e);
                if let Ok(mut guard) = self.config.write() {
                    *guard = prev_cfg;
                }
                return Err(e);
            }
        };
        let pipeline_changed = prev_cfg.width != snapshot.width
            || prev_cfg.height != snapshot.height
            || prev_cfg.fps != snapshot.fps
            || prev_cfg.quality != snapshot.quality
            || prev_cfg.container != snapshot.container
            || prev_cfg.capture_policy != snapshot.capture_policy
            || prev_cfg.audio != snapshot.audio
            || prev_cfg.audio_bitrate_kbps != snapshot.audio_bitrate_kbps
            || prev_cfg.separate_audio_tracks != snapshot.separate_audio_tracks
            || prev_cfg.mic_muted != snapshot.mic_muted
            || prev_cfg.mic_device != snapshot.mic_device
            || prev_cfg.buffer_duration_secs != snapshot.buffer_duration_secs;
        if pipeline_changed {
            if let Some(ref s) = self.sink {
                s.emit(
                    "settings.updated",
                    None,
                    json!({
                        "fps": snapshot.fps.as_u32(),
                        "width": snapshot.width,
                        "height": snapshot.height,
                        "container": snapshot.container.extension(),
                        "capture_policy": snapshot.capture_policy.as_str(),
                        "separate_audio_tracks": snapshot.separate_audio_tracks,
                        "audio_bitrate_kbps": snapshot.audio_bitrate_kbps,
                    }),
                );
            }
        }
        Ok(saved_path)
    }

    pub fn share_anonymous_stats(&self) -> bool {
        self.config
            .read()
            .map(|c| c.share_anonymous_stats)
            .unwrap_or(false)
    }

    pub fn appearance_mode(&self) -> String {
        self.config
            .read()
            .map(|c| c.appearance.clone())
            .unwrap_or_else(|_| "system".to_string())
    }

    pub fn set_appearance_mode(&self, mode: &str) -> Result<PathBuf, String> {
        let normalized = match mode.trim().to_lowercase().as_str() {
            "light" => "light".to_string(),
            "dark" => "dark".to_string(),
            _ => "system".to_string(),
        };
        self.update_and_save_config(|cfg| {
            cfg.appearance = normalized;
        })
    }

    pub fn launch_on_startup(&self) -> bool {
        self.config
            .read()
            .map(|c| c.launch_on_startup)
            .unwrap_or(true)
    }

    pub fn set_launch_on_startup(&self, enabled: bool) -> Result<PathBuf, String> {
        let _ = crate::core::config::apply_windows_startup_registration(enabled);
        self.update_and_save_config(|cfg| {
            cfg.launch_on_startup = enabled;
        })
    }

    pub fn set_hotkeys_paused(&self, paused: bool) {
        if let Some(ref s) = self.sink {
            s.emit(
                "settings.hotkeys.pause",
                None,
                json!({
                    "paused": paused,
                }),
            );
        }
    }

    // Pause or resume idle desktop recording when entering/leaving the clip viewer/editor.
    pub fn set_clip_viewer_active(&self, active: bool) {
        if let Some(ref s) = self.sink {
            s.emit(
                "ui.clip_viewer_state",
                None,
                json!({
                    "active": active,
                }),
            );
        }
    }

    pub fn trash_clip(
        &self,
        video_path: &Path,
        thumb_path: Option<&Path>,
    ) -> Result<(), String> {
        if video_path.exists() {
            move_to_trash(video_path)?;
        }
        let _ = crate::clips::delete_clip_transactional(video_path);
        if let Some(tp) = thumb_path {
            if tp.exists() {
                let _ = std::fs::remove_file(tp);
            }
        }
        Ok(())
    }

    pub fn rename_clip(&self, video_path: &Path, new_title_or_stem: &str) -> Result<PathBuf, String> {
        crate::clips::rename_clip_transactional(video_path, new_title_or_stem)
            .map_err(|e| format!("Failed to rename clip: {e}"))
    }

    pub fn move_clip(&self, video_path: &Path, target_dir: &Path) -> Result<PathBuf, String> {
        crate::clips::move_clip_transactional(video_path, target_dir)
            .map_err(|e| format!("Failed to move clip: {e}"))
    }

    pub fn reconcile_storage_orphans(&self) -> crate::clips::OrphanReconcileReport {
        let clips_dir = self.resolve_active_clips_dir();
        crate::clips::reconcile_orphan_cache_and_index(&clips_dir)
    }

    pub fn compute_storage_breakdown(&self) -> crate::clips::StorageBreakdown {
        let clips_dir = self.resolve_active_clips_dir();
        crate::clips::compute_storage_breakdown(&clips_dir)
    }

    pub fn purge_cache_and_tmp_storage(&self) -> Result<u64, String> {
        let _ = self.reconcile_storage_orphans();
        crate::clips::purge_cache_and_tmp_storage()
            .map_err(|e| format!("Failed to clean cache storage: {e}"))
    }

    pub fn query_data_driven_clip_stats(
        &self,
        clips: &[crate::clips::ClipItem],
        game_filter: Option<&str>,
        window_days: u32,
    ) -> crate::stats::models::ClipStatsBreakdown {
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let matches = match self.stats_store.read() {
            Ok(g) => g.history().to_vec(),
            Err(p) => p.into_inner().history().to_vec(),
        };
        crate::stats::reports::compute_data_driven_clip_stats(
            clips,
            &matches,
            game_filter,
            window_days,
            now_secs,
        )
    }

    pub fn extract_frame_rgba(
        &self,
        input_path: impl AsRef<Path>,
        target_ms: u64,
        dst_w: u32,
        dst_h: u32,
    ) -> Result<Vec<u8>, String> {
        editor::extract_frame_rgba(input_path, target_ms, dst_w, dst_h)
    }

    pub fn save_frame_screenshot(
        &self,
        input_path: impl AsRef<Path>,
        target_ms: u64,
    ) -> Result<PathBuf, String> {
        editor::save_frame_screenshot_png(input_path, target_ms, None)
    }

    pub fn copy_file_to_clipboard(&self, path: &Path) -> Result<(), String> {
        editor::copy_file_to_clipboard(path)
    }

    pub fn open_preview_session(
        &self,
        input_path: impl AsRef<Path>,
    ) -> Result<VideoPreviewSession, String> {
        editor::VideoPreviewSession::open(input_path)
    }

    pub fn validate_and_query_folder_free_gb(&self, path: &Path) -> Result<f64, String> {
        static PROBE_CACHE: std::sync::OnceLock<std::sync::Mutex<Option<(PathBuf, std::time::Instant, f64)>>> =
            std::sync::OnceLock::new();
        let cache_mutex = PROBE_CACHE.get_or_init(|| std::sync::Mutex::new(None));
        if let Ok(guard) = cache_mutex.lock() {
            if let Some((ref cached_p, ts, val)) = *guard {
                if cached_p == path && ts.elapsed() < std::time::Duration::from_secs(30) {
                    return Ok(val);
                }
            }
        }
        if !path.exists() {
            std::fs::create_dir_all(path)
                .map_err(|e| format!("Folder does not exist and cannot be created: {e}"))?;
        }
        if !path.is_dir() {
            return Err("Selected path is not a directory".to_string());
        }
        let probe_file = path.join(".clotch_write_test.tmp");
        std::fs::write(&probe_file, b"ok")
            .map_err(|e| format!("Folder is not writable: {e}"))?;
        let _ = std::fs::remove_file(&probe_file);

        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            use windows::core::PCWSTR;
            use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
            let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
            wide.push(0);
            let mut free_bytes = 0u64;
            let ok = unsafe {
                GetDiskFreeSpaceExW(
                    PCWSTR(wide.as_ptr()),
                    Some(&mut free_bytes),
                    None,
                    None,
                )
            };
            if ok.is_ok() {
                let gb = free_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
                if let Ok(mut guard) = cache_mutex.lock() {
                    *guard = Some((path.to_path_buf(), std::time::Instant::now(), gb));
                }
                return Ok(gb);
            }
        }
        // Real free space, from the filesystem that holds `path`.
        //
        // This used to return a made-up 50 GB whenever the Windows API was not
        // available, which told users they had room they did not have.
        let free_bytes = free_space_bytes(path)
            .ok_or_else(|| "could not read free space for that folder".to_string())?;
        let gb = free_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
        if let Ok(mut guard) = cache_mutex.lock() {
            *guard = Some((path.to_path_buf(), std::time::Instant::now(), gb));
        }
        Ok(gb)
    }

    pub fn trigger_firebase_telemetry_sync_now(&self) {
        if let Some(ref s) = self.sink {
            s.emit("telemetry.flush_now", None, json!({ "manual": true }));
        }
    }

    pub fn set_privacy_share_anonymous_stats(&self, enabled: bool) -> Result<PathBuf, String> {
        if let Ok(mut cfg) = self.config.write() {
            cfg.share_anonymous_stats = enabled;
        }
        let saved_path = stats::persist_share_anonymous_stats(enabled)?;
        if let Some(ref s) = self.sink {
            s.emit(
                "settings.privacy.share_anonymous_stats",
                None,
                json!({
                    "path": PRIVACY_SETTING_PATH,
                    "share_anonymous_stats": enabled,
                    "enabled": enabled,
                    "status": if enabled { "On" } else { "Off" },
                }),
            );
        }
        Ok(saved_path)
    }

    pub fn set_auto_clip_visual_detection(&self, enabled: bool) -> Result<PathBuf, String> {
        crate::tracker::set_experimental_hud_pixel_enabled(enabled);
        let saved = self.update_and_save_config(|cfg| {
            cfg.auto_clip_visual_detection = enabled;
        })?;
        if let Some(ref s) = self.sink {
            s.emit(
                "settings.updated",
                None,
                json!({
                    "auto_clip_visual_detection": enabled,
                }),
            );
        }
        Ok(saved)
    }

    pub fn discord_rpc_enabled(&self) -> bool {
        crate::integrations::discord::is_discord_rpc_enabled()
    }

    pub fn set_discord_rpc_enabled(&self, enabled: bool) -> Result<PathBuf, String> {
        crate::integrations::discord::set_discord_rpc_enabled(enabled);
        let saved_path = crate::integrations::discord::persist_discord_rpc_enabled(enabled)?;
        if let Some(ref s) = self.sink {
            s.emit(
                "settings.discord.rich_presence",
                None,
                json!({
                    "enabled": enabled,
                    "discord_enabled": enabled,
                    "status": if enabled { "On" } else { "Off" },
                }),
            );
        }
        Ok(saved_path)
    }

    pub fn set_mic_device(&self, device: Option<String>) -> Result<PathBuf, String> {
        let clean_dev = device
            .map(|s| s.trim().to_string())
            .filter(|s| {
                !s.is_empty()
                    && !s.eq_ignore_ascii_case("default")
                    && !s.eq_ignore_ascii_case("auto")
            });
        let saved = self.update_and_save_config(|cfg| {
            cfg.mic_device = clean_dev.clone();
        })?;
        if let Some(ref s) = self.sink {
            s.emit(
                "audio.set_mic_device",
                None,
                json!({
                    "device": clean_dev.unwrap_or_else(|| "default".to_string()),
                }),
            );
        }
        Ok(saved)
    }

    pub fn set_keybinds(&self, keybinds: KeybindsConfig) -> Result<PathBuf, String> {
        let saved = self.update_and_save_config(|cfg| {
            cfg.keybinds = keybinds.clone();
        })?;
        if let Some(ref s) = self.sink {
            s.emit(
                "settings.keybinds.updated",
                None,
                json!({
                    "replay_clip": keybinds.replay_clip.label,
                    "direct_clip": keybinds.direct_clip.label,
                    "discord_clip": keybinds.discord_clip.label,
                    "mic_mute": keybinds.mic_mute.label,
                }),
            );
        }
        Ok(saved)
    }

    pub fn trigger_save_replay(&self) {
        let cfg = self.recorder_config();
        let kb = cfg.keybinds.replay_clip.label.clone();
        let lookback_ms = cfg.manual_lookback_secs.max(1).saturating_mul(1000);
        if let Some(ref s) = self.sink {
            s.emit(
                "manual.clip",
                None,
                json!({
                    "hotkey": kb,
                    "attach_open_or_recent_window": true,
                    "lookback_ms": lookback_ms,
                    "fallback_tag": "manual",
                }),
            );
        }
    }

    pub fn trigger_direct_clip(&self) {
        let cfg = self.recorder_config();
        let kb = cfg.keybinds.direct_clip.label.clone();
        let lookback_ms = cfg.manual_lookback_secs.max(1).saturating_mul(1000);
        if let Some(ref s) = self.sink {
            s.emit(
                "manual.direct_clip",
                None,
                json!({
                    "hotkey": kb,
                    "attach_open_or_recent_window": true,
                    "lookback_ms": lookback_ms,
                    "fallback_tag": "manual",
                }),
            );
        }
    }

    pub fn toggle_mic_mute(&self) {
        if let Some(ref s) = self.sink {
            s.emit("audio.toggle_mic_mute", None, json!({}));
        }
    }

    pub fn resolve_active_clips_dir(&self) -> PathBuf {
        let cfg = self.recorder_config();
        StorageManager::resolve_clips_root(&cfg.storage).unwrap_or_else(|_| {
            let fallback = std::env::temp_dir().join("ClotchClips");
            let _ = std::fs::create_dir_all(&fallback);
            fallback
        })
    }

    pub fn resolve_active_clips_dir_for_game(&self, game: Option<&str>) -> PathBuf {
        let root = self.resolve_active_clips_dir();
        let Some(raw_game) = game.map(str::trim).filter(|g| !g.is_empty()) else {
            return root;
        };
        if matches!(
            raw_game.to_ascii_lowercase().as_str(),
            "all" | "highlights" | "replays" | "favorites"
        ) {
            return root;
        }
        crate::core::shell::resolve_existing_game_dir(&root, raw_game).unwrap_or(root)
    }

    pub fn apply_setting_by_path(&self, path: &str, value: &str) -> Result<(), SettingsError> {
        let normalized = path
            .replace('\u{2192}', "->")
            .split("->")
            .map(|s| s.trim().to_lowercase())
            .collect::<Vec<_>>()
            .join(" -> ");

        let val_trimmed = value.trim();
        let val_low = val_trimmed.to_lowercase();

        let parse_toggle = |raw: &str| -> Result<bool, SettingsError> {
            match raw {
                "on" | "true" | "1" | "yes" | "enabled" => Ok(true),
                "off" | "false" | "0" | "no" | "disabled" => Ok(false),
                _ => Err(SettingsError::InvalidValue {
                    path: path.to_string(),
                    value: val_trimmed.to_string(),
                    message: format!("Invalid toggle value '{val_trimmed}' for {path}"),
                }),
            }
        };

        match normalized.as_str() {
            "settings -> privacy -> share anonymous stats"
            | "privacy -> share anonymous stats"
            | "share_anonymous_stats"
            | "telemetry_enabled" => {
                let enabled = parse_toggle(val_low.as_str())?;
                self.set_privacy_share_anonymous_stats(enabled)
                    .map_err(|e| SettingsError::PersistenceFailed { message: e })?;
                Ok(())
            }
            "settings -> capture -> auto clip visual detection"
            | "capture -> auto clip visual detection"
            | "capture -> auto_clip_visual_detection"
            | "auto_clip_visual_detection"
            | "experimental_hud_pixel" => {
                let enabled = parse_toggle(val_low.as_str())?;
                self.set_auto_clip_visual_detection(enabled)
                    .map_err(|e| SettingsError::PersistenceFailed { message: e })?;
                Ok(())
            }
            "settings -> advanced -> discord rich presence"
            | "discord_rich_presence"
            | "discord_enabled" => {
                let enabled = parse_toggle(val_low.as_str())?;
                self.set_discord_rpc_enabled(enabled)
                    .map_err(|e| SettingsError::PersistenceFailed { message: e })?;
                Ok(())
            }
            "settings -> capture -> resolution" | "capture -> resolution" | "resolution" => {
                let Some((w, h)) = parse_resolution_pair(val_trimmed) else {
                    return Err(SettingsError::InvalidValue {
                        path: path.to_string(),
                        value: val_trimmed.to_string(),
                        message: format!("Unsupported resolution preset: {val_trimmed}"),
                    });
                };
                self.update_and_save_config(|cfg| {
                    cfg.width = w;
                    cfg.height = h;
                })
                .map_err(|e| SettingsError::PersistenceFailed { message: e })?;
                Ok(())
            }
            "settings -> capture -> fps" | "capture -> fps" | "fps" => {
                let Some(fps) = Fps::parse_str(val_trimmed) else {
                    return Err(SettingsError::InvalidValue {
                        path: path.to_string(),
                        value: val_trimmed.to_string(),
                        message: format!("Unsupported FPS value: {val_trimmed}"),
                    });
                };
                self.update_and_save_config(|cfg| {
                    cfg.fps = fps;
                })
                .map_err(|e| SettingsError::PersistenceFailed { message: e })?;
                Ok(())
            }
            "settings -> capture -> quality" | "capture -> quality" | "quality" => {
                let Some(q) = Quality::parse_str(val_trimmed) else {
                    return Err(SettingsError::InvalidValue {
                        path: path.to_string(),
                        value: val_trimmed.to_string(),
                        message: format!("Unsupported quality preset: {val_trimmed}"),
                    });
                };
                self.update_and_save_config(|cfg| {
                    cfg.quality = q;
                })
                .map_err(|e| SettingsError::PersistenceFailed { message: e })?;
                Ok(())
            }
            "settings -> capture -> container"
            | "settings -> capture -> format"
            | "capture -> container"
            | "capture -> format"
            | "container"
            | "video_format"
            | "format" => {
                let Some(c) = Container::parse_str(val_trimmed) else {
                    return Err(SettingsError::InvalidValue {
                        path: path.to_string(),
                        value: val_trimmed.to_string(),
                        message: format!("Unsupported container format: {val_trimmed}"),
                    });
                };
                self.update_and_save_config(|cfg| {
                    cfg.container = c;
                })
                .map_err(|e| SettingsError::PersistenceFailed { message: e })?;
                Ok(())
            }
            "settings -> capture -> policy"
            | "capture -> policy"
            | "capture_policy" => {
                let Some(pol) = crate::recorder::CapturePolicy::parse_str(val_trimmed) else {
                    return Err(SettingsError::InvalidValue {
                        path: path.to_string(),
                        value: val_trimmed.to_string(),
                        message: format!("Unsupported capture policy: {val_trimmed}"),
                    });
                };
                self.update_and_save_config(|cfg| {
                    cfg.capture_policy = pol;
                })
                .map_err(|e| SettingsError::PersistenceFailed { message: e })?;
                Ok(())
            }
            "settings -> audio -> separate tracks"
            | "audio -> separate tracks"
            | "separate_audio_tracks" => {
                let enabled = parse_toggle(val_low.as_str())?;
                self.update_and_save_config(|cfg| {
                    cfg.separate_audio_tracks = enabled;
                })
                .map_err(|e| SettingsError::PersistenceFailed { message: e })?;
                Ok(())
            }
            "settings -> audio -> microphone" | "audio -> microphone" | "mic_device" => {
                let dev_opt = if val_low == "default" || val_low == "auto" || val_low.is_empty() {
                    None
                } else {
                    Some(val_trimmed.to_string())
                };
                self.set_mic_device(dev_opt)
                    .map_err(|e| SettingsError::PersistenceFailed { message: e })?;
                Ok(())
            }
            _ => Err(SettingsError::UnknownSettingPath {
                path: path.to_string(),
                message: format!("Unknown setting path: {path}"),
            }),
        }
    }

    pub fn list_microphones(&self) -> Vec<AudioInputDeviceInfo> {
        recorder::list_input_devices()
    }

    pub fn probe_clip(&self, path: impl AsRef<Path>) -> Result<ClipMetadata, String> {
        editor::probe_clip(path)
    }

    pub fn probe_clip_header_fast(&self, path: impl AsRef<Path>) -> Result<(f64, bool), String> {
        editor::probe_clip_header_fast(path)
    }

    pub fn run_edit_job(&self, job: EditJob) -> Result<EditResult, String> {
        let res = editor::run_edit_job(job)?;
        if let Some(ref s) = self.sink {
            s.emit(
                "editor.job_done",
                None,
                json!({
                    "output_path": res.output_path.to_string_lossy(),
                    "duration_ms": res.duration_ms,
                }),
            );
        }
        Ok(res)
    }

    pub fn cut_clip(
        &self,
        input_path: impl AsRef<Path>,
        start_ms: u64,
        end_ms: u64,
        mode: CutMode,
        output_path: Option<PathBuf>,
    ) -> Result<EditResult, String> {
        let res = editor::cut_clip(input_path, start_ms, end_ms, mode, output_path)?;
        if let Some(ref s) = self.sink {
            s.emit(
                "editor.job_done",
                None,
                json!({
                    "output_path": res.output_path.to_string_lossy(),
                    "duration_ms": res.duration_ms,
                }),
            );
        }
        Ok(res)
    }

    pub fn split_clip(
        &self,
        input_path: impl AsRef<Path>,
        split_at_ms: u64,
        mode: CutMode,
        output_dir: Option<&Path>,
    ) -> Result<SplitResult, String> {
        let res = editor::split_clip(input_path, split_at_ms, mode, output_dir)?;
        if let Some(ref s) = self.sink {
            s.emit(
                "editor.split_done",
                None,
                json!({
                    "parts_count": res.parts.len(),
                }),
            );
        }
        Ok(res)
    }

    pub fn split_multi_clip(
        &self,
        input_path: impl AsRef<Path>,
        split_points_ms: &[u64],
        mode: CutMode,
        output_dir: Option<&Path>,
    ) -> Result<SplitResult, String> {
        let res = editor::split_multi_clip(input_path, split_points_ms, mode, output_dir)?;
        if let Some(ref s) = self.sink {
            s.emit(
                "editor.split_done",
                None,
                json!({
                    "parts_count": res.parts.len(),
                }),
            );
        }
        Ok(res)
    }

    pub fn remove_middle_segment(
        &self,
        input_path: impl AsRef<Path>,
        remove_start_ms: u64,
        remove_end_ms: u64,
        output_path: Option<PathBuf>,
    ) -> Result<EditResult, String> {
        let res =
            editor::remove_middle_segment(input_path, remove_start_ms, remove_end_ms, output_path)?;
        if let Some(ref s) = self.sink {
            s.emit(
                "editor.job_done",
                None,
                json!({
                    "output_path": res.output_path.to_string_lossy(),
                    "duration_ms": res.duration_ms,
                }),
            );
        }
        Ok(res)
    }

    pub fn splice_kept_segments(
        &self,
        input_path: impl AsRef<Path>,
        segments_ms: &[(u64, u64)],
        template_job: &EditJob,
        output_path: Option<PathBuf>,
    ) -> Result<EditResult, String> {
        let res = editor::splice_kept_segments(input_path, segments_ms, template_job, output_path)?;
        if let Some(ref s) = self.sink {
            s.emit(
                "editor.job_done",
                None,
                json!({
                    "output_path": res.output_path.to_string_lossy(),
                    "duration_ms": res.duration_ms,
                }),
            );
        }
        Ok(res)
    }

    pub fn reload_stats_from_disk(&self) {
        if let Ok(guard) = self.stats_store.read() {
            guard.flush_debounced_writer();
        }
    }

    pub fn query_local_stats_summary(
        &self,
        days: u32,
        game_filter: Option<&str>,
    ) -> MonthlyStatsSummary {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        match self.stats_store.read() {
            Ok(store) => store.summary_for_days_filtered(days, game_filter, now_ms),
            Err(poison) => poison.into_inner().summary_for_days_filtered(days, game_filter, now_ms),
        }
    }

    pub fn query_year_wrapped(
        &self,
        year_filter: Option<i32>,
        game_filter: Option<&str>,
    ) -> YearWrappedSummary {
        let val = match self.stats_store.read() {
            Ok(store) => store.compute_year_wrapped_value(year_filter, game_filter),
            Err(poison) => poison.into_inner().compute_year_wrapped_value(year_filter, game_filter),
        };
        serde_json::from_value(val).unwrap_or_default()
    }

    pub fn discover_local_identities(&self) -> Vec<LocalLauncherIdentity> {
        if let Ok(guard) = self.identities_cache.read() {
            if !guard.is_empty() {
                return guard.clone();
            }
        }
        self.refresh_local_identities_blocking()
    }

    pub fn refresh_local_identities_blocking(&self) -> Vec<LocalLauncherIdentity> {
        let val = LocalMatchStatsStore::discover_local_identities_value();
        let list: Vec<LocalLauncherIdentity> = serde_json::from_value(val).unwrap_or_default();
        if let Ok(mut guard) = self.identities_cache.write() {
            *guard = list.clone();
        }
        list
    }

    pub fn query_live_game_state(&self) -> Option<LiveGameStateSnapshot> {
        Some(
            crate::tracker::load_live_game_state_snapshot()
                .unwrap_or_else(LiveGameStateSnapshot::idle),
        )
    }

    pub fn reconcile_clips_with_stats(&self, clips: &[crate::clips::ClipItem]) -> usize {
        match self.stats_store.write() {
            Ok(mut guard) => guard.reconcile_clips_into_store(clips),
            Err(poison) => poison.into_inner().reconcile_clips_into_store(clips),
        }
    }

    pub fn sync_game_files_now(&self) -> usize {
        let added = match self.stats_store.write() {
            Ok(mut guard) => guard.sync_historical_game_logs(),
            Err(poison) => poison.into_inner().sync_historical_game_logs(),
        };
        let _ = self.refresh_local_identities_blocking();
        added
    }

    pub fn save_custom_match_stats(
        &self,
        record: MatchStatsRecord,
    ) -> Result<MatchStatsRecord, String> {
        let saved = {
            let mut guard = match self.stats_store.write() {
                Ok(g) => g,
                Err(poison) => poison.into_inner(),
            };
            guard.add_or_update_custom_match(record)
        };
        if let Some(ref s) = self.sink {
            s.emit("stats.add_custom_match", None, json!({ "match_id": saved.match_id }));
        }
        Ok(saved)
    }

    pub fn delete_match_stats(&self, match_id: &str) -> Result<bool, String> {
        let deleted = {
            let mut guard = match self.stats_store.write() {
                Ok(g) => g,
                Err(poison) => poison.into_inner(),
            };
            guard.delete_match(match_id)
        };
        if deleted {
            if let Some(ref s) = self.sink {
                s.emit("stats.delete_match", None, json!({ "match_id": match_id }));
            }
        }
        Ok(deleted)
    }

    pub fn rescale_clip(
        &self,
        input_path: impl AsRef<Path>,
        preset: ResolutionPreset,
        target_fps: Option<u32>,
        video_bitrate_kbps: Option<u32>,
        output_path: Option<PathBuf>,
    ) -> Result<EditResult, String> {
        let res = editor::rescale_clip(
            input_path,
            preset,
            target_fps,
            video_bitrate_kbps,
            output_path,
        )?;
        if let Some(ref s) = self.sink {
            s.emit(
                "editor.job_done",
                None,
                json!({
                    "output_path": res.output_path.to_string_lossy(),
                    "duration_ms": res.duration_ms,
                }),
            );
        }
        Ok(res)
    }

    pub fn remix_clip_audio(
        &self,
        input_path: impl AsRef<Path>,
        mix_config: AudioStemMixConfig,
        output_path: Option<PathBuf>,
    ) -> Result<EditResult, String> {
        let res = editor::remix_clip_audio(input_path, mix_config, output_path)?;
        if let Some(ref s) = self.sink {
            s.emit(
                "editor.job_done",
                None,
                json!({
                    "output_path": res.output_path.to_string_lossy(),
                    "duration_ms": res.duration_ms,
                }),
            );
        }
        Ok(res)
    }

    pub fn export_separated_stems(
        &self,
        input_path: impl AsRef<Path>,
        output_dir: Option<PathBuf>,
    ) -> Result<StemExportResult, String> {
        let res = editor::export_separated_stems(input_path, output_dir.as_deref())?;
        if let Some(ref s) = self.sink {
            s.emit(
                "editor.stems_exported",
                None,
                json!({
                    "stems_count": res.stems.len(),
                }),
            );
        }
        Ok(res)
    }

    pub fn cancel_discord_compression(&self) {
        self.discord_cancel_flag
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub async fn compress_for_discord(
        &self,
        input_path: impl Into<PathBuf>,
        target_mb: Option<f64>,
    ) -> Result<DiscordCompressResult, String> {
        self.discord_cancel_flag
            .store(false, std::sync::atomic::Ordering::Release);
        let game_active = self
            .query_live_game_state()
            .map(|s| !s.is_idle())
            .unwrap_or(false);
        let opts = DiscordCompressOptions {
            target_mb: target_mb.unwrap_or(recorder::DEFAULT_DISCORD_TARGET_MB),
            output_path: None,
            max_fps: None,
            prefer_hardware: true,
            overflow_mode: recorder::DiscordOverflowMode::AutoSplit,
            game_session_active: game_active,
            cancel_flag: Some(Arc::clone(&self.discord_cancel_flag)),
        };
        recorder::make_it_for_discord_async(input_path.into(), opts, self.sink.clone()).await
    }

    pub fn compress_for_discord_blocking(
        &self,
        input_path: impl Into<PathBuf>,
        target_mb: Option<f64>,
    ) -> Result<DiscordCompressResult, String> {
        self.compress_for_discord_with_mode(
            input_path,
            target_mb,
            recorder::DiscordOverflowMode::AutoSplit,
        )
    }

    pub fn compress_for_discord_with_mode(
        &self,
        input_path: impl Into<PathBuf>,
        target_mb: Option<f64>,
        overflow_mode: recorder::DiscordOverflowMode,
    ) -> Result<DiscordCompressResult, String> {
        self.discord_cancel_flag
            .store(false, std::sync::atomic::Ordering::Release);
        let game_active = self
            .query_live_game_state()
            .map(|s| !s.is_idle())
            .unwrap_or(false);
        let opts = DiscordCompressOptions {
            target_mb: target_mb.unwrap_or(recorder::DEFAULT_DISCORD_TARGET_MB),
            output_path: None,
            max_fps: None,
            prefer_hardware: true,
            overflow_mode,
            game_session_active: game_active,
            cancel_flag: Some(Arc::clone(&self.discord_cancel_flag)),
        };
        let res = recorder::make_it_for_discord(input_path.into(), opts)?;
        if let Some(ref s) = self.sink {
            s.emit(
                "discord.compress_done",
                None,
                json!({
                    "output_path": res.output_path.to_string_lossy(),
                    "output_bytes": res.output_bytes,
                    "backend": res.backend,
                    "elapsed_ms": res.elapsed_ms,
                    "part_paths": res.part_paths,
                    "overflow_handled": res.overflow_handled,
                }),
            );
        }
        Ok(res)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct BridgeEnvGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        root: PathBuf,
        saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl BridgeEnvGuard {
        fn new(name: &str) -> Self {
            let lock = crate::clips::metadata::CACHE_ENV_TEST_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "clotch_bridge_test_{}_{}_{}",
                name,
                std::process::id(),
                nanos
            ));
            let appdata = root.join("appdata");
            let local_appdata = root.join("localappdata");
            let _ = std::fs::create_dir_all(appdata.join("Clotch"));
            let _ = std::fs::create_dir_all(local_appdata.join("Clotch"));
            let mut saved = Vec::new();
            for (k, val) in [
                ("APPDATA", Some(appdata.as_os_str())),
                ("LOCALAPPDATA", Some(local_appdata.as_os_str())),
                ("XDG_CONFIG_HOME", Some(appdata.as_os_str())),
                ("CLOTCH_DATA_DIR", Some(local_appdata.join("Clotch").as_os_str())),
                ("CLOTCH_CACHE_DIR", Some(local_appdata.join("Clotch").as_os_str())),
            ] {
                saved.push((k, std::env::var_os(k)));
                if let Some(v) = val {
                    std::env::set_var(k, v);
                } else {
                    std::env::remove_var(k);
                }
            }
            Self {
                _lock: lock,
                root,
                saved,
            }
        }
    }

    impl Drop for BridgeEnvGuard {
        fn drop(&mut self) {
            for (k, prev) in self.saved.drain(..).rev() {
                match prev {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn test_settings_privacy_and_discord_rpc_paths() {
        let _env = BridgeEnvGuard::new("privacy_rpc");
        let cfg = RecorderConfig::default();
        let bridge = UiBridge::new(cfg, None);
        assert!(bridge.share_anonymous_stats());

        let res = bridge.apply_setting_by_path(
            "Settings → Privacy → Share anonymous stats",
            "Off",
        );
        assert!(res.is_ok());
        assert!(!bridge.share_anonymous_stats());

        let res_rpc = bridge.apply_setting_by_path(
            "Settings -> Advanced -> Discord Rich Presence",
            "Off",
        );
        assert!(res_rpc.is_ok());
        assert!(!bridge.discord_rpc_enabled());

        let _ = bridge.apply_setting_by_path(
            "Settings -> Advanced -> Discord Rich Presence",
            "On",
        );
        assert!(bridge.discord_rpc_enabled());
    }
    #[test]
    fn test_every_setting_path_round_trips_including_descriptive_labels_and_container() {
        let _env = BridgeEnvGuard::new("setting_roundtrip");
        let cfg = RecorderConfig::default();
        let bridge = UiBridge::new(cfg, None);

        bridge
            .apply_setting_by_path("Settings -> Capture -> Quality", "High (20 Mbps)")
            .unwrap();
        assert_eq!(bridge.recorder_config().quality, Quality::High);

        bridge
            .apply_setting_by_path("Settings -> Capture -> Quality", "Medium (12 Mbps)")
            .unwrap();
        assert_eq!(bridge.recorder_config().quality, Quality::Medium);

        bridge
            .apply_setting_by_path("Settings -> Capture -> Resolution", "1080p (1920x1080)")
            .unwrap();
        assert_eq!(bridge.recorder_config().width, 1920);
        assert_eq!(bridge.recorder_config().height, 1080);

        bridge
            .apply_setting_by_path("Settings -> Capture -> FPS", "120 FPS")
            .unwrap();
        assert_eq!(bridge.recorder_config().fps.as_u32(), 120);

        bridge
            .apply_setting_by_path("Settings -> Capture -> Container", "MKV")
            .unwrap();
        assert_eq!(bridge.recorder_config().container, Container::Mkv);

        bridge
            .apply_setting_by_path("Settings -> Capture -> Format", "MP4")
            .unwrap();
        assert_eq!(bridge.recorder_config().container, Container::Mp4);

        bridge
            .apply_setting_by_path("Settings -> Audio -> Separate Tracks", "On")
            .unwrap();
        assert!(bridge.recorder_config().separate_audio_tracks);

        assert!(matches!(
            bridge.apply_setting_by_path("Settings -> Capture -> Unknown", "val"),
            Err(SettingsError::UnknownSettingPath { .. })
        ));
    }
}
/// Move a file to the platform trash / recycle bin.
///
/// `trash` has no Android backend, and Android has no user-visible ``recycle
/// bin'' for app-private files either: the platform equivalent is to drop the
/// file from the app's own storage. Keeping this behind one function means the
/// call site stays platform-agnostic.
fn move_to_trash(path: &Path) -> Result<(), String> {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        trash::delete(path).map_err(|e| format!("Failed to move clip to trash: {e}"))
    }
    #[cfg(target_os = "android")]
    {
        std::fs::remove_file(path).map_err(|e| format!("Failed to delete clip: {e}"))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "android", windows)))]
    {
        let _ = path;
        Err("Deleting clips is not supported on this platform".to_string())
    }
}

#[cfg(test)]
mod free_space_tests {
#[test]
fn free_space_reports_real_numbers() {
    let cfg = crate::recorder::engine::config::RecorderConfig::default();
    let b = crate::bridge::UiBridge::new(cfg, None);
    let dir = std::env::temp_dir();
    let gb = b.validate_and_query_folder_free_gb(&dir).expect("free space");
    println!("free_gb={gb:.2}");
    assert!(gb != 50.0, "still the placeholder 50 GB");
    assert!(gb >= 0.0);
}

}
