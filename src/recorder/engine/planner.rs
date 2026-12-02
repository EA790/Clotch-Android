use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::games::definitions::{canonical_game_key, highlight_policy_for_game, AceRule};

use super::config::{Container, RecorderConfig};
use super::{diag, telemetry, Event};

static NEXT_WINDOW_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_STREAK_ID: AtomicU64 = AtomicU64::new(1);

pub fn next_window_id() -> u64 {
    NEXT_WINDOW_ID.fetch_add(1, Ordering::Relaxed)
}

pub fn next_streak_id() -> u64 {
    NEXT_STREAK_ID.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowState {
    Open,
    Sealed,
    Closing,
    Dispatched,
    Saved,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipMetadataUpgrade {
    pub window_id: u64,
    pub game: String,
    pub primary_highlight: crate::clips::CanonicalHighlightKind,
    pub kill_count: u32,
    pub tags: Vec<String>,
    pub events: Vec<crate::clips::ClipEventMarker>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipWindow {
    pub window_id: u64,
    pub state: WindowState,
    pub game: String,
    pub primary_highlight: crate::clips::CanonicalHighlightKind,
    pub event_kind: String,
    pub tags: Vec<String>,
    pub first_event_ms: u64,
    pub last_event_ms: u64,
    pub window_start_ms: u64,
    pub window_end_ms: u64,
    pub first_instant: Instant,
    pub deadline: Instant,
    pub priority_rank: u8,
    pub map_name: String,
    pub mode_name: String,
    pub weapon_name: String,
    pub kill_count: u32,
    pub events: Vec<crate::clips::ClipEventMarker>,
    pub supersede_clip_path: Option<std::path::PathBuf>,
    pub manual_attached: bool,
    pub event_kinds: Vec<String>,
    pub streak_id: Option<u64>,
    pub zero_pre_roll: bool,
}

impl ClipWindow {
    pub fn recompute_bounds(&mut self, config: &RecorderConfig) {
        self.recompute_bounds_with_retention(config, false, None);
    }

    pub(crate) fn recompute_bounds_internal(&mut self, config: &RecorderConfig, inferred_only: bool) {
        self.recompute_bounds_with_retention(config, inferred_only, None);
    }

    pub(crate) fn recompute_bounds_with_retention(
        &mut self,
        config: &RecorderConfig,
        inferred_only: bool,
        retention_ms: Option<u64>,
    ) {
        let has_canonical_kills = self.events.iter().any(|e| {
            matches!(
                e.kind.trim().to_ascii_lowercase().as_str(),
                "player.kill" | "kill" | "first_blood"
            )
        });
        let has_kill_markers = has_canonical_kills
            || self.events.iter().any(|e| {
                matches!(
                    e.kind.trim().to_ascii_lowercase().as_str(),
                    "workshop.kill" | "champion_kill"
                )
            });
        let marker_kills = self
            .events
            .iter()
            .filter(|e| {
                let low = e.kind.trim().to_ascii_lowercase();
                if has_canonical_kills {
                    matches!(low.as_str(), "player.kill" | "kill" | "first_blood")
                } else {
                    matches!(low.as_str(), "workshop.kill" | "champion_kill")
                }
            })
            .map(|e| e.kills_delta.unwrap_or(1))
            .sum::<u32>();
        let explicit_streak_kills = self
            .events
            .iter()
            .filter(|e| {
                matches!(
                    e.kind.trim().to_ascii_lowercase().as_str(),
                    "player.multikill" | "multikill" | "player.ace" | "ace" | "pentakill" | "rampage" | "player.squad_wipe" | "squad_wipe"
                )
            })
            .filter_map(|e| e.kills_delta)
            .max()
            .unwrap_or(0);
        if has_kill_markers {
            self.kill_count = marker_kills.max(explicit_streak_kills);
        } else if explicit_streak_kills > 0 {
            self.kill_count = self.kill_count.max(explicit_streak_kills);
        }
        if has_kill_markers && self.kill_count <= 1 {
            self.events.retain(|e| {
                !matches!(
                    e.kind.trim().to_ascii_lowercase().as_str(),
                    "player.multikill" | "multikill" | "player.ace" | "ace"
                )
            });
        }
        if self.weapon_name.is_empty() {
            if let Some(w) = self.events.iter().find_map(|e| e.weapon.as_ref()) {
                self.weapon_name = w.clone();
            }
        }
        let highest = if !self.events.is_empty() {
            crate::clips::classify_window_for_game(
                &self.game,
                &self.events,
                self.kill_count,
                inferred_only,
            )
        } else {
            self.primary_highlight
        };
        self.primary_highlight = highest;
        self.event_kind = highest.as_event_kind().to_string();
        self.priority_rank = highest.priority_rank();

        let policy = highlight_policy_for_game(&self.game);
        let pre_roll = config.pre_roll_ms_for(highest.as_tag());
        let post_roll = if highest == crate::clips::CanonicalHighlightKind::Manual || self.manual_attached {
            0
        } else {
            config.post_roll_ms_for(highest.as_tag())
        };
        let actual_ret_ms = retention_ms.unwrap_or_else(|| {
            config
                .buffer_duration_secs
                .clamp(10, 7200)
                .saturating_mul(1000)
        });
        let max_dur = if highest == crate::clips::CanonicalHighlightKind::Manual {
            actual_ret_ms.max(config.max_clip_duration_ms())
        } else {
            let buf_safe_ms = actual_ret_ms
                .saturating_sub(5_000)
                .max(10_000);
            config.max_clip_duration_ms().min(buf_safe_ms)
        };

        if highest == crate::clips::CanonicalHighlightKind::Manual
            && self.window_start_ms > 0
            && self.window_start_ms < self.first_event_ms
        {
            self.window_end_ms = self.last_event_ms;
        } else {
            self.window_start_ms = if self.zero_pre_roll {
                self.first_event_ms
            } else {
                self.first_event_ms.saturating_sub(pre_roll)
            };
            let unclamped_end = self.last_event_ms.saturating_add(post_roll);
            self.window_end_ms = unclamped_end.min(self.window_start_ms.saturating_add(max_dur));
        }

        if !self.events.windows(2).all(|w| w[0].t_ms <= w[1].t_ms) {
            self.events.sort_by_key(|e| e.t_ms);
        }
        for ev in &mut self.events {
            ev.relative_t_ms = ev.t_ms.saturating_sub(self.window_start_ms);
        }

        let mut event_kinds = Vec::new();
        for ev in &self.events {
            if !event_kinds
                .iter()
                .any(|existing: &String| existing.eq_ignore_ascii_case(&ev.kind))
            {
                event_kinds.push(ev.kind.clone());
            }
        }
        self.event_kinds = event_kinds;

        let mut tags = vec![highest.as_tag().to_string()];
        for ev in &self.events {
            let t = ev.canonical_kind().as_tag().to_string();
            if !tags.iter().any(|existing| existing.eq_ignore_ascii_case(&t)) {
                tags.push(t);
            }
        }
        if self.manual_attached && !tags.iter().any(|t| t.eq_ignore_ascii_case("manual")) {
            tags.push("manual".to_string());
        }
        if highest.is_highlight() && !tags.iter().any(|t| t.eq_ignore_ascii_case("highlight")) {
            tags.push("highlight".to_string());
        }
        self.tags = tags;

        let merge_gap = config.merge_gap_ms_for(highest.as_tag());
        let seal_ms = self
            .last_event_ms
            .saturating_add(post_roll.max(merge_gap).max(policy.settle_delay_ms));
        let capped_seal = seal_ms.min(self.window_start_ms.saturating_add(max_dur));
        let remaining_ms = capped_seal.saturating_sub(self.last_event_ms);
        self.deadline = Instant::now() + Duration::from_millis(remaining_ms);
    }

    pub fn format_filename(&self, container: Container) -> String {
        super::super::formats::format_clip_filename_with_container(
            &self.game,
            self.primary_highlight.as_tag(),
            self.first_event_ms,
            container,
        )
    }
}

pub fn is_qualifying_highlight_event(event: &Event) -> bool {
    qualify_highlight_event(event).is_some()
}

fn log_planner_suppress(event: &Event, reason: &str, details: &str) {
    if !diag::should_emit_diag() {
        return;
    }
    diag::log_event_suppression(
        &event.game,
        &event.kind,
        &event.source,
        reason,
        &crate::tracker::current_live_phase(),
        details,
    );
}

pub fn qualify_highlight_event(event: &Event) -> Option<crate::tracker::Confidence> {
    qualify_highlight_event_with_noise(event, crate::tracker::is_combat_noise_filter_enabled())
}

pub fn qualify_highlight_event_with_noise(
    event: &Event,
    noise_filter_on: bool,
) -> Option<crate::tracker::Confidence> {
    let k = event.kind.trim().to_ascii_lowercase();
    if k.is_empty() || event.confidence == crate::tracker::Confidence::Unavailable {
        log_planner_suppress(event, "unavailable_confidence", "");
        return None;
    }
    if telemetry::is_hud_derived_event(event) {
        let via_str = event.data.get("via").and_then(|v| v.as_str()).unwrap_or("");
        if via_str.contains("ocr") {
            log_planner_suppress(event, "hud_ocr_rejected", via_str);
            return None;
        }
        let tier = crate::games::registry::automation_tier_for_game(&event.game);
        let allowed = crate::tracker::is_experimental_hud_pixel_enabled()
            || tier == crate::games::definitions::AutomationTier::VisualHud;
        if !allowed {
            log_planner_suppress(event, "hud_suppressed", "detail=hud_pixel_disabled");
            return None;
        }
    }
    let rule = telemetry::clip_rule_for_event(&event.game, &k);
    if !rule.opens_clip {
        return None;
    }
    qualify_highlight_confidence(event, &k, rule, noise_filter_on)
}

fn qualify_highlight_confidence(
    event: &Event,
    k: &str,
    rule: telemetry::GameClipRule,
    noise_filter_on: bool,
) -> Option<crate::tracker::Confidence> {
    let by_local_opt = event.data.get("by_local").and_then(|v| v.as_bool());
    let resolved_confidence = match by_local_opt {
        Some(true) => event.confidence,
        Some(false) => {
            let assisted = event
                .data
                .get("assisted_by_local")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if !(assisted && rule.allows_assisted_team_objective) && noise_filter_on {
                log_planner_suppress(event, "non_local_attribution", "by_local=false");
                return None;
            }
            event.confidence
        }
        None => {
            if rule.requires_local_attribution && noise_filter_on {
                log_planner_suppress(event, "non_local_attribution", "by_local=none");
                return None;
            }
            event.confidence
        }
    };

    if matches!(k, "player.clutch" | "clutch" | "player.round_multikill_win") {
        if let Some(won_val) = event.data.get("won") {
            if (won_val.is_null() || won_val.as_bool() == Some(false)) && noise_filter_on {
                log_planner_suppress(event, "clutch_not_won", "");
                return None;
            }
        }
    }

    if matches!(k, "player.multikill" | "multikill") {
        let count = event
            .data
            .get("count")
            .or_else(|| event.data.get("kill_streak"))
            .or_else(|| event.data.get("round_kills"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        if count < 2 && noise_filter_on {
            log_planner_suppress(event, "multikill_below_min", &format!("count={count}"));
            return None;
        }
    }

    if matches!(k, "player.ace" | "ace" | "pentakill" | "rampage") {
        let policy = highlight_policy_for_game(&event.game);
        let reported_count = event
            .data
            .get("round_kills")
            .or_else(|| event.data.get("count"))
            .or_else(|| event.data.get("kill_streak"))
            .or_else(|| event.data.get("kills"))
            .and_then(|v| v.as_u64());
        match policy.ace {
            AceRule::RoundWipe(req) | AceRule::StreakKills(req) => {
                if reported_count.unwrap_or(0) < req as u64 && noise_filter_on {
                    log_planner_suppress(
                        event,
                        "ace_below_threshold",
                        &format!("count={:?} req={req}", reported_count),
                    );
                    return None;
                }
            }
            AceRule::HatTrick(req) => {
                if reported_count.unwrap_or(0) < req as u64 && noise_filter_on {
                    log_planner_suppress(
                        event,
                        "hat_trick_below_threshold",
                        &format!("count={:?} req={req}", reported_count),
                    );
                    return None;
                }
            }
            AceRule::Never => {
                log_planner_suppress(event, "ace_disallowed_for_game", "");
                return None;
            }
        }
    }

    Some(resolved_confidence)
}

#[derive(Clone, Debug, Default)]
pub struct HighlightAccumulator {
    pub(crate) seq_start_ms: Option<u64>,
    pub(crate) seq_end_ms: Option<u64>,
    pub(crate) kills: u32,
    pub(crate) inferred_only: bool,
    pub(crate) has_any_event: bool,
    pub(crate) observed_round: Option<u64>,
    pub(crate) observed_map: Option<String>,
}

impl HighlightAccumulator {
    pub(crate) fn reset(&mut self) {
        self.seq_start_ms = None;
        self.seq_end_ms = None;
        self.kills = 0;
        self.inferred_only = false;
        self.has_any_event = false;
        self.observed_round = None;
        self.observed_map = None;
    }

    pub(crate) fn record_event(
        &mut self,
        game: &str,
        event: &Event,
        ev_at_ms: u64,
        payload_seq_start: Option<u64>,
    ) {
        let ev_round = event
            .data
            .get("round")
            .or_else(|| event.data.get("rounds_played"))
            .and_then(|v| v.as_u64());
        let ev_map = event
            .data
            .get("map")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let round_changed = matches!((self.observed_round, ev_round), (Some(a), Some(b)) if a != b);
        let map_changed = matches!(
            (self.observed_map.as_deref(), ev_map),
            (Some(a), Some(b)) if !a.eq_ignore_ascii_case(b)
        );
        if round_changed || map_changed {
            self.reset();
        }
        if let Some(r) = ev_round {
            self.observed_round = Some(r);
        }
        if let Some(m) = ev_map {
            self.observed_map = Some(m.to_string());
        }

        let policy = highlight_policy_for_game(game);
        let streak_win =
            crate::games::event_mapping::combat_timing_profile_for_game(game).streak_window_ms;
        if let Some(prev_end) = self.seq_end_ms {
            if !policy.round_scoped && ev_at_ms.saturating_sub(prev_end) > streak_win {
                self.reset();
            }
        }

        let k_low = event.kind.trim().to_ascii_lowercase();
        let is_counted_kill = matches!(k_low.as_str(), "player.kill" | "kill" | "first_blood")
            && event.data.get("knockdown").and_then(|v| v.as_bool()) != Some(true)
            && event.data.get("npc").and_then(|v| v.as_bool()) != Some(true);

        let is_cross_source_dup = event
            .data
            .get("cross_source_duplicate")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        if is_counted_kill {
            if !is_cross_source_dup {
                if let Some(prev_end) = self.seq_end_ms {
                    if ev_at_ms.saturating_sub(prev_end) > streak_win {
                        self.reset();
                    }
                }
                let delta = event
                    .data
                    .get("counter_delta")
                    .and_then(|v| v.as_u64())
                    .or_else(|| event.data.get("count").and_then(|v| v.as_u64()).filter(|&c| c > 1))
                    .unwrap_or(1) as u32;
                self.kills = self.kills.saturating_add(delta);
            }
        } else if self.kills == 0
            && matches!(
                k_low.as_str(),
                "player.multikill" | "multikill" | "player.ace" | "ace" | "pentakill" | "rampage" | "player.squad_wipe" | "squad_wipe"
            )
        {
            let count_kills = event
                .data
                .get("count")
                .or_else(|| event.data.get("kills"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32;
            self.kills = self.kills.max(count_kills);
        }

        let effective_start = match (self.seq_start_ms, payload_seq_start) {
            (Some(a), Some(b)) => a.min(b).min(ev_at_ms),
            (Some(a), None) => a.min(ev_at_ms),
            (None, Some(b)) => b.min(ev_at_ms),
            (None, None) => ev_at_ms,
        };
        self.seq_start_ms = Some(effective_start);
        self.seq_end_ms = Some(self.seq_end_ms.map_or(ev_at_ms, |prev| prev.max(ev_at_ms)));

        let is_inferred = event.confidence == crate::tracker::Confidence::Inferred;
        if !self.has_any_event {
            self.has_any_event = true;
            self.inferred_only = is_inferred;
        } else if !is_inferred {
            self.inferred_only = false;
        }
    }
}

pub struct ClipPlanner {
    pub config: RecorderConfig,
    pub active_game: Option<String>,
    pub active_map: String,
    pub active_mode: String,
    pub open_window: Option<ClipWindow>,
    pub recent_events: VecDeque<Event>,
    pub seq_start_ms: Option<u64>,
    pub seq_end_ms: Option<u64>,
    pub seq_kills: u32,
    pub accumulator: HighlightAccumulator,
    pub save_in_progress: bool,
    pub queued_windows: VecDeque<ClipWindow>,
    pub completed_windows: Vec<ClipWindow>,
    dispatched_windows: HashMap<u64, ClipWindow>,
    snapshotted_windows: HashSet<u64>,
    pending_upgrades: Vec<ClipMetadataUpgrade>,
    clock_origin: Instant,
    pub open_window_locked: bool,
    pub open_window_inferred_only: bool,
    pub effective_retention_ms: Option<u64>,
}

fn is_metadata_only_upgrade_event(event: &Event) -> bool {
    matches!(
        event.kind.trim().to_ascii_lowercase().as_str(),
        "player.ace"
            | "ace"
            | "pentakill"
            | "rampage"
            | "player.multikill"
            | "multikill"
            | "player.clutch"
            | "clutch"
            | "player.round_multikill_win"
            | "player.squad_wipe"
            | "squad_wipe"
            | "hat_trick"
    )
}

impl ClipPlanner {
    pub fn new(config: RecorderConfig) -> Self {
        Self {
            config,
            active_game: None,
            active_map: String::new(),
            active_mode: String::new(),
            open_window: None,
            recent_events: VecDeque::with_capacity(64),
            seq_start_ms: None,
            seq_end_ms: None,
            seq_kills: 0,
            accumulator: HighlightAccumulator::default(),
            save_in_progress: false,
            queued_windows: VecDeque::new(),
            completed_windows: Vec::new(),
            dispatched_windows: HashMap::new(),
            snapshotted_windows: HashSet::new(),
            pending_upgrades: Vec::new(),
            clock_origin: Instant::now(),
            open_window_locked: false,
            open_window_inferred_only: false,
            effective_retention_ms: None,
        }
    }

    pub fn set_effective_retention_ms(&mut self, retention_ms: u64) {
        self.effective_retention_ms = (retention_ms > 0).then_some(retention_ms);
    }

    pub fn mark_window_snapshotted(&mut self, window_id: u64) {
        self.snapshotted_windows.insert(window_id);
    }

    pub fn is_window_snapshotted(&self, window_id: u64) -> bool {
        self.snapshotted_windows.contains(&window_id)
    }

    pub fn seal_deadline_ms(&self, window: &ClipWindow) -> u64 {
        let post_roll = if window.primary_highlight == crate::clips::CanonicalHighlightKind::Manual
            || window.manual_attached
        {
            0
        } else {
            self.config
                .post_roll_ms_for(window.primary_highlight.as_tag())
        };
        let policy = highlight_policy_for_game(&window.game);
        let post_roll_deadline = window
            .last_event_ms
            .saturating_add(post_roll.max(policy.settle_delay_ms));
        if self.open_window_locked
            && self.config.filter_window_lock
            && crate::tracker::is_window_lock_filter_enabled()
            && self
                .open_window
                .as_ref()
                .is_some_and(|w| w.window_id == window.window_id)
        {
            return window.window_end_ms.min(post_roll_deadline);
        }
        let merge_gap = self
            .config
            .merge_gap_ms_for(window.primary_highlight.as_tag());
        let merge_gap_deadline = window
            .last_event_ms
            .saturating_add(merge_gap.max(policy.settle_delay_ms));
        post_roll_deadline.max(merge_gap_deadline)
    }

    pub fn next_deadline_ms(&self) -> Option<u64> {
        self.open_window.as_ref().map(|w| self.seal_deadline_ms(w))
    }

    pub fn take_metadata_upgrades(&mut self) -> Vec<ClipMetadataUpgrade> {
        std::mem::take(&mut self.pending_upgrades)
    }

    pub fn mark_window_saved(&mut self, window_id: u64) {
        if let Some(w) = self.dispatched_windows.get_mut(&window_id) {
            w.state = WindowState::Saved;
        }
    }

    pub fn set_save_in_progress(&mut self, in_progress: bool) -> Vec<ClipWindow> {
        self.save_in_progress = in_progress;
        let mut drained = Vec::new();
        if !in_progress {
            while let Some(mut w) = self.queued_windows.pop_front() {
                if self.dispatched_windows.contains_key(&w.window_id) {
                    continue;
                }
                w.state = WindowState::Dispatched;
                self.dispatched_windows.insert(w.window_id, w.clone());
                self.completed_windows.push(w.clone());
                drained.push(w);
            }
        }
        drained
    }

    fn dispatch_or_queue(&mut self, mut win: ClipWindow) -> Vec<ClipWindow> {
        if matches!(win.state, WindowState::Dispatched | WindowState::Saved) {
            if diag::should_emit_diag() {
                diag::log_event_suppression(
                    &win.game,
                    win.primary_highlight.as_tag(),
                    "planner",
                    "duplicate_window_state",
                    &crate::tracker::current_live_phase(),
                    &format!("window_id={}", win.window_id),
                );
            }
            return Vec::new();
        }
        let inferred = std::mem::take(&mut self.open_window_inferred_only);
        win.recompute_bounds_with_retention(&self.config, inferred, self.effective_retention_ms);
        win.state = WindowState::Sealed;

        if self.dispatched_windows.contains_key(&win.window_id) {
            if diag::should_emit_diag() {
                diag::log_event_suppression(
                    &win.game,
                    win.primary_highlight.as_tag(),
                    "planner",
                    "duplicate_window_id",
                    &crate::tracker::current_live_phase(),
                    &format!("window_id={}", win.window_id),
                );
            }
            return Vec::new();
        }

        let norm_game = canonical_game_key(&win.game);
        if let Some(existing) = self.dispatched_windows.values_mut().find(|d| {
            canonical_game_key(&d.game) == norm_game
                && d.first_event_ms == win.first_event_ms
                && win.last_event_ms <= d.window_end_ms
                && (!win.manual_attached || d.manual_attached)
        }) {
            if win.primary_highlight > existing.primary_highlight || win.kill_count > existing.kill_count {
                existing.primary_highlight = existing.primary_highlight.max(win.primary_highlight);
                existing.kill_count = existing.kill_count.max(win.kill_count);
                for ev in win.events {
                    if !existing.events.iter().any(|e| e.kind == ev.kind && e.t_ms == ev.t_ms) {
                        existing.events.push(ev);
                    }
                }
                existing.recompute_bounds_with_retention(&self.config, inferred, self.effective_retention_ms);
                diag::record_highlight_diagnostic(
                    existing.last_event_ms,
                    &existing.game,
                    "upgraded_dispatched",
                    existing.primary_highlight.as_event_kind(),
                    existing.window_id,
                    existing.kill_count,
                    existing.window_start_ms,
                    existing.window_end_ms,
                    "late_signal_upgrade",
                );
                self.pending_upgrades.push(ClipMetadataUpgrade {
                    window_id: existing.window_id,
                    game: existing.game.clone(),
                    primary_highlight: existing.primary_highlight,
                    kill_count: existing.kill_count,
                    tags: existing.tags.clone(),
                    events: existing.events.clone(),
                });
            }
            return Vec::new();
        }
        diag::record_highlight_diagnostic(
            win.last_event_ms,
            &win.game,
            "sealed_window",
            win.primary_highlight.as_event_kind(),
            win.window_id,
            win.kill_count,
            win.window_start_ms,
            win.window_end_ms,
            if self.save_in_progress { "queued" } else { "dispatched" },
        );

        if self.save_in_progress {
            if let Some(back) = self.queued_windows.back_mut() {
                let gap_limit = self
                    .config
                    .merge_gap_ms_for(win.primary_highlight.as_tag())
                    .max(self.config.merge_gap_ms_for(back.primary_highlight.as_tag()));
                let can_merge = canonical_game_key(&back.game) == norm_game
                    && win.first_event_ms <= back.last_event_ms.saturating_add(gap_limit)
                    && win.last_event_ms.saturating_sub(back.first_event_ms)
                        <= self.config.max_clip_duration_ms();
                if can_merge
                    && (win.first_event_ms == back.first_event_ms
                        || !win.manual_attached
                        || !back.manual_attached)
                {
                    back.first_event_ms = back.first_event_ms.min(win.first_event_ms);
                    back.last_event_ms = back.last_event_ms.max(win.last_event_ms);
                    back.kill_count = back.kill_count.max(win.kill_count);
                    back.primary_highlight = back.primary_highlight.max(win.primary_highlight);
                    back.manual_attached |= win.manual_attached;
                    if back.streak_id.is_none() {
                        back.streak_id = win.streak_id;
                    }
                    for ev in win.events {
                        if !back
                            .events
                            .iter()
                            .any(|e| e.kind == ev.kind && e.t_ms == ev.t_ms)
                        {
                            back.events.push(ev);
                        }
                    }
                    back.recompute_bounds(&self.config);
                    return Vec::new();
                }
            }
            self.queued_windows.push_back(win);
            Vec::new()
        } else {
            win.state = WindowState::Dispatched;
            self.dispatched_windows.insert(win.window_id, win.clone());
            self.completed_windows.push(win.clone());
            vec![win]
        }
    }

    pub fn compute_event_importance_score(event: &Event, current_kills: u32) -> f32 {
        let canonical = crate::clips::CanonicalHighlightKind::from_event_kind(&event.kind);
        let k_lower = event.kind.trim().to_ascii_lowercase();
        let base: f32 = match canonical {
            crate::clips::CanonicalHighlightKind::Ace => 10.0,
            crate::clips::CanonicalHighlightKind::Clutch => 9.2,
            crate::clips::CanonicalHighlightKind::SquadWipe => 8.6,
            crate::clips::CanonicalHighlightKind::MultikillWin => 7.8,
            crate::clips::CanonicalHighlightKind::Multikill => {
                if k_lower.contains("penta") || k_lower.contains("rampage") {
                    10.0
                } else if k_lower.contains("quad") || k_lower.contains("ultra") {
                    8.5
                } else if k_lower.contains("triple") || k_lower.contains("hat_trick") {
                    7.2
                } else {
                    6.4
                }
            }
            crate::clips::CanonicalHighlightKind::Goal => 7.5,
            crate::clips::CanonicalHighlightKind::HatTrick => 8.8,
            crate::clips::CanonicalHighlightKind::Save => {
                if k_lower.contains("epic") || k_lower.contains("savior") {
                    7.2
                } else {
                    6.4
                }
            }
            crate::clips::CanonicalHighlightKind::Kill => {
                if k_lower.contains("headshot") || k_lower.contains("first_blood") {
                    4.5
                } else {
                    3.5
                }
            }
            crate::clips::CanonicalHighlightKind::Manual => 8.0,
        };
        let headshot_bonus = if event.data.get("headshot").and_then(|v| v.as_bool()) == Some(true) {
            1.1
        } else {
            0.0
        };
        let overtime_bonus = if event.data.get("overtime").and_then(|v| v.as_bool()) == Some(true) {
            1.5
        } else {
            0.0
        };
        let streak_bonus = (current_kills.saturating_sub(1) as f32 * 0.85).min(3.5);
        (base + headshot_bonus + overtime_bonus + streak_bonus).clamp(1.0, 10.0)
    }

    pub fn adaptive_merge_gap_ms(
        config: &RecorderConfig,
        open: &ClipWindow,
        incoming: Option<&Event>,
        ev_canonical: crate::clips::CanonicalHighlightKind,
    ) -> u64 {
        let base_gap = config
            .merge_gap_ms_for(ev_canonical.as_tag())
            .max(config.merge_gap_ms_for(open.primary_highlight.as_tag()));
        let Some(ev) = incoming else {
            return base_gap;
        };
        let mut bonus_ms = 0u64;
        if open.kill_count >= 2 && ev.data.get("round").and_then(|v| v.as_u64()).is_some() {
            bonus_ms = bonus_ms.saturating_add(2_500);
        }
        if ev.data.get("overtime").and_then(|v| v.as_bool()) == Some(true) {
            bonus_ms = bonus_ms.saturating_add(2_000);
        }
        if ev.data.get("streak_kills").and_then(|v| v.as_u64()).unwrap_or(0) >= 3 {
            bonus_ms = bonus_ms.saturating_add(2_000);
        }
        base_gap.saturating_add(bonus_ms)
    }

    pub fn next_deadline_instant(&self) -> Option<Instant> {
        self.open_window.as_ref().map(|w| w.deadline)
    }

    pub fn advance_to_ms(&mut self, current_ms: u64) -> Vec<ClipWindow> {
        let should_seal = self
            .open_window
            .as_ref()
            .map_or(false, |w| current_ms >= self.seal_deadline_ms(w));
        if should_seal {
            if let Some(mut win) = self.open_window.take() {
                self.open_window_locked = false;
                win.state = WindowState::Sealed;
                self.accumulator.reset();
                self.seq_start_ms = None;
                self.seq_end_ms = None;
                self.seq_kills = 0;
                return self.dispatch_or_queue(win);
            }
        }
        Vec::new()
    }

    pub fn flush_all(&mut self) -> Vec<ClipWindow> {
        let mut out = Vec::new();
        if let Some(win) = self.open_window.take() {
            self.open_window_locked = false;
            self.accumulator.reset();
            self.seq_start_ms = None;
            self.seq_end_ms = None;
            self.seq_kills = 0;
            out.extend(self.dispatch_or_queue(win));
        }
        if !self.save_in_progress {
            while let Some(mut w) = self.queued_windows.pop_front() {
                if self.dispatched_windows.contains_key(&w.window_id) {
                    continue;
                }
                w.state = WindowState::Dispatched;
                self.dispatched_windows.insert(w.window_id, w.clone());
                self.completed_windows.push(w.clone());
                out.push(w);
            }
        }
        out
    }

    pub(crate) fn prune_recent_events(&mut self, now_epoch_ms: u64, lookback_ms: u64) {
        let cutoff = now_epoch_ms.saturating_sub(lookback_ms);
        while let Some(front) = self.recent_events.front() {
            if front.at_ms < cutoff {
                self.recent_events.pop_front();
            } else {
                break;
            }
        }
    }

    pub fn ingest_event(&mut self, event: &Event) -> Vec<ClipWindow> {
        let mut emitted = Vec::new();
        let already_compensated = event
            .data
            .get("latency_compensated")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let has_explicit_source_ts = event.data.get("occurred_at_ms").is_some()
            || event.data.get("source_ts_ms").is_some()
            || event.data.get("log_ts_ms").is_some();
        let force_compensate = event
            .data
            .get("latency_compensated")
            .and_then(|v| v.as_bool())
            == Some(false);
        let ev_at_ms = if !already_compensated && (has_explicit_source_ts || force_compensate) {
            telemetry::resolve_event_occurrence_ms_with_config(event, &self.config)
        } else if event.at_ms > 0 {
            event.at_ms
        } else {
            telemetry::MasterClock::global().now_recorder_ms()
        };

        if !event.game.is_empty() && event.game.as_ref() != "system" {
            let incoming_key = canonical_game_key(event.game.as_ref());
            let switched = self
                .active_game
                .as_deref()
                .map_or(false, |g| canonical_game_key(g) != incoming_key);
            if switched {
                if let Some(win) = self.open_window.take() {
                    self.open_window_locked = false;
                    emitted.extend(self.dispatch_or_queue(win));
                }
                self.active_map.clear();
                self.active_mode.clear();
                self.recent_events.clear();
                self.accumulator.reset();
                self.seq_start_ms = None;
                self.seq_end_ms = None;
                self.seq_kills = 0;
            }
            if event.kind.as_str() == "source.disconnected" {
                if let Some(win) = self.open_window.take() {
                    self.open_window_locked = false;
                    emitted.extend(self.dispatch_or_queue(win));
                }
                self.active_game = None;
                self.active_map.clear();
                self.active_mode.clear();
                self.recent_events.clear();
                self.accumulator.reset();
                self.seq_start_ms = None;
                self.seq_end_ms = None;
                self.seq_kills = 0;
                return emitted;
            }
            if self.active_game.is_none() || switched {
                self.active_game = Some(event.game.to_string());
            }
        }
        let cur_game = self.active_game.as_deref().unwrap_or(event.game.as_ref());
        if let Some(m) = event.data.get("map").and_then(|v| v.as_str()).map(str::trim) {
            if !m.is_empty() {
                let (bad_map, _, _) = crate::clips::is_cs2_exclusive_map_or_mode(cur_game, m, "", "");
                if !bad_map {
                    self.active_map = m.to_string();
                }
            }
        }
        if let Some(md) = event
            .data
            .get("mode")
            .or_else(|| event.data.get("queue_id"))
            .and_then(|v| v.as_str())
            .map(str::trim)
        {
            let norm_md = crate::stats::models::normalize_game_mode(cur_game, md);
            if !norm_md.is_empty() {
                let (_, bad_mode, _) =
                    crate::clips::is_cs2_exclusive_map_or_mode(cur_game, "", &norm_md, "");
                if !bad_mode {
                    self.active_mode = norm_md;
                }
            }
        }

        if matches!(event.kind.as_str(), "round.start" | "round.freezetime" | "round.over" | "round.end") {
            if let Some(ref mut win) = self.open_window {
                let seal_at = win.window_end_ms;
                if ev_at_ms >= seal_at {
                    if let Some(finished) = self.open_window.take() {
                        self.open_window_locked = false;
                        emitted.extend(self.dispatch_or_queue(finished));
                    }
                } else {
                    self.open_window_locked = true;
                    let rem_ms = seal_at.saturating_sub(ev_at_ms);
                    win.deadline = Instant::now() + Duration::from_millis(rem_ms);
                }
            }
            self.accumulator.reset();
            self.seq_start_ms = None;
            self.seq_end_ms = None;
            self.seq_kills = 0;
            return emitted;
        }

        if event.kind.as_str() == "player.death" {
            self.accumulator.reset();
            self.seq_start_ms = None;
            self.seq_end_ms = None;
            self.seq_kills = 0;
            return emitted;
        }

        if event.kind.as_str() == "match.end" {
            if let Some(ref mut win) = self.open_window {
                let seal_at = win.window_end_ms;
                if ev_at_ms >= seal_at {
                    if let Some(finished) = self.open_window.take() {
                        self.open_window_locked = false;
                        emitted.extend(self.dispatch_or_queue(finished));
                    }
                } else {
                    self.open_window_locked = true;
                    let rem_ms = seal_at.saturating_sub(ev_at_ms);
                    win.deadline = Instant::now() + Duration::from_millis(rem_ms);
                }
            }
            self.active_map.clear();
            self.active_mode.clear();
            self.recent_events.clear();
            self.accumulator.reset();
            self.seq_start_ms = None;
            self.seq_end_ms = None;
            self.seq_kills = 0;
            return emitted;
        }

        if matches!(
            event.kind.as_str(),
            "match.leave" | "game.stopped"
        ) {
            if let Some(win) = self.open_window.take() {
                self.open_window_locked = false;
                emitted.extend(self.dispatch_or_queue(win));
            }
            self.active_map.clear();
            self.active_mode.clear();
            self.recent_events.clear();
            self.accumulator.reset();
            self.seq_start_ms = None;
            self.seq_end_ms = None;
            self.seq_kills = 0;
            return emitted;
        }

        if matches!(
            event.kind.as_str(),
            "manual.clip" | "replay.hotkey" | "manual.direct_clip" | "direct.clip"
        ) {
            let lookback_ms = event
                .data
                .get("lookback_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or_else(|| self.config.manual_lookback_ms());
            self.prune_recent_events(ev_at_ms, lookback_ms);

            if let Some(ref open) = self.open_window {
                let merge_gap = self.config.merge_gap_ms_for(open.primary_highlight.as_tag());
                if ev_at_ms > open.window_end_ms
                    && ev_at_ms.saturating_sub(open.last_event_ms) > merge_gap.max(lookback_ms)
                {
                    if let Some(expired) = self.open_window.take() {
                        self.open_window_locked = false;
                        emitted.extend(self.dispatch_or_queue(expired));
                    }
                }
            }

            if let Some(mut open) = self.open_window.take() {
                self.open_window_locked = false;
                open.manual_attached = true;
                open.last_event_ms = open.last_event_ms.max(ev_at_ms);
                open.events.push(crate::clips::ClipEventMarker::new(
                    "manual",
                    ev_at_ms,
                    open.window_start_ms,
                ));
                open.recompute_bounds(&self.config);
                emitted.extend(self.dispatch_or_queue(open));
                return emitted;
            }

            let game_name = event
                .data
                .get("active_game")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("system"))
                .map(String::from)
                .or_else(|| self.active_game.clone())
                .unwrap_or_else(|| {
                    if event.game.is_empty() || event.game.as_ref() == "system" {
                        "Desktop".to_string()
                    } else {
                        event.game.to_string()
                    }
                });

            let mut lookback_markers: Vec<crate::clips::ClipEventMarker> = self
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

            if !lookback_markers.is_empty() {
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
                let mut win = ClipWindow {
                    window_id: next_window_id(),
                    state: WindowState::Open,
                    game: game_name,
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
                    map_name: self.active_map.clone(),
                    mode_name: self.active_mode.clone(),
                    weapon_name: String::new(),
                    kill_count: kills,
                    events: lookback_markers,
                    supersede_clip_path: None,
                    manual_attached: true,
                    event_kinds: Vec::new(),
                    streak_id: None,
                    zero_pre_roll: false,
                };
                win.recompute_bounds(&self.config);
                emitted.extend(self.dispatch_or_queue(win));
                return emitted;
            }

            let mut manual_win = ClipWindow {
                window_id: next_window_id(),
                state: WindowState::Open,
                game: game_name,
                primary_highlight: crate::clips::CanonicalHighlightKind::Manual,
                event_kind: "manual".to_string(),
                tags: vec!["manual".to_string()],
                first_event_ms: ev_at_ms,
                last_event_ms: ev_at_ms,
                window_start_ms: ev_at_ms.saturating_sub(self.config.pre_roll_ms_for("manual")),
                window_end_ms: ev_at_ms.saturating_add(self.config.post_roll_ms_for("manual")),
                first_instant: Instant::now(),
                deadline: Instant::now(),
                priority_rank: crate::clips::CanonicalHighlightKind::Manual.priority_rank(),
                map_name: self.active_map.clone(),
                mode_name: self.active_mode.clone(),
                weapon_name: String::new(),
                kill_count: 0,
                events: vec![crate::clips::ClipEventMarker::new("manual", ev_at_ms, 0)],
                supersede_clip_path: None,
                manual_attached: true,
                event_kinds: Vec::new(),
                streak_id: None,
                zero_pre_roll: false,
            };
            manual_win.recompute_bounds(&self.config);
            emitted.extend(self.dispatch_or_queue(manual_win));
            return emitted;
        }

        let noise_filter_on =
            self.config.filter_combat_noise && crate::tracker::is_combat_noise_filter_enabled();
        let Some(qualified_confidence) = qualify_highlight_event_with_noise(event, noise_filter_on) else {
            return emitted;
        };
        let mut effective_event_owned = event.clone();
        effective_event_owned.confidence = qualified_confidence;
        let event = &effective_event_owned;

        let ev_canonical = crate::clips::CanonicalHighlightKind::from_event_kind(&event.kind);
        let actual_retention_ms = self.effective_retention_ms.unwrap_or_else(|| {
            self.config
                .buffer_duration_secs
                .clamp(10, 7200)
                .saturating_mul(1000)
        });
        let buf_safe_ms = actual_retention_ms
            .saturating_sub(5_000)
            .max(10_000);
        let max_dur = self.config.max_clip_duration_ms().min(buf_safe_ms);

        let norm_game_top = canonical_game_key(cur_game);
        let latest_dispatched_floor = if self.open_window.is_none() {
            self.dispatched_windows
                .values()
                .filter(|d| canonical_game_key(&d.game) == norm_game_top && ev_at_ms > d.window_end_ms)
                .map(|d| d.last_event_ms)
                .max()
        } else {
            None
        };
        let payload_seq_start = event
            .data
            .get("sequence_start_ms")
            .and_then(|v| v.as_u64())
            .filter(|&ms| ms > 0)
            .and_then(|raw_ms| {
                if latest_dispatched_floor.is_some_and(|floor| raw_ms <= floor) {
                    return None;
                }
                let min_allowed = ev_at_ms.saturating_sub(max_dur);
                let clamped = raw_ms.clamp(min_allowed, ev_at_ms);
                if clamped != raw_ms && diag::should_emit_diag() {
                    diag::log_line(
                        "PLANNER_SEQ_START_CLAMPED",
                        &format!(
                            "game={} raw_seq_start_ms={} clamped_ms={} ev_at_ms={} max_dur_ms={}",
                            event.game, raw_ms, clamped, ev_at_ms, max_dur
                        ),
                    );
                }
                Some(clamped)
            });
        if let Some(floor) = latest_dispatched_floor {
            if self.accumulator.seq_start_ms.is_some_and(|s| s <= floor) {
                self.accumulator.reset();
            }
        }

        let mut linked_streak_id: Option<u64> = None;
        let mut continuation_zero_pre_roll = false;

        if self.open_window.is_none() {
            let norm_game = canonical_game_key(cur_game);
            let reopen_idx = self.queued_windows.iter().rposition(|w| {
                w.state == WindowState::Sealed
                    && !self.snapshotted_windows.contains(&w.window_id)
                    && canonical_game_key(&w.game) == norm_game
                    && {
                        let merge_gap = self
                            .config
                            .merge_gap_ms_for(ev_canonical.as_tag())
                            .max(self.config.merge_gap_ms_for(w.primary_highlight.as_tag()));
                        let within_gap = ev_at_ms.saturating_sub(w.last_event_ms) <= merge_gap
                            && w.first_event_ms.saturating_sub(ev_at_ms) <= merge_gap;
                        let combined_primary = w.primary_highlight.max(ev_canonical);
                        let cand_pre = if w.zero_pre_roll {
                            0
                        } else {
                            self.config.pre_roll_ms_for(combined_primary.as_tag())
                        };
                        let cand_post = self.config.post_roll_ms_for(combined_primary.as_tag());
                        let cand_first = w.first_event_ms.min(ev_at_ms);
                        let cand_start = cand_first.saturating_sub(cand_pre);
                        let cand_end = w.last_event_ms.max(ev_at_ms).saturating_add(cand_post);
                        within_gap && cand_end.saturating_sub(cand_start) <= max_dur
                    }
            });
            if let Some(idx) = reopen_idx {
                if let Some(mut reopened) = self.queued_windows.remove(idx) {
                    reopened.state = WindowState::Open;
                    self.accumulator.kills = reopened.kill_count;
                    self.accumulator.seq_start_ms = Some(reopened.first_event_ms);
                    self.accumulator.seq_end_ms = Some(reopened.last_event_ms);
                    self.accumulator.has_any_event = true;
                    self.seq_start_ms = Some(reopened.first_event_ms);
                    self.seq_end_ms = Some(reopened.last_event_ms);
                    self.seq_kills = reopened.kill_count;
                    self.open_window = Some(reopened);
                }
            }
        }

        if self.open_window.is_none() {
            let norm_game = canonical_game_key(cur_game);
            if is_metadata_only_upgrade_event(event) {
                if let Some(existing) = self.dispatched_windows.values_mut().find(|d| {
                    canonical_game_key(&d.game) == norm_game
                        && ev_at_ms >= d.window_start_ms
                        && ev_at_ms <= d.window_end_ms
                }) {
                    let mut upgraded = false;
                    if ev_canonical > existing.primary_highlight {
                        existing.primary_highlight = ev_canonical;
                        upgraded = true;
                    }
                    if upgraded {
                        let mut marker = crate::clips::ClipEventMarker::new(
                            event.kind.clone(),
                            ev_at_ms,
                            existing.window_start_ms,
                        );
                        if let Some(c) = event.data.get("count").and_then(|v| v.as_u64()).filter(|&c| c >= 2) {
                            marker.kills_delta = Some(c as u32);
                        }
                        if let Some(vc) = event.data.get("verified_clutch").and_then(|v| v.as_bool()) {
                            marker.verified_clutch = Some(vc);
                        }
                        existing.events.push(marker);
                        existing.recompute_bounds_with_retention(&self.config, false, self.effective_retention_ms);
                        self.pending_upgrades.push(ClipMetadataUpgrade {
                            window_id: existing.window_id,
                            game: existing.game.clone(),
                            primary_highlight: existing.primary_highlight,
                            kill_count: existing.kill_count,
                            tags: existing.tags.clone(),
                            events: existing.events.clone(),
                        });
                        return emitted;
                    }
                }
            }

            if let Some(prev) = self
                .dispatched_windows
                .values_mut()
                .filter(|d| canonical_game_key(&d.game) == norm_game)
                .filter(|d| {
                    let merge_gap = self
                        .config
                        .merge_gap_ms_for(ev_canonical.as_tag())
                        .max(self.config.merge_gap_ms_for(d.primary_highlight.as_tag()));
                    ev_at_ms.saturating_sub(d.last_event_ms) <= merge_gap
                })
                .max_by_key(|d| d.last_event_ms)
            {
                let sid = *prev.streak_id.get_or_insert_with(next_streak_id);
                linked_streak_id = Some(sid);
            }
        }

        if let Some(ref mut open) = self.open_window {
            let merge_gap = self
                .config
                .merge_gap_ms_for(ev_canonical.as_tag())
                .max(self.config.merge_gap_ms_for(open.primary_highlight.as_tag()));
            let within_merge_gap = ev_at_ms.saturating_sub(open.last_event_ms) <= merge_gap
                && open.first_event_ms.saturating_sub(ev_at_ms) <= merge_gap;
            let same_round_sequence = payload_seq_start
                .map_or(false, |seq_ms| seq_ms <= open.first_event_ms.saturating_add(1_000));
            let candidate_first = payload_seq_start
                .map_or(open.first_event_ms, |seq_ms| open.first_event_ms.min(seq_ms))
                .min(ev_at_ms);
            let combined_primary = open.primary_highlight.max(ev_canonical);
            let candidate_pre = if open.zero_pre_roll {
                0
            } else {
                self.config.pre_roll_ms_for(combined_primary.as_tag())
            };
            let candidate_post = self.config.post_roll_ms_for(combined_primary.as_tag());
            let candidate_start = candidate_first.saturating_sub(candidate_pre);
            let candidate_end = open.last_event_ms.max(ev_at_ms).saturating_add(candidate_post);
            let fits_max_duration = candidate_end.saturating_sub(candidate_start) <= max_dur;

            let is_cross_source_dup = event
                .data
                .get("cross_source_duplicate")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let is_same_round_late_event = is_cross_source_dup
                || is_metadata_only_upgrade_event(event)
                || same_round_sequence
                || ev_at_ms <= open.last_event_ms.saturating_add(4_000);
            let lock_active = self.open_window_locked
                && self.config.filter_window_lock
                && crate::tracker::is_window_lock_filter_enabled()
                && !is_same_round_late_event;
            if lock_active && (within_merge_gap || same_round_sequence)
                && diag::should_emit_diag()
            {
                diag::log_event_suppression(
                    &event.game,
                    &event.kind,
                    &event.source,
                    "window_locked",
                    &crate::tracker::current_live_phase(),
                    &format!(
                        "open_window_id={} split_new_window=true",
                        open.window_id
                    ),
                );
            }
            let is_continuation =
                !lock_active && (within_merge_gap || same_round_sequence || is_cross_source_dup);
            if !is_continuation || !fits_max_duration {
                if is_continuation && !fits_max_duration {
                    let sid = *open.streak_id.get_or_insert_with(next_streak_id);
                    linked_streak_id = Some(sid);
                    continuation_zero_pre_roll = true;
                }
                if let Some(mut finished) = self.open_window.take() {
                    self.open_window_locked = false;
                    finished.state = WindowState::Sealed;
                    emitted.extend(self.dispatch_or_queue(finished));
                }
                self.accumulator.reset();
                self.seq_start_ms = None;
                self.seq_end_ms = None;
                self.seq_kills = 0;
            }
        }

        let mut stored_ev = event.clone();
        stored_ev.at_ms = ev_at_ms;
        self.recent_events.push_back(stored_ev);
        while self.recent_events.len() > 500 {
            self.recent_events.pop_front();
        }
        self.prune_recent_events(ev_at_ms, self.config.manual_lookback_ms().max(max_dur));

        let acc_game = self
            .active_game
            .as_deref()
            .unwrap_or(event.game.as_ref());
        self.accumulator
            .record_event(acc_game, event, ev_at_ms, payload_seq_start);
        self.seq_start_ms = self.accumulator.seq_start_ms;
        self.seq_end_ms = self.accumulator.seq_end_ms;
        self.seq_kills = self.accumulator.kills;
        let effective_kills = self.accumulator.kills;
        let effective_seq_start = self.accumulator.seq_start_ms.unwrap_or(ev_at_ms);

        let ev_weapon = event
            .data
            .get("weapon")
            .or_else(|| event.data.get("ability"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_default();
        let ev_map = event
            .data
            .get("map")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| self.active_map.clone());
        let ev_mode = event
            .data
            .get("mode")
            .or_else(|| event.data.get("queue"))
            .or_else(|| event.data.get("game_mode"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| self.active_mode.clone());
        let ev_is_headshot = event
            .data
            .get("headshot")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
            && !event.kind.eq_ignore_ascii_case("player.headshot");
        let ev_kills_delta = event
            .data
            .get("counter_delta")
            .and_then(|v| v.as_u64())
            .or_else(|| event.data.get("count").and_then(|v| v.as_u64()).filter(|&c| c > 1))
            .map(|v| v as u32);
        let ev_verified_clutch = event.data.get("verified_clutch").and_then(|v| v.as_bool());
        let ev_teammates_alive = event
            .data
            .get("alive_teammates")
            .and_then(|v| v.as_u64())
            .map(|v| v.min(u8::MAX as u64) as u8);

        let build_marker = |t_ms: u64, base_ms: u64| {
            let mut m = crate::clips::ClipEventMarker::new(event.kind.clone(), t_ms, base_ms);
            if ev_is_headshot {
                m.headshot = Some(true);
            }
            if !ev_weapon.is_empty() {
                m.weapon = Some(ev_weapon.clone());
            }
            if matches!(
                event.kind.trim().to_ascii_lowercase().as_str(),
                "player.kill" | "kill" | "workshop.kill" | "champion_kill" | "first_blood"
            ) {
                m.kills_delta = Some(ev_kills_delta.unwrap_or(1));
            } else if matches!(
                event.kind.trim().to_ascii_lowercase().as_str(),
                "player.multikill" | "multikill" | "player.ace" | "ace" | "pentakill" | "rampage" | "player.squad_wipe" | "squad_wipe"
            ) {
                if let Some(c) = event.data.get("count").and_then(|v| v.as_u64()).filter(|&c| c >= 2) {
                    m.kills_delta = Some(c as u32);
                }
            }
            m.verified_clutch = ev_verified_clutch;
            if let Some(ta) = ev_teammates_alive {
                m.teammates_alive_at_win = ta;
            }
            m
        };

        if let Some(ref mut open) = self.open_window {
            let is_cross_source_dup = event
                .data
                .get("cross_source_duplicate")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if event.confidence != crate::tracker::Confidence::Inferred {
                self.open_window_inferred_only = false;
            }
            open.first_event_ms = open.first_event_ms.min(effective_seq_start).min(ev_at_ms);
            open.last_event_ms = open.last_event_ms.max(ev_at_ms);
            open.kill_count = open.kill_count.max(effective_kills);
            open.primary_highlight = open.primary_highlight.max(ev_canonical);
            if !ev_map.is_empty() {
                open.map_name = ev_map;
            }
            if !ev_mode.is_empty() {
                open.mode_name = ev_mode;
            }
            if !ev_weapon.is_empty() {
                open.weapon_name = ev_weapon.clone();
            }
            if is_cross_source_dup {
                if let Some(existing_m) = open.events.iter_mut().rev().find(|e| e.kind == event.kind) {
                    if ev_is_headshot {
                        existing_m.headshot = Some(true);
                    }
                    if existing_m.weapon.is_none() && !ev_weapon.is_empty() {
                        existing_m.weapon = Some(ev_weapon.clone());
                    }
                    if existing_m.verified_clutch.is_none() {
                        existing_m.verified_clutch = ev_verified_clutch;
                    }
                }
            } else {
                let ins_idx = open.events.partition_point(|e| e.t_ms <= ev_at_ms);
                let marker = build_marker(ev_at_ms, open.window_start_ms);
                open.events.insert(ins_idx, marker);
            }
            open.recompute_bounds_with_retention(
                &self.config,
                self.open_window_inferred_only,
                self.effective_retention_ms,
            );
            diag::record_highlight_diagnostic(
                ev_at_ms,
                &open.game,
                "merged_open",
                &event.kind,
                open.window_id,
                open.kill_count,
                open.window_start_ms,
                open.window_end_ms,
                "chain_merge",
            );
        } else {
            let game = self
                .active_game
                .clone()
                .unwrap_or_else(|| event.game.to_string());
            let init_events = vec![build_marker(ev_at_ms, 0)];
            self.open_window_inferred_only = event.confidence == crate::tracker::Confidence::Inferred;
            let mut win = ClipWindow {
                window_id: next_window_id(),
                state: WindowState::Open,
                game,
                primary_highlight: ev_canonical,
                event_kind: ev_canonical.as_event_kind().to_string(),
                tags: Vec::new(),
                first_event_ms: effective_seq_start,
                last_event_ms: ev_at_ms,
                window_start_ms: 0,
                window_end_ms: 0,
                first_instant: Instant::now(),
                deadline: Instant::now(),
                priority_rank: ev_canonical.priority_rank(),
                map_name: ev_map,
                mode_name: ev_mode,
                weapon_name: ev_weapon.clone(),
                kill_count: effective_kills,
                events: init_events,
                supersede_clip_path: None,
                manual_attached: false,
                event_kinds: Vec::new(),
                streak_id: linked_streak_id,
                zero_pre_roll: continuation_zero_pre_roll,
            };
            if effective_seq_start < ev_at_ms {
                for r_ev in &self.recent_events {
                    if r_ev.at_ms >= effective_seq_start
                        && r_ev.at_ms < ev_at_ms
                        && latest_dispatched_floor.map_or(true, |floor| r_ev.at_ms > floor)
                    {
                        if !win
                            .events
                            .iter()
                            .any(|e| e.kind == r_ev.kind && e.t_ms == r_ev.at_ms)
                        {
                            win.events.push(crate::clips::ClipEventMarker::new(
                                r_ev.kind.clone(),
                                r_ev.at_ms,
                                0,
                            ));
                        }
                    }
                }
            }
            win.recompute_bounds_with_retention(
                &self.config,
                self.open_window_inferred_only,
                self.effective_retention_ms,
            );
            diag::record_highlight_diagnostic(
                ev_at_ms,
                &win.game,
                "opened_window",
                &event.kind,
                win.window_id,
                win.kill_count,
                win.window_start_ms,
                win.window_end_ms,
                "chain_open",
            );
            self.open_window = Some(win);
        }

        emitted
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    fn make_ev(game: &str, source: &str, kind: &str, at_ms: u64, data: serde_json::Value) -> Event {
        Event {
            seq: at_ms,
            dedup_key: None,
            at_ms,
            game: Arc::from(game),
            source: Arc::from(source),
            kind: kind.to_string(),
            game_time: None,
            confidence: crate::tracker::Confidence::Confirmed,
            data,
            pid: Some(100),
        }
    }

    #[test]
    fn test_attribution_gating_rejects_unknown_and_hud() {
        let ev_unknown = make_ev("valorant", "log", "player.kill", 10_000, json!({ "weapon": "Vandal" }));
        assert!(qualify_highlight_event(&ev_unknown).is_none());

        let ev_enemy = make_ev("valorant", "log", "player.kill", 10_000, json!({ "by_local": false }));
        assert!(qualify_highlight_event(&ev_enemy).is_none());

        let ev_hud = make_ev("valorant", "valorant_hud", "player.kill", 10_000, json!({ "by_local": true, "via": "hud_ocr" }));
        assert!(qualify_highlight_event(&ev_hud).is_none());

        let ev_local = make_ev("valorant", "log", "player.kill", 10_000, json!({ "by_local": true }));
        assert_eq!(qualify_highlight_event(&ev_local), Some(crate::tracker::Confidence::Confirmed));
    }

    #[test]
    fn test_ace_validation_per_game_and_cumulative_counting() {
        let fake_val_ace = make_ev("valorant", "log", "player.ace", 10_000, json!({ "by_local": true, "count": 3 }));
        assert!(qualify_highlight_event(&fake_val_ace).is_none());

        let real_val_ace = make_ev("valorant", "log", "player.ace", 10_000, json!({ "by_local": true, "count": 5 }));
        assert!(qualify_highlight_event(&real_val_ace).is_some());

        let bf_ace = make_ev("battlefield", "log", "player.ace", 10_000, json!({ "by_local": true, "count": 5 }));
        assert!(qualify_highlight_event(&bf_ace).is_none());

        let mut acc = HighlightAccumulator::default();
        let k1 = make_ev("valorant", "log", "player.kill", 10_000, json!({ "by_local": true, "round_kills": 1 }));
        let k2 = make_ev("valorant", "log", "player.kill", 12_000, json!({ "by_local": true, "round_kills": 2 }));
        let k3 = make_ev("valorant", "log", "player.kill", 14_000, json!({ "by_local": true, "round_kills": 3 }));
        acc.record_event("valorant", &k1, 10_000, None);
        acc.record_event("valorant", &k2, 12_000, None);
        acc.record_event("valorant", &k3, 14_000, None);
        assert_eq!(acc.kills, 3);
    }

    #[test]
    fn test_window_state_machine_no_duplicate_dispatch_and_late_upgrade() {
        let mut planner = ClipPlanner::new(RecorderConfig::default());
        let k1 = make_ev("valorant", "log", "player.kill", 20_000, json!({ "by_local": true }));
        assert!(planner.ingest_event(&k1).is_empty());
        let emitted = planner.flush_all();
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].state, WindowState::Dispatched);

        let late_ace = make_ev("valorant", "log", "player.ace", 21_000, json!({ "by_local": true, "count": 5 }));
        let second_emit = planner.ingest_event(&late_ace);
        assert!(second_emit.is_empty());
        let upgrades = planner.take_metadata_upgrades();
        assert_eq!(upgrades.len(), 1);
        assert_eq!(upgrades[0].window_id, emitted[0].window_id);
        assert_eq!(upgrades[0].primary_highlight, crate::clips::CanonicalHighlightKind::Ace);
    }

    #[test]
    fn test_sequence_start_clamping_not_dropped() {
        let mut planner = ClipPlanner::new(RecorderConfig::default());
        let ev = make_ev(
            "valorant",
            "log",
            "player.multikill",
            100_000,
            json!({ "by_local": true, "count": 3, "sequence_start_ms": 1_000 }),
        );
        let _ = planner.ingest_event(&ev);
        let open = planner.open_window.as_ref().unwrap();
        assert!(open.first_event_ms < 100_000);
    }

    #[test]
    fn test_consecutive_kills_merge_into_single_window() {
        let cfg = RecorderConfig::default();
        let mut planner = ClipPlanner::new(cfg.clone());
        let post_roll = cfg.post_roll_ms_for("multikill");
        let merge_gap = cfg.merge_gap_ms_for("kill").max(cfg.merge_gap_ms_for("multikill"));
        assert!(merge_gap >= 4_000);

        let base_t = 10_000;
        let k1 = make_ev("valorant", "log", "player.kill", base_t, json!({ "by_local": true }));
        let k2 = make_ev("valorant", "log", "player.kill", base_t + 3_500, json!({ "by_local": true }));
        let k3 = make_ev("valorant", "log", "player.kill", base_t + 7_000, json!({ "by_local": true }));

        assert!(planner.ingest_event(&k1).is_empty());
        assert!(planner.advance_to_ms(base_t + 3_100).is_empty());
        assert!(planner.ingest_event(&k2).is_empty());
        assert!(planner.advance_to_ms(base_t + 6_600).is_empty());
        assert!(planner.ingest_event(&k3).is_empty());

        let seal_deadline = planner.next_deadline_ms().unwrap();
        assert!(planner.advance_to_ms(seal_deadline.saturating_sub(1)).is_empty());

        let emitted = planner.advance_to_ms(seal_deadline);
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].kill_count, 3);
        assert_eq!(emitted[0].first_event_ms, base_t);
        assert_eq!(emitted[0].last_event_ms, base_t + 7_000);
        assert_eq!(emitted[0].window_end_ms, base_t + 7_000 + post_roll);
        assert_eq!(emitted[0].events.len(), 3);
    }

    #[test]
    fn test_distant_kills_produce_two_windows() {
        let mut planner = ClipPlanner::new(RecorderConfig::default());
        let k1 = make_ev("valorant", "log", "player.kill", 10_000, json!({ "by_local": true }));
        let k2 = make_ev("valorant", "log", "player.kill", 50_000, json!({ "by_local": true }));

        assert!(planner.ingest_event(&k1).is_empty());
        let mut emitted = planner.ingest_event(&k2);
        emitted.extend(planner.flush_all());
        assert_eq!(emitted.len(), 2);
        assert_eq!(emitted[0].first_event_ms, 10_000);
        assert_eq!(emitted[1].first_event_ms, 50_000);
    }

    #[test]
    fn test_merge_gap_exact_boundary_joins_and_plus_one_ms_splits() {
        let cfg = RecorderConfig::default();
        let merge_gap = cfg.merge_gap_ms_for("kill");

        let mut planner_join = ClipPlanner::new(cfg.clone());
        let k1 = make_ev("valorant", "log", "player.kill", 10_000, json!({ "by_local": true }));
        let k2_exact = make_ev(
            "valorant",
            "log",
            "player.kill",
            10_000 + merge_gap,
            json!({ "by_local": true }),
        );
        assert!(planner_join.ingest_event(&k1).is_empty());
        assert!(planner_join.ingest_event(&k2_exact).is_empty());
        let joined = planner_join.flush_all();
        assert_eq!(joined.len(), 1);
        assert_eq!(joined[0].kill_count, 2);

        let mut planner_split = ClipPlanner::new(cfg);
        let k2_after = make_ev(
            "valorant",
            "log",
            "player.kill",
            10_000 + merge_gap + 1,
            json!({ "by_local": true }),
        );
        assert!(planner_split.ingest_event(&k1).is_empty());
        let mut split = planner_split.ingest_event(&k2_after);
        split.extend(planner_split.flush_all());
        assert_eq!(split.len(), 2);
    }

    #[test]
    fn test_sealed_not_snapshotted_reopens_and_post_snapshot_links_continuation() {
        let cfg = RecorderConfig::default();
        let merge_gap = cfg.merge_gap_ms_for("kill");

        let mut planner_reopen = ClipPlanner::new(cfg.clone());
        planner_reopen.set_save_in_progress(true);
        let k1 = make_ev("valorant", "log", "player.kill", 20_000, json!({ "by_local": true }));
        assert!(planner_reopen.ingest_event(&k1).is_empty());
        let deadline = planner_reopen.next_deadline_ms().unwrap();
        assert!(planner_reopen.advance_to_ms(deadline).is_empty());
        assert_eq!(planner_reopen.queued_windows.len(), 1);
        assert_eq!(planner_reopen.queued_windows[0].state, WindowState::Sealed);

        let k2_reopen = make_ev(
            "valorant",
            "log",
            "player.kill",
            20_000 + merge_gap.min(2_000),
            json!({ "by_local": true }),
        );
        assert!(planner_reopen.ingest_event(&k2_reopen).is_empty());
        assert!(planner_reopen.queued_windows.is_empty());
        assert!(planner_reopen.open_window.is_some());
        planner_reopen.set_save_in_progress(false);
        let reopened_out = planner_reopen.flush_all();
        assert_eq!(reopened_out.len(), 1);
        assert_eq!(reopened_out[0].kill_count, 2);

        let mut planner_linked = ClipPlanner::new(cfg);
        assert!(planner_linked.ingest_event(&k1).is_empty());
        let first_emitted = planner_linked.flush_all();
        assert_eq!(first_emitted.len(), 1);
        planner_linked.mark_window_snapshotted(first_emitted[0].window_id);

        let k2_after_snap = make_ev(
            "valorant",
            "log",
            "player.kill",
            20_000 + merge_gap.min(2_000),
            json!({ "by_local": true }),
        );
        assert!(planner_linked.ingest_event(&k2_after_snap).is_empty());
        let second_emitted = planner_linked.flush_all();
        assert_eq!(second_emitted.len(), 1);
        assert!(second_emitted[0].streak_id.is_some());
        assert!(!second_emitted[0].zero_pre_roll);
        assert!(second_emitted[0].window_start_ms < second_emitted[0].first_event_ms);
    }

    #[test]
    fn test_max_duration_cap_creates_zero_preroll_continuation() {
        let mut cfg = RecorderConfig::default();
        cfg.buffer_duration_secs = 20;
        let mut planner = ClipPlanner::new(cfg);

        let mut emitted = Vec::new();
        for i in 0..12u64 {
            let t = 50_000 + i * 2_500;
            let ev = make_ev("valorant", "log", "player.kill", t, json!({ "by_local": true }));
            emitted.extend(planner.ingest_event(&ev));
        }
        emitted.extend(planner.flush_all());

        assert!(emitted.len() >= 2);
        let total_events: usize = emitted.iter().map(|w| w.events.len()).sum();
        assert_eq!(total_events, 12);
        let first_sid = emitted[0].streak_id;
        assert!(first_sid.is_some());
        assert_eq!(emitted[1].streak_id, first_sid);
        assert!(emitted[1].zero_pre_roll);
        assert_eq!(emitted[1].window_start_ms, emitted[1].first_event_ms);
    }

    #[test]
    fn test_out_of_order_timestamps_within_tolerance_ordered_correctly() {
        let mut planner = ClipPlanner::new(RecorderConfig::default());
        let k_late = make_ev("valorant", "log", "player.kill", 14_000, json!({ "by_local": true }));
        let k_early = make_ev("valorant", "log", "player.kill", 12_500, json!({ "by_local": true }));
        let k_mid = make_ev("valorant", "log", "player.kill", 13_200, json!({ "by_local": true }));

        assert!(planner.ingest_event(&k_late).is_empty());
        assert!(planner.ingest_event(&k_early).is_empty());
        assert!(planner.ingest_event(&k_mid).is_empty());

        let emitted = planner.flush_all();
        assert_eq!(emitted.len(), 1);
        let ts: Vec<u64> = emitted[0].events.iter().map(|e| e.t_ms).collect();
        assert_eq!(ts, vec![12_500, 13_200, 14_000]);
        assert_eq!(emitted[0].first_event_ms, 12_500);
        assert_eq!(emitted[0].last_event_ms, 14_000);
        assert_eq!(emitted[0].kill_count, 3);
    }

    #[test]
    fn test_property_random_event_streams_preserve_all_timestamps() {
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next_u64 = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };

        for _ in 0..50 {
            let mut planner = ClipPlanner::new(RecorderConfig::default());
            let count = (next_u64() % 30) as usize + 1;
            let mut now = 20_000u64;
            let mut input_ts = Vec::with_capacity(count);
            let mut emitted = Vec::new();

            for _ in 0..count {
                let delta = match next_u64() % 4 {
                    0 => 500 + (next_u64() % 1_500),
                    1 => 2_000 + (next_u64() % 3_000),
                    2 => 10_000 + (next_u64() % 15_000),
                    _ => 100 + (next_u64() % 400),
                };
                now = now.saturating_add(delta);
                let jitter_back = if next_u64() % 5 == 0 {
                    next_u64() % 400
                } else {
                    0
                };
                let ev_t = now.saturating_sub(jitter_back);
                input_ts.push(ev_t);

                emitted.extend(planner.advance_to_ms(now));
                let ev = make_ev("valorant", "log", "player.kill", ev_t, json!({ "by_local": true }));
                emitted.extend(planner.ingest_event(&ev));
            }
            emitted.extend(planner.flush_all());

            let mut emitted_ts: Vec<u64> = emitted
                .iter()
                .flat_map(|w| w.events.iter().map(|e| e.t_ms))
                .collect();
            let mut expected_ts = input_ts.clone();
            emitted_ts.sort_unstable();
            expected_ts.sort_unstable();
            assert_eq!(emitted_ts, expected_ts);

            for w in &emitted {
                assert!(w.events.windows(2).all(|pair| pair[0].t_ms <= pair[1].t_ms));
                assert!(w.first_event_ms <= w.last_event_ms);
            }
        }
    }

    #[test]
    fn test_round_end_preserves_post_roll_and_blocks_cross_round_merge() {
        let cfg = RecorderConfig::default();
        let post_roll = cfg.post_roll_ms_for("kill");
        let mut planner = ClipPlanner::new(cfg);

        let k1 = make_ev("valorant", "log", "player.kill", 30_000, json!({ "by_local": true }));
        assert!(planner.ingest_event(&k1).is_empty());

        let r_end = make_ev("valorant", "log", "round.end", 31_000, json!({ "round": "5" }));
        let early = planner.ingest_event(&r_end);
        assert!(early.is_empty(), "round.end must preserve remaining post_roll instead of truncating early");
        assert!(planner.open_window.is_some());
        assert!(planner.open_window_locked);
        assert_eq!(planner.accumulator.kills, 0);

        let expected_seal = 30_000 + post_roll;
        assert!(planner.advance_to_ms(expected_seal.saturating_sub(1)).is_empty());
        let saved = planner.advance_to_ms(expected_seal);
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].window_end_ms, expected_seal);
    }

    #[test]
    fn test_multikill_continuation_not_dropped_by_stale_sequence_start() {
        let mut cfg = RecorderConfig::default();
        cfg.source_latency_log_ms = 0;
        let mut planner = ClipPlanner::new(cfg);

        let k1 = make_ev(
            "valorant",
            "log",
            "player.kill",
            20_000,
            json!({ "by_local": true, "sequence_start_ms": 20_000 }),
        );
        assert!(planner.ingest_event(&k1).is_empty());
        let w1 = planner.flush_all();
        assert_eq!(w1.len(), 1);

        let k2 = make_ev(
            "valorant",
            "log",
            "player.kill",
            60_000,
            json!({ "by_local": true, "count": 1, "sequence_start_ms": 20_000 }),
        );
        assert!(planner.ingest_event(&k2).is_empty());
        let w2 = planner.flush_all();
        assert_eq!(w2.len(), 1, "subsequent kill past w1.window_end_ms must not be dropped");
        assert!(w2[0].first_event_ms >= 59_000);
        assert_eq!(w2[0].last_event_ms, 60_000);
    }

    #[test]
    fn test_new_window_deadline_is_in_future() {
        let mut planner = ClipPlanner::new(RecorderConfig::default());
        let k1 = make_ev("valorant", "log", "player.kill", 50_000, json!({ "by_local": true }));
        let _ = planner.ingest_event(&k1);
        let dl = planner.next_deadline_instant().expect("open window must set deadline");
        assert!(dl > Instant::now(), "window deadline must be in the future to avoid busy spin");
    }

    #[test]
    fn test_hud_event_with_occurred_at_ms_compensates_latency_in_planner() {
        let mut cfg = RecorderConfig::default();
        cfg.source_latency_hud_ms = 700;
        let mut planner = ClipPlanner::new(cfg);
        let hud_ev = make_ev(
            "valorant",
            "valorant_hud",
            "player.kill",
            62_500,
            json!({
                "by_local": true,
                "via": "hud_banner",
                "occurred_at_ms": 61_900,
                "latency_compensated": false
            }),
        );
        assert!(planner.ingest_event(&hud_ev).is_empty());
        let wins = planner.flush_all();
        assert_eq!(wins.len(), 1);
        assert_eq!(wins[0].first_event_ms, 61_200);
    }

    #[test]
    fn test_filter_toggles_allow_bypassing_window_lock_and_combat_noise() {
        let mut cfg_unlocked = RecorderConfig::default();
        cfg_unlocked.filter_window_lock = false;
        cfg_unlocked.filter_combat_noise = false;
        let mut planner = ClipPlanner::new(cfg_unlocked);

        let k_unattributed = make_ev("valorant", "log", "player.kill", 20_000, json!({}));
        assert!(
            planner.ingest_event(&k_unattributed).is_empty(),
            "with filter_combat_noise=false, unknown attribution opens a clip window"
        );
        planner.open_window_locked = true;
        let k_next = make_ev("valorant", "log", "player.kill", 22_000, json!({}));
        let flushed = planner.ingest_event(&k_next);
        assert!(
            flushed.is_empty(),
            "with filter_window_lock=false, open_window_locked must not split mergeable kills"
        );
        let wins = planner.flush_all();
        assert_eq!(wins.len(), 1);
        assert_eq!(wins[0].events.len(), 2);
    }

    #[test]
    fn test_cross_source_duplicate_upgrades_open_window_without_double_counting_or_splitting() {
        let mut cfg = RecorderConfig::default();
        cfg.source_latency_log_ms = 0;
        cfg.source_latency_hud_ms = 0;
        let mut planner = ClipPlanner::new(cfg);

        let hud_ev = make_ev(
            "valorant",
            "valorant",
            "player.kill",
            20_000,
            json!({ "via": "hud_banner", "by_local": true, "sequence_start_ms": 20_000 }),
        );
        assert!(planner.ingest_event(&hud_ev).is_empty());

        let r_end = make_ev("valorant", "valorant", "round.end", 21_000, json!({}));
        assert!(planner.ingest_event(&r_end).is_empty());
        assert!(planner.open_window_locked);

        let log_upgrade = make_ev(
            "valorant",
            "valorant",
            "player.kill",
            20_700,
            json!({
                "via": "log",
                "by_local": true,
                "weapon": "Vandal",
                "headshot": true,
                "cross_source_duplicate": true,
                "dedup_ref_occurred_at_ms": 20_000
            }),
        );
        assert!(planner.ingest_event(&log_upgrade).is_empty());

        let wins = planner.flush_all();
        assert_eq!(wins.len(), 1);
        assert_eq!(wins[0].kill_count, 1);
        assert_eq!(wins[0].weapon_name, "Vandal");
        assert_eq!(wins[0].events.len(), 1);
        assert_eq!(
            wins[0].events.iter().filter(|e| e.kind == "player.kill").count(),
            1
        );
        assert_eq!(wins[0].events[0].headshot, Some(true));
    }

    #[test]
    fn test_round_kills_never_inflates_isolated_late_kill_or_synthesizes_headshot() {
        let mut cfg = RecorderConfig::default();
        cfg.source_latency_log_ms = 0;
        let mut planner = ClipPlanner::new(cfg);

        let k1 = make_ev(
            "cs2",
            "gsi",
            "player.kill",
            10_000,
            json!({ "by_local": true, "round_kills": 1, "counter_delta": 1, "headshot": true }),
        );
        assert!(planner.ingest_event(&k1).is_empty());
        let dl1 = planner.next_deadline_ms().unwrap();
        let first_wins = planner.advance_to_ms(dl1);
        assert_eq!(first_wins.len(), 1);
        assert_eq!(first_wins[0].kill_count, 1);
        assert_eq!(first_wins[0].primary_highlight, crate::clips::CanonicalHighlightKind::Kill);
        assert_eq!(first_wins[0].events.len(), 1);
        assert_eq!(first_wins[0].events[0].headshot, Some(true));

        let k2_late = make_ev(
            "cs2",
            "gsi",
            "player.kill",
            dl1 + 40_000,
            json!({ "by_local": true, "round_kills": 2, "streak_kills": 1, "count": 1, "counter_delta": 1, "headshot": true, "weapon": "weapon_ak47" }),
        );
        assert!(planner.ingest_event(&k2_late).is_empty());
        let late_wins = planner.flush_all();
        assert_eq!(late_wins.len(), 1);
        assert_eq!(late_wins[0].kill_count, 1);
        assert_eq!(late_wins[0].primary_highlight, crate::clips::CanonicalHighlightKind::Kill);
        assert_eq!(late_wins[0].events.len(), 1);
        assert!(!late_wins[0].events.iter().any(|e| e.kind == "player.headshot"));
        assert_eq!(late_wins[0].events[0].headshot, Some(true));
    }

    #[test]
    fn test_effective_retention_clamps_window_duration_and_preserves_late_events() {
        let mut cfg = RecorderConfig::default();
        cfg.max_clip_duration_secs = 90;
        let mut planner = ClipPlanner::new(cfg);
        planner.set_effective_retention_ms(35_000);
        let k1 = make_ev("cs2", "gsi", "player.kill", 30_000, json!({ "by_local": true, "counter_delta": 1 }));
        assert!(planner.ingest_event(&k1).is_empty());
        let k2 = make_ev("cs2", "gsi", "player.kill", 33_000, json!({ "by_local": true, "counter_delta": 1 }));
        let mut all_wins = planner.ingest_event(&k2);
        let k3_over_cap = make_ev("cs2", "gsi", "player.kill", 54_000, json!({ "by_local": true, "counter_delta": 1 }));
        all_wins.extend(planner.ingest_event(&k3_over_cap));
        all_wins.extend(planner.flush_all());
        assert_eq!(all_wins.len(), 2);
        assert_eq!(all_wins[0].events.len(), 2);
        assert_eq!(all_wins[1].events.len(), 1);
        assert!(all_wins[0].window_end_ms.saturating_sub(all_wins[0].window_start_ms) <= 30_000);
    }
}
