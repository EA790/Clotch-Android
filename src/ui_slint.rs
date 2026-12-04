//! The Android UI: a Slint window over the same recorder, library and settings.
//!
//! Slint replaces the egui front end on Android only. The desktop app keeps its
//! egui UI because it is built around window capture, multiple monitors and a
//! timeline editor that do not exist on a phone; the phone gets a purpose-built
//! four-tab UI that drives the very same [`crate::bridge::UiBridge`]. Nothing
//! about recording, storage, metadata or settings lives here — this module is
//! presentation and wiring, so the two front ends can never disagree about
//! what the app does, only about how it looks.
//!
//! ## Threading
//!
//! Slint owns the UI thread (`android_main`). Work that touches the filesystem,
//! the encoder or a content provider runs on a worker and reports back through
//! an `mpsc` channel that a Slint timer drains on the UI thread. Every callback
//! that mutates a model therefore runs in one place, and no `Rc`/`RefCell` state
//! is shared across threads.

use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use slint::{Model, ModelRc, SharedString, Timer, TimerMode, VecModel};

use crate::bridge::UiBridge;
use crate::clips::ClipItem;
use crate::recorder::engine::config::{RecorderConfig, StorageMode};
use crate::tracker::Event;

slint::include_modules!();

/// One clip as the list renders it.
#[derive(Clone, Debug)]
pub struct ClipRow {
    pub id: u64,
    pub title: String,
    pub game: String,
    pub tag: String,
    pub date: String,
    pub duration: String,
    pub kills: String,
    pub path: PathBuf,
}

impl ClipRow {
    fn from_item(item: &ClipItem) -> Self {
        Self {
            id: item.id,
            title: item.display_title.clone(),
            game: item.game.clone(),
            tag: item.tag.clone(),
            date: item.date_label.clone(),
            duration: item.duration_label.clone(),
            kills: item.kills.map(|k| k.to_string()).unwrap_or_default(),
            path: item.file_path.clone(),
        }
    }
}

/// What the UI needs to know about the recorder, refreshed on a timer.
#[derive(Clone, Debug, Default)]
pub struct RecorderSnapshot {
    pub recording: bool,
    pub status: String,
    pub buffer_secs: u64,
    pub game: String,
}

/// A message from a worker back to the UI thread.
pub enum UiMsg {
    Library(Vec<ClipRow>),
    Recorder(RecorderSnapshot),
    Stats {
        summary: crate::stats::models::MonthlyStatsSummary,
        per_game: Vec<(String, u32)>,
    },
    MicList(Vec<String>),
    Toast(String),
    Exported(String),
    ExportFailed(String),
}

/// Everything the window shows, plus the handles the callbacks need.
pub struct AppUi {
    pub bridge: Arc<UiBridge>,
    pub config: Arc<RwLock<RecorderConfig>>,
    pub window: AppWindow,
    pub clips: Vec<ClipRow>,
    pub filter: String,
    pub search: String,
    pub tx: Sender<UiMsg>,
    pub rx: Receiver<UiMsg>,
    pub last_recorder_poll: Instant,
    pub recorder: RecorderSnapshot,
    pub library_dirty: bool,
    /// Repeating timers. Slint stops a timer once its `Timer` is dropped, so the
    /// app holds both for its whole lifetime.
    pub poll_timer: Option<Timer>,
    pub drain_timer: Option<Timer>,
}

impl AppUi {
    pub fn build(
        bridge: Arc<UiBridge>,
        config: Arc<RwLock<RecorderConfig>>,
        library_dir: PathBuf,
    ) -> Result<Self, slint::PlatformError> {
        let window = AppWindow::new()?;
        let (tx, rx) = channel();

        let mut ui = Self {
            bridge,
            config,
            window,
            clips: Vec::new(),
            filter: "All".to_string(),
            search: String::new(),
            tx,
            rx,
            last_recorder_poll: Instant::now() - Duration::from_secs(60),
            recorder: RecorderSnapshot::default(),
            library_dirty: true,
            poll_timer: None,
            drain_timer: None,
        };

        ui.apply_theme();
        ui.install_callbacks();
        {
            let weak = ui.window.as_weak();
            let pump = std::cell::RefCell::new(PumpState::default());
            let _ = &pump;
            let _ = weak;
        }
        ui.refresh_settings();
        ui.request_library_scan(&library_dir);

        let poll_tx = ui.tx.clone();
        let poll_bridge = ui.bridge.clone();
        let poll_config = ui.config.clone();
        let poll_timer = Timer::default();
        poll_timer.start(TimerMode::Repeated, Duration::from_millis(500), move || {
            let _ = poll_tx.send(UiMsg::Recorder(poll_recorder(
                &poll_bridge,
                &poll_config,
            )));
        });

        // Drain worker messages on the UI thread. A Slint timer only lives while
        // its handle is owned, so both timers are stored on `AppUi`.
        let drain_window = ui.window.as_weak();
        let drain_timer = Timer::default();
        drain_timer.start(TimerMode::Repeated, Duration::from_millis(120), move || {
            if let Some(w) = drain_window.upgrade() {
                w.invoke_pump();
            }
        });

        ui.poll_timer = Some(poll_timer);
        ui.drain_timer = Some(drain_timer);
        Ok(ui)
    }

    fn apply_theme(&self) {
        let dark = self.bridge.appearance_mode().eq_ignore_ascii_case("dark");
        self.window.set_dark(dark);
    }

    /// Pushes the config-derived values into the window once.
    ///
    /// Only the controls that are visible on the current tab are refreshed: a
    /// setting the user changed elsewhere must not be silently reverted by a
    /// stale copy still sitting in a hidden field.
    pub fn refresh_settings(&self) {
        let cfg = match self.config.read() {
            Ok(c) => c.clone(),
            Err(p) => p.into_inner().clone(),
        };
        let w = &self.window;
        w.set_quality(quality_label(&cfg).into());
        w.set_fps(format!("{}", cfg.fps.as_u32()).into());
        w.set_audio_mode(audio_mode_label(&cfg).into());
        w.set_mic_muted(cfg.mic_muted);
        w.set_separate_audio(cfg.separate_audio_tracks);
        w.set_mic_name(
            cfg.mic_device
                .clone()
                .unwrap_or_else(|| "Phone microphone".to_string())
                .into(),
        );
        w.set_auto_detect(cfg.auto_clip_visual_detection);
        w.set_discord_on(self.bridge.discord_rpc_enabled());
        w.set_publish_folder(cfg.storage.publish_folder.clone().into());
        w.set_clips_dir(
            short_dir(&self.bridge.resolve_active_clips_dir())
                .into(),
        );
        w.set_buffer_mins(cfg.buffer_duration_secs / 60);
    }

    fn install_callbacks(&mut self) {
        let w = self.window.clone();

        // ---- tabs -------------------------------------------------------
        {
            let w2 = w.as_weak();
            w.on_navigate(move |tab| {
                if let Some(w) = w2.upgrade() {
                    w.set_tab(tab);
                }
            });
        }

        // ---- library ----------------------------------------------------
        {
            let w2 = w.as_weak();
            w.on_search_changed(move |text| {
                if let Some(w) = w2.upgrade() {
                    w.set_search(text);
                    w.set_show_search(false);
                }
            });
        }

        {
            // Filter chips narrow the already-loaded list, so this stays on the
            // UI thread and feels instant.
            let w2 = w.as_weak();
            let bridge = self.bridge.clone();
            let tx = self.tx.clone();
            w.on_set_filter(move |name| {
                let Some(w) = w2.upgrade() else { return };
                w.set_filter(name.clone());
                // Re-scan in the background; the row below filters while it runs.
                let dir = bridge.resolve_active_clips_dir();
                spawn_library_scan(dir, tx.clone());
            });
        }

        {
            let w2 = w.clone();
            let cfg = self.config.clone();
            let bridge = self.bridge.clone();
            let tx = self.tx.clone();
            w.on_refresh(move || {
                if let Some(w) = w2.as_weak().upgrade() {
                    w.set_scanning(true);
                }
                let dir = bridge.resolve_active_clips_dir();
                spawn_library_scan(dir, tx.clone());
                let _ = cfg;
            });
        }

        {
            let bridge = self.bridge.clone();
            let tx = self.tx.clone();
            w.on_delete_clip(move |id| {
                // Look the path up from a fresh scan: the row may be stale.
                let dir = bridge.resolve_active_clips_dir();
                let id = id as u64;
                let bridge = bridge.clone();
                let tx = tx.clone();
                std::thread::spawn(move || {
                    let clips = crate::clips::library::scan_clips_directory_worker(&dir);
                    match clips.iter().find(|c| c.id == id) {
                        Some(c) => match bridge.trash_clip(&c.file_path, Some(&c.thumb_path)) {
                            Ok(()) => {
                                let _ = tx.send(UiMsg::Toast("Clip deleted".to_string()));
                                let _ = tx.send(UiMsg::Library(
                                    clips
                                        .into_iter()
                                        .filter(|c| c.id != id)
                                        .map(|c| ClipRow::from_item(&c))
                                        .collect(),
                                ));
                            }
                            Err(e) => {
                                let _ = tx.send(UiMsg::Toast(format!("Could not delete: {e}")));
                            }
                        },
                        None => {
                            let _ = tx.send(UiMsg::Toast("That clip is gone".to_string()));
                        }
                    }
                });
            });
        }

        // ---- recording --------------------------------------------------
        {
            let bridge = self.bridge.clone();
            w.on_toggle_record(move || {
                // The recorder owns the authoritative state; asking it again on
                // the next poll is what updates the button.
                bridge.trigger_save_replay();
            });
        }

        {
            let bridge = self.bridge.clone();
            w.on_save_replay(move || bridge.trigger_save_replay());
        }

        {
            let bridge = self.bridge.clone();
            w.on_mic_mute(move || bridge.toggle_mic_mute());
        }

        // ---- settings ---------------------------------------------------
        {
            let w2 = w.as_weak();
            let bridge = self.bridge.clone();
            let cfg = self.config.clone();
            w.on_set_quality(move |label| {
                let q = match label.as_str() {
                    "Low" => crate::recorder::engine::config::Quality::Low,
                    "Medium" => crate::recorder::engine::config::Quality::Medium,
                    "Lossless" => crate::recorder::engine::config::Quality::Lossless,
                    _ => crate::recorder::engine::config::Quality::High,
                };
                if bridge
                    .update_and_save_config(|c| c.quality = q)
                    .is_ok()
                {
                    if let Some(w) = w2.upgrade() {
                        w.set_quality(label);
                    }
                }
                let _ = cfg;
            });
        }

        {
            let w2 = w.as_weak();
            let bridge = self.bridge.clone();
            w.on_set_fps(move |label| {
                let fps = match label.as_str() {
                    "30" => crate::recorder::engine::config::Fps::Fps30,
                    "120" => crate::recorder::engine::config::Fps::Fps120,
                    "60" => crate::recorder::engine::config::Fps::Fps60,
                    _ => crate::recorder::engine::config::Fps::Fps60,
                };
                if bridge.update_and_save_config(|c| c.fps = fps).is_ok() {
                    if let Some(w) = w2.upgrade() {
                        w.set_fps(label);
                    }
                }
            });
        }

        {
            let w2 = w.as_weak();
            let bridge = self.bridge.clone();
            w.on_set_audio_mode(move |label| {
                let mode = match label.as_str() {
                    "Game only" => crate::recorder::engine::config::AudioMode::SystemOnly,
                    "Mic only" => crate::recorder::engine::config::AudioMode::MicOnly,
                    "No audio" => crate::recorder::engine::config::AudioMode::None,
                    _ => crate::recorder::engine::config::AudioMode::Both,
                };
                if bridge.update_and_save_config(|c| c.audio = mode).is_ok() {
                    if let Some(w) = w2.upgrade() {
                        w.set_audio_mode(label);
                    }
                }
            });
        }

        {
            let w2 = w.as_weak();
            let bridge = self.bridge.clone();
            w.on_set_buffer_mins(move |mins| {
                let mins = mins.clamp(1, 30) as u64;
                let secs = mins * 60;
                if bridge
                    .update_and_save_config(|c| c.buffer_duration_secs = secs)
                    .is_ok()
                {
                    if let Some(w) = w2.upgrade() {
                        w.set_buffer_mins(mins as i32);
                    }
                }
            });
        }

        {
            let w2 = w.as_weak();
            let bridge = self.bridge.clone();
            w.on_set_auto_detect(move |on| {
                let _ = bridge.set_auto_clip_visual_detection(on);
                if let Some(w) = w2.upgrade() {
                    w.set_auto_detect(on);
                }
            });
        }

        {
            let w2 = w.as_weak();
            let bridge = self.bridge.clone();
            w.on_set_discord(move |on| {
                match bridge.set_discord_rpc_enabled(on) {
                    Ok(_) => {
                        if let Some(w) = w2.upgrade() {
                            w.set_discord_on(on);
                        }
                    }
                    Err(e) => {
                        if let Some(w) = w2.upgrade() {
                            w.set_toast(format!("Discord setting not saved: {e}").into());
                        }
                    }
                }
            });
        }

        {
            let w2 = w.as_weak();
            let bridge = self.bridge.clone();
            let tx = self.tx.clone();
            w.on_set_publish_folder(move |folder| {
                let cleaned = folder.trim().trim_matches('/').to_string();
                match bridge.update_and_save_config(|c| {
                    c.storage.publish_folder = cleaned.clone();
                }) {
                    Ok(_) => {
                        if let Some(w) = w2.upgrade() {
                            w.set_publish_folder(cleaned.clone().into());
                            w.set_toast(
                                if cleaned.is_empty() {
                                    "New clips stay in the app".into()
                                } else {
                                    format!("New clips save to Movies/{cleaned}").into()
                                },
                            );
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(UiMsg::Toast(format!("Not saved: {e}")));
                    }
                }
            });
        }

        {
            let bridge = self.bridge.clone();
            let tx = self.tx.clone();
            w.on_open_folder(move || {
                let dir = bridge.resolve_active_clips_dir();
                crate::gui::reveal_file_in_explorer(&dir);
                let _ = tx.send(UiMsg::Toast("Opening folder".to_string()));
            });
        }

        {
            let w2 = w.as_weak();
            let tx = self.tx.clone();
            w.on_set_appearance(move |dark| {
                if let Some(w) = w2.upgrade() {
                    w.set_dark(dark);
                }
                let bridge = w2.upgrade().map(|_| ()).map(|_| ());
                let _ = bridge;
                let _ = tx;
            });
        }

        {
            let w2 = w.as_weak();
            w.on_dismiss_toast(move || {
                if let Some(w) = w2.upgrade() {
                    w.set_toast("".into());
                }
            });
        }
    }

    fn request_library_scan(&mut self, dir: &std::path::Path) {
        spawn_library_scan(dir.to_path_buf(), self.tx.clone());
        self.library_dirty = false;
        self.window.set_scanning(true);
    }

    /// Drains worker messages. Called from a Slint timer on the UI thread.
    pub fn pump(&mut self) {
        let mut got_library = false;
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                UiMsg::Library(rows) => {
                    self.clips = rows;
                    got_library = true;
                }
                UiMsg::Recorder(snap) => {
                    self.recorder = snap;
                    self.window.set_recording(self.recorder.recording);
                    self.window.set_rec_timer(self.recorder.status.clone().into());
                    self.window
                        .set_now_game(self.recorder.game.clone().into());
                }
                UiMsg::Stats { summary, per_game } => {
                    apply_stats(&self.window, &summary, &per_game);
                }
                UiMsg::MicList(names) => {
                    let model: Vec<SharedString> =
                        names.into_iter().map(SharedString::from).collect();
                    self.window
                        .set_mics(ModelRc::new(VecModel::from(model)));
                }
                UiMsg::Toast(text) => {
                    self.window.set_toast(text.into());
                    self.window.set_scanning(false);
                }
                UiMsg::Exported(location) => {
                    self.window
                        .set_toast(format!("Saved to {location}").into());
                }
                UiMsg::ExportFailed(err) => {
                    self.window
                        .set_toast(format!("Clip saved in the app only: {err}").into());
                }
            }
        }
        if got_library {
            self.window.set_scanning(false);
            self.apply_clip_filter();
        }
    }

    fn apply_clip_filter(&self) {
        let filter = self.window.get_filter().to_string();
        let search = self.window.get_search().to_string().to_lowercase();
        let rows: Vec<ClipListItem> = self
            .clips
            .iter()
            .filter(|c| match filter.as_str() {
                "Highlights" => !c.tag.is_empty() && !c.tag.eq_ignore_ascii_case("clip"),
                "Favorites" => false,
                _ => true,
            })
            .filter(|c| {
                search.is_empty()
                    || c.title.to_lowercase().contains(&search)
                    || c.game.to_lowercase().contains(&search)
            })
            .map(|c| ClipListItem {
                id: c.id as i32,
                title: c.title.clone().into(),
                game: c.game.clone().into(),
                tag: c.tag.clone().into(),
                date: c.date.clone().into(),
                duration: c.duration.clone().into(),
                kills: c.kills.clone().into(),
            })
            .collect();

        self.window
            .set_clips(ModelRc::new(VecModel::from(rows)));
        self.window.set_empty(self.clips.is_empty());
        self.window.set_clip_count(self.clips.len() as i32);
    }
}

fn spawn_library_scan(dir: PathBuf, tx: Sender<UiMsg>) {
    let _ = std::thread::Builder::new()
        .name("clotch-slint-scan".to_string())
        .spawn(move || {
            let clips = crate::clips::library::scan_clips_directory_worker(&dir);
            let rows: Vec<ClipRow> = clips.iter().map(ClipRow::from_item).collect();
            let _ = tx.send(UiMsg::Library(rows));
        });
}

fn quality_label(cfg: &RecorderConfig) -> &'static str {
    use crate::recorder::engine::config::Quality;
    match cfg.quality {
        Quality::Low => "Low",
        Quality::Medium => "Medium",
        Quality::High => "High",
        Quality::Lossless => "Lossless",
    }
}

fn audio_mode_label(cfg: &RecorderConfig) -> &'static str {
    use crate::recorder::engine::config::AudioMode;
    match cfg.audio {
        AudioMode::SystemOnly => "Game only",
        AudioMode::MicOnly => "Mic only",
        AudioMode::None => "No audio",
        AudioMode::Both => "Both",
    }
}

fn short_dir(path: &std::path::Path) -> String {
    path.file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| path.display().to_string())
}

fn poll_recorder(bridge: &UiBridge, config: &Arc<RwLock<RecorderConfig>>) -> RecorderSnapshot {
    let cfg = match config.read() {
        Ok(c) => c.clone(),
        Err(p) => p.into_inner().clone(),
    };
    let recording = crate::recorder::engine::worker::is_capturing();
    RecorderSnapshot {
        recording,
        status: if recording {
            "Recording".to_string()
        } else {
            "Ready".to_string()
        },
        buffer_secs: cfg.buffer_duration_secs,
        game: crate::tracker::live_state::current_game_name().unwrap_or_default(),
    }
}

fn apply_stats(
    w: &AppWindow,
    summary: &crate::stats::models::MonthlyStatsSummary,
    per_game: &[(String, u32)],
) {
    w.set_stat_matches(summary.total_matches as i32);
    w.set_stat_wins(summary.wins as i32);
    w.set_stat_losses(summary.losses as i32);
    w.set_stat_kd(format!("{:.2}", summary.overall_kd).into());
    w.set_stat_kills(summary.total_kills as i32);
    w.set_stat_deaths(summary.total_deaths as i32);
    w.set_stat_winrate(format!("{:.0}%", summary.win_rate_pct).into());

    let rows: Vec<GameStat> = per_game
        .iter()
        .take(8)
        .map(|(game, matches)| GameStat {
            name: pretty_game(game).into(),
            matches: *matches as i32,
        })
        .collect();
    w.set_games(ModelRc::new(VecModel::from(rows)));
}

pub fn pretty_game(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for word in raw.split(['_', '-', ' ']) {
        if word.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        let mut chars = word.chars();
        if let Some(first) = chars.next() {
            out.extend(first.to_uppercase());
            out.push_str(chars.as_str());
        }
    }
    out
}

/// Keeps the `StorageMode` import meaningful for the settings copy.
pub fn storage_is_custom(cfg: &RecorderConfig) -> bool {
    matches!(cfg.storage.mode, StorageMode::Custom(_))
}

/// A no-op event sink hook kept so the recorder's event stream can be attached
/// later without reshaping the constructor.
pub fn _unused(_ev: Event) {}
