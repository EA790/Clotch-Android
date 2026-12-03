#![allow(dead_code, unused_imports)]
pub mod components;
pub mod fonts;
pub mod pages;
pub mod theme;

pub use components::*;
pub use pages::*;
pub use theme::*;

pub use crate::clips::*;

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossbeam_channel::{unbounded, Receiver, Sender};
use eframe::egui::{
    self, Align, Color32, ColorImage, CursorIcon, FontData, FontDefinitions,
    FontFamily, FontId, Id, Key, Layout, Margin, Modifiers, Pos2, Rect, RichText, ScrollArea,
    CornerRadius, Sense, Stroke, TextureHandle, TextureOptions, UiBuilder, Vec2,
};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::audio::AudioInputDeviceInfo;
use crate::bridge::{
    role_column_label_for_game, LiveGameStateSnapshot, LocalLauncherIdentity, UiBridge,
    YearWrappedSummary,
};
use crate::editor::{
    default_edited_output_path, AudioStemMixConfig, CutMode, EditJob,
};
use crate::stats::{GamePeriodStats, MatchStatsRecord, MonthlyStatsSummary};
use crate::tracker::Event;
use crate::recorder::config::{
    AudioMode, Container, Fps, Keybind, KeybindsConfig, Quality, StorageMode,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewTab {
    Clips,
    Editor,
    Stats,
    Settings,
}

impl Default for ViewTab {
    fn default() -> Self {
        Self::Clips
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppShortcutEntry {
    pub id: &'static str,
    pub keys_label: &'static str,
    pub description: &'static str,
    pub allow_when_text_focused: bool,
}

pub const APP_SHORTCUT_REGISTRY: &[AppShortcutEntry] = &[
    AppShortcutEntry {
        id: "escape_back_or_modal",
        keys_label: "Esc",
        description: "Close popup or go back",
        allow_when_text_focused: false,
    },
    AppShortcutEntry {
        id: "navigate_back",
        keys_label: "Alt+Left",
        description: "Go back",
        allow_when_text_focused: false,
    },
    AppShortcutEntry {
        id: "navigate_forward",
        keys_label: "Alt+Right",
        description: "Go forward",
        allow_when_text_focused: false,
    },
    AppShortcutEntry {
        id: "open_settings",
        keys_label: "Ctrl+,",
        description: "Open Settings",
        allow_when_text_focused: false,
    },
    AppShortcutEntry {
        id: "focus_search",
        keys_label: "Ctrl+F",
        description: "Search clips",
        allow_when_text_focused: true,
    },
    AppShortcutEntry {
        id: "delete_item",
        keys_label: "Delete",
        description: "Delete selected clip",
        allow_when_text_focused: false,
    },
    AppShortcutEntry {
        id: "refresh_library",
        keys_label: "F5",
        description: "Refresh clips",
        allow_when_text_focused: false,
    },
];

#[derive(Clone, Debug, Default)]
pub struct NavigationHistory {
    pub current: ViewTab,
    pub back_stack: Vec<ViewTab>,
    pub forward_stack: Vec<ViewTab>,
}

impl NavigationHistory {
    pub fn new(initial: ViewTab) -> Self {
        Self {
            current: initial,
            back_stack: Vec::new(),
            forward_stack: Vec::new(),
        }
    }

    pub fn navigate_to(&mut self, target: ViewTab) {
        if self.current == target {
            return;
        }
        self.back_stack.push(self.current);
        if self.back_stack.len() > 32 {
            self.back_stack.remove(0);
        }
        self.current = target;
        self.forward_stack.clear();
    }

    pub fn can_go_back(&self) -> bool {
        !self.back_stack.is_empty()
    }

    pub fn can_go_forward(&self) -> bool {
        !self.forward_stack.is_empty()
    }

    pub fn go_back(&mut self) -> Option<ViewTab> {
        let prev = self.back_stack.pop()?;
        self.forward_stack.push(self.current);
        self.current = prev;
        Some(prev)
    }

    pub fn go_forward(&mut self) -> Option<ViewTab> {
        let next = self.forward_stack.pop()?;
        self.back_stack.push(self.current);
        self.current = next;
        Some(next)
    }

    pub fn handle_escape(&mut self, has_open_modal: bool) -> bool {
        if has_open_modal {
            return true;
        }
        self.go_back().is_some()
    }
}

#[derive(Clone, Debug)]
pub enum UiAsyncMessage {
    EngineEvent(Event),
    LibraryScanned(Vec<ClipItem>),
    SingleClipDiscovered(ClipItem),
    ThumbnailLoaded {
        clip_id: u64,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    EditorKeyframesLoaded {
        clip_id: u64,
        width: u32,
        height: u32,
        fps: u32,
        keyframes_secs: Vec<f64>,
    },
    EditorPreviewLoaded {
        clip_id: u64,
        target_ms: u64,
        width: u32,
        height: u32,
        rgba: Arc<Vec<u8>>,
        audio_clock_ms: Option<u64>,
    },
    EditorProjectStateLoaded {
        clip_id: u64,
        project: crate::editor::EditorProjectState,
    },
    EditorJobProgress(String),
    EditorExportProgress(crate::editor::ExportProgressSnapshot),
    EditorJobFinished {
        message: String,
        reveal_path: Option<PathBuf>,
    },
    DiscordCompressFinished {
        clip_id: u64,
        message: String,
        reveal_path: Option<PathBuf>,
    },
    CustomSaveFolderPicked(PathBuf),
    SettingsRefreshed {
        mics: Vec<AudioInputDeviceInfo>,
        missing_mic: Option<String>,
        clips_dir: PathBuf,
        clips_dir_label: String,
        folder_status: Result<f64, String>,
        storage: crate::clips::StorageBreakdown,
        thumb_disk_bytes: u64,
        clip_stats: crate::stats::models::ClipStatsBreakdown,
    },
    TelemetrySyncFinished {
        added: usize,
        identities: Vec<LocalLauncherIdentity>,
        lockfile_online: bool,
        notify_toast: bool,
    },
    StoreUpdateChecked {
        info: Option<crate::core::config::StoreUpdateInfo>,
        manual_check: bool,
    },
    ShellOpenFailed(String),
}

pub(crate) struct ClipCardMeta {
    pub(crate) id: u64,
    pub(crate) title: String,
    pub(crate) subtitle: String,
    pub(crate) date_bucket: &'static str,
}

#[derive(Clone, Copy)]
pub(crate) enum ClipRowKind {
    Header(&'static str, f32),
    Cards(usize, usize),
}

#[derive(Clone, Copy)]
pub(crate) struct ClipGridRow {
    pub(crate) y0: f32,
    pub(crate) y1: f32,
    pub(crate) kind: ClipRowKind,
}

#[derive(Default)]
pub(crate) struct ClipGridCache {
    pub(crate) key: (u64, usize, u32, u32),
    pub(crate) total_h: f32,
    pub(crate) rows: Vec<ClipGridRow>,
    pub(crate) card_indices: Vec<usize>,
}

pub struct ClotchGuiApp {
    pub(crate) bridge: UiBridge,
    pub(crate) async_tx: Sender<UiAsyncMessage>,
    pub(crate) async_rx: Receiver<UiAsyncMessage>,
    pub(crate) appearance: AppearancePreference,
    pub(crate) last_effective_dark: Option<bool>,
    pub(crate) view: ViewTab,
    pub(crate) filter: String,
    pub(crate) search: String,
    pub(crate) status_text: String,
    pub(crate) is_recording_active: bool,
    pub(crate) clips: Vec<ClipItem>,
    pub(crate) card_meta: Vec<ClipCardMeta>,
    pub(crate) filtered_indices: Vec<usize>,
    pub(crate) available_games: Vec<String>,
    pub(crate) cached_sidebar_counts: (usize, usize, usize),
    pub(crate) cached_game_rows: Vec<(String, String, usize, Color32)>,
    pub(crate) cached_kpis: [(String, String); 5],
    pub(crate) cached_header_title: String,
    /// Height of the system status bar in points, 0 on desktop.
    pub(crate) top_inset: f32,
    /// Height of the system navigation bar in points, 0 on desktop.
    pub(crate) bottom_inset: f32,
    pub(crate) cached_grid: ClipGridCache,
    pub(crate) cards_dirty: bool,
    pub(crate) filters_dirty: bool,
    pub(crate) filters_rev: u64,
    pub(crate) scan_in_progress: bool,
    pub(crate) thumb_cache: ThumbnailLruCache,
    pub(crate) thumb_inflight: HashSet<u64>,
    pub(crate) thumb_failed: HashMap<u64, (u8, Instant)>,
    pub(crate) cached_storage_breakdown: Option<crate::clips::StorageBreakdown>,
    pub(crate) cached_clip_stats: crate::stats::models::ClipStatsBreakdown,
    pub(crate) compressing_clips: HashSet<u64>,
    pub(crate) renaming_clip_id: Option<u64>,
    pub(crate) rename_buffer: String,
    pub(crate) rename_focus_requested: bool,
    pub(crate) confirm_delete_clip_id: Option<u64>,
    pub(crate) editor_state: Option<EditorViewState>,
    pub(crate) recording_keybind_slot: Option<&'static str>,
    pub(crate) recording_held_mods: u32,
    pub(crate) recording_held_vks: Vec<u32>,
    pub(crate) recording_wait_release: bool,
    pub(crate) keybind_error_msg: Option<String>,
    pub(crate) keybinds_custom_mode: bool,
    pub(crate) custom_path_buffer: String,
    pub(crate) folder_validation_status: Option<Result<f64, String>>,
    pub(crate) microphones: Vec<AudioInputDeviceInfo>,
    pub(crate) selected_mic_missing: Option<String>,
    pub(crate) toast: Option<(String, Option<PathBuf>, Instant)>,
    pub(crate) was_minimized: bool,
    pub(crate) minimized_since: Option<Instant>,
    pub(crate) active_clips_dir: PathBuf,
    pub(crate) active_clips_dir_label: String,
    pub(crate) app_data_root: PathBuf,
    pub(crate) app_data_hint: String,
    pub(crate) settings_refresh_inflight: bool,
    pub(crate) settings_needs_refresh: bool,
    pub(crate) stats_window_days: u32,
    pub(crate) stats_game_filter: String,
    pub(crate) stats_subview_wrapped: bool,
    pub(crate) wrapped_year_filter: i32,
    pub(crate) stats_summary: MonthlyStatsSummary,
    pub(crate) year_wrapped: YearWrappedSummary,
    pub(crate) local_identities: Vec<LocalLauncherIdentity>,
    pub(crate) live_game_state: Option<LiveGameStateSnapshot>,
    pub(crate) last_live_state_poll: Instant,
    pub(crate) match_modal: MatchRecordModalState,
    pub(crate) expanded_match_id: Option<String>,
    pub(crate) riot_lockfile_online: bool,
    pub(crate) telemetry_sync_in_progress: bool,
    pub(crate) nav_history: NavigationHistory,
    pub(crate) search_focus_requested: bool,
    pub(crate) thumb_pool: BoundedThumbnailPool,
    pub(crate) timeline_asset_pool: crate::editor::TimelineAssetWorkerPool,
    pub(crate) cached_thumb_disk_bytes: u64,
    pub(crate) last_thumb_disk_scan: Instant,
    pub(crate) store_update: Option<crate::core::config::StoreUpdateInfo>,
    pub(crate) store_update_dismissed: bool,
    pub(crate) store_update_checking: bool,
    pub(crate) clip_viewer_pause_sent: bool,
}

fn view_label(view: ViewTab) -> &'static str {
    match view {
        ViewTab::Clips => "Clips",
        ViewTab::Stats => "Stats",
        ViewTab::Editor => "Editor",
        ViewTab::Settings => "Settings",
    }
}

fn fill_preview_img(
    slot: &mut Option<Arc<ColorImage>>,
    dims: [usize; 2],
    rgba: &[u8],
) -> Arc<ColorImage> {
    let pixel_cnt = dims[0].saturating_mul(dims[1]);
    let img_arc = slot.get_or_insert_with(|| {
        Arc::new(ColorImage {
            size: dims,
            pixels: Vec::with_capacity(pixel_cnt),
        })
    });
    let img = Arc::make_mut(img_arc);
    img.size = dims;
    if img.pixels.len() != pixel_cnt {
        img.pixels.resize(pixel_cnt, Color32::BLACK);
    }
    let expected_bytes = pixel_cnt.saturating_mul(4);
    if std::mem::size_of::<Color32>() == 4 && rgba.len() >= expected_bytes {
        unsafe {
            std::ptr::copy_nonoverlapping(
                rgba.as_ptr(),
                img.pixels.as_mut_ptr() as *mut u8,
                expected_bytes,
            );
        }
    }
    Arc::clone(img_arc)
}

fn predicted_frame_dt(ctx: &egui::Context) -> Duration {
    ctx.input(|i| {
        if i.predicted_dt.is_finite() && i.predicted_dt > 0.0 {
            Duration::from_secs_f32(i.predicted_dt.clamp(0.0, 0.1))
        } else {
            Duration::from_millis(17)
        }
    })
}

pub(crate) fn request_repaint_capped(ctx: &egui::Context, min_delay: Duration) {
    let predicted = predicted_frame_dt(ctx);
    let floor_delay = min_delay.max(Duration::from_millis(16));
    ctx.request_repaint_after(floor_delay.saturating_add(predicted));
}

pub(crate) fn request_single_repaint(ctx: &egui::Context) {
    let predicted = predicted_frame_dt(ctx);
    ctx.request_repaint_after(Duration::from_millis(1).saturating_add(predicted));
}

impl ClotchGuiApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        bridge: UiBridge,
        mut event_rx: broadcast::Receiver<Event>,
    ) -> Self {
        if !fonts::is_lazy_font_loading_enabled() {
            fonts::install_fonts(&cc.egui_ctx);
        }

        let (async_tx, async_rx) = unbounded();
        let tx_events = async_tx.clone();
        let ctx_events = cc.egui_ctx.clone();

        let _ = std::thread::Builder::new()
            .name("clotch-gui-events".to_string())
            .spawn(move || {
                let mut last_event_wake: Option<Instant> = None;
                let mut last_status_wake: Option<Instant> = None;
                let mut last_status_sig: Option<(bool, String)> = None;
                loop {
                    match event_rx.blocking_recv() {
                        Ok(ev) => {
                            let is_status = ev.kind == "recorder.status";
                            let wake = if is_status {
                                let rec = ev
                                    .data
                                    .get("recording")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false);
                                let tgt = ev
                                    .data
                                    .get("target")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let sig = (rec, tgt);
                                let changed = last_status_sig.as_ref() != Some(&sig);
                                if changed {
                                    last_status_sig = Some(sig);
                                    last_status_wake.map_or(true, |t| {
                                        t.elapsed() >= Duration::from_secs(1)
                                    })
                                } else {
                                    false
                                }
                            } else {
                                matches!(
                                    ev.kind.as_str(),
                                    "game.started"
                                        | "game.stopped"
                                        | "clip.pending"
                                        | "clip.saved"
                                        | "discord.compress_done"
                                        | "discord.compress_error"
                                        | "recorder.error"
                                        | "recorder.warning"
                                        | "match.start"
                                )
                            };
                            if tx_events.send(UiAsyncMessage::EngineEvent(ev)).is_err() {
                                break;
                            }
                            if wake {
                                let now = Instant::now();
                                if is_status {
                                    last_status_wake = Some(now);
                                    last_event_wake = Some(now);
                                    request_single_repaint(&ctx_events);
                                } else if last_event_wake
                                    .map_or(true, |t| t.elapsed() >= Duration::from_millis(16))
                                {
                                    last_event_wake = Some(now);
                                    request_single_repaint(&ctx_events);
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            });

        let cfg = bridge.recorder_config();
        let _ = crate::core::config::apply_windows_startup_registration(cfg.launch_on_startup);
        {
            let tx_upd = async_tx.clone();
            let ctx_upd = cc.egui_ctx.clone();
            let _ = std::thread::Builder::new()
                .name("clotch-store-update".to_string())
                .spawn(move || {
                    let info = crate::core::config::check_microsoft_store_update();
                    let _ = tx_upd.send(UiAsyncMessage::StoreUpdateChecked {
                        info,
                        manual_check: false,
                    });
                    request_single_repaint(&ctx_upd);
                });
        }
        let default_kb = KeybindsConfig::default();
        let is_custom_kb = cfg.keybinds.replay_clip.label != default_kb.replay_clip.label
            || cfg.keybinds.direct_clip.label != default_kb.direct_clip.label
            || cfg.keybinds.discord_clip.label != default_kb.discord_clip.label
            || cfg.keybinds.mic_mute.label != default_kb.mic_mute.label;

        let initial_clips_dir = bridge.resolve_active_clips_dir();
        let active_clips_dir_label = initial_clips_dir.to_string_lossy().to_string();
        // Debug builds only: on a phone the save path is drawn as pixels, not
        // as a text widget, so it cannot be read back from the view hierarchy.
        // stderr shows up in `adb logcat` under RustStdoutStderr.
        #[cfg(all(target_os = "android", debug_assertions))]
        eprintln!("[CLOTCH] clips_dir={active_clips_dir_label}");
        let app_data_root = crate::core::config::resolve_unified_app_data_root();
        let app_data_hint = format!("Saved in {}", app_data_root.to_string_lossy());
        let custom_path_str = match &cfg.storage.mode {
            StorageMode::AutoPartition => active_clips_dir_label.clone(),
            StorageMode::Custom(p) => p.to_string_lossy().to_string(),
        };

        let appearance = AppearancePreference::from_config_str(&bridge.appearance_mode());

        let mut app = Self {
            bridge,
            async_tx: async_tx.clone(),
            async_rx,
            appearance,
            last_effective_dark: None,
            view: ViewTab::Clips,
            filter: "All".to_string(),
            search: String::new(),
            status_text: "Idle — waiting for game".to_string(),
            is_recording_active: false,
            clips: Vec::new(),
            card_meta: Vec::new(),
            filtered_indices: Vec::new(),
            available_games: Vec::new(),
            cached_sidebar_counts: (0, 0, 0),
            cached_game_rows: Vec::new(),
            cached_kpis: Default::default(),
            cached_header_title: "All clips".to_string(),
            top_inset: { 
                #[cfg(target_os = "android")]
                {
                    crate::platform::android::bridge::status_bar_height_px() as f32
                        / crate::platform::android::bridge::density_scale().max(0.5)
                }
                #[cfg(not(target_os = "android"))]
                {
                    0.0
                }
            },
            bottom_inset: {
                #[cfg(target_os = "android")]
                {
                    crate::platform::android::bridge::nav_bar_height_px() as f32
                        / crate::platform::android::bridge::density_scale().max(0.5)
                }
                #[cfg(not(target_os = "android"))]
                {
                    0.0
                }
            },
            cached_grid: ClipGridCache::default(),
            cards_dirty: true,
            filters_dirty: true,
            filters_rev: 1,
            scan_in_progress: false,
            thumb_cache: ThumbnailLruCache::new(256),
            thumb_inflight: HashSet::new(),
            thumb_failed: HashMap::new(),
            cached_storage_breakdown: None,
            cached_clip_stats: crate::stats::models::ClipStatsBreakdown::default(),
            compressing_clips: HashSet::new(),
            renaming_clip_id: None,
            rename_buffer: String::new(),
            rename_focus_requested: false,
            confirm_delete_clip_id: None,
            editor_state: None,
            recording_keybind_slot: None,
            recording_held_mods: 0,
            recording_held_vks: Vec::new(),
            recording_wait_release: false,
            keybind_error_msg: None,
            keybinds_custom_mode: is_custom_kb,
            custom_path_buffer: custom_path_str,
            folder_validation_status: None,
            microphones: Vec::new(),
            selected_mic_missing: None,
            toast: None,
            was_minimized: false,
            minimized_since: None,
            active_clips_dir: initial_clips_dir,
            active_clips_dir_label,
            app_data_root,
            app_data_hint,
            settings_refresh_inflight: false,
            settings_needs_refresh: true,
            stats_window_days: 30,
            stats_game_filter: "All".to_string(),
            stats_subview_wrapped: false,
            wrapped_year_filter: 2026,
            stats_summary: MonthlyStatsSummary::default(),
            year_wrapped: YearWrappedSummary::default(),
            local_identities: Vec::new(),
            live_game_state: None,
            last_live_state_poll: Instant::now(),
            match_modal: MatchRecordModalState::default(),
            expanded_match_id: None,
            riot_lockfile_online: false,
            telemetry_sync_in_progress: false,
            nav_history: NavigationHistory::new(ViewTab::Clips),
            search_focus_requested: false,
            thumb_pool: BoundedThumbnailPool::new(1, async_tx.clone(), cc.egui_ctx.clone()),
            timeline_asset_pool: crate::editor::TimelineAssetWorkerPool::new(1),
            cached_thumb_disk_bytes: 0,
            last_thumb_disk_scan: Instant::now(),
            store_update: None,
            store_update_dismissed: false,
            store_update_checking: false,
            clip_viewer_pause_sent: false,
        };

        app.clips = load_cached_clips_from_index();
        app.cards_dirty = true;
        app.filters_dirty = true;
        app.rebuild_filters_and_games_if_needed();
        app.spawn_background_settings_refresh(&cc.egui_ctx);
        if app.clips.is_empty() {
            app.spawn_background_library_scan(&cc.egui_ctx);
        } else {
            let clips_dir = app.active_clips_dir.clone();
            let tx = app.async_tx.clone();
            let ctx_clone = cc.egui_ctx.clone();
            let known_count = app.clips.len();
            let _ = std::thread::Builder::new()
                .name("clotch-clip-reconcile".to_string())
                .spawn(move || {
                    let _ = crate::recorder::priority::set_background_priority();
                    let mut raw_paths = Vec::new();
                    crate::clips::collect_video_files_recursive(&clips_dir, 0, &mut raw_paths);
                    if raw_paths.len() != known_count {
                        let items = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            scan_clips_directory_worker(&clips_dir)
                        }))
                        .unwrap_or_default();
                        let _ = tx.send(UiAsyncMessage::LibraryScanned(items));
                        request_single_repaint(&ctx_clone);
                    }
                });
        }
        let effective_dark = app.resolve_effective_dark(&cc.egui_ctx);
        app.apply_theme(&cc.egui_ctx, effective_dark);
        app
    }

    pub(crate) fn resolve_effective_dark(&self, ctx: &egui::Context) -> bool {
        match self.appearance {
            AppearancePreference::Dark => true,
            AppearancePreference::Light => false,
            AppearancePreference::System => match ctx.system_theme() {
                Some(egui::Theme::Light) => false,
                Some(egui::Theme::Dark) | None => true,
            },
        }
    }

    pub(crate) fn colors(&self, ctx: &egui::Context) -> ThemeColors {
        if self.resolve_effective_dark(ctx) {
            ThemeColors::dark()
        } else {
            ThemeColors::light()
        }
    }

    pub(crate) fn apply_theme(&mut self, ctx: &egui::Context, dark: bool) {
        self.last_effective_dark = Some(dark);
        let c = if dark {
            ThemeColors::dark()
        } else {
            ThemeColors::light()
        };
        let mut visuals = if dark {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        };
        visuals.panel_fill = c.bg;
        visuals.window_fill = c.surface;
        visuals.faint_bg_color = c.surface_2;
        visuals.extreme_bg_color = c.surface;
        visuals.override_text_color = Some(c.text);
        visuals.selection.bg_fill = c.accent;
        visuals.selection.stroke = Stroke::new(1.0_f32, c.accent_text);
        visuals.widgets.noninteractive.bg_fill = c.surface;
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, c.border);
        visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, c.text);
        visuals.widgets.inactive.bg_fill = c.surface;
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, c.border);
        visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, c.text);
        visuals.widgets.hovered.bg_fill = c.surface_2;
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, c.border_strong);
        visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, c.text);
        visuals.widgets.active.bg_fill = c.accent;
        visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, c.accent);
        visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, c.accent_text);
        ctx.set_visuals(visuals);
        ctx.style_mut(|s| s.animation_time = 0.0);
    }

    pub(crate) fn show_toast(&mut self, msg: impl Into<String>, reveal_path: Option<PathBuf>) {
        let m = msg.into();
        let low = m.to_ascii_lowercase();
        if low.contains("fail")
            || low.contains("error")
            || low.contains("unable")
            || low.contains("not found")
            || low.contains("canceled")
            || low.contains("invalid")
        {
            crate::dev_probe::record_warn("UI_TOAST_ERR", &m);
        } else {
            crate::dev_probe::record_action("ui.toast", &m);
        }
        self.toast = Some((m, reveal_path, Instant::now()));
    }

    pub(crate) fn spawn_open_in_explorer(&self, path: PathBuf, ctx: &egui::Context) {
        let bridge = self.bridge.clone();
        let tx = self.async_tx.clone();
        let ctx_clone = ctx.clone();
        let _ = std::thread::Builder::new()
            .name("clotch-open-explorer".to_string())
            .spawn(move || {
                let clips_root = bridge.resolve_active_clips_dir();
                if let Err(err) =
                    crate::core::shell::open_path_in_explorer_with_root(&path, &clips_root)
                {
                    let _ = tx.send(UiAsyncMessage::ShellOpenFailed(err));
                    request_single_repaint(&ctx_clone);
                }
            });
    }

    pub(crate) fn spawn_open_clips_folder(
        &self,
        game_filter: Option<String>,
        ctx: &egui::Context,
    ) {
        let bridge = self.bridge.clone();
        let tx = self.async_tx.clone();
        let ctx_clone = ctx.clone();
        let _ = std::thread::Builder::new()
            .name("clotch-open-explorer".to_string())
            .spawn(move || {
                let clips_root = bridge.resolve_active_clips_dir();
                let target = match game_filter
                    .as_deref()
                    .map(str::trim)
                    .filter(|g| !g.is_empty())
                {
                    Some(g)
                        if !matches!(
                            g.to_ascii_lowercase().as_str(),
                            "all" | "highlights" | "replays" | "favorites"
                        ) =>
                    {
                        crate::core::shell::resolve_existing_game_dir(&clips_root, g)
                            .unwrap_or_else(|| clips_root.clone())
                    }
                    _ => clips_root.clone(),
                };
                if let Err(err) =
                    crate::core::shell::open_path_in_explorer_with_root(&target, &clips_root)
                {
                    let _ = tx.send(UiAsyncMessage::ShellOpenFailed(err));
                    request_single_repaint(&ctx_clone);
                }
            });
    }

    pub(crate) fn spawn_store_update_check(&mut self, ctx: &egui::Context, manual_check: bool) {
        if self.store_update_checking {
            return;
        }
        self.store_update_checking = true;
        let tx = self.async_tx.clone();
        let ctx_c = ctx.clone();
        let _ = std::thread::Builder::new()
            .name("clotch-store-update".to_string())
            .spawn(move || {
                let info = crate::core::config::check_microsoft_store_update();
                let _ = tx.send(UiAsyncMessage::StoreUpdateChecked { info, manual_check });
                request_single_repaint(&ctx_c);
            });
    }

    pub(crate) fn spawn_background_telemetry_sync(&mut self, ctx: &egui::Context, notify_toast: bool) {
        if self.telemetry_sync_in_progress {
            return;
        }
        self.telemetry_sync_in_progress = true;
        let bridge = self.bridge.clone();
        let tx = self.async_tx.clone();
        let ctx_clone = ctx.clone();

        let _ = std::thread::Builder::new()
            .name("net-sync".to_string())
            .spawn(move || {
                let added = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    bridge.sync_game_files_now()
                }))
                .unwrap_or(0);
                let identities = bridge.discover_local_identities();
                let lockfile_online = std::env::var_os("LOCALAPPDATA")
                    .map(|p| {
                        PathBuf::from(p)
                            .join("Riot Games/Riot Client/Config/lockfile")
                            .is_file()
                    })
                    .unwrap_or(false);
                let _ = tx.send(UiAsyncMessage::TelemetrySyncFinished {
                    added,
                    identities,
                    lockfile_online,
                    notify_toast,
                });
                request_single_repaint(&ctx_clone);
            });
    }

    pub(crate) fn spawn_background_library_scan(&mut self, ctx: &egui::Context) {
        if self.scan_in_progress {
            return;
        }
        self.scan_in_progress = true;
        let clips_dir = self.bridge.resolve_active_clips_dir();
        self.active_clips_dir = clips_dir.clone();
        let tx = self.async_tx.clone();
        let ctx_clone = ctx.clone();

        let _ = std::thread::Builder::new()
            .name("clotch-clip-scan".to_string())
            .spawn(move || {
                let _ = crate::recorder::priority::set_background_priority();
                let items = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    scan_clips_directory_worker(&clips_dir)
                }))
                .unwrap_or_default();
                let _ = tx.send(UiAsyncMessage::LibraryScanned(items));
                request_single_repaint(&ctx_clone);
            });
    }

    pub(crate) fn spawn_single_clip_probe(&self, path: PathBuf, ctx: &egui::Context) {
        let tx = self.async_tx.clone();
        let ctx_clone = ctx.clone();
        let _ = std::thread::Builder::new()
            .name("clotch-clip-probe".to_string())
            .spawn(move || {
                let thumbs_dir = resolve_thumbs_cache_dir();
                let mut empty_index = HashMap::new();
                if let Some(item) =
                    build_clip_item_from_path(&path, &thumbs_dir, &mut empty_index)
                {
                    let _ = tx.send(UiAsyncMessage::SingleClipDiscovered(item));
                    request_single_repaint(&ctx_clone);
                }
            });
    }

    pub(crate) fn open_clip_path_in_viewer(&mut self, path: PathBuf, ctx: &egui::Context) {
        let existing = self.clips.iter().find(|c| c.file_path == path).cloned();
        let clip_opt = existing.or_else(|| {
            let thumbs_dir = resolve_thumbs_cache_dir();
            let mut empty_index = HashMap::new();
            let item = build_clip_item_from_path(&path, &thumbs_dir, &mut empty_index)?;
            self.clips.insert(0, item.clone());
            self.cards_dirty = true;
            self.filters_dirty = true;
            Some(item)
        });
        if let Some(clip) = clip_opt {
            self.close_editor_session();
            crate::dev_probe::record_action(
                "ui.open_clip",
                &format!("{} ({:.1}s)", clip.display_title, clip.duration_secs),
            );
            let dur = clip.duration_secs.max(1.0);
            let mut default_kf = Vec::new();
            let mut t = 0.0;
            while t <= dur {
                default_kf.push((t * 100.0).round() / 100.0);
                t += 2.0;
            }
            let mut st = EditorViewState::from_clip(&clip, default_kf);
            st.inspect_mode = true;
            self.editor_state = Some(st);
            self.navigate_to(ViewTab::Editor);
            self.request_editor_preview_frame(clip.id, clip.file_path, 0, ctx);
        }
    }

    pub(crate) fn navigate_to(&mut self, target: ViewTab) {
        let prev_view = self.view;
        if self.view == ViewTab::Editor && target != ViewTab::Editor {
            self.close_editor_session();
            trim_process_working_set();
        }
        if target == ViewTab::Stats && self.view != ViewTab::Stats {
            self.refresh_stats_and_wrapped();
        }
        if target == ViewTab::Settings && self.view != ViewTab::Settings {
            self.settings_needs_refresh = true;
        }
        self.nav_history.current = self.view;
        self.nav_history.navigate_to(target);
        self.view = self.nav_history.current;
        if prev_view != self.view {
            crate::dev_probe::record_action(
                "ui.navigate",
                &format!("{prev_view:?} -> {:?}", self.view),
            );
        }
    }

    pub(crate) fn can_navigate_back(&self) -> bool {
        self.nav_history.can_go_back() || self.view != ViewTab::Clips
    }

    pub(crate) fn navigate_back(&mut self) -> bool {
        if self.view == ViewTab::Editor {
            if let Some(ref mut ed) = self.editor_state {
                if !ed.inspect_mode {
                    ed.inspect_mode = true;
                    return true;
                }
            }
            self.close_editor_session();
        }
        self.nav_history.current = self.view;
        if let Some(prev) = self.nav_history.go_back() {
            if prev == ViewTab::Editor && self.editor_state.is_none() {
                self.view = ViewTab::Clips;
                self.nav_history.current = ViewTab::Clips;
            } else {
                self.view = prev;
            }
            return true;
        }
        if self.view != ViewTab::Clips {
            self.view = ViewTab::Clips;
            self.nav_history.current = ViewTab::Clips;
            return true;
        }
        false
    }

    pub(crate) fn navigate_forward(&mut self) -> bool {
        self.nav_history.current = self.view;
        if let Some(next) = self.nav_history.go_forward() {
            if next == ViewTab::Editor && self.editor_state.is_none() {
                return false;
            }
            if self.view == ViewTab::Editor && next != ViewTab::Editor {
                self.close_editor_session();
            }
            self.view = next;
            return true;
        }
        false
    }

    pub(crate) fn has_open_modal(&self) -> bool {
        self.match_modal.open
            || self.confirm_delete_clip_id.is_some()
            || self.renaming_clip_id.is_some()
    }

    pub(crate) fn close_topmost_modal(&mut self) -> bool {
        if self.match_modal.open {
            self.match_modal.open = false;
            return true;
        }
        if self.confirm_delete_clip_id.is_some() {
            self.confirm_delete_clip_id = None;
            return true;
        }
        if self.renaming_clip_id.is_some() {
            self.renaming_clip_id = None;
            return true;
        }
        false
    }

    pub(crate) fn handle_global_navigation_shortcuts(&mut self, ctx: &egui::Context) {
        if self.recording_keybind_slot.is_some() {
            return;
        }
        let text_focused = ctx.wants_keyboard_input();
        let mut esc_pressed = false;
        let mut alt_left = false;
        let mut alt_right = false;
        let mut ctrl_comma = false;
        let mut ctrl_f = false;
        let mut f5_pressed = false;

        ctx.input(|i| {
            if i.key_pressed(Key::Escape) {
                esc_pressed = true;
            }
            if i.modifiers.alt && !i.modifiers.ctrl && i.key_pressed(Key::ArrowLeft) {
                alt_left = true;
            }
            if i.modifiers.alt && !i.modifiers.ctrl && i.key_pressed(Key::ArrowRight) {
                alt_right = true;
            }
            if (i.modifiers.ctrl || i.modifiers.command) && i.key_pressed(Key::Comma) {
                ctrl_comma = true;
            }
            if (i.modifiers.ctrl || i.modifiers.command) && i.key_pressed(Key::F) {
                ctrl_f = true;
            }
            if !i.modifiers.ctrl && !i.modifiers.alt && i.key_pressed(Key::F5) {
                f5_pressed = true;
            }
        });

        if esc_pressed {
            if self.close_topmost_modal() {
                return;
            }
            if !text_focused {
                let _ = self.navigate_back();
            }
            return;
        }

        if ctrl_f {
            if self.view != ViewTab::Clips {
                self.navigate_to(ViewTab::Clips);
            }
            self.search_focus_requested = true;
            return;
        }

        if text_focused {
            return;
        }

        if alt_left {
            let _ = self.navigate_back();
        } else if alt_right {
            let _ = self.navigate_forward();
        } else if ctrl_comma {
            self.navigate_to(ViewTab::Settings);
        } else if f5_pressed {
            self.spawn_background_library_scan(ctx);
        }
    }

    pub(crate) fn request_thumbnail_if_needed(&mut self, clip: &ClipItem, _ctx: &egui::Context) {
        if self.thumb_cache.map.contains_key(&clip.id) || self.thumb_inflight.contains(&clip.id) {
            return;
        }
        self.thumb_inflight.insert(clip.id);
        let mut active_ids = HashSet::new();
        active_ids.insert(clip.id);
        self.thumb_pool.submit_progressive_batch(
            vec![ThumbnailJob {
                clip_id: clip.id,
                video_path: clip.file_path.clone(),
                thumb_path: clip.thumb_path.clone(),
                duration_secs: clip.duration_secs,
                priority: ThumbnailPriority::Visible,
            }],
            &active_ids,
        );
    }

    pub(crate) fn request_editor_keyframes(&mut self, clip_id: u64, video_path: PathBuf, _ctx: &egui::Context) {
        let dur_secs = self
            .clips
            .iter()
            .find(|c| c.id == clip_id)
            .map(|c| c.duration_secs)
            .unwrap_or(15.0);
        self.timeline_asset_pool
            .request_clip_assets(video_path, dur_secs, 8, 160);
    }

    pub(crate) fn ensure_editor_preview_worker(
        &mut self,
        clip_id: u64,
        video_path: PathBuf,
        ctx: &egui::Context,
    ) -> Option<Sender<PreviewWorkerCmd>> {
        let clip_has_stems = self
            .clips
            .iter()
            .find(|c| c.id == clip_id)
            .map(|c| c.has_separate_stems)
            .unwrap_or(false);
        let Some(ref mut ed) = self.editor_state else {
            return None;
        };
        if ed.clip_id != clip_id {
            return None;
        }
        if let Some(ref tx) = ed.preview_worker_tx {
            return Some(tx.clone());
        }
        let (cmd_tx, cmd_rx) = unbounded::<PreviewWorkerCmd>();
        ed.preview_worker_tx = Some(cmd_tx.clone());
        let inflight_flag = ed.preview_frame_inflight.clone();
        let session_cancel = ed.session_cancel.clone();
        let initial_playing = ed.is_playing;
        let initial_pos_ms = (ed.playhead_secs * 1000.0).round() as u64;
        let initial_rate = ed.playback_speed;
        let initial_mix = ed.build_audio_mix_config(clip_has_stems);
        let bridge = self.bridge.clone();
        let ui_tx = self.async_tx.clone();
        let ctx_clone = ctx.clone();

        let _ = std::thread::Builder::new()
            .name("clip-session".to_string())
            .spawn(move || {
                let t_session_start = Instant::now();
                if session_cancel.load(Ordering::Acquire) {
                    inflight_flag.store(false, Ordering::Release);
                    return;
                }
                let mut session_opt =
                    crate::editor::VideoPreviewSession::open_video_only(&video_path).ok();
                let mut worker_is_playing = initial_playing;
                let mut last_sent_frame: Option<(u64, u32, u32)> = None;
                if session_opt.is_none() {
                    if let Some(rgba) = crate::editor::extract_mp4_single_keyframe_fast(&video_path, initial_pos_ms, 768, 432) {
                        last_sent_frame = Some((initial_pos_ms, 768, 432));
                        let _ = ui_tx.send(UiAsyncMessage::EditorPreviewLoaded {
                            clip_id,
                            target_ms: initial_pos_ms,
                            width: 768,
                            height: 432,
                            rgba: Arc::new(rgba),
                            audio_clock_ms: None,
                        });
                        ctx_clone.request_repaint();
                    }
                }
                if let Some(ref mut sess) = session_opt {
                    sess.set_preview_playing(initial_playing, Some(initial_pos_ms));
                    let meta = sess.metadata().clone();
                    let sw = meta.width.max(320);
                    let sh = meta.height.max(180);
                    let (init_w, init_h) = if sw > 768 || sh > 432 {
                        let scale = (768.0 / sw as f64).min(432.0 / sh as f64);
                        (
                            (((sw as f64 * scale).round() as u32).max(320)) & !1,
                            (((sh as f64 * scale).round() as u32).max(180)) & !1,
                        )
                    } else {
                        (sw & !1, sh & !1)
                    };
                    let t_first_dec = Instant::now();
                    if let Ok(Some((actual_ms, actual_w, actual_h, rgba))) =
                        sess.decode_frame_rgba_shared_with_dims(initial_pos_ms, init_w, init_h)
                    {
                        let first_dec_ms = t_first_dec.elapsed().as_millis() as u64;
                        let total_ms = t_session_start.elapsed().as_millis() as u64;
                        sess.record_first_frame_timing(first_dec_ms, total_ms);
                        inflight_flag.store(false, Ordering::Release);
                        last_sent_frame = Some((actual_ms, actual_w, actual_h));
                        let _ = ui_tx.send(UiAsyncMessage::EditorPreviewLoaded {
                            clip_id,
                            target_ms: actual_ms,
                            width: actual_w,
                            height: actual_h,
                            rgba,
                            audio_clock_ms: None,
                        });
                        ctx_clone.request_repaint();
                    } else {
                        inflight_flag.store(false, Ordering::Release);
                    }
                    let kf: Vec<f64> = meta
                        .keyframe_timestamps_ms
                        .iter()
                        .map(|&ms| ms as f64 / 1000.0)
                        .collect();
                    let _ = ui_tx.send(UiAsyncMessage::EditorKeyframesLoaded {
                        clip_id,
                        width: meta.width,
                        height: meta.height,
                        fps: meta.fps,
                        keyframes_secs: kf,
                    });
                    if session_cancel.load(Ordering::Acquire) {
                        inflight_flag.store(false, Ordering::Release);
                        sess.set_preview_playing(false, None);
                        drop(session_opt);
                        trim_process_working_set();
                        return;
                    }
                    if let Some(proj) = crate::editor::load_editor_project_state(&video_path) {
                        let _ = ui_tx.send(UiAsyncMessage::EditorProjectStateLoaded {
                            clip_id,
                            project: proj,
                        });
                    }
                    sess.set_preview_audio_mix(initial_mix);
                    sess.set_preview_playback_rate(initial_rate);
                    sess.start_audio_if_needed();
                }
                while let Ok(cmd) = cmd_rx.recv() {
                    let mut latest_decode: Option<(u64, u32, u32)> = None;
                    let mut apply_cmd = |c: PreviewWorkerCmd, sess: &mut Option<crate::editor::VideoPreviewSession>| -> bool {
                        match c {
                            PreviewWorkerCmd::Shutdown => return true,
                            PreviewWorkerCmd::DecodeAt {
                                target_ms,
                                width,
                                height,
                            } => {
                                latest_decode = Some((target_ms, width, height));
                            }
                            PreviewWorkerCmd::SetPlayState {
                                is_playing,
                                position_ms,
                            } => {
                                worker_is_playing = is_playing;
                                if let Some(ref s) = sess {
                                    s.set_preview_playing(is_playing, position_ms);
                                }
                            }
                            PreviewWorkerCmd::SeekAudio { target_ms } => {
                                if let Some(ref s) = sess {
                                    s.seek_preview_audio(target_ms);
                                }
                            }
                            PreviewWorkerCmd::UpdateAudioMix(mix) => {
                                if let Some(ref s) = sess {
                                    s.set_preview_audio_mix(mix);
                                }
                            }
                            PreviewWorkerCmd::SetPlaybackRate(rate) => {
                                if let Some(ref s) = sess {
                                    s.set_preview_playback_rate(rate);
                                }
                            }
                        }
                        false
                    };

                    let mut should_stop = apply_cmd(cmd, &mut session_opt);
                    if !should_stop {
                        while let Ok(newer) = cmd_rx.try_recv() {
                            if apply_cmd(newer, &mut session_opt) {
                                should_stop = true;
                                break;
                            }
                        }
                    }
                    if should_stop || session_cancel.load(Ordering::Acquire) {
                        inflight_flag.store(false, Ordering::Release);
                        break;
                    }

                    if let Some((target_ms, w, h)) = latest_decode {
                        let (decoded_res, audio_clock_ms) = if let Some(ref mut sess) = session_opt {
                            let res = sess.decode_frame_rgba_shared_with_dims(target_ms, w, h);
                            let clk = sess.preview_audio_clock_ms();
                            (res, clk)
                        } else {
                            let res = bridge
                                .extract_frame_rgba(&video_path, target_ms, w, h)
                                .map(|rgba| Some((target_ms, w, h, Arc::new(rgba))));
                            (res, None)
                        };
                        inflight_flag.store(false, Ordering::Release);
                        if session_cancel.load(Ordering::Acquire) {
                            break;
                        }
                        let mut pushed_new = false;
                        if let Ok(Some((actual_ms, actual_w, actual_h, rgba))) = decoded_res {
                            let key = (actual_ms, actual_w, actual_h);
                            if last_sent_frame != Some(key) {
                                last_sent_frame = Some(key);
                                pushed_new = true;
                                let _ = ui_tx.send(UiAsyncMessage::EditorPreviewLoaded {
                                    clip_id,
                                    target_ms: actual_ms,
                                    width: actual_w,
                                    height: actual_h,
                                    rgba,
                                    audio_clock_ms,
                                });
                            }
                        }
                        if pushed_new || !worker_is_playing {
                            ctx_clone.request_repaint();
                        }
                    }
                }
                if let Some(mut sess) = session_opt.take() {
                    sess.set_preview_playing(false, None);
                    drop(sess);
                }
                trim_process_working_set();
            });

        Some(cmd_tx)
    }

    pub(crate) fn request_editor_preview_frame(
        &mut self,
        clip_id: u64,
        video_path: PathBuf,
        target_ms: u64,
        ctx: &egui::Context,
    ) {
        let (w, h, inflight_arc, is_playing) = match self.editor_state.as_ref() {
            Some(ed) => {
                let (tw, th) = ed.target_vp();
                (
                    tw,
                    th,
                    Some(ed.preview_frame_inflight.clone()),
                    ed.is_playing,
                )
            }
            None => (768, 432, None, false),
        };
        if is_playing {
            if let Some(ref flag) = inflight_arc {
                if flag.load(Ordering::Acquire) {
                    return;
                }
            }
        }
        if let Some(cmd_tx) = self.ensure_editor_preview_worker(clip_id, video_path, ctx) {
            if let Some(flag) = inflight_arc {
                flag.store(true, Ordering::Release);
            }
            let _ = cmd_tx.send(PreviewWorkerCmd::DecodeAt {
                target_ms,
                width: w,
                height: h,
            });
        }
    }

    pub(crate) fn close_editor_session(&mut self) {
        self.timeline_asset_pool.cancel_active_requests();
        if let Some(mut ed) = self.editor_state.take() {
            crate::dev_probe::record_action("ui.close_editor", &format!("clip_id={}", ed.clip_id));
            ed.is_playing = false;
            ed.session_cancel.store(true, Ordering::Release);
            ed.preview_frame_inflight.store(false, Ordering::Release);
            if let Some(tx) = ed.preview_worker_tx.take() {
                let _ = tx.send(PreviewWorkerCmd::Shutdown);
            }
            if let Some(cf) = ed.cancel_flag.take() {
                cf.store(true, Ordering::Release);
            }
            ed.preview_texture = None;
            ed.preview_img = None;
            ed.last_uploaded_pts = None;
            ed.cached_inspector = None;
            ed.cached_tl_segs.clear();
            ed.filmstrip_slots.clear();
            ed.stem_icon_textures.clear();
            ed.master_waveform.clear();
            ed.stem_waveforms.clear();
        }
        crate::editor::clear_demux_clip_cache();
        trim_process_working_set();
    }

    pub(crate) fn shutdown_for_exit(&mut self) {
        self.close_editor_session();
        self.timeline_asset_pool.shutdown_nonblocking();
        self.thumb_pool.shutdown_nonblocking();
        self.thumb_cache.clear();
        crate::editor::clear_demux_clip_cache();
    }

    pub(crate) fn rebuild_filters_and_games_if_needed(&mut self) {
        if !self.filters_dirty && !self.cards_dirty {
            return;
        }
        if self.cards_dirty {
            self.cards_dirty = false;
            self.filters_dirty = true;
            let now_secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            self.card_meta.clear();
            self.card_meta.reserve(self.clips.len());
            let mut games_set: Vec<String> = Vec::new();
            let mut highlights_count = 0usize;
            let mut fav_count = 0usize;
            for c in &self.clips {
                if is_highlight_clip(c) {
                    highlights_count += 1;
                }
                if c.favorite {
                    fav_count += 1;
                }
                let g_clean = c.game.trim();
                if !g_clean.is_empty()
                    && !games_set
                        .iter()
                        .any(|g| pretty_game_title(g).eq_ignore_ascii_case(&pretty_game_title(g_clean)))
                {
                    games_set.push(g_clean.to_string());
                }
                self.card_meta.push(ClipCardMeta {
                    id: c.id,
                    title: shape_arabic_for_egui(&c.display_title),
                    subtitle: format_card_subtitle(c),
                    date_bucket: classify_clip_date_bucket(c, now_secs),
                });
            }
            self.available_games = games_set;
            let replays_count = self.clips.len().saturating_sub(highlights_count);
            self.cached_sidebar_counts = (highlights_count, replays_count, fav_count);

            let mut game_rows: Vec<(String, String, usize, Color32)> = Vec::new();
            for g in &self.available_games {
                let pretty = pretty_game_title(g);
                if game_rows.iter().any(|r| r.1.eq_ignore_ascii_case(&pretty)) {
                    continue;
                }
                let cnt = self
                    .clips
                    .iter()
                    .filter(|cl| {
                        cl.game.eq_ignore_ascii_case(g)
                            || pretty_game_title(&cl.game).eq_ignore_ascii_case(&pretty)
                    })
                    .count();
                if cnt == 0 {
                    continue;
                }
                let dot = game_indicator_color(&pretty);
                game_rows.push((g.clone(), pretty, cnt, dot));
            }
            game_rows.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.1.cmp(&b.1)));
            self.cached_game_rows = game_rows;
        }
        if !self.filters_dirty {
            return;
        }
        self.filters_dirty = false;
        self.filters_rev = self.filters_rev.wrapping_add(1);

        if self.filter != "All"
            && self.filter != "Highlights"
            && self.filter != "Replays"
            && self.filter != "Favorites"
            && !self.available_games.iter().any(|g| {
                g.eq_ignore_ascii_case(&self.filter)
                    || pretty_game_title(g).eq_ignore_ascii_case(&pretty_game_title(&self.filter))
            })
        {
            self.filter = "All".to_string();
        }

        if self.stats_game_filter != "All"
            && !self.stats_summary.per_game.keys().any(|g| {
                g.eq_ignore_ascii_case(&self.stats_game_filter)
                    || pretty_game_title(g)
                        .eq_ignore_ascii_case(&pretty_game_title(&self.stats_game_filter))
            })
            && !self.available_games.iter().any(|g| {
                g.eq_ignore_ascii_case(&self.stats_game_filter)
                    || pretty_game_title(g)
                        .eq_ignore_ascii_case(&pretty_game_title(&self.stats_game_filter))
            })
        {
            self.stats_game_filter = "All".to_string();
        }

        let q = self.search.trim();
        let mut scored_indices: Vec<(u32, u64, usize)> = Vec::with_capacity(self.clips.len());
        for (idx, clip) in self.clips.iter().enumerate() {
            let match_filter = if self.filter == "All" {
                true
            } else if self.filter == "Highlights" {
                is_highlight_clip(clip)
            } else if self.filter == "Replays" {
                !is_highlight_clip(clip)
            } else if self.filter == "Favorites" {
                clip.favorite
            } else {
                clip.game.eq_ignore_ascii_case(&self.filter)
                    || pretty_game_title(&clip.game)
                        .eq_ignore_ascii_case(&pretty_game_title(&self.filter))
            };
            if !match_filter {
                continue;
            }
            if q.is_empty() {
                scored_indices.push((1, clip.mtime_secs, idx));
            } else if let Some(score) = compute_clip_search_score(clip, q) {
                scored_indices.push((score, clip.mtime_secs, idx));
            }
        }
        if !q.is_empty() {
            scored_indices.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        }
        self.filtered_indices = scored_indices.into_iter().map(|(_, _, idx)| idx).collect();
        self.cached_header_title = match self.filter.as_str() {
            "All" => "All clips".to_string(),
            "Highlights" => "Highlights".to_string(),
            "Replays" => "Replays".to_string(),
            "Favorites" => "Favorites".to_string(),
            other => pretty_game_title(other),
        };
        self.cached_kpis = self.compute_library_summary_kpis();
    }

    pub(crate) fn process_async_messages(&mut self, ctx: &egui::Context) {
        while let Some(tl_msg) = self.timeline_asset_pool.try_recv() {
            if let Some(ref mut ed) = self.editor_state {
                match tl_msg {
                    crate::editor::TimelineAssetMessage::KeyframesAndWaveforms {
                        keyframes_secs,
                        master_waveform,
                        stem_waveforms,
                        ..
                    } => {
                        if !keyframes_secs.is_empty() {
                            ed.keyframes_secs = keyframes_secs;
                        }
                        ed.master_waveform = master_waveform;
                        ed.stem_waveforms = stem_waveforms;
                    }
                    crate::editor::TimelineAssetMessage::FilmstripSlot {
                        slot_index,
                        total_slots,
                        time_secs,
                        width,
                        height,
                        rgba,
                        ..
                    } => {
                        if ed.filmstrip_slots.len() != total_slots {
                            ed.filmstrip_slots.resize(total_slots, None);
                        }
                        if slot_index < ed.filmstrip_slots.len()
                            && rgba.len() == (width as usize) * (height as usize) * 4
                        {
                            let img = ColorImage::from_rgba_unmultiplied(
                                [width as usize, height as usize],
                                &rgba,
                            );
                            let tex = ctx.load_texture(
                                format!("editor_filmstrip_{}_{slot_index}", ed.clip_id),
                                img,
                                TextureOptions::LINEAR,
                            );
                            ed.filmstrip_slots[slot_index] = Some((time_secs, tex));
                        }
                    }
                }
            }
        }
        while let Ok(msg) = self.async_rx.try_recv() {
            match msg {
                UiAsyncMessage::EngineEvent(ev) => {
                    let _ = self.bridge.enqueue_stats_event_nonblocking(ev.clone());
                    match ev.kind.as_str() {
                    "game.started" | "game.pid_updated" => {
                        self.is_recording_active = true;
                        let g =
                            if ev.game.trim().is_empty() || ev.game.eq_ignore_ascii_case("system") {
                                "Game".to_string()
                            } else {
                                pretty_game_title(&ev.game)
                            };
                        self.status_text = format!("Recording: {g}");
                    }
                    "recorder.status" => {
                        self.is_recording_active = ev
                            .data
                            .get("recording")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        if !self.is_recording_active {
                            self.status_text = ev
                                .data
                                .get("target")
                                .and_then(|v| v.as_str())
                                .filter(|s| s.eq_ignore_ascii_case("Paused (Clip Viewer)"))
                                .map(|_| "Paused — viewing clip".to_string())
                                .unwrap_or_else(|| "Idle — waiting for game".to_string());
                        } else if let Some(target) = ev.data.get("target").and_then(|v| v.as_str()) {
                            if target.trim().is_empty() || target.eq_ignore_ascii_case("desktop") || target.eq_ignore_ascii_case("system") {
                                self.status_text = "Desktop recording".to_string();
                            } else {
                                self.status_text = format!("Recording: {}", pretty_game_title(target));
                            }
                        }
                    }
                    "game.stopped" => {
                        let desktop_active = self.bridge.recorder_config().capture_policy
                            == crate::recorder::config::CapturePolicy::DesktopAlways
                            && !self.clip_viewer_pause_sent;
                        self.is_recording_active = desktop_active;
                        self.status_text = if desktop_active {
                            "Desktop recording".to_string()
                        } else if self.clip_viewer_pause_sent {
                            "Paused — viewing clip".to_string()
                        } else {
                            "Idle — waiting for game".to_string()
                        };
                    }
                    "clip.pending" => {
                        let game_name = ev
                            .data
                            .get("game")
                            .and_then(|v| v.as_str())
                            .unwrap_or(&ev.game);
                        let kind_name = ev
                            .data
                            .get("event_kind")
                            .and_then(|v| v.as_str())
                            .unwrap_or("highlight");
                        let post_secs = ev
                            .data
                            .get("post_roll_secs")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        crate::clips::insert_pending_clip_item(
                            &mut self.clips,
                            game_name,
                            kind_name,
                            ev.at_ms,
                            post_secs,
                        );
                        self.cards_dirty = true;
                        self.filters_dirty = true;
                    }
                    "clip.saved" => {
                        if let Some(item_val) = ev.data.get("clip_item") {
                            if let Ok(item) = serde_json::from_value::<ClipItem>(item_val.clone()) {
                                let path = item.file_path.clone();
                                let name = path
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("clip")
                                    .to_string();
                                let saved_id = item.id;
                                self.thumb_failed.remove(&saved_id);
                                self.thumb_inflight.remove(&saved_id);
                                self.thumb_cache.map.remove(&saved_id);
                                crate::clips::insert_or_replace_clip_item(&mut self.clips, item);
                                self.cards_dirty = true;
                                self.filters_dirty = true;
                                self.show_toast(format!("Clip saved: {name}"), Some(path));
                                continue;
                            }
                        }
                        if let Some(p_str) = ev.data.get("path").and_then(|v| v.as_str()) {
                            let path = PathBuf::from(p_str);
                            self.spawn_single_clip_probe(path.clone(), ctx);
                            let name = path
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("clip.mp4");
                            self.show_toast(format!("Clip saved: {name}"), Some(path));
                        }
                    }
                    "discord.compress_done" => {
                        if let Some(out_p) = ev.data.get("output_path").and_then(|v| v.as_str()) {
                            let path = PathBuf::from(out_p);
                            let out_b = ev
                                .data
                                .get("output_bytes")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0);
                            let mb = out_b as f64 / (1024.0 * 1024.0);
                            self.show_toast(
                                format!("Compressed for Discord ({mb:.2} MB)"),
                                Some(path.clone()),
                            );
                            self.spawn_single_clip_probe(path, ctx);
                        }
                    }
                    "match.start" => {
                        self.is_recording_active = true;
                        if !ev.game.trim().is_empty() && !ev.game.eq_ignore_ascii_case("system") {
                            self.status_text = format!("Recording {}", pretty_game_title(&ev.game));
                        }
                    }
                    "discord.compress_error" | "recorder.error" => {
                        if let Some(err_m) = ev.data.get("message").and_then(|v| v.as_str()) {
                            self.show_toast(format!("Error: {err_m}"), None);
                        }
                    }
                    "recorder.warning" => {
                        if let Some(warn_m) = ev.data.get("message").and_then(|v| v.as_str()) {
                            self.show_toast(warn_m.to_string(), None);
                        }
                    }
                    _ => {}
                    }
                }
                UiAsyncMessage::LibraryScanned(items) => {
                    self.scan_in_progress = false;
                    self.thumb_failed.clear();
                    self.clips = items;
                    self.cards_dirty = true;
                    self.filters_dirty = true;
                }
                UiAsyncMessage::SingleClipDiscovered(item) => {
                    self.thumb_failed.remove(&item.id);
                    if let Some(pos) = self.clips.iter().position(|c| c.id == item.id) {
                        self.clips[pos] = item;
                    } else {
                        self.clips.insert(0, item);
                    }
                    self.cards_dirty = true;
                    self.filters_dirty = true;
                }
                UiAsyncMessage::ThumbnailLoaded {
                    clip_id,
                    width,
                    height,
                    rgba,
                } => {
                    self.thumb_inflight.remove(&clip_id);
                    if width > 0
                        && height > 0
                        && rgba.len() == (width as usize) * (height as usize) * 4
                    {
                        self.thumb_failed.remove(&clip_id);
                        let image = ColorImage::from_rgba_unmultiplied(
                            [width as usize, height as usize],
                            &rgba,
                        );
                        let tex = ctx.load_texture(
                            format!("clip_thumb_{clip_id}"),
                            image,
                            TextureOptions::LINEAR,
                        );
                        self.thumb_cache.insert(clip_id, tex);
                    } else {
                        let next_attempts = self
                            .thumb_failed
                            .get(&clip_id)
                            .map(|(a, _)| a.saturating_add(1))
                            .unwrap_or(1);
                        self.thumb_failed.insert(clip_id, (next_attempts, Instant::now()));
                    }
                }
                UiAsyncMessage::EditorKeyframesLoaded {
                    clip_id,
                    width,
                    height,
                    fps,
                    keyframes_secs,
                } => {
                    if let Some(ref mut ed) = self.editor_state {
                        if ed.clip_id == clip_id {
                            if width > 0 && height > 0 {
                                ed.source_width = width;
                                ed.source_height = height;
                            }
                            if fps > 0 {
                                ed.source_fps = fps;
                            }
                            if !keyframes_secs.is_empty() {
                                ed.keyframes_secs = keyframes_secs;
                            }
                        }
                    }
                }
                UiAsyncMessage::EditorPreviewLoaded {
                    clip_id,
                    target_ms,
                    width,
                    height,
                    rgba,
                    audio_clock_ms,
                } => {
                    let mut trigger_deferred_assets: Option<PathBuf> = None;
                    if let Some(ref mut ed) = self.editor_state {
                        if ed.clip_id == clip_id {
                            ed.preview_frame_inflight.store(false, Ordering::Release);
                            if ed.is_playing {
                                if let Some(clk_ms) = audio_clock_ms {
                                    let clk_secs = (clk_ms as f64) / 1000.0;
                                    let diff = (ed.playhead_secs - clk_secs).abs();
                                    if diff < 1.5 && clk_secs >= ed.playhead_secs - 0.08 {
                                        ed.playhead_secs = clk_secs;
                                    }
                                }
                            }
                            let cur_target_ms = (ed.playhead_secs * 1000.0).round() as u64;
                            if cur_target_ms <= target_ms.saturating_add(80) {
                                ed.is_buffering = false;
                            }
                            if rgba.len() == (width as usize) * (height as usize) * 4 {
                                let target_dims = [width as usize, height as usize];
                                if let Some((ref mut prev_ms, ref mut existing_tex)) =
                                    ed.preview_texture
                                {
                                    let size_changed = existing_tex.size() != target_dims;
                                    let same_pts = ed.last_uploaded_pts == Some(target_ms);
                                    let should_upload = size_changed
                                        || (!same_pts
                                            && *prev_ms != target_ms
                                            && (!ed.is_playing
                                                || ed.pending_preview_ms.is_some()
                                                || target_ms > *prev_ms
                                                || prev_ms.abs_diff(target_ms) > 120));
                                    if should_upload {
                                        let img_arc = fill_preview_img(
                                            &mut ed.preview_img,
                                            target_dims,
                                            &rgba,
                                        );
                                        if size_changed {
                                            existing_tex.set(
                                                egui::ImageData::Color(img_arc),
                                                TextureOptions::LINEAR,
                                            );
                                        } else {
                                            existing_tex.set_partial(
                                                [0, 0],
                                                egui::ImageData::Color(img_arc),
                                                TextureOptions::LINEAR,
                                            );
                                        }
                                        *prev_ms = target_ms;
                                        ed.last_uploaded_pts = Some(target_ms);
                                    }
                                } else {
                                    let img_arc = fill_preview_img(
                                        &mut ed.preview_img,
                                        target_dims,
                                        &rgba,
                                    );
                                    let tex = ctx.load_texture(
                                        format!("editor_preview_{clip_id}"),
                                        egui::ImageData::Color(img_arc),
                                        TextureOptions::LINEAR,
                                    );
                                    ed.preview_texture = Some((target_ms, tex));
                                    ed.last_uploaded_pts = Some(target_ms);
                                }
                                if !ed.deferred_assets_requested && !ed.inspect_mode {
                                    ed.deferred_assets_requested = true;
                                    trigger_deferred_assets = Some(ed.clip_path.clone());
                                }
                            }
                        }
                    }
                    if let Some(v_path) = trigger_deferred_assets {
                        self.request_editor_keyframes(clip_id, v_path, ctx);
                    }
                }
                UiAsyncMessage::EditorProjectStateLoaded { clip_id, project } => {
                    if let Some(ref mut ed) = self.editor_state {
                        if ed.clip_id == clip_id {
                            ed.apply_loaded_project_state(project);
                        }
                    }
                }
                UiAsyncMessage::EditorJobProgress(line) => {
                    if let Some(ref mut ed) = self.editor_state {
                        ed.status_line = line;
                    }
                }
                UiAsyncMessage::EditorExportProgress(snap) => {
                    if let Some(ref mut ed) = self.editor_state {
                        ed.status_line = format!("{} ({:.0}%)", snap.stage_label, snap.percent);
                        if let Some(ref out_p) = snap.output_path {
                            ed.export_completed_path = Some(out_p.clone());
                        }
                        ed.export_progress = Some(snap);
                    }
                }
                UiAsyncMessage::EditorJobFinished {
                    message,
                    reveal_path,
                } => {
                    if let Some(ref mut ed) = self.editor_state {
                        ed.busy = false;
                        ed.cancel_flag = None;
                        ed.status_line = message.clone();
                        if let Some(ref p) = reveal_path {
                            ed.export_completed_path = Some(p.clone());
                        }
                    }
                    if let Some(ref p) = reveal_path {
                        if p.is_file() {
                            self.spawn_single_clip_probe(p.clone(), ctx);
                        } else {
                            self.spawn_background_library_scan(ctx);
                        }
                    }
                    self.show_toast(message, reveal_path);
                }
                UiAsyncMessage::DiscordCompressFinished {
                    clip_id,
                    message,
                    reveal_path,
                } => {
                    self.compressing_clips.remove(&clip_id);
                    if let Some(ref p) = reveal_path {
                        self.spawn_single_clip_probe(p.clone(), ctx);
                    }
                    self.show_toast(message, reveal_path);
                }
                UiAsyncMessage::CustomSaveFolderPicked(folder) => {
                    self.custom_path_buffer = folder.to_string_lossy().to_string();
                    self.apply_custom_save_folder(folder, ctx);
                }
                UiAsyncMessage::SettingsRefreshed {
                    mics,
                    missing_mic,
                    clips_dir,
                    clips_dir_label,
                    folder_status,
                    storage,
                    thumb_disk_bytes,
                    clip_stats,
                } => {
                    self.settings_refresh_inflight = false;
                    self.microphones = mics;
                    self.selected_mic_missing = missing_mic;
                    self.active_clips_dir = clips_dir;
                    self.active_clips_dir_label = clips_dir_label;
                    self.folder_validation_status = Some(folder_status);
                    self.cached_storage_breakdown = Some(storage);
                    self.cached_thumb_disk_bytes = thumb_disk_bytes;
                    self.last_thumb_disk_scan = Instant::now();
                    self.cached_clip_stats = clip_stats;
                }
                UiAsyncMessage::StoreUpdateChecked { info, manual_check } => {
                    self.store_update_checking = false;
                    if let Some(upd) = info {
                        if upd.available {
                            self.store_update = Some(upd.clone());
                            self.store_update_dismissed = false;
                            let ver_txt = upd.latest_version.as_deref().unwrap_or("");
                            let msg = if ver_txt.is_empty() {
                                "Update available on Microsoft Store".to_string()
                            } else {
                                format!("Update v{ver_txt} available on Microsoft Store")
                            };
                            self.show_toast(&msg, None);
                        } else {
                            self.store_update = None;
                            if manual_check {
                                let ver_txt = upd.latest_version.as_deref().unwrap_or(env!("CARGO_PKG_VERSION"));
                                self.show_toast(&format!("You are on the latest version (v{ver_txt})"), None);
                            }
                        }
                    } else if manual_check {
                        self.show_toast("Unable to check Microsoft Store", None);
                    }
                }
                UiAsyncMessage::TelemetrySyncFinished {
                    added,
                    identities,
                    lockfile_online,
                    notify_toast,
                } => {
                    self.telemetry_sync_in_progress = false;
                    self.local_identities = identities;
                    self.riot_lockfile_online = lockfile_online;
                    self.refresh_stats_and_wrapped();
                    self.filters_dirty = true;
                    if notify_toast {
                        if added > 0 {
                            self.show_toast(
                                format!("Synced {added} verified match(es) from official telemetry"),
                                None,
                            );
                        } else {
                            self.show_toast(
                                "All local game files & Riot API matches are up to date",
                                None,
                            );
                        }
                    }
                }
                UiAsyncMessage::ShellOpenFailed(err) => {
                    crate::dev_probe::record_error("SHELL_OPEN", &err);
                    self.show_toast(format!("Unable to open folder: {err}"), None);
                }
            }
        }
    }

    pub(crate) fn spawn_background_settings_refresh(&mut self, ctx: &egui::Context) {
        if self.settings_refresh_inflight {
            return;
        }
        self.settings_refresh_inflight = true;
        self.settings_needs_refresh = false;
        let bridge = self.bridge.clone();
        let tx = self.async_tx.clone();
        let ctx_c = ctx.clone();
        let clips_snap = self.clips.clone();
        let g_filter = if self.stats_game_filter == "All" || self.stats_game_filter.is_empty() {
            None
        } else {
            Some(self.stats_game_filter.clone())
        };
        let win_days = self.stats_window_days;
        let _ = std::thread::Builder::new()
            .name("ui-settings-scan".to_string())
            .spawn(move || {
                let _ = crate::recorder::priority::set_background_priority();
                let cfg = bridge.recorder_config();
                let mics = bridge.list_microphones();
                let missing_mic = check_missing_mic(&cfg, &mics);
                let clips_dir = bridge.resolve_active_clips_dir();
                let clips_dir_label = clips_dir.to_string_lossy().to_string();
                let check_dir = match &cfg.storage.mode {
                    StorageMode::Custom(p) => p.clone(),
                    StorageMode::AutoPartition => clips_dir.clone(),
                };
                let folder_status = bridge.validate_and_query_folder_free_gb(&check_dir);
                // Debug builds only: confirms on a device that the free-space
                // figure is a real measurement rather than an error.
                #[cfg(all(target_os = "android", debug_assertions))]
                eprintln!(
                    "[CLOTCH] storage probe {} -> {:?}",
                    check_dir.display(),
                    folder_status.as_ref().map(|g| format!("{g:.2} GB free"))
                );
                let storage = crate::clips::compute_storage_breakdown(&clips_dir);
                let thumb_disk_bytes = crate::clips::query_thumbnail_cache_disk_bytes(
                    &crate::clips::resolve_thumbs_cache_dir(),
                );
                let clip_stats = bridge.query_data_driven_clip_stats(
                    &clips_snap,
                    g_filter.as_deref(),
                    win_days,
                );
                let _ = tx.send(UiAsyncMessage::SettingsRefreshed {
                    mics,
                    missing_mic,
                    clips_dir,
                    clips_dir_label,
                    folder_status,
                    storage,
                    thumb_disk_bytes,
                    clip_stats,
                });
                request_single_repaint(&ctx_c);
            });
    }

    pub(crate) fn apply_custom_save_folder(&mut self, path: PathBuf, ctx: &egui::Context) {
        let validation = self.bridge.validate_and_query_folder_free_gb(&path);
        match validation {
            Ok(free_gb) => {
                self.folder_validation_status = Some(Ok(free_gb));
                let _ = self.bridge.update_and_save_config(|c| {
                    c.storage.mode = StorageMode::Custom(path);
                });
                self.spawn_background_library_scan(ctx);
                self.show_toast(
                    format!("Save location updated ({free_gb:.1} GB free)"),
                    None,
                );
            }
            Err(err) => {
                self.folder_validation_status = Some(Err(err.clone()));
                self.show_toast(format!("Invalid folder: {err}"), None);
            }
        }
    }

    pub(crate) fn handle_keybind_recording(&mut self, ctx: &egui::Context) {
        let Some(slot) = self.recording_keybind_slot else {
            return;
        };
        let mut cancel_pressed = false;
        let mut captured_combo: Option<String> = None;
        let mut unsupported_key_pressed = false;

        #[cfg(windows)]
        {
            use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
            let is_down = |vk: u32| -> bool {
                (unsafe { GetAsyncKeyState(vk as i32) } as u16 & 0x8000) != 0
            };

            if !ctx.input(|i| i.viewport().minimized.unwrap_or(false)) {
                request_repaint_capped(ctx, Duration::from_millis(33));
            }

            if is_down(0x1B) {
                cancel_pressed = true;
            } else {
                let mut cur_mods = 0u32;
                if is_down(0x11) {
                    cur_mods |= crate::recorder::engine::config::MOD_CONTROL_FLAG;
                }
                if is_down(0x12) {
                    cur_mods |= crate::recorder::engine::config::MOD_ALT_FLAG;
                }
                if is_down(0x10) {
                    cur_mods |= crate::recorder::engine::config::MOD_SHIFT_FLAG;
                }
                if is_down(0x5B) || is_down(0x5C) {
                    cur_mods |= crate::recorder::engine::config::MOD_WIN_FLAG;
                }

                let mut any_down_now = cur_mods != 0;
                if cur_mods != 0 {
                    self.recording_held_mods |= cur_mods;
                }

                const SCAN_VKS: &[u32] = &[
                    0x08, 0x09, 0x0D, 0x13, 0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28,
                    0x2C, 0x2D, 0x2E, 0x30, 0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39,
                    0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4A, 0x4B, 0x4C, 0x4D,
                    0x4E, 0x4F, 0x50, 0x51, 0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A,
                    0x60, 0x61, 0x62, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6A, 0x6B, 0x6D,
                    0x6E, 0x6F, 0x70, 0x71, 0x72, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A,
                    0x7B, 0x7C, 0x7D, 0x7E, 0x7F, 0x80, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87,
                    0x91, 0xBA, 0xBB, 0xBC, 0xBD, 0xBE, 0xBF, 0xC0, 0xDB, 0xDC, 0xDD, 0xDE,
                ];
                for &vk in SCAN_VKS {
                    if is_down(vk) {
                        any_down_now = true;
                        if !self.recording_held_vks.contains(&vk) && self.recording_held_vks.len() < 4 {
                            self.recording_held_vks.push(vk);
                        }
                    }
                }

                if any_down_now {
                    self.recording_wait_release = true;
                } else if self.recording_wait_release {
                    let combo = format_recording_combo(
                        self.recording_held_mods,
                        &self.recording_held_vks,
                    );
                    self.recording_held_mods = 0;
                    self.recording_held_vks.clear();
                    self.recording_wait_release = false;
                    if combo.is_empty() {
                        unsupported_key_pressed = true;
                    } else {
                        captured_combo = Some(combo);
                    }
                }
            }
        }

        #[cfg(not(windows))]
        ctx.input(|i| {
            if i.key_pressed(Key::Escape) {
                cancel_pressed = true;
                return;
            }
            for ev in &i.events {
                if let egui::Event::Key {
                    key,
                    pressed: true,
                    repeat: false,
                    modifiers,
                    ..
                } = ev
                {
                    if *key == Key::Escape {
                        cancel_pressed = true;
                        break;
                    }
                    if let Some(key_token) = key_to_token(*key) {
                        let combo = format_hotkey(*modifiers, &key_token);
                        captured_combo = Some(combo);
                        break;
                    } else {
                        unsupported_key_pressed = true;
                    }
                }
            }
        });

        if cancel_pressed {
            self.recording_keybind_slot = None;
            self.recording_held_mods = 0;
            self.recording_held_vks.clear();
            self.recording_wait_release = false;
            self.keybind_error_msg = None;
            self.bridge.set_hotkeys_paused(false);
            return;
        }

        if unsupported_key_pressed && captured_combo.is_none() {
            self.keybind_error_msg = Some(
                "Unsupported key. Press any key or key combination (Esc to cancel)."
                    .to_string(),
            );
            return;
        }

        if let Some(combo_str) = captured_combo {
            let Some(parsed_kb) = Keybind::parse(&combo_str) else {
                self.keybind_error_msg = Some(format!(
                    "'{combo_str}' is not supported as a global shortcut. Press Esc to cancel."
                ));
                return;
            };

            let mut kb_cfg = self.bridge.recorder_config().keybinds;
            let other_slots: [(&str, &str, &Keybind); 4] = [
                ("replay_clip", "Save replay", &kb_cfg.replay_clip),
                ("direct_clip", "Clip last seconds", &kb_cfg.direct_clip),
                ("discord_clip", "Compress for Discord", &kb_cfg.discord_clip),
                ("mic_mute", "Mute microphone", &kb_cfg.mic_mute),
            ];

            for &(other_id, other_label, other_kb) in &other_slots {
                if other_id != slot && other_kb.matches_keys(&parsed_kb) {
                    self.keybind_error_msg = Some(format!(
                        "{} is already used by {}",
                        parsed_kb.label, other_label
                    ));
                    return;
                }
            }

            let label_saved = parsed_kb.label.clone();
            match slot {
                "replay_clip" => kb_cfg.replay_clip = parsed_kb,
                "direct_clip" => kb_cfg.direct_clip = parsed_kb,
                "discord_clip" => kb_cfg.discord_clip = parsed_kb,
                "mic_mute" => kb_cfg.mic_mute = parsed_kb,
                _ => {}
            }
            self.recording_keybind_slot = None;
            self.recording_held_mods = 0;
            self.recording_held_vks.clear();
            self.recording_wait_release = false;
            self.keybind_error_msg = None;
            self.bridge.set_hotkeys_paused(false);
            if self.bridge.set_keybinds(kb_cfg).is_ok() {
                self.show_toast(format!("Shortcut updated to {label_saved}"), None);
            }
        }
    }

    pub(crate) fn save_clip_rename(&mut self, clip_id: u64) {
        let new_title = self.rename_buffer.trim().to_string();
        self.renaming_clip_id = None;
        if new_title.is_empty() {
            return;
        }
        if let Some(clip) = self.clips.iter_mut().find(|c| c.id == clip_id) {
            clip.display_title = new_title;
            persist_clip_sidecar(clip);
            self.cards_dirty = true;
            self.filters_dirty = true;
            self.show_toast("Clip title saved", None);
        }
    }

    pub(crate) fn toggle_clip_favorite(&mut self, clip_id: u64) {
        if let Some(clip) = self.clips.iter_mut().find(|c| c.id == clip_id) {
            clip.favorite = !clip.favorite;
            persist_clip_sidecar(clip);
            self.cards_dirty = true;
            self.filters_dirty = true;
        }
    }

    pub(crate) fn delete_clip_to_recycle_bin(&mut self, clip_id: u64) {
        self.confirm_delete_clip_id = None;
        let Some(pos) = self.clips.iter().position(|c| c.id == clip_id) else {
            return;
        };
        let removed = self.clips[pos].clone();
        match self
            .bridge
            .trash_clip(&removed.file_path, Some(&removed.thumb_path))
        {
            Ok(()) => {
                self.clips.remove(pos);
                self.thumb_cache.remove(clip_id);
                self.cards_dirty = true;
                self.filters_dirty = true;
                self.show_toast(
                    format!("Moved '{}' to Recycle Bin", removed.display_title),
                    None,
                );
            }
            Err(err) => {
                self.show_toast(err, None);
            }
        }
    }

    pub(crate) fn trigger_editor_save_copy(&mut self, ctx: &egui::Context) {
        self.trigger_editor_save_internal(ctx, false);
    }

    pub(crate) fn trigger_editor_save_split_parts(&mut self, ctx: &egui::Context) {
        self.trigger_editor_save_internal(ctx, true);
    }

    pub(crate) fn trigger_editor_save_internal(&mut self, ctx: &egui::Context, export_separate_parts: bool) {
        let mut ed = match self.editor_state {
            Some(ref mut e) => e,
            None => return,
        };
        if ed.busy {
            return;
        }
        let Some(clip) = self.clips.iter().find(|c| c.id == ed.clip_id).cloned() else {
            self.show_toast("Source clip file was not found on disk.", None);
            return;
        };
        if !clip.file_path.exists() {
            self.show_toast("Source clip file does not exist on disk.", None);
            return;
        }

        let dur = clip.duration_secs.max(1.0);
        let kept_segments = ed.kept_segments_ms(dur);
        if kept_segments.is_empty() {
            self.show_toast("All parts are deleted. Restore at least one part to save.", None);
            return;
        }

        let cut_mode = ed.cut_mode;
        let rescale_dims: Option<(u32, u32)> = match ed.resolution.as_str() {
            "1440p" => Some((2560, 1440)),
            "1080p" => Some((1920, 1080)),
            "720p" => Some((1280, 720)),
            "9:16 Vertical" => Some((1080, 1920)),
            _ => None,
        };
        let target_fps = match ed.fps.as_str() {
            "120 fps" => Some(120u32),
            "60 fps" => Some(60u32),
            "30 fps" => Some(30u32),
            _ => None,
        };
        let target_size_mb = match ed.quality.as_str() {
            "Discord 8 MB" | "Small file" => Some(8.0f64),
            "Discord 10 MB" => Some(10.0f64),
            _ => None,
        };
        let bitrate_kbps = match ed.quality.as_str() {
            "Medium" => Some(12_000u32),
            _ => None,
        };
        let audio_mix = ed.build_audio_mix_config(clip.has_separate_stems);
        let remove_all_audio = ed.remove_all_audio;
        let crop_rect = ed.active_crop_option();
        let input_path = clip.file_path.clone();
        let bridge = self.bridge.clone();
        let tx = self.async_tx.clone();
        let ctx_clone = ctx.clone();

        crate::dev_probe::record_action(
            "ui.editor_export_start",
            &format!(
                "{} parts={} mode={:?}",
                clip.display_title,
                kept_segments.len(),
                cut_mode
            ),
        );
        let cancel_flag = Arc::new(AtomicBool::new(false));
        ed.busy = true;
        ed.cancel_flag = Some(cancel_flag.clone());
        ed.export_completed_path = None;
        ed.export_progress = Some(crate::editor::compute_export_progress_snapshot(
            crate::editor::ExportStage::Preparing,
            0.0,
            0,
            1,
            0.0,
            0.0,
            None,
        ));
        ed.status_line = "Preparing (0%)".to_string();

        let _ = std::thread::Builder::new()
            .name("clotch-editor-save".to_string())
            .spawn(move || {
                let mut guard = EditorBusyResetGuard {
                    tx: tx.clone(),
                    ctx: ctx_clone.clone(),
                    completed_cleanly: false,
                };

                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                    || -> Result<(String, Option<PathBuf>), String> {
                        if cancel_flag.load(Ordering::Relaxed) {
                            return Err("Edit canceled.".to_string());
                        }

                        let template_job = EditJob {
                            input_path: input_path.clone(),
                            output_path: None,
                            trim_start_ms: None,
                            trim_end_ms: None,
                            cut_mode,
                            rescale: rescale_dims,
                            crop_rect,
                            target_fps,
                            video_bitrate_kbps: bitrate_kbps,
                            audio_mix: Some(audio_mix.clone()),
                            mute_all_audio: remove_all_audio,
                            prefer_hardware: true,
                            target_size_mb,
                        };

                        let tx_prog = tx.clone();
                        let ctx_prog = ctx_clone.clone();
                        let mut last_prog_wake: Option<Instant> = None;
                        let mut progress_cb = |snap: crate::editor::ExportProgressSnapshot| {
                            let _ = tx_prog.send(UiAsyncMessage::EditorExportProgress(snap));
                            if last_prog_wake
                                .map_or(true, |t| t.elapsed() >= Duration::from_millis(50))
                            {
                                request_single_repaint(&ctx_prog);
                                last_prog_wake = Some(Instant::now());
                            }
                        };

                        if export_separate_parts && kept_segments.len() > 1 {
                            let total = kept_segments.len();
                            let mut created_paths = Vec::with_capacity(total);
                            for (idx, &(seg_start, seg_end)) in kept_segments.iter().enumerate() {
                                if cancel_flag.load(Ordering::Relaxed) {
                                    for p in &created_paths {
                                        let _ = std::fs::remove_file(p);
                                    }
                                    return Err("Edit canceled.".to_string());
                                }
                                let part_out = default_edited_output_path(
                                    &input_path,
                                    &format!("part {}", idx + 1),
                                );
                                let mut job = template_job.clone();
                                job.output_path = Some(part_out);
                                job.trim_start_ms = Some(seg_start);
                                job.trim_end_ms = Some(seg_end);
                                let r = crate::editor::run_edit_job_with_progress(
                                    job,
                                    Some(&cancel_flag),
                                    Some(&mut progress_cb),
                                )?;
                                created_paths.push(r.output_path);
                            }
                            let first_out = created_paths.first().cloned();
                            return Ok((
                                format!("Saved {} separate parts", created_paths.len()),
                                first_out,
                            ));
                        }

                        let final_out = default_edited_output_path(&input_path, "edited");
                        let res = crate::editor::splice_kept_segments_with_progress(
                            &input_path,
                            &kept_segments,
                            &template_job,
                            Some(final_out),
                            Some(&cancel_flag),
                            Some(&mut progress_cb),
                        )?;
                        if cancel_flag.load(Ordering::Relaxed) {
                            let _ = std::fs::remove_file(&res.output_path);
                            return Err("Edit canceled.".to_string());
                        }
                        let fname = res
                            .output_path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("edited.mp4");
                        Ok((format!("Saved copy: {fname}"), Some(res.output_path)))
                    },
                ));

                guard.completed_cleanly = true;
                match outcome {
                    Ok(Ok((msg, path))) => {
                        let _ = tx.send(UiAsyncMessage::EditorJobFinished {
                            message: msg,
                            reveal_path: path,
                        });
                    }
                    Ok(Err(err_msg)) => {
                        crate::dev_probe::record_error("EDITOR_EXPORT", &err_msg);
                        let _ = tx.send(UiAsyncMessage::EditorJobFinished {
                            message: err_msg,
                            reveal_path: None,
                        });
                    }
                    Err(_) => {
                        crate::dev_probe::record_error("EDITOR_EXPORT", "editor worker panicked");
                        let _ = tx.send(UiAsyncMessage::EditorJobFinished {
                            message: "Editor worker panicked unexpectedly.".to_string(),
                            reveal_path: None,
                        });
                    }
                }
                request_single_repaint(&ctx_clone);
            });
    }

    pub(crate) fn trigger_editor_export_stems(&mut self, ctx: &egui::Context) {
        let mut ed = match self.editor_state {
            Some(ref mut e) => e,
            None => return,
        };
        if ed.busy {
            return;
        }
        let Some(clip) = self.clips.iter().find(|c| c.id == ed.clip_id).cloned() else {
            self.show_toast("Source clip file was not found on disk.", None);
            return;
        };
        if !clip.file_path.exists() {
            self.show_toast("Source clip file does not exist on disk.", None);
            return;
        }
        if !clip.has_separate_stems {
            self.show_toast("This clip was recorded with a single audio track.", None);
            return;
        }

        let input_path = clip.file_path.clone();
        let bridge = self.bridge.clone();
        let tx = self.async_tx.clone();
        let ctx_clone = ctx.clone();

        ed.busy = true;
        ed.status_line = "Exporting separated audio tracks...".to_string();

        let _ = std::thread::Builder::new()
            .name("clotch-export-stems".to_string())
            .spawn(move || {
                let mut guard = EditorBusyResetGuard {
                    tx: tx.clone(),
                    ctx: ctx_clone.clone(),
                    completed_cleanly: false,
                };
                let res = bridge.export_separated_stems(&input_path, None);
                guard.completed_cleanly = true;
                match res {
                    Ok(stems_res) => {
                        let first_stem = stems_res.stems.first().map(|s| s.m4a_path.clone());
                        let _ = tx.send(UiAsyncMessage::EditorJobFinished {
                            message: format!(
                                "Exported {} audio stem files (.m4a)",
                                stems_res.stems.len()
                            ),
                            reveal_path: first_stem,
                        });
                    }
                    Err(e) => {
                        let _ = tx.send(UiAsyncMessage::EditorJobFinished {
                            message: format!("Stem export failed: {e}"),
                            reveal_path: None,
                        });
                    }
                }
                request_single_repaint(&ctx_clone);
            });
    }

    pub(crate) fn trigger_clip_discord_compress(&mut self, clip_id: u64, ctx: &egui::Context) {
        if self.compressing_clips.contains(&clip_id) {
            return;
        }
        let Some(clip) = self.clips.iter().find(|c| c.id == clip_id).cloned() else {
            return;
        };
        if !clip.file_path.exists() {
            self.show_toast("Clip file was not found on disk.", None);
            return;
        }

        self.compressing_clips.insert(clip_id);
        self.show_toast(
            format!("Compressing '{}' for Discord...", clip.display_title),
            None,
        );

        let path = clip.file_path;
        let bridge = self.bridge.clone();
        let tx = self.async_tx.clone();
        let ctx_clone = ctx.clone();

        let _ = std::thread::Builder::new()
            .name("clotch-discord-compress".to_string())
            .spawn(move || {
                match bridge.compress_for_discord_blocking(path, None) {
                    Ok(res) => {
                        let mb = res.output_bytes as f64 / (1024.0 * 1024.0);
                        let _ = tx.send(UiAsyncMessage::DiscordCompressFinished {
                            clip_id,
                            message: format!("Discord ready ({mb:.2} MB)"),
                            reveal_path: Some(res.output_path),
                        });
                    }
                    Err(e) => {
                        let _ = tx.send(UiAsyncMessage::DiscordCompressFinished {
                            clip_id,
                            message: format!("Discord compression failed: {e}"),
                            reveal_path: None,
                        });
                    }
                }
                request_single_repaint(&ctx_clone);
            });
    }

    // Pause idle desktop_always capture while Player/Editor is active; restore when returning to Clip Grid.
    pub(crate) fn sync_clip_viewer_recorder_state(&mut self) {
        let viewer_active = self.view == ViewTab::Editor && self.editor_state.is_some();
        if viewer_active != self.clip_viewer_pause_sent {
            self.clip_viewer_pause_sent = viewer_active;
            crate::dev_probe::record_action(
                "ui.viewer_recorder_pause",
                if viewer_active { "paused_for_viewer" } else { "resumed" },
            );
            self.bridge.set_clip_viewer_active(viewer_active);
        }
    }

}

impl eframe::App for ClotchGuiApp {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.shutdown_for_exit();
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let (close_requested, alt_f4) = ctx.input(|i| {
            (
                i.viewport().close_requested(),
                i.modifiers.alt && i.key_pressed(Key::F4),
            )
        });
        if alt_f4 {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if close_requested || alt_f4 {
            self.shutdown_for_exit();
            return;
        }
        self.process_async_messages(ctx);

        let is_minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        if is_minimized {
            if !self.was_minimized {
                self.was_minimized = true;
                self.minimized_since = Some(Instant::now());
                crate::dev_probe::record_action("ui.window", "minimized");
                if let Some(ref mut ed) = self.editor_state {
                    ed.is_playing = false;
                    ed.last_play_tick = None;
                    if let Some(ref tx) = ed.preview_worker_tx {
                        let _ = tx.send(PreviewWorkerCmd::SetPlayState {
                            is_playing: false,
                            position_ms: None,
                        });
                    }
                }
            } else if self
                .minimized_since
                .is_some_and(|since| since.elapsed() > Duration::from_secs(60))
                && !self.thumb_cache.map.is_empty()
            {
                self.thumb_cache.clear();
                trim_process_working_set();
            }
            crate::dev_probe::update_gui_metrics(
                view_label(self.view),
                "minimized_trimmed",
                self.thumb_cache.memory_bytes(),
                self.cached_thumb_disk_bytes,
                crate::editor::current_decoded_frame_cache_bytes(),
                false,
            );
            self.sync_clip_viewer_recorder_state();
            return;
        }
        if self.was_minimized {
            crate::dev_probe::record_action("ui.window", "restored");
        }
        self.was_minimized = false;
        self.minimized_since = None;
        fonts::ensure_fonts_installed_on_show(ctx);

        let effective_dark = self.resolve_effective_dark(ctx);
        if self.last_effective_dark != Some(effective_dark) {
            self.apply_theme(ctx, effective_dark);
        }

        self.handle_keybind_recording(ctx);
        self.handle_global_navigation_shortcuts(ctx);
        let idle_policy_state = if self.was_minimized {
            "minimized_trimmed"
        } else if self.is_recording_active {
            "recording_active"
        } else if self.view == ViewTab::Editor {
            "editor_active"
        } else {
            "idle_foreground"
        };
        if crate::recorder::diag::maybe_log_diag(
            self.thumb_cache.memory_bytes(),
            self.cached_thumb_disk_bytes,
            crate::editor::current_decoded_frame_cache_bytes(),
            idle_policy_state,
        )
        .is_some()
        {
            if self.last_thumb_disk_scan.elapsed() >= Duration::from_secs(120) {
                self.last_thumb_disk_scan = Instant::now();
                if self.view == ViewTab::Settings {
                    self.spawn_background_settings_refresh(ctx);
                } else {
                    self.settings_needs_refresh = true;
                }
            }
        }
        if crate::dev_probe::is_enabled() {
            static LAST_ED_PLAYING: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            let cur_playing = self.editor_state.as_ref().is_some_and(|e| e.is_playing);
            let prev_playing = LAST_ED_PLAYING.swap(cur_playing, std::sync::atomic::Ordering::Relaxed);
            if cur_playing != prev_playing {
                crate::dev_probe::record_action(
                    "ui.editor_playback",
                    if cur_playing { "playing" } else { "paused" },
                );
            }
            crate::dev_probe::update_gui_metrics(
                view_label(self.view),
                idle_policy_state,
                self.thumb_cache.memory_bytes(),
                self.cached_thumb_disk_bytes,
                crate::editor::current_decoded_frame_cache_bytes(),
                cur_playing,
            );
            let (clicked_pos, key_pressed) = ctx.input(|i| {
                let click = if i.pointer.primary_released() {
                    i.pointer.interact_pos().map(|p| ("LClick", p.x as i32, p.y as i32))
                } else if i.pointer.secondary_released() {
                    i.pointer.interact_pos().map(|p| ("RClick", p.x as i32, p.y as i32))
                } else {
                    None
                };
                let key = i.events.iter().find_map(|ev| match ev {
                    egui::Event::Key {
                        key,
                        pressed: true,
                        repeat: false,
                        ..
                    } => Some(format!("{key:?}")),
                    _ => None,
                });
                (click, key)
            });
            if let Some((btn, x, y)) = clicked_pos {
                crate::dev_probe::record_action(
                    "ui.click",
                    &format!("{btn} at ({x},{y}) tab={:?}", self.view),
                );
            }
            if let Some(k) = key_pressed {
                crate::dev_probe::record_action(
                    "ui.key",
                    &format!("{k} tab={:?}", self.view),
                );
            }
        }
        let c = self.colors(ctx);

        // Phones and small foldables have no room for a 176px rail beside the
        // content, so navigation moves to a bar along the bottom instead. The
        // wide layout is unchanged.
        let narrow = ctx.screen_rect().width() < NARROW_BREAKPOINT;
        if self.view != ViewTab::Editor {
            if narrow {
                egui::TopBottomPanel::bottom("clotch_bottom_nav")
                    // Phones with gesture navigation reserve a strip at the
                    // bottom; the bar sits above it instead of under it.
                    .exact_height(56.0 + self.bottom_inset)
                    .frame(
                        egui::Frame::none()
                            .fill(c.bg)
                            .stroke(Stroke::new(1.0_f32, c.border))
                            .inner_margin(Margin::symmetric(0, 0)),
                    )
                    .show(ctx, |ui| {
                        self.render_bottom_nav(ui, ctx, c);
                    });
            } else {
                egui::SidePanel::left("clotch_left_sidebar")
                    .exact_width(176.0)
                    .resizable(false)
                    .frame(
                        egui::Frame::none()
                            .fill(c.bg)
                            .stroke(Stroke::new(1.0_f32, c.border))
                            .inner_margin(Margin::symmetric(0, 0)),
                    )
                    .show(ctx, |ui| {
                        self.render_right_sidebar(ui, ctx, c);
                    });
            }
        }

        // Logged once per orientation change rather than every frame, which
        // would flood logcat at 60 fps.
        #[cfg(all(target_os = "android", debug_assertions))]
        {
            use std::sync::atomic::{AtomicI32, Ordering};
            static LAST_W: AtomicI32 = AtomicI32::new(-1);
            let w = ctx.screen_rect().width() as i32;
            if LAST_W.swap(w, Ordering::Relaxed) != w {
                eprintln!(
                    "[CLOTCH] viewport: screen_rect={:?} ppp={} narrow={}",
                    ctx.screen_rect(),
                    ctx.pixels_per_point(),
                    narrow
                );
            }
        }
        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(c.bg)
                    .inner_margin(if narrow {
                        // A phone has ~360dp of usable width; the desktop gutter
                        // would eat a sixth of it. The extra top margin keeps
                        // the first row clear of the status bar, which the app
                        // draws underneath.
                        Margin {
                            left: 14,
                            right: 14,
                            top: 12 + self.top_inset as i8,
                            bottom: 12,
                        }
                    } else {
                        Margin {
                            left: 28,
                            right: 28,
                            top: 22,
                            bottom: 18,
                        }
                    }),
            )
            .show(ctx, |ui| {
                // The only update channel is the Microsoft Store, which does not
                // exist on Android; the banner would offer an action that cannot
                // work.
                if cfg!(not(target_os = "android"))
                    && self.view != ViewTab::Editor
                    && !self.store_update_dismissed
                {
                    if let Some(upd) = self.store_update.clone() {
                        let mut open_store = false;
                        let mut dismiss_banner = false;
                        egui::Frame::none()
                            .fill(c.surface)
                            .stroke(Stroke::new(1.0_f32, c.border_strong))
                            .rounding(CornerRadius::same(6))
                            .inner_margin(Margin::symmetric(12, 8))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    let msg = match upd.latest_version {
                                        Some(ref ver) if !ver.is_empty() => {
                                            format!("Clotch v{ver} is available on Microsoft Store")
                                        }
                                        _ => "A Clotch update is available on Microsoft Store"
                                            .to_string(),
                                    };
                                    ui.label(RichText::new(msg).size(12.5).color(c.text));
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        ui.spacing_mut().item_spacing.x = 10.0;
                                        if text_action_link(ui, "Later", c.text_3, c.text).clicked() {
                                            dismiss_banner = true;
                                        }
                                        if draw_primary_button(ui, "Update", true, c).clicked() {
                                            open_store = true;
                                        }
                                    });
                                });
                            });
                        ui.add_space(12.0);
                        if open_store {
                            crate::core::config::open_microsoft_store_update(&upd.store_uri);
                        }
                        if dismiss_banner {
                            self.store_update_dismissed = true;
                        }
                    }
                }
                match self.view {
                    ViewTab::Clips => self.render_clips_view(ui, ctx, c),
                    ViewTab::Stats => self.render_stats_view(ui, ctx, c),
                    ViewTab::Editor => self.render_editor_view(ui, ctx, c),
                    ViewTab::Settings => self.render_settings_view(ui, ctx, c),
                }
            });

        let mut clear_toast = false;
        let mut reveal_target: Option<PathBuf> = None;
        if let Some((ref msg, ref opt_path, ts)) = self.toast {
            let max_dur = if opt_path.is_some() {
                Duration::from_secs(6)
            } else {
                Duration::from_millis(2800)
            };
            if ts.elapsed() < max_dur {
                egui::Area::new(Id::new("clotch_toast_area"))
                    .anchor(egui::Align2::LEFT_BOTTOM, Vec2::new(28.0, -24.0))
                    .show(ctx, |ui| {
                        egui::Frame::none()
                            .fill(c.surface)
                            .stroke(Stroke::new(1.0_f32, c.border_strong))
                            .rounding(CornerRadius::same(6))
                            .inner_margin(Margin::symmetric(14, 10))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 12.0;
                                    ui.label(RichText::new(msg).size(12.5).color(c.text));
                                    if let Some(ref p) = opt_path {
                                        if text_action_link(ui, "Show in folder", c.accent, c.text)
                                            .clicked()
                                        {
                                            reveal_target = Some(p.clone());
                                            clear_toast = true;
                                        }
                                    }
                                });
                            });
                    });
                let rem = max_dur
                    .saturating_sub(ts.elapsed())
                    .max(Duration::from_millis(50));
                let predicted = predicted_frame_dt(ctx);
                ctx.request_repaint_after(rem.saturating_add(predicted));
            } else {
                clear_toast = true;
            }
        }
        if let Some(p) = reveal_target {
            self.spawn_open_in_explorer(p, ctx);
        }
        if clear_toast {
            self.toast = None;
        }
        self.sync_clip_viewer_recorder_state();
    }
}

fn trim_process_working_set() {
    crate::editor::clear_demux_clip_cache();
    #[cfg(windows)]
    unsafe {
        extern "system" {
            fn GetCurrentProcess() -> isize;
            fn SetProcessWorkingSetSize(
                hProcess: isize,
                dwMinimumWorkingSetSize: usize,
                dwMaximumWorkingSetSize: usize,
            ) -> i32;
        }
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

pub(crate) fn open_file_in_default_player(path: &Path) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", &path.to_string_lossy()])
            .creation_flags(0x08000000)
            .spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = path;
    }
}

pub(crate) fn reveal_file_in_explorer(path: &Path) {
    let target = path.to_path_buf();
    let _ = std::thread::Builder::new()
        .name("clotch-open-explorer".to_string())
        .spawn(move || {
            let _ = crate::core::shell::open_path_in_explorer(&target);
        });
}

fn load_clotch_window_icon() -> Option<egui::IconData> {
    let bytes = include_bytes!("../../clotch.ico");
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (width, height) = img.dimensions();
    Some(egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    })
}

pub fn run_gui(bridge: UiBridge, event_rx: broadcast::Receiver<Event>) -> Result<(), String> {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Clotch")
        .with_inner_size([1120.0, 760.0])
        .with_min_inner_size([520.0, 480.0]);
    if let Some(icon) = load_clotch_window_icon() {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "Clotch",
        options,
        Box::new(move |cc| Ok(Box::new(ClotchGuiApp::new(cc, bridge, event_rx)))),
    )
    .map_err(|e| format!("Failed to start Clotch GUI: {e}"))
}


#[cfg(test)]
mod nav_tests {
    use super::{NavigationHistory, ViewTab, APP_SHORTCUT_REGISTRY};

    #[test]
    fn test_navigation_stack_modal_back_forward_and_settings_round_trip() {
        let mut nav = NavigationHistory::new(ViewTab::Clips);
        assert_eq!(nav.current, ViewTab::Clips);
        assert!(!nav.can_go_back());

        assert!(nav.handle_escape(true));
        assert_eq!(nav.current, ViewTab::Clips);

        nav.navigate_to(ViewTab::Settings);
        assert_eq!(nav.current, ViewTab::Settings);
        assert!(nav.can_go_back());

        assert!(nav.handle_escape(false));
        assert_eq!(nav.current, ViewTab::Clips);
        assert!(nav.can_go_forward());

        assert_eq!(nav.go_forward(), Some(ViewTab::Settings));
        assert_eq!(nav.current, ViewTab::Settings);

        nav.navigate_to(ViewTab::Editor);
        assert_eq!(nav.current, ViewTab::Editor);
        assert_eq!(nav.go_back(), Some(ViewTab::Settings));
        assert_eq!(nav.go_back(), Some(ViewTab::Clips));
        assert_eq!(nav.go_back(), None);

        assert!(APP_SHORTCUT_REGISTRY.iter().any(|s| s.keys_label == "Esc"));
        assert!(APP_SHORTCUT_REGISTRY.iter().any(|s| s.keys_label == "Alt+Left"));
        assert!(APP_SHORTCUT_REGISTRY.iter().any(|s| s.keys_label == "Alt+Right"));
        assert!(APP_SHORTCUT_REGISTRY.iter().any(|s| s.keys_label == "Ctrl+,"));
        assert!(APP_SHORTCUT_REGISTRY.iter().any(|s| s.keys_label == "Ctrl+F"));
        assert!(APP_SHORTCUT_REGISTRY.iter().any(|s| s.keys_label == "Delete"));
        assert!(APP_SHORTCUT_REGISTRY.iter().any(|s| s.keys_label == "F5"));
    }
}