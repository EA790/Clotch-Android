//! The Android UI: a Slint window over the same recorder, library and settings.
//!
//! Slint replaces the egui front end on Android only. The desktop app keeps its
//! egui UI because it is built around window capture, multiple monitors and a
//! timeline editor that do not exist on a phone; the phone gets a purpose-built
//! three-tab UI that drives the very same [`crate::bridge::UiBridge`]. Nothing
//! about recording, storage, metadata or settings lives here — this module is
//! presentation and wiring, so the two front ends can never disagree about
//! what the app does, only about how it looks.
//!
//! ## Threading
//!
//! Slint owns the UI thread. Work that touches the filesystem, the encoder or a
//! content provider runs on a worker and reports back through a channel that a
//! Slint timer drains on the UI thread. Every mutation of the view model happens
//! in one of three places, all on the UI thread: a Slint callback, the drain
//! timer, or the opening refresh. That is why [`Shared`] needs no locks.
//!
//! ## Why the state is shared rather than owned
//!
//! Slint callbacks are `Fn + 'static`, so they cannot borrow the app. The model
//! therefore lives behind `Rc<RefCell<..>>`, and each callback upgrades a
//! `Weak` so the window does not leak if the app is torn down while a timer is
//! still queued.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use slint::{Model, ModelRc, SharedString, Timer, TimerMode, VecModel};

use crate::bridge::UiBridge;
use crate::clips::ClipItem;
use crate::recorder::engine::config::{AudioMode, Fps, Quality, RecorderConfig, StorageMode};
use crate::tracker::Event;

slint::include_modules!();

/// Everything the window shows, plus the handles the callbacks need.
///
/// All fields are UI-thread-only. Workers never receive this struct; they send
/// [`UiMsg`] instead.
pub struct AppState {
    pub window: AppWindow,
    pub bridge: Arc<UiBridge>,
    pub config: Arc<RwLock<RecorderConfig>>,
    pub clips: Vec<ClipRow>,
    /// Ids the user asked to see only in a filtered view, kept so switching
    /// filters does not need a re-scan.
    pub recorder: RecorderSnapshot,
    /// Clips confirmed for deletion, cleared when the list refreshes.
    pub confirm_delete: Option<u64>,
    /// Set when capture starts, so the header can count up rather than show a
    /// frozen "recording" label.
    pub recording_since: Option<Instant>,
    /// The last `recorder.status` seen, including a stop with no body.
    pub last_status: RecorderSnapshot,
}

pub struct AppUi {
    state: Rc<RefCell<AppState>>,
    tx: Sender<UiMsg>,
    rx: Rc<RefCell<Receiver<UiMsg>>>,
    /// Repeating timers. Slint stops a timer once its `Timer` is dropped, so the
    /// app holds both for its whole lifetime.
    _poll_timer: Timer,
    _drain_timer: Timer,
    _event_task: Option<tokio::task::JoinHandle<()>>,
}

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
    pub favorite: bool,
    pub path: PathBuf,
    pub thumb_path: PathBuf,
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
            favorite: item.favorite,
            path: item.file_path.clone(),
            thumb_path: item.thumb_path.clone(),
        }
    }
}

/// What the UI needs to know about the recorder, refreshed on a timer.
///
/// Android capture is a pull, not a stream: the encoder writes MP4 directly and
/// only announces itself through `recorder.status` events, which can fire before
/// the UI is listening. The poll therefore tracks the *last status seen* rather
/// than asking the engine, and resets it when the event reader reports a stop.
#[derive(Clone, Debug, Default)]
pub struct RecorderSnapshot {
    pub recording: bool,
    pub status: String,
    pub game: String,
    pub clips_saved: u32,
    pub buffer_secs: u64,
}

/// A message from a worker or the event reader back to the UI thread.
pub enum UiMsg {
    Library(Vec<ClipRow>),
    Recorder(RecorderSnapshot),
    Stats {
        summary: Box<crate::stats::models::MonthlyStatsSummary>,
        per_game: Vec<(String, u32)>,
    },
    /// A `recorder.status` event, carrying just what the header shows.
    Status { recording: bool, status: String },
    Toast(String),
    Exported(String),
    ExportFailed(String),
    ConfigChanged,
}

impl AppUi {
    pub fn build(
        bridge: Arc<UiBridge>,
        config: Arc<RwLock<RecorderConfig>>,
        library_dir: PathBuf,
        ui_events: tokio::sync::broadcast::Receiver<Event>,
    ) -> Result<Self, slint::PlatformError> {
        let window = AppWindow::new()?;
        let (tx, rx) = channel();

        let state = Rc::new(RefCell::new(AppState {
            window,
            bridge,
            config,
            clips: Vec::new(),
            recorder: RecorderSnapshot::default(),
            confirm_delete: None,
            recording_since: None,
            last_status: RecorderSnapshot::default(),
        }));

        // Opening refresh: theme, settings, and the first library scan.
        {
            let st = state.borrow();
            let dark = st.bridge.appearance_mode().eq_ignore_ascii_case("dark");
            st.window.set_dark(dark);
            refresh_settings(&st);
        }
        {
            state.borrow().window.set_scanning(true);
            spawn_library_scan(library_dir, tx.clone());
        }
        install_callbacks(&state, tx.clone());

        // Recorder state is polled rather than pushed: the capture thread owns
        // its own lifecycle and its status events can be missed while the UI is
        // starting, whereas a poll always reflects the current truth.
        let poll_tx = tx.clone();
        let poll_state = Rc::downgrade(&state);
        let poll_timer = Timer::default();
        poll_timer.start(TimerMode::Repeated, Duration::from_millis(500), move || {
            let Some(st) = poll_state.upgrade() else { return };
            let snap = {
                let st = st.borrow();
                poll_recorder(&st)
            };
            let _ = poll_tx.send(UiMsg::Recorder(snap));
        });

        // Drain worker messages on the UI thread. Slint repaints only from the
        // UI thread, so this is also what makes worker results visible.
        //
        // The receiver is shared with `AppUi::run`, which drains it before
        // showing the window; the timer takes a clone of the `Rc` wrapper below.
        let drain_state = Rc::downgrade(&state);
        let drain_rx = Rc::new(RefCell::new(rx));
        let drain_rx_timer = drain_rx.clone();
        let drain_timer = Timer::default();
        drain_timer.start(TimerMode::Repeated, Duration::from_millis(100), move || {
            let Some(st) = drain_state.upgrade() else { return };
            let mut redraw = false;
            while let Ok(msg) = drain_rx_timer.borrow_mut().try_recv() {
                redraw |= apply(&st, msg);
            }
            if redraw {
                render_clips(&st);
            }
        });

        // Library and export events arrive on a tokio broadcast channel. Moving
        // them onto the same mpsc keeps one drain path for all results.
        let event_tx = tx.clone();
        let event_task = crate::android_entry::rt_handle().map(|rt| {
            rt.spawn(async move {
                let mut rx = ui_events;
                loop {
                    match rx.recv().await {
                        Ok(ev) => match ev.kind.as_str() {
                            "clip.saved" | "clip.exported" => {
                                let _ = event_tx.send(UiMsg::ConfigChanged);
                            }
                            "recorder.status" => {
                                let recording = ev
                                    .data
                                    .get("recording")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false);
                                let status = ev
                                    .data
                                    .get("target")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or(if recording { "Recording" } else { "Ready" })
                                    .to_string();
                                let _ = event_tx.send(UiMsg::Status { recording, status });
                            }
                            _ => {}
                        },
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    }
                }
            })
        });

        Ok(Self {
            state,
            tx,
            rx: drain_rx,
            _poll_timer: poll_timer,
            _drain_timer: drain_timer,
            _event_task: event_task,
        })
    }

    /// Runs the window until it is closed.
    ///
    /// Anything queued by the opening library scan is applied first so the
    /// first frame already shows clips instead of an empty state that flickers
    /// away a moment later.
    pub fn run(self) -> Result<(), slint::PlatformError> {
        while let Ok(msg) = self.rx.borrow_mut().try_recv() {
            if apply(&self.state, msg) {
                render_clips(&self.state);
            }
        }
        let window = self.state.borrow().window.clone_strong();
        let result = window.run();
        drop(self);
        result
    }
}

/// Applies one message. Returns true if the clip list must be re-rendered.
pub fn apply(state: &Rc<RefCell<AppState>>, msg: UiMsg) -> bool {
    let mut st = state.borrow_mut();
    match msg {
        UiMsg::Library(rows) => {
            st.clips = rows;
            st.confirm_delete = None;
            st.window.set_scanning(false);
            return true;
        }
        UiMsg::Recorder(snap) => {
            let rec = snap.clone();
            let elapsed = if rec.recording {
                Some(st.recording_since.get_or_insert_with(Instant::now))
            } else {
                st.recording_since = None;
                None
            };
            let label = match elapsed {
                Some(started) => format_elapsed(started.elapsed()),
                None => rec.status.clone(),
            };
            st.recorder = snap;
            st.window.set_recording(rec.recording);
            st.window.set_rec_timer(label.into());
            st.window.set_now_game(rec.game.clone().into());
            st.window.set_clips_saved(rec.clips_saved as i32);
        }
        UiMsg::Stats { summary, per_game } => {
            apply_stats(&st.window, &summary, &per_game);
        }
        UiMsg::Status { recording, status } => {
            st.last_status = RecorderSnapshot {
                recording,
                status,
                game: st.last_status.game.clone(),
                clips_saved: st.clips.len() as u32,
                buffer_secs: st.last_status.buffer_secs,
            };
        }
        UiMsg::Toast(text) => {
            st.window.set_toast(text.into());
            st.window.set_scanning(false);
        }
        UiMsg::Exported(location) => {
            st.window.set_toast(format!("Saved to {location}").into());
        }
        UiMsg::ExportFailed(err) => {
            st.window
                .set_toast(format!("Clip kept in the app: {err}").into());
        }
        UiMsg::ConfigChanged => {
            refresh_settings(&st);
            return false;
        }
    }
    false
}

/// Rebuilds the visible clip list from `state.clips` using the active filters.
pub fn render_clips(state: &Rc<RefCell<AppState>>) {
    let st = state.borrow();
    render_clips_inner(&st);
}

fn render_clips_inner(st: &AppState) {
    let filter = st.window.get_filter().to_string();
    let search = st.window.get_search().to_string().to_lowercase();
    let confirm = st.confirm_delete;

    let rows: Vec<ClipListItem> = st
        .clips
        .iter()
        .filter(|c| match filter.as_str() {
            "Highlights" => !c.tag.is_empty() && !c.tag.eq_ignore_ascii_case("clip"),
            "Replays" => c.tag.eq_ignore_ascii_case("replay") || c.tag.eq_ignore_ascii_case("clip"),
            "Favorites" => c.favorite,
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
            game: pretty_game(&c.game).into(),
            tag: c.tag.clone().into(),
            date: c.date.clone().into(),
            duration: c.duration.clone().into(),
            kills: c.kills.clone().into(),
            confirm: confirm == Some(c.id),
        })
        .collect();

    let empty = st.clips.is_empty();
    st.window.set_clips(ModelRc::new(VecModel::from(rows)));
    st.window.set_empty(empty);
    st.window.set_clip_count(st.clips.len() as i32);
}

fn refresh_settings(st: &AppState) {
    let cfg = match st.config.read() {
        Ok(c) => c.clone(),
        Err(p) => p.into_inner().clone(),
    };
    let w = &st.window;
    w.set_quality(quality_label(&cfg).into());
    w.set_fps(format!("{}", cfg.fps.as_u32()).into());
    w.set_audio_mode(audio_mode_label(&cfg).into());
    w.set_mic_muted(cfg.mic_muted);
    w.set_separate_audio(cfg.separate_audio_tracks);
    w.set_auto_detect(cfg.auto_clip_visual_detection);
    w.set_discord_on(st.bridge.discord_rpc_enabled());
    w.set_publish_folder(cfg.storage.publish_folder.clone().into());
    w.set_buffer_mins((cfg.buffer_duration_secs / 60).max(1) as i32);
    w.set_clips_dir(short_dir(&st.bridge.resolve_active_clips_dir()).into());
    w.set_storage_mode(
        if matches!(cfg.storage.mode, StorageMode::Custom(_)) {
            "Custom"
        } else {
            "Automatic"
        }
        .into(),
    );
}

fn install_callbacks(state: &Rc<RefCell<AppState>>, tx: Sender<UiMsg>) {
    let w = state.borrow().window.clone_strong();

    // ---- navigation ----------------------------------------------------
    {
        let weak = Rc::downgrade(state);
        // Clone per closure: capturing `tx` itself would move it and starve the
        // callbacks installed below.
        let tx = tx.clone();
        w.on_navigate(move |tab| {
            let Some(st) = weak.upgrade() else { return };
            let mut st = st.borrow_mut();
            st.window.set_tab(tab);
            if tab != 1 {
                return;
            }
            // Stats is the one tab whose numbers are computed on demand; refresh
            // it when opened rather than keeping a background poll alive.
            let bridge = st.bridge.clone();
            let tx = tx.clone();
            let summary = bridge.query_local_stats_summary(30, None);
            let mut per_game: Vec<(String, u32)> = summary
                .per_game
                .values()
                .filter(|g| g.matches_played > 0)
                .map(|g| (g.game.clone(), g.matches_played))
                .collect();
            per_game.sort_by(|a, b| b.1.cmp(&a.1));
            drop(st);
            let _ = tx.send(UiMsg::Stats {
                summary: Box::new(summary),
                per_game,
            });
        });
    }

    // ---- library -------------------------------------------------------
    {
        let weak = Rc::downgrade(state);
        w.on_search_changed(move |text| {
            let Some(st) = weak.upgrade() else { return };
            {
                let mut st = st.borrow_mut();
                st.window.set_search(text);
                st.window.set_show_search(false);
            }
            render_clips(&st);
        });
    }
    {
        let weak = Rc::downgrade(state);
        w.on_set_filter(move |name| {
            let Some(st) = weak.upgrade() else { return };
            st.borrow_mut().window.set_filter(name);
            render_clips(&st);
        });
    }
    {
        let weak = Rc::downgrade(state);
        let tx2 = tx.clone();
        w.on_refresh(move || {
            let Some(st) = weak.upgrade() else { return };
            let dir = {
                let st = st.borrow();
                st.window.set_scanning(true);
                st.bridge.resolve_active_clips_dir()
            };
            spawn_library_scan(dir, tx2.clone());
        });
    }
    {
        // Two taps to delete: the first arms the row, the second acts.
        let weak = Rc::downgrade(state);
        w.on_ask_delete(move |id| {
            let Some(st) = weak.upgrade() else { return };
            st.borrow_mut().confirm_delete = Some(id as u64);
            render_clips(&st);
        });
    }
    {
        let weak = Rc::downgrade(state);
        w.on_cancel_delete(move || {
            let Some(st) = weak.upgrade() else { return };
            st.borrow_mut().confirm_delete = None;
            render_clips(&st);
        });
    }
    {
        let weak = Rc::downgrade(state);
        let tx2 = tx.clone();
        w.on_delete_clip(move |id| {
            let Some(st) = weak.upgrade() else { return };
            let target = {
                let mut st = st.borrow_mut();
                st.confirm_delete = None;
                st.clips.iter().find(|c| c.id == id as u64).cloned()
            };
            render_clips(&st);
            let Some(row) = target else { return };
            // Resolve everything the worker needs on the UI thread: the worker
            // must not touch `Rc` state, which is not `Send`.
            let (bridge, dir) = {
                let st = st.borrow();
                (st.bridge.clone(), st.bridge.resolve_active_clips_dir())
            };
            let tx2 = tx2.clone();
            std::thread::spawn(move || {
                let result = bridge.trash_clip(&row.path, Some(&row.thumb_path));
                let _ = match result {
                    Ok(()) => tx2.send(UiMsg::Toast("Clip deleted".to_string())),
                    Err(e) => tx2.send(UiMsg::Toast(format!("Could not delete: {e}"))),
                };
                spawn_library_scan(dir, tx2);
            });
        });
    }

    // ---- recording -----------------------------------------------------
    {
        let weak = Rc::downgrade(state);
        w.on_save_replay(move || {
            if let Some(st) = weak.upgrade() {
                let bridge = st.borrow().bridge.clone();
                bridge.trigger_save_replay();
                st.borrow().window.set_toast("Saving replay…".into());
            }
        });
    }
    {
        let weak = Rc::downgrade(state);
        w.on_mic_mute(move || {
            let Some(st) = weak.upgrade() else { return };
            let bridge = st.borrow().bridge.clone();
            bridge.toggle_mic_mute();
            let muted = !bridge.recorder_config().mic_muted;
            st.borrow().window.set_mic_muted(muted);
        });
    }

    // ---- settings ------------------------------------------------------
    {
        let weak = Rc::downgrade(state);
        w.on_set_quality(move |label| {
            let Some(st) = weak.upgrade() else { return };
            let q = match label.as_str() {
                "Low" => Quality::Low,
                "Medium" => Quality::Medium,
                "Lossless" => Quality::Lossless,
                _ => Quality::High,
            };
            let bridge = st.borrow().bridge.clone();
            if bridge.update_and_save_config(|c| c.quality = q).is_ok() {
                let mut st = st.borrow_mut();
                st.window.set_quality(label);
                refresh_settings(&st);
            }
        });
    }
    {
        let weak = Rc::downgrade(state);
        w.on_set_fps(move |label| {
            let Some(st) = weak.upgrade() else { return };
            let fps = Fps::from_u32(label.parse::<u32>().unwrap_or(60));
            let bridge = st.borrow().bridge.clone();
            if bridge.update_and_save_config(|c| c.fps = fps).is_ok() {
                let mut st = st.borrow_mut();
                st.window.set_fps(label);
                refresh_settings(&st);
            }
        });
    }
    {
        let weak = Rc::downgrade(state);
        w.on_set_audio_mode(move |label| {
            let Some(st) = weak.upgrade() else { return };
            let mode = match label.as_str() {
                "Game only" => AudioMode::SystemOnly,
                "Mic only" => AudioMode::MicOnly,
                "No audio" => AudioMode::None,
                _ => AudioMode::Both,
            };
            let bridge = st.borrow().bridge.clone();
            if bridge.update_and_save_config(|c| c.audio = mode).is_ok() {
                let mut st = st.borrow_mut();
                st.window.set_audio_mode(label);
                refresh_settings(&st);
            }
        });
    }
    {
        let weak = Rc::downgrade(state);
        w.on_set_buffer_mins(move |mins| {
            let Some(st) = weak.upgrade() else { return };
            let mins = mins.clamp(1, 30) as u64;
            let bridge = st.borrow().bridge.clone();
            if bridge
                .update_and_save_config(|c| c.buffer_duration_secs = mins * 60)
                .is_ok()
            {
                let mut st = st.borrow_mut();
                st.window.set_buffer_mins(mins as i32);
                refresh_settings(&st);
            }
        });
    }
    {
        let weak = Rc::downgrade(state);
        w.on_set_auto_detect(move |on| {
            let Some(st) = weak.upgrade() else { return };
            let bridge = st.borrow().bridge.clone();
            let _ = bridge.set_auto_clip_visual_detection(on);
            st.borrow_mut().window.set_auto_detect(on);
        });
    }
    {
        let weak = Rc::downgrade(state);
        w.on_set_separate_audio(move |on| {
            let Some(st) = weak.upgrade() else { return };
            let bridge = st.borrow().bridge.clone();
            let _ = bridge.update_and_save_config(|c| c.separate_audio_tracks = on);
            let mut st = st.borrow_mut();
            st.window.set_separate_audio(on);
            refresh_settings(&st);
        });
    }
    {
        let weak = Rc::downgrade(state);
        w.on_set_discord(move |on| {
            let Some(st) = weak.upgrade() else { return };
            let bridge = st.borrow().bridge.clone();
            match bridge.set_discord_rpc_enabled(on) {
                Ok(_) => st.borrow_mut().window.set_discord_on(on),
                Err(e) => st
                    .borrow()
                    .window
                    .set_toast(format!("Discord setting not saved: {e}").into()),
            }
        });
    }
    {
        let weak = Rc::downgrade(state);
        w.on_set_publish_folder(move |folder| {
            let Some(st) = weak.upgrade() else { return };
            let cleaned = folder.trim().trim_matches('/').to_string();
            let bridge = st.borrow().bridge.clone();
            match bridge.update_and_save_config(|c| c.storage.publish_folder = cleaned.clone()) {
                Ok(_) => {
                    let mut st = st.borrow_mut();
                    st.window.set_publish_folder(cleaned.clone().into());
                    st.window.set_toast(
                        if cleaned.is_empty() {
                            "New clips stay in the app".into()
                        } else {
                            format!("New clips save to Movies/{cleaned}").into()
                        },
                    );
                    refresh_settings(&st);
                }
                Err(e) => st
                    .borrow()
                    .window
                    .set_toast(format!("Not saved: {e}").into()),
            }
        });
    }
    {
        let weak = Rc::downgrade(state);
        let tx2 = tx.clone();
        w.on_open_folder(move || {
            let Some(st) = weak.upgrade() else { return };
            let dir = st.borrow().bridge.resolve_active_clips_dir();
            crate::platform::android::bridge::open_folder(&dir);
            let _ = tx2.send(UiMsg::Toast("Opening clips folder".to_string()));
        });
    }
    {
        let weak = Rc::downgrade(state);
        w.on_set_appearance(move |dark| {
            let Some(st) = weak.upgrade() else { return };
            let bridge = st.borrow().bridge.clone();
            let mode = if dark { "dark" } else { "light" };
            let _ = bridge.set_appearance_mode(mode);
            st.borrow().window.set_dark(dark);
        });
    }
    {
        let weak = Rc::downgrade(state);
        w.on_dismiss_toast(move || {
            let Some(st) = weak.upgrade() else { return };
            st.borrow().window.set_toast("".into());
        });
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

fn poll_recorder(st: &AppState) -> RecorderSnapshot {
    let cfg = match st.config.read() {
        Ok(c) => c.clone(),
        Err(p) => p.into_inner().clone(),
    };
    let mut snap = st.last_status.clone();
    if snap.status.is_empty() {
        snap.status = "Ready".to_string();
    }
    snap.clips_saved = st.clips.len() as u32;
    snap.buffer_secs = cfg.buffer_duration_secs;
    snap
}

/// `mm:ss` for the header; hours only appear once they matter.
fn format_elapsed(d: Duration) -> String {
    let secs = d.as_secs();
    if secs >= 3600 {
        format!("{}:{:02}:{:02}", secs / 3600, (secs / 60) % 60, secs % 60)
    } else {
        format!("{:02}:{:02}", secs / 60, secs % 60)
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

    let mut games: Vec<(String, u32)> = per_game.to_vec();
    games.sort_by(|a, b| b.1.cmp(&a.1));
    let rows: Vec<GameStat> = games
        .iter()
        .take(8)
        .map(|(game, matches)| GameStat {
            name: pretty_game(game).into(),
            matches: *matches as i32,
        })
        .collect();
    w.set_games(ModelRc::new(VecModel::from(rows)));
}

fn quality_label(cfg: &RecorderConfig) -> &'static str {
    match cfg.quality {
        Quality::Low => "Low",
        Quality::Medium => "Medium",
        Quality::High => "High",
        Quality::Lossless => "Lossless",
    }
}

fn audio_mode_label(cfg: &RecorderConfig) -> &'static str {
    match cfg.audio {
        AudioMode::SystemOnly => "Game only",
        AudioMode::MicOnly => "Mic only",
        AudioMode::None => "No audio",
        AudioMode::Both => "Both",
    }
}

fn short_dir(path: &Path) -> String {
    path.file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| path.display().to_string())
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
