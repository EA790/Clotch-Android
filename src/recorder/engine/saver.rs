use serde_json::json;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use super::buffer;
use super::config::RecorderConfig;
use super::diag;
use super::encoder;
use super::planner::{ClipMetadataUpgrade, ClipWindow};
use super::priority;
use super::storage;
use super::worker::{request_save_watermark_o1, wait_for_encoder_watermark, wait_for_flush};

const OVERLAP_COALESCE_MS: u64 = 1_000;
const MAX_OVERLAP_QUEUE: usize = 4;
const WATERMARK_WAIT_TIMEOUT: Duration = Duration::from_millis(300);

struct BackgroundIoPriorityGuard {
    #[cfg(windows)]
    bg_io_active: bool,
}

impl BackgroundIoPriorityGuard {
    fn enter() -> Self {
        priority::set_low_priority();
        #[cfg(windows)]
        {
            use windows::Win32::System::Threading::{
                GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
            };
            let bg_ok = unsafe {
                SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN).is_ok()
            };
            Self {
                bg_io_active: bg_ok,
            }
        }
        #[cfg(not(windows))]
        {
            Self {}
        }
    }
}

impl Drop for BackgroundIoPriorityGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.bg_io_active {
            use windows::Win32::System::Threading::{
                GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_END,
            };
            unsafe {
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_END);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OverlapQueueOutcome {
    Coalesced,
    Queued,
    Busy,
}

pub fn part_path_for(final_path: &Path) -> std::path::PathBuf {
    let mut os = final_path.as_os_str().to_os_string();
    os.push(".part");
    std::path::PathBuf::from(os)
}

fn finalize_part_file(part_path: &Path, final_path: &Path) -> Result<(), String> {
    let meta = std::fs::metadata(part_path)
        .map_err(|e| format!("failed to stat partial clip: {e}"))?;
    if meta.len() == 0 {
        let _ = std::fs::remove_file(part_path);
        return Err("finalized clip file is empty".to_string());
    }
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(part_path)
        .map_err(|e| {
            let _ = std::fs::remove_file(part_path);
            format!("failed to open partial clip for fsync: {e}")
        })?;
    if let Err(e) = file.sync_all() {
        drop(file);
        let _ = std::fs::remove_file(part_path);
        return Err(format!("fsync clip failed: {e}"));
    }
    drop(file);
    if let Err(e) = std::fs::rename(part_path, final_path) {
        let _ = std::fs::remove_file(part_path);
        return Err(format!("atomic rename clip failed: {e}"));
    }
    Ok(())
}

fn merge_window_into(dst: &mut ClipWindow, src: ClipWindow, cfg: &RecorderConfig) {
    dst.first_event_ms = dst.first_event_ms.min(src.first_event_ms);
    dst.last_event_ms = dst.last_event_ms.max(src.last_event_ms);
    dst.primary_highlight = dst.primary_highlight.max(src.primary_highlight);
    dst.manual_attached |= src.manual_attached;
    if dst.streak_id.is_none() {
        dst.streak_id = src.streak_id;
    }
    for ev in src.events {
        if !dst
            .events
            .iter()
            .any(|e| e.kind == ev.kind && e.t_ms == ev.t_ms)
        {
            dst.events.push(ev);
        }
    }
    let marker_kills = dst
        .events
        .iter()
        .filter(|e| {
            matches!(
                e.kind.trim().to_ascii_lowercase().as_str(),
                "player.kill" | "kill" | "workshop.kill" | "champion_kill"
            )
        })
        .count() as u32;
    dst.kill_count = dst.kill_count.max(src.kill_count).max(marker_kills);
    dst.recompute_bounds(cfg);
}

pub(crate) fn enqueue_overlapping_window(
    queue: &mut std::collections::VecDeque<ClipWindow>,
    win: ClipWindow,
    cfg: &RecorderConfig,
    sink: &Option<EventSink>,
) -> OverlapQueueOutcome {
    let max_dur = cfg.max_clip_duration_ms();
    let merge_idx = queue.iter().rposition(|existing| {
        if existing.game != win.game {
            return false;
        }
        let merge_gap = cfg
            .merge_gap_ms_for(win.primary_highlight.as_tag())
            .max(cfg.merge_gap_ms_for(existing.primary_highlight.as_tag()));
        let same_streak = existing.streak_id.is_some() && existing.streak_id == win.streak_id;
        let touches_or_overlaps = win.window_start_ms <= existing.window_end_ms
            || win.first_event_ms <= existing.last_event_ms.saturating_add(merge_gap)
            || win.first_event_ms.abs_diff(existing.last_event_ms) <= OVERLAP_COALESCE_MS;
        let combined_start = existing.window_start_ms.min(win.window_start_ms);
        let combined_end = existing.window_end_ms.max(win.window_end_ms);
        let within_cap = combined_end.saturating_sub(combined_start) <= max_dur;
        (same_streak && touches_or_overlaps && within_cap) || (touches_or_overlaps && within_cap)
    });
    if let Some(idx) = merge_idx {
        if let Some(target) = queue.get_mut(idx) {
            merge_window_into(target, win, cfg);
            return OverlapQueueOutcome::Coalesced;
        }
    }
    if queue.len() >= MAX_OVERLAP_QUEUE {
        emit_error(sink, "save_busy", "clip saver is busy; try again shortly");
        if let Some(ref s) = sink {
            s.emit(
                "clip.save_busy",
                None,
                json!({
                    "queued": queue.len(),
                    "cap": MAX_OVERLAP_QUEUE,
                    "message": "clip saver is busy; try again shortly",
                }),
            );
        }
        return OverlapQueueOutcome::Busy;
    }
    queue.push_back(win);
    OverlapQueueOutcome::Queued
}
use super::{
    emit_error, extract_clean_window_app_name, lock_config, make_it_for_discord, now_ms,
    push_tracked_task, ActiveSaveGuard, DiscordCompressOptions, DiscordCompressResult, Event,
    EventSink, SessionState, MAX_QUEUED_SAVES, MAX_SAVES,
};

static LAST_SAVED_CLIP_PATH: std::sync::OnceLock<Mutex<Option<std::path::PathBuf>>> =
    std::sync::OnceLock::new();

fn set_last_saved_clip(path: std::path::PathBuf) {
    let mtx = LAST_SAVED_CLIP_PATH.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = mtx.lock() {
        *guard = Some(path);
    }
}

pub fn last_saved_clip() -> Option<std::path::PathBuf> {
    let mtx = LAST_SAVED_CLIP_PATH.get_or_init(|| Mutex::new(None));
    mtx.lock().ok().and_then(|g| g.clone())
}

pub fn validate_snapshot_packets(
    video_packets: &[Arc<buffer::CompressedPacket>],
) -> Result<f64, &'static str> {
    if video_packets.is_empty() {
        return Err("snapshot contains no video packets");
    }
    if !video_packets.iter().any(|p| p.is_keyframe) {
        return Err("snapshot contains no keyframe");
    }
    let first_ms = video_packets.first().map(|p| p.pts_ms).unwrap_or(0);
    let last_ms = video_packets.last().map(|p| p.pts_ms).unwrap_or(first_ms);
    let span_ms = last_ms.saturating_sub(first_ms);
    let min_frame_ms = if video_packets.len() >= 2 { 16 } else { 1 };
    let dur_secs = (span_ms.max(min_frame_ms) as f64) / 1000.0;
    if !(dur_secs.is_finite() && dur_secs > 0.0) {
        return Err("snapshot duration is not positive");
    }
    Ok(dur_secs)
}

pub fn apply_clip_metadata_upgrade(
    clip_path: &Path,
    upgrade: &ClipMetadataUpgrade,
    sink: &Option<EventSink>,
) -> Result<(), String> {
    if !clip_path.is_file() {
        return Err("clip file does not exist for metadata upgrade".to_string());
    }
    let meta_len = std::fs::metadata(clip_path).map(|m| m.len()).unwrap_or(0);
    if meta_len == 0 {
        return Err("refusing to upgrade metadata for empty clip file".to_string());
    }
    let mut sidecar = crate::clips::migrate_or_read_clip_sidecar(clip_path).unwrap_or_default();
    let tag = upgrade.primary_highlight.as_tag().to_string();
    sidecar.primary_highlight = Some(upgrade.primary_highlight);
    sidecar.tag = tag.clone();
    sidecar.event_kind = upgrade.primary_highlight.as_event_kind().to_string();
    if upgrade.kill_count > 0 {
        sidecar.kills = Some(upgrade.kill_count);
    }
    if !upgrade.tags.is_empty() {
        sidecar.tags = upgrade.tags.clone();
    }
    if !upgrade.events.is_empty() {
        sidecar.events = upgrade.events.clone();
    }
    let clean_game = if sidecar.game.trim().is_empty() {
        upgrade.game.clone()
    } else {
        sidecar.game.clone()
    };
    sidecar.game = clean_game.clone();
    let now_local = chrono::Local::now().format("%b %d %H:%M").to_string();
    sidecar.display_title = format!("{clean_game} {tag}, {now_local}");
    crate::clips::save_clip_sidecar(clip_path, &sidecar).map_err(|e| e.to_string())?;
    let clip_id = crate::clips::compute_stable_clip_id(clip_path);
    if let Some(ref s) = sink {
        s.emit(
            "clip.metadata_updated",
            None,
            json!({
                "clip_id": clip_id,
                "path": clip_path.to_string_lossy(),
                "tag": tag,
                "kills": sidecar.kills,
                "display_title": sidecar.display_title,
            }),
        );
    }
    Ok(())
}

pub async fn make_it_for_discord_async(
    input_path: std::path::PathBuf,
    options: DiscordCompressOptions,
    sink: Option<EventSink>,
) -> Result<DiscordCompressResult, String> {
    if let Some(ref s) = sink {
        s.emit(
            "discord.compress_started",
            None,
            json!({
                "input_path": input_path.to_string_lossy(),
                "target_mb": options.target_mb,
            }),
        );
    }

    let in_for_err = input_path.clone();
    let res = tokio::task::spawn_blocking(move || make_it_for_discord(input_path, options)).await;

    match res {
        Ok(Ok(info)) => {
            if let Some(ref s) = sink {
                s.emit(
                    "discord.compress_done",
                    None,
                    json!({
                        "input_path": info.input_path.to_string_lossy(),
                        "output_path": info.output_path.to_string_lossy(),
                        "input_bytes": info.input_bytes,
                        "output_bytes": info.output_bytes,
                        "width": info.width,
                        "height": info.height,
                        "fps": info.fps,
                        "video_bitrate_kbps": info.video_bitrate_kbps,
                        "backend": info.backend,
                        "elapsed_ms": info.elapsed_ms,
                    }),
                );
            }
            play_manual_clip_sound();
            Ok(info)
        }
        Ok(Err(e)) => {
            if let Some(ref s) = sink {
                s.emit(
                    "discord.compress_error",
                    None,
                    json!({
                        "input_path": in_for_err.to_string_lossy(),
                        "message": e,
                    }),
                );
            }
            Err(e)
        }
        Err(join_err) => {
            let msg = format!("discord compress worker panicked: {join_err}");
            if let Some(ref s) = sink {
                s.emit(
                    "discord.compress_error",
                    None,
                    json!({
                        "input_path": in_for_err.to_string_lossy(),
                        "message": msg,
                    }),
                );
            }
            Err(msg)
        }
    }
}

pub(crate) fn start_direct_clip(
    event: &Event,
    active_game: Option<String>,
    config: &Arc<RwLock<RecorderConfig>>,
    buffer: &buffer::RingBuffer<buffer::CompressedPacket>,
    codec_info: &Arc<Mutex<Option<encoder::CodecContextInfo>>>,
    flush_signal: &Arc<AtomicBool>,
    flush_done: &Arc<AtomicBool>,
    video_thread_alive: &Arc<AtomicBool>,
    sink: &Option<EventSink>,
) {
    let raw_title = event
        .data
        .get("window_title")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let game_title = active_game.unwrap_or_else(|| extract_clean_window_app_name(raw_title));

    let cfg = lock_config(config);
    let direct_dur = Duration::from_secs(cfg.direct_clip_duration_secs.clamp(3, 3600));
    let start_ms = now_ms().saturating_sub(buffer.pause_offset_ms());
    let event_at_ms = event.at_ms;
    let sink_clone = sink.clone();
    let buf_clone = buffer.clone();
    let codec_clone = codec_info.clone();
    let flush_sig = flush_signal.clone();
    let flush_dn = flush_done.clone();
    let video_alive = video_thread_alive.clone();

    if let Some(ref s) = sink {
        s.emit(
            "clip.direct_started",
            None,
            json!({
                "window_title": game_title,
                "duration_secs": direct_dur.as_secs(),
            }),
        );
    }

    tokio::spawn(async move {
        tokio::time::sleep(direct_dur).await;
        if cfg.is_async_nonblocking_clip_save_enabled() {
            let end_ms = now_ms().saturating_sub(buf_clone.pause_offset_ms());
            request_save_watermark_o1(end_ms);
            let buf_for_wait = buf_clone.clone();
            let alive_for_wait = video_alive.clone();
            let snap_res = tokio::task::spawn_blocking(move || {
                let _bg = BackgroundIoPriorityGuard::enter();
                let reached = wait_for_encoder_watermark(
                    &buf_for_wait,
                    end_ms,
                    &alive_for_wait,
                    WATERMARK_WAIT_TIMEOUT,
                );
                if !reached {
                    diag::log_line(
                        "SAVE_WATERMARK_TIMEOUT",
                        &format!(
                            "target_pts_ms={end_ms} last_pts_ms={}",
                            buf_for_wait.last_video_pts_ms()
                        ),
                    );
                }
                buf_for_wait.snapshot_range(start_ms, end_ms)
            })
            .await;
            if let Ok(snapshot) = snap_res {
                let _ = save_clip_from_snapshot_with_meta(
                    snapshot,
                    cfg,
                    codec_clone,
                    &game_title,
                    "direct.clip",
                    event_at_ms,
                    sink_clone,
                    true,
                    ClipHighlightMeta::default(),
                )
                .await;
            }
        } else {
            wait_for_flush(&flush_sig, &flush_dn, &video_alive).await;
            let (v_pkts, a_pkts) = buf_clone.snapshot_since(Some(start_ms));
            save_clip_async(
                v_pkts,
                a_pkts,
                cfg,
                codec_clone,
                &game_title,
                "direct.clip",
                event_at_ms,
                sink_clone,
                true,
            )
            .await;
        }
    });
}

static SAVE_PERMITS: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(MAX_SAVES as usize);

#[derive(Clone, Debug, Default)]
struct ClipHighlightMeta {
    map: String,
    mode: String,
    weapon: String,
    kills: u32,
    primary_highlight: Option<crate::clips::CanonicalHighlightKind>,
    tags: Vec<String>,
    events: Vec<crate::clips::ClipEventMarker>,
    window_start_ms: Option<u64>,
    window_end_ms: Option<u64>,
    streak_id: Option<u64>,
    priority_rank: Option<u8>,
}

pub(crate) async fn queue_or_save_window(
    mut win: ClipWindow,
    state: &mut SessionState,
    config: &Arc<RwLock<RecorderConfig>>,
    buffer: &buffer::RingBuffer<buffer::CompressedPacket>,
    codec_info: &Arc<Mutex<Option<encoder::CodecContextInfo>>>,
    sink: &Option<EventSink>,
    save_tasks: &Arc<tokio::sync::Semaphore>,
) {
    let cfg = lock_config(config);
    win.recompute_bounds(&cfg);
    if state.active_save_count.load(Ordering::Acquire) > 0 {
        let _ = enqueue_overlapping_window(&mut state.queued_saves, win, &cfg, sink);
        return;
    }
    spawn_save_now(win, state, config, buffer, codec_info, sink, save_tasks).await;
}

pub(crate) async fn spawn_save_now(
    h: ClipWindow,
    state: &mut SessionState,
    config: &Arc<RwLock<RecorderConfig>>,
    buffer: &buffer::RingBuffer<buffer::CompressedPacket>,
    codec_info: &Arc<Mutex<Option<encoder::CodecContextInfo>>>,
    sink: &Option<EventSink>,
    save_tasks: &Arc<tokio::sync::Semaphore>,
) {
    spawn_save_with_snapshot(h, None, state, config, buffer, codec_info, sink, save_tasks).await;
}

pub(crate) async fn spawn_save_with_snapshot(
    mut h: ClipWindow,
    pre_snapshot: Option<(
        Vec<Arc<buffer::CompressedPacket>>,
        Vec<Arc<buffer::CompressedPacket>>,
    )>,
    state: &mut SessionState,
    config: &Arc<RwLock<RecorderConfig>>,
    buffer: &buffer::RingBuffer<buffer::CompressedPacket>,
    codec_info: &Arc<Mutex<Option<encoder::CodecContextInfo>>>,
    sink: &Option<EventSink>,
    save_tasks: &Arc<tokio::sync::Semaphore>,
) {
    let cfg = lock_config(config);
    h.recompute_bounds_internal(&cfg, state.planner.accumulator.inferred_only);
    if cfg.diagnostics_enabled {
        let reasons = h.tags.join(",");
        diag::log_line(
            "WIN_DECISION",
            &format!(
                "window_id={} game={} kills={} tier={:?} reasons=[{}] events={} inferred_only={}",
                h.window_id,
                h.game,
                h.kill_count,
                h.primary_highlight,
                reasons,
                h.events.len(),
                state.planner.accumulator.inferred_only
            ),
        );
    }
    let flush_sig = state.flush_signal.clone();
    let flush_dn = state.flush_done.clone();
    let video_alive = state.video_thread_alive.clone();
    let buf_clone = buffer.clone();
    let c_info = codec_info.clone();
    let s = sink.clone();
    let sem = save_tasks.clone();
    let active_saves = state.active_save_count.clone();
    let last_seq_slot = state.last_saved_seq.clone();
    let saved_windows_slot = state.saved_window_paths.clone();
    let window_id = h.window_id;
    state.planner.mark_window_snapshotted(window_id);
    let seq_start_for_slot = h.first_event_ms;
    let hl_meta = ClipHighlightMeta {
        map: h.map_name.clone(),
        mode: h.mode_name.clone(),
        weapon: h.weapon_name.clone(),
        kills: h.kill_count,
        primary_highlight: Some(h.primary_highlight),
        tags: h.tags.clone(),
        events: h.events.clone(),
        window_start_ms: Some(h.window_start_ms),
        window_end_ms: Some(h.window_end_ms),
        streak_id: h.streak_id,
        priority_rank: Some(h.priority_rank),
    };
    active_saves.fetch_add(1, Ordering::AcqRel);
    let active_guard = ActiveSaveGuard(active_saves);
    let handle = tokio::spawn(async move {
        let _active_guard = active_guard;
        let _permit = sem.acquire_owned().await.ok();
        let game_only_snap = h.primary_highlight != crate::clips::CanonicalHighlightKind::Manual
            && !h.manual_attached
            && !crate::clips::is_non_game_app_label(&h.game);
        let pts_off = buf_clone.pause_offset_ms();
        let saved_opt = if pre_snapshot.is_none() && cfg.is_async_nonblocking_clip_save_enabled() {
            let target_pts = if h.window_end_ms > 0 {
                h.window_end_ms.saturating_sub(pts_off)
            } else {
                now_ms().saturating_sub(pts_off)
            };
            request_save_watermark_o1(target_pts);
            let win_start = h.window_start_ms.saturating_sub(pts_off);
            let buf_for_wait = buf_clone.clone();
            let alive_for_wait = video_alive.clone();
            let snap_res = tokio::task::spawn_blocking(move || {
                let _bg = BackgroundIoPriorityGuard::enter();
                let reached = wait_for_encoder_watermark(
                    &buf_for_wait,
                    target_pts,
                    &alive_for_wait,
                    WATERMARK_WAIT_TIMEOUT,
                );
                if !reached {
                    diag::log_line(
                        "SAVE_WATERMARK_TIMEOUT",
                        &format!(
                            "target_pts_ms={target_pts} last_pts_ms={}",
                            buf_for_wait.last_video_pts_ms()
                        ),
                    );
                }
                buf_for_wait.snapshot_range_for_context(
                    win_start,
                    target_pts,
                    game_only_snap.then_some(buffer::CaptureContext::Game),
                )
            })
            .await;
            match snap_res {
                Ok(snapshot) => {
                    save_clip_from_snapshot_with_meta(
                        snapshot,
                        cfg,
                        c_info,
                        &h.game,
                        h.primary_highlight.as_tag(),
                        h.first_event_ms,
                        s,
                        true,
                        hl_meta,
                    )
                    .await
                }
                Err(join_err) => {
                    emit_error(&s, "snapshot_task_panicked", &format!("{join_err}"));
                    None
                }
            }
        } else {
            let (v_pkts, a_pkts) = if let Some(snap) = pre_snapshot {
                snap
            } else {
                wait_for_flush(&flush_sig, &flush_dn, &video_alive).await;
                buf_clone.snapshot_window(
                    h.window_start_ms.saturating_sub(pts_off),
                    h.window_end_ms.saturating_sub(pts_off),
                    game_only_snap,
                )
            };
            save_clip_with_meta(
                v_pkts,
                a_pkts,
                cfg,
                c_info,
                &h.game,
                h.primary_highlight.as_tag(),
                h.first_event_ms,
                s,
                true,
                hl_meta,
            )
            .await
        };
        if let Some(saved_p) = saved_opt
        {
            if let Ok(mut map) = saved_windows_slot.lock() {
                map.insert(window_id, saved_p.clone());
                if map.len() > 128 {
                    if let Some(&oldest_key) = map.keys().min() {
                        map.remove(&oldest_key);
                    }
                }
            }
            if let Ok(mut guard) = last_seq_slot.lock() {
                *guard = Some((saved_p, seq_start_for_slot));
            }
        }
    });
    push_tracked_task(&state.tracked_tasks, handle);
}

pub(crate) async fn save_clip_async(
    video_packets: Vec<Arc<buffer::CompressedPacket>>,
    audio_packets: Vec<Arc<buffer::CompressedPacket>>,
    config: RecorderConfig,
    codec_info: Arc<Mutex<Option<encoder::CodecContextInfo>>>,
    game: &str,
    event_kind: &str,
    event_ms: u64,
    sink: Option<EventSink>,
    is_priority: bool,
) {
    let _ = save_clip_with_meta(
        video_packets,
        audio_packets,
        config,
        codec_info,
        game,
        event_kind,
        event_ms,
        sink,
        is_priority,
        ClipHighlightMeta::default(),
    )
    .await;
}

pub fn play_manual_clip_sound() {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        const SND_ASYNC: u32 = 0x0001;
        const SND_NODEFAULT: u32 = 0x0002;
        const SND_FILENAME: u32 = 0x0002_0000;

        #[link(name = "winmm")]
        extern "system" {
            fn PlaySoundW(psz_sound: *const u16, hmod: isize, fdw_sound: u32) -> i32;
        }

        static LAST_SOUND_PLAYED_MS: AtomicU64 = AtomicU64::new(0);
        static SOUND_PATH_WIDE: std::sync::OnceLock<Option<Vec<u16>>> = std::sync::OnceLock::new();

        let now = now_ms();
        let last = LAST_SOUND_PLAYED_MS.load(Ordering::Relaxed);
        if now.saturating_sub(last) < 800 {
            return;
        }
        if LAST_SOUND_PLAYED_MS
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
        {
            return;
        }

        let wide_opt = SOUND_PATH_WIDE.get_or_init(|| {
            let mut candidates: Vec<std::path::PathBuf> = Vec::with_capacity(5);
            if let Ok(exe) = std::env::current_exe() {
                if let Some(dir) = exe.parent() {
                    candidates.push(dir.join("manu.wav"));
                    if let Some(p1) = dir.parent() {
                        candidates.push(p1.join("manu.wav"));
                        if let Some(p2) = p1.parent() {
                            candidates.push(p2.join("manu.wav"));
                        }
                    }
                }
            }
            candidates.push(std::path::PathBuf::from("manu.wav"));

            candidates.into_iter().find(|p| p.is_file()).map(|wav_path| {
                wav_path
                    .as_os_str()
                    .encode_wide()
                    .chain(std::iter::once(0))
                    .collect()
            })
        });

        if let Some(wide) = wide_opt.as_ref() {
            unsafe {
                let _ = PlaySoundW(wide.as_ptr(), 0, SND_FILENAME | SND_ASYNC | SND_NODEFAULT);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn finalize_saved_clip_metadata(
    output_path: std::path::PathBuf,
    config: &RecorderConfig,
    game_owned: String,
    event_kind_owned: String,
    event_ms: u64,
    dur_secs: f64,
    mut canonical_primary: crate::clips::CanonicalHighlightKind,
    hl_meta: ClipHighlightMeta,
    base_v_pts: u64,
    video_width: u32,
    video_height: u32,
    keyframe_timestamps_ms: Vec<u64>,
    mut captured_stems: Vec<crate::clips::ClipStemSidecarEntry>,
    has_legacy_stems: bool,
    sink: Option<EventSink>,
    is_priority: bool,
) -> Option<std::path::PathBuf> {
    set_last_saved_clip(output_path.clone());
    play_manual_clip_sound();
    let created_epoch_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let now_local = chrono::Local::now().format("%b %d %H:%M").to_string();
    let clean_game = if game_owned.trim().is_empty() || game_owned.eq_ignore_ascii_case("system") {
        "Desktop".to_string()
    } else {
        game_owned.clone()
    };
    let mut clean_tag = canonical_primary.as_tag().to_string();
    let mut default_title = format!("{clean_game} {clean_tag}, {now_local}");
    let verified_kills = crate::clips::count_verified_kills_in_markers(
        &hl_meta.events,
        (hl_meta.kills > 0).then_some(hl_meta.kills),
        canonical_primary,
    );
    let mut map_val = hl_meta.map.clone();
    let mut mode_val = hl_meta.mode.clone();
    let mut weapon_val = hl_meta.weapon.clone();
    let mut kills_opt = if verified_kills > 0 { Some(verified_kills) } else { None };
    let win_start = hl_meta
        .window_start_ms
        .unwrap_or_else(|| event_ms.saturating_sub(config.pre_roll_ms_for(&clean_tag)));
    let marker_base_ms = if base_v_pts > 0 { base_v_pts } else { win_start };
    let mut ordered_events = hl_meta.events.clone();
    if ordered_events.is_empty() {
        ordered_events.push(crate::clips::ClipEventMarker::new(
            canonical_primary.as_event_kind(),
            event_ms,
            marker_base_ms,
        ));
    } else {
        ordered_events.sort_by_key(|e| e.t_ms);
        for ev in &mut ordered_events {
            ev.relative_t_ms = ev.t_ms.saturating_sub(marker_base_ms);
        }
    }
    crate::clips::enforce_clip_metadata_invariants(
        &clean_game,
        &mut map_val,
        &mut mode_val,
        &mut weapon_val,
        &mut kills_opt,
        &mut clean_tag,
        &mut canonical_primary,
        &mut default_title,
        &ordered_events,
    );
    let mut resolved_tags = vec![clean_tag.clone()];
    for t in &hl_meta.tags {
        if !resolved_tags.iter().any(|existing| existing.eq_ignore_ascii_case(t)) {
            resolved_tags.push(t.to_ascii_lowercase());
        }
    }
    for ev in &ordered_events {
        let t = ev.canonical_kind().as_tag().to_string();
        if !resolved_tags.iter().any(|existing| existing.eq_ignore_ascii_case(&t)) {
            resolved_tags.push(t);
        }
    }
    if canonical_primary.is_highlight()
        && !resolved_tags.iter().any(|t| t.eq_ignore_ascii_case("highlight"))
    {
        resolved_tags.push("highlight".to_string());
    }
    if captured_stems.is_empty() && has_legacy_stems {
        captured_stems = vec![
            crate::clips::ClipStemSidecarEntry {
                id: "game".to_string(),
                executable: format!("{}.exe", clean_game.to_lowercase().replace(' ', "")),
                display_name: clean_game.clone(),
                icon_path: None,
            },
            crate::clips::ClipStemSidecarEntry {
                id: "discord".to_string(),
                executable: "discord.exe".to_string(),
                display_name: "Discord".to_string(),
                icon_path: None,
            },
            crate::clips::ClipStemSidecarEntry {
                id: "mic".to_string(),
                executable: "microphone".to_string(),
                display_name: "Microphone".to_string(),
                icon_path: None,
            },
            crate::clips::ClipStemSidecarEntry {
                id: "other".to_string(),
                executable: "other".to_string(),
                display_name: "Other".to_string(),
                icon_path: None,
            },
        ];
    }
    for entry in &mut captured_stems {
        if entry.id == "game" && (entry.display_name.is_empty() || entry.display_name.eq_ignore_ascii_case("game")) {
            entry.display_name = clean_game.clone();
        }
    }
    let separate_audio_tracks = config.separate_audio_tracks;
    let has_isolated_app_stem = captured_stems
        .iter()
        .any(|s| !matches!(s.id.as_str(), "mic" | "microphone" | "unseparated"));
    let has_stems = separate_audio_tracks && !captured_stems.is_empty() && has_isolated_app_stem;
    let fallback_reason = if has_stems {
        None
    } else if separate_audio_tracks {
        crate::core::config::stem_unavailable_reason(
            crate::core::config::evaluate_stem_capability_status(
                config,
                crate::audio::query_windows_build_number(),
                crate::audio::last_stem_failure_reason().as_deref(),
            ),
        )
        .or_else(crate::audio::last_stem_failure_reason)
        .or_else(|| {
            Some("unseparated: isolated per-application stems were unavailable during recording".to_string())
        })
    } else {
        crate::core::config::stem_unavailable_reason(
            crate::core::config::evaluate_stem_capability_status(
                config,
                crate::audio::query_windows_build_number(),
                crate::audio::last_stem_failure_reason().as_deref(),
            ),
        )
    };
    let mut stem_names_for_meta = vec!["Master".to_string()];
    if has_stems {
        for entry in &captured_stems {
            stem_names_for_meta.push(entry.display_name.clone());
        }
    }
    let stem_rates_for_meta = vec![48_000; stem_names_for_meta.len()];
    let sidecar_meta = crate::clips::ClipSidecarMeta {
        display_title: default_title.clone(),
        game: clean_game.clone(),
        tag: clean_tag.clone(),
        event_kind: canonical_primary.as_event_kind().to_string(),
        primary_highlight: Some(canonical_primary),
        tags: resolved_tags.clone(),
        events: ordered_events.clone(),
        map: map_val.clone(),
        mode: mode_val.clone(),
        weapon: weapon_val.clone(),
        kills: kills_opt,
        favorite: false,
        created_epoch_secs,
        duration_secs: Some(dur_secs),
        has_separated_stems: Some(has_stems),
        stem_names: stem_names_for_meta.clone(),
        stem_sample_rates: stem_rates_for_meta.clone(),
        stems: if has_stems { captured_stems.clone() } else { Vec::new() },
        stem_fallback_reason: fallback_reason.clone(),
        keyframe_timestamps_ms,
        video_width: Some(video_width),
        video_height: Some(video_height),
        video_fps: Some(config.fps.as_u32()),
        video_codec: Some("h264".to_string()),
        audio_codec: Some("aac".to_string()),
        streak_id: hl_meta.streak_id,
        priority_rank: Some(canonical_primary.priority_rank()),
    };
    if let Err(e) = crate::clips::save_clip_sidecar(&output_path, &sidecar_meta) {
        emit_error(&sink, "sidecar_write_failed", &e.to_string());
        return None;
    }
    let file_mtime_secs = std::fs::metadata(&output_path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(created_epoch_secs);
    let clip_id = crate::clips::compute_stable_clip_id(&output_path);
    let thumb_path = crate::clips::resolve_thumb_cache_path(&output_path, file_mtime_secs);
    let clip_item = crate::clips::ClipItem {
        id: clip_id,
        display_title: default_title,
        game: clean_game,
        tag: clean_tag,
        primary_highlight: canonical_primary,
        tags: resolved_tags,
        events: ordered_events,
        map: map_val,
        mode: mode_val,
        weapon: weapon_val,
        kills: kills_opt,
        date_label: "Today".to_string(),
        duration_secs: dur_secs,
        duration_label: crate::clips::format_mm_ss(dur_secs),
        favorite: false,
        has_separate_stems: has_stems,
        stem_fallback_reason: fallback_reason,
        file_path: output_path.clone(),
        thumb_path,
        mtime_secs: file_mtime_secs,
        is_pending: false,
        stem_names: stem_names_for_meta,
        stem_sample_rates: stem_rates_for_meta,
        stems: if has_stems { captured_stems } else { Vec::new() },
    };
    if let Some(ref s) = sink {
        s.emit(
            "clip.saved",
            None,
            json!({
                "path": output_path.to_string_lossy(),
                "game": game_owned,
                "event": event_kind_owned,
                "priority": is_priority,
                "clip_item": serde_json::to_value(&clip_item).unwrap_or(serde_json::Value::Null),
            }),
        );
    }
    Some(output_path)
}

/// Copies a finished clip into the user's shared folder.
///
/// Only Android needs this: every other platform writes the clip straight into
/// a real directory, so the file is already where the user asked for it. On a
/// phone the recording lives in the app's private storage and MediaStore owns
/// `Movies`, so the finished file is published there.
///
/// The copy is deliberately fire-and-forget: it can block on a slow volume and
/// a slow save must never delay the encoder or the UI. The outcome goes back
/// through `clip.exported` so the GUI can confirm it, and a failure leaves the
/// recording in place where the library still lists it.
pub(crate) fn publish_finished_clip(
    path: &Path,
    folder: &str,
    sink: &Option<EventSink>,
) {
    #[cfg(target_os = "android")]
    {
        let path = path.to_path_buf();
        let sink = sink.clone();
        let folder = folder.to_string();
        crate::platform::android::export::spawn_export(path, folder, move |res| {
            if let Some(s) = sink {
                match res {
                    Ok(location) => s.emit(
                        "clip.exported",
                        None,
                        json!({ "location": location, "ok": true }),
                    ),
                    Err(err) => s.emit(
                        "clip.export_failed",
                        None,
                        json!({ "error": err, "ok": false }),
                    ),
                }
            }
        });
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (path, folder, sink);
    }
}

pub(crate) async fn save_clip_with_meta(
    video_packets: Vec<Arc<buffer::CompressedPacket>>,
    audio_packets: Vec<Arc<buffer::CompressedPacket>>,
    config: RecorderConfig,
    codec_info: Arc<Mutex<Option<encoder::CodecContextInfo>>>,
    game: &str,
    event_kind: &str,
    event_ms: u64,
    sink: Option<EventSink>,
    is_priority: bool,
    hl_meta: ClipHighlightMeta,
) -> Option<std::path::PathBuf> {
    let dur_secs = match validate_snapshot_packets(&video_packets) {
        Ok(d) => d,
        Err(reason) => {
            emit_error(&sink, "highlight_snapshot_invalid", reason);
            return None;
        }
    };

    let _permit = match tokio::time::timeout(Duration::from_secs(30), SAVE_PERMITS.acquire()).await {
        Ok(Ok(permit)) => permit,
        Ok(Err(_)) => {
            emit_error(&sink, "save_semaphore_closed", "save semaphore closed");
            return None;
        }
        Err(_) => {
            emit_error(
                &sink,
                "save_timeout",
                "clip save timed out after 30s waiting for save slot",
            );
            return None;
        }
    };

    let storage_cfg_for_check = config.storage.clone();
    let game_for_dir = game.to_string();
    let min_free_gb = config.storage.min_free_gb;
    let storage_prep = tokio::task::spawn_blocking(move || {
        let dir = storage::StorageManager::resolve_game_clip_dir(
            &storage_cfg_for_check,
            &game_for_dir,
            None,
        )
        .map_err(|e| ("storage_resolution_failed", e))?;
        storage::StorageManager::ensure_free_space(&dir, min_free_gb)
            .map_err(|e| ("storage_full", e))?;
        Ok::<std::path::PathBuf, (&'static str, String)>(dir)
    })
    .await;

    let clip_dir = match storage_prep {
        Ok(Ok(dir)) => dir,
        Ok(Err((code, e))) => {
            emit_error(&sink, code, &e);
            return None;
        }
        Err(join_err) => {
            emit_error(
                &sink,
                "storage_resolution_failed",
                &format!("storage check panicked: {join_err}"),
            );
            return None;
        }
    };

    let canonical_primary = hl_meta
        .primary_highlight
        .or_else(|| hl_meta.events.iter().map(|e| e.canonical_kind()).max())
        .unwrap_or_else(|| crate::clips::CanonicalHighlightKind::from_event_kind(event_kind));
    let canonical_tag_str = canonical_primary.as_tag().to_string();
    let filename = super::super::formats::format_clip_filename_with_container(
        game,
        &canonical_tag_str,
        event_ms,
        config.container,
    );
    let mut base_name = std::path::PathBuf::from(filename);
    base_name.set_extension(config.container.extension());
    let base_name_str = base_name
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("clip.mp4");
    let output_path = crate::recorder::formats::ensure_unique_clip_path(&clip_dir, base_name_str);

    let info_opt = match codec_info.lock() {
        Ok(g) => g.clone(),
        Err(poison) => poison.into_inner().clone(),
    };

    let info = match info_opt {
        Some(i) => i,
        None => {
            emit_error(
                &sink,
                "missing_codec_info",
                "cannot mux clip without video sps/pps headers",
            );
            return None;
        }
    };

    let game_owned = game.to_string();
    let event_kind_owned = event_kind.to_string();
    let output_path_clone = output_path.clone();
    let config_clone = config.clone();
    let separate_audio_tracks = config.separate_audio_tracks;
    let base_v_pts = video_packets.first().map(|p| p.pts_ms).unwrap_or(0);
    let keyframe_timestamps_ms: Vec<u64> = video_packets
        .iter()
        .filter(|p| p.is_keyframe)
        .map(|p| p.pts_ms.saturating_sub(base_v_pts))
        .collect();
    let video_width = info.width;
    let video_height = info.height;
    let mut captured_stems = if separate_audio_tracks {
        encoder::collect_ordered_stem_descriptors(&audio_packets)
    } else {
        Vec::new()
    };
    let has_legacy_stems = separate_audio_tracks
        && captured_stems.is_empty()
        && audio_packets.iter().any(|p| {
            p.stems.as_ref().map_or(false, |s| {
                !s.game.is_empty() || !s.discord.is_empty() || !s.mic.is_empty() || !s.other.is_empty()
            })
        });

    let res = tokio::task::spawn_blocking(move || {
        priority::set_low_priority();
        let part_path = part_path_for(&output_path_clone);
        let mux_res = encoder::EncoderPipeline::mux_clip(
            &video_packets,
            &audio_packets,
            &part_path,
            &config_clone,
            &info,
        );
        if let Err(e) = mux_res {
            let _ = std::fs::remove_file(&part_path);
            return Err(e);
        }
        finalize_part_file(&part_path, &output_path_clone)
    })
    .await;

    match res {
        Ok(Ok(())) => {
            let sink_for_export = sink.clone();
            // The config is still owned here at this point; the mux closure only
            // got `config_clone`.
            let publish_folder = config.storage.publish_folder.clone();
            let saved = finalize_saved_clip_metadata(
            output_path,
            &config,
            game_owned,
            event_kind_owned,
            event_ms,
            dur_secs,
            canonical_primary,
            hl_meta,
            base_v_pts,
            video_width,
            video_height,
            keyframe_timestamps_ms,
            captured_stems,
            has_legacy_stems,
            sink,
            is_priority,
            );
            if let Some(p) = saved.as_ref() {
                publish_finished_clip(p, &publish_folder, &sink_for_export);
            }
            saved
        }
        Ok(Err(e)) => {
            emit_error(&sink, "clip_mux_failed", &e);
            None
        }
        Err(join_err) => {
            emit_error(&sink, "mux_task_panicked", &format!("{join_err}"));
            None
        }
    }
}


pub(crate) async fn save_clip_from_snapshot_with_meta(
    snapshot: buffer::ClipSnapshot,
    config: RecorderConfig,
    codec_info: Arc<Mutex<Option<encoder::CodecContextInfo>>>,
    game: &str,
    event_kind: &str,
    event_ms: u64,
    sink: Option<EventSink>,
    is_priority: bool,
    hl_meta: ClipHighlightMeta,
) -> Option<std::path::PathBuf> {
    let dur_secs = match snapshot.duration_secs() {
        Ok(d) => d,
        Err(reason) => {
            drop(snapshot);
            emit_error(&sink, "highlight_snapshot_invalid", reason);
            return None;
        }
    };

    let _permit = match tokio::time::timeout(Duration::from_secs(30), SAVE_PERMITS.acquire()).await {
        Ok(Ok(permit)) => permit,
        Ok(Err(_)) => {
            drop(snapshot);
            emit_error(&sink, "save_semaphore_closed", "save semaphore closed");
            return None;
        }
        Err(_) => {
            drop(snapshot);
            emit_error(
                &sink,
                "save_timeout",
                "clip save timed out after 30s waiting for save slot",
            );
            return None;
        }
    };

    let storage_cfg_for_check = config.storage.clone();
    let game_for_dir = game.to_string();
    let min_free_gb = config.storage.min_free_gb;
    let storage_prep = tokio::task::spawn_blocking(move || {
        let dir = storage::StorageManager::resolve_game_clip_dir(
            &storage_cfg_for_check,
            &game_for_dir,
            None,
        )
        .map_err(|e| ("storage_resolution_failed", e))?;
        storage::StorageManager::ensure_free_space(&dir, min_free_gb)
            .map_err(|e| ("storage_full", e))?;
        Ok::<std::path::PathBuf, (&'static str, String)>(dir)
    })
    .await;

    let clip_dir = match storage_prep {
        Ok(Ok(dir)) => dir,
        Ok(Err((code, e))) => {
            drop(snapshot);
            emit_error(&sink, code, &e);
            return None;
        }
        Err(join_err) => {
            drop(snapshot);
            emit_error(
                &sink,
                "storage_resolution_failed",
                &format!("storage check panicked: {join_err}"),
            );
            return None;
        }
    };

    let canonical_primary = hl_meta
        .primary_highlight
        .or_else(|| hl_meta.events.iter().map(|e| e.canonical_kind()).max())
        .unwrap_or_else(|| crate::clips::CanonicalHighlightKind::from_event_kind(event_kind));
    let canonical_tag_str = canonical_primary.as_tag().to_string();
    let filename = super::super::formats::format_clip_filename_with_container(
        game,
        &canonical_tag_str,
        event_ms,
        config.container,
    );
    let mut base_name = std::path::PathBuf::from(filename);
    base_name.set_extension(config.container.extension());
    let base_name_str = base_name
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("clip.mp4");
    let output_path = crate::recorder::formats::ensure_unique_clip_path(&clip_dir, base_name_str);

    let info_opt = snapshot.codec_info().cloned().or_else(|| {
        match codec_info.lock() {
            Ok(g) => g.clone(),
            Err(poison) => poison.into_inner().clone(),
        }
    });

    let info = match info_opt {
        Some(i) => i,
        None => {
            drop(snapshot);
            emit_error(
                &sink,
                "missing_codec_info",
                "cannot mux clip without video sps/pps headers",
            );
            return None;
        }
    };

    let game_owned = game.to_string();
    let event_kind_owned = event_kind.to_string();
    let output_path_clone = output_path.clone();
    let config_clone = config.clone();
    let separate_audio_tracks = config.separate_audio_tracks;
    let base_v_pts = snapshot.first_video_pts_ms().unwrap_or(0);
    let keyframe_timestamps_ms = snapshot.keyframe_timestamps_ms();
    let video_width = info.width;
    let video_height = info.height;
    let mut captured_stems = if separate_audio_tracks {
        encoder::collect_ordered_stem_descriptors(snapshot.audio_packets())
    } else {
        Vec::new()
    };
    let has_legacy_stems = separate_audio_tracks
        && captured_stems.is_empty()
        && snapshot.audio_packets().iter().any(|p| {
            p.stems.as_ref().map_or(false, |s| {
                !s.game.is_empty()
                    || !s.discord.is_empty()
                    || !s.mic.is_empty()
                    || !s.other.is_empty()
            })
        });

    let res = tokio::task::spawn_blocking(move || {
        let _bg = BackgroundIoPriorityGuard::enter();
        let part_path = part_path_for(&output_path_clone);
        let mux_res = encoder::EncoderPipeline::mux_clip_from_snapshot(
            &snapshot,
            &part_path,
            &config_clone,
            &info,
        );
        drop(snapshot);
        if let Err(e) = mux_res {
            let _ = std::fs::remove_file(&part_path);
            return Err(e);
        }
        finalize_part_file(&part_path, &output_path_clone)
    })
    .await;

    match res {
        Ok(Ok(())) => {
            let sink_for_export = sink.clone();
            // The config is still owned here at this point; the mux closure only
            // got `config_clone`.
            let publish_folder = config.storage.publish_folder.clone();
            let saved = finalize_saved_clip_metadata(
            output_path,
            &config,
            game_owned,
            event_kind_owned,
            event_ms,
            dur_secs,
            canonical_primary,
            hl_meta,
            base_v_pts,
            video_width,
            video_height,
            keyframe_timestamps_ms,
            captured_stems,
            has_legacy_stems,
            sink,
            is_priority,
            );
            if let Some(p) = saved.as_ref() {
                publish_finished_clip(p, &publish_folder, &sink_for_export);
            }
            saved
        }
        Ok(Err(e)) => {
            let _ = std::fs::remove_file(&output_path);
            emit_error(&sink, "clip_mux_failed", &e);
            None
        }
        Err(join_err) => {
            let _ = std::fs::remove_file(&output_path);
            emit_error(&sink, "mux_task_panicked", &format!("{join_err}"));
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    fn mk_pkt(pts_ms: u64, key: bool) -> Arc<buffer::CompressedPacket> {
        Arc::new(buffer::CompressedPacket {
            kind: buffer::PacketKind::Video,
            pts_ms,
            pts: (pts_ms as i64) * 90,
            dts: (pts_ms as i64) * 90,
            duration: 1500,
            is_keyframe: key,
            data: Bytes::from_static(&[0, 0, 0, 2, 0x65, 0x88]),
            stems: None,
        })
    }

    #[test]
    fn test_atomic_save_rejects_empty_and_keyframeless_snapshots() {
        assert!(validate_snapshot_packets(&[]).is_err());
        assert!(validate_snapshot_packets(&[mk_pkt(1000, false), mk_pkt(1016, false)]).is_err());
        let dur = validate_snapshot_packets(&[mk_pkt(1000, true), mk_pkt(2000, false)]).unwrap();
        assert!(dur >= 0.99);
    }

    #[test]
    fn test_metadata_upgrade_preserves_stable_clip_id() {
        let _env_guard = crate::clips::metadata::CACHE_ENV_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!(
            "clotch_meta_up_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        struct SaverCacheGuard(Option<std::ffi::OsString>);
        impl Drop for SaverCacheGuard {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(v) => std::env::set_var("CLOTCH_CACHE_DIR", v),
                    None => std::env::remove_var("CLOTCH_CACHE_DIR"),
                }
            }
        }
        let _cache_guard = SaverCacheGuard(std::env::var_os("CLOTCH_CACHE_DIR"));
        std::env::set_var("CLOTCH_CACHE_DIR", &dir);
        let clip_path = dir.join("Val_kill_1000.mp4");
        std::fs::write(&clip_path, b"valid_mp4_bytes").unwrap();
        let id_before = crate::clips::compute_stable_clip_id(&clip_path);
        let upgrade = ClipMetadataUpgrade {
            window_id: 7,
            game: "Valorant".to_string(),
            primary_highlight: crate::clips::CanonicalHighlightKind::Ace,
            kill_count: 5,
            tags: vec!["ace".to_string(), "highlight".to_string()],
            events: Vec::new(),
        };
        apply_clip_metadata_upgrade(&clip_path, &upgrade, &None).unwrap();
        assert_eq!(crate::clips::compute_stable_clip_id(&clip_path), id_before);
        let sidecar = crate::clips::migrate_or_read_clip_sidecar(&clip_path).unwrap();
        assert_eq!(sidecar.primary_highlight, Some(crate::clips::CanonicalHighlightKind::Ace));
        assert_eq!(sidecar.kills, Some(5));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_overlap_coalesce_and_busy_queue_bound() {
        let cfg = RecorderConfig::default();
        let mut queue = std::collections::VecDeque::new();
        let mk_win = |id: u64, game: &str, t_ms: u64| ClipWindow {
            window_id: id,
            state: super::super::planner::WindowState::Open,
            game: game.to_string(),
            primary_highlight: crate::clips::CanonicalHighlightKind::Manual,
            event_kind: "manual".to_string(),
            tags: vec!["manual".to_string()],
            first_event_ms: t_ms,
            last_event_ms: t_ms,
            window_start_ms: t_ms.saturating_sub(5_000),
            window_end_ms: t_ms,
            first_instant: std::time::Instant::now(),
            deadline: std::time::Instant::now(),
            priority_rank: 1,
            map_name: String::new(),
            mode_name: String::new(),
            weapon_name: String::new(),
            kill_count: 0,
            events: Vec::new(),
            supersede_clip_path: None,
            manual_attached: true,
            event_kinds: Vec::new(),
            streak_id: None,
            zero_pre_roll: false,
        };

        assert_eq!(
            enqueue_overlapping_window(&mut queue, mk_win(1, "Val", 10_000), &cfg, &None),
            OverlapQueueOutcome::Queued
        );
        assert_eq!(
            enqueue_overlapping_window(&mut queue, mk_win(2, "Val", 10_600), &cfg, &None),
            OverlapQueueOutcome::Coalesced
        );
        assert_eq!(queue.len(), 1);

        assert_eq!(
            enqueue_overlapping_window(&mut queue, mk_win(3, "CS2", 12_000), &cfg, &None),
            OverlapQueueOutcome::Queued
        );
        assert_eq!(
            enqueue_overlapping_window(&mut queue, mk_win(4, "Apex", 14_000), &cfg, &None),
            OverlapQueueOutcome::Queued
        );
        assert_eq!(
            enqueue_overlapping_window(&mut queue, mk_win(5, "RL", 16_000), &cfg, &None),
            OverlapQueueOutcome::Queued
        );
        assert_eq!(queue.len(), MAX_OVERLAP_QUEUE);
        assert_eq!(
            enqueue_overlapping_window(&mut queue, mk_win(6, "OW2", 18_000), &cfg, &None),
            OverlapQueueOutcome::Busy
        );
        assert_eq!(queue.len(), MAX_OVERLAP_QUEUE);
    }

    #[tokio::test]
    async fn test_async_save_failure_drops_pins_and_deletes_partial_file() {
        let rb = buffer::RingBuffer::new(Duration::from_secs(30), 256);
        rb.set_active_context(buffer::CaptureContext::Game);
        rb.push_video(1_000, mk_pkt(1_000, true));
        rb.push_video(1_500, mk_pkt(1_500, false));
        let snap = rb.snapshot_range(1_000, 1_500);
        assert_eq!(rb.total_pin_refcount(), 1);

        let mut cfg = RecorderConfig::default();
        cfg.storage.mode = super::super::config::StorageMode::Custom(
            std::path::PathBuf::from("/nonexistent_invalid_root_clotch_dir_zzzz"),
        );
        let codec_info = Arc::new(Mutex::new(None));
        let res = save_clip_from_snapshot_with_meta(
            snap,
            cfg,
            codec_info,
            "Valorant",
            "manual",
            1_500,
            None,
            true,
            ClipHighlightMeta::default(),
        )
        .await;
        assert!(res.is_none());
        assert_eq!(rb.total_pin_refcount(), 0);
        assert_eq!(rb.pinned_segment_count(), 0);
    }

    #[test]
    fn test_linked_streak_windows_coalesce_within_cap_and_stay_separate_over_cap() {
        let cfg = RecorderConfig::default();
        let mut queue = std::collections::VecDeque::new();
        let mk_streak = |id: u64, start_ms: u64, end_ms: u64, streak: u64| ClipWindow {
            window_id: id,
            state: super::super::planner::WindowState::Sealed,
            game: "Valorant".to_string(),
            primary_highlight: crate::clips::CanonicalHighlightKind::Kill,
            event_kind: "player.kill".to_string(),
            tags: vec!["kill".to_string()],
            first_event_ms: start_ms,
            last_event_ms: end_ms,
            window_start_ms: start_ms.saturating_sub(2_000),
            window_end_ms: end_ms.saturating_add(2_000),
            first_instant: std::time::Instant::now(),
            deadline: std::time::Instant::now(),
            priority_rank: 1,
            map_name: String::new(),
            mode_name: String::new(),
            weapon_name: String::new(),
            kill_count: 1,
            events: vec![crate::clips::ClipEventMarker::new("player.kill", start_ms, 0)],
            supersede_clip_path: None,
            manual_attached: false,
            event_kinds: vec!["player.kill".to_string()],
            streak_id: Some(streak),
            zero_pre_roll: false,
        };

        assert_eq!(
            enqueue_overlapping_window(&mut queue, mk_streak(1, 10_000, 10_000, 42), &cfg, &None),
            OverlapQueueOutcome::Queued
        );
        assert_eq!(
            enqueue_overlapping_window(&mut queue, mk_streak(2, 12_000, 12_000, 42), &cfg, &None),
            OverlapQueueOutcome::Coalesced
        );
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].kill_count, 2);
        assert_eq!(queue[0].streak_id, Some(42));

        let far_end = 10_000 + cfg.max_clip_duration_ms() + 10_000;
        assert_eq!(
            enqueue_overlapping_window(&mut queue, mk_streak(3, far_end, far_end, 42), &cfg, &None),
            OverlapQueueOutcome::Queued
        );
        assert_eq!(queue.len(), 2);
        assert_eq!(queue[1].streak_id, Some(42));
    }

    #[test]
    fn test_atomic_part_file_finalize_and_rename() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "clotch_atomic_part_test_{}_{}",
            std::process::id(),
            nanos
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let final_path = dir.join("clip.mp4");
        let part_path = part_path_for(&final_path);
        assert_eq!(part_path, dir.join("clip.mp4.part"));

        std::fs::write(&part_path, b"mp4_payload_bytes").unwrap();
        finalize_part_file(&part_path, &final_path).unwrap();
        assert!(!part_path.exists());
        assert!(final_path.is_file());

        let _ = std::fs::remove_dir_all(&dir);
    }
}