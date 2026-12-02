use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use crossbeam_channel::{Receiver, Sender, TrySendError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::games::definitions::{canonical_game_key, descriptor_for_game, highlight_policy_for_game, AutomationTier};
use crate::tracker::{Confidence, Event};

use super::{capture, diag, priority};

pub const TELEMETRY_SCHEMA_VERSION: u32 = 1;
const TELEMETRY_CHANNEL_CAPACITY: usize = 2048;
const TELEMETRY_MAX_SEGMENT_BYTES: u64 = 4 * 1024 * 1024;
const MAX_CLOCK_JUMP_MS: i64 = 10_000;
const MAX_CLOCK_OFFSET_ABS_MS: i64 = 86_400_000;

static MASTER_CLOCK: OnceLock<MasterClock> = OnceLock::new();
static TELEMETRY_SEQ: AtomicU64 = AtomicU64::new(1);
static TELEMETRY_SESSION_ID: OnceLock<String> = OnceLock::new();
static TELEMETRY_PIPELINE: OnceLock<TelemetryPipeline> = OnceLock::new();

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TelemetryAttribution {
    Local,
    Teammate,
    Enemy,
    Unknown,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TelemetryEnvelope {
    pub schema_version: u32,
    pub seq: u64,
    pub game_id: String,
    pub session_id: String,
    pub match_id: Option<String>,
    pub source_name: String,
    pub source_tier: String,
    pub kind: String,
    pub occurred_at_ms: u64,
    pub wall_clock_ms: u64,
    pub source_reported_ms: Option<u64>,
    pub attribution: TelemetryAttribution,
    pub confidence: Confidence,
    pub importance: u8,
    pub payload: Value,
}

struct SourceClockState {
    offset_ms: i64,
    initialized: bool,
}

pub struct MasterClock {
    epoch_qpc: i64,
    qpc_freq: i64,
    epoch_wall_ms: u64,
    source_offsets: Mutex<HashMap<String, SourceClockState>>,
}

impl MasterClock {
    pub fn global() -> &'static Self {
        MASTER_CLOCK.get_or_init(Self::new)
    }

    pub fn new() -> Self {
        let epoch_qpc = capture::query_qpc();
        let qpc_freq = capture::query_qpc_freq().max(1);
        let epoch_wall_ms = wall_now_ms();
        Self {
            epoch_qpc,
            qpc_freq,
            epoch_wall_ms,
            source_offsets: Mutex::new(HashMap::new()),
        }
    }

    pub fn now_recorder_ms(&self) -> u64 {
        let cur_qpc = capture::query_qpc();
        let delta_qpc = cur_qpc.saturating_sub(self.epoch_qpc).max(0) as u128;
        let elapsed_ms = ((delta_qpc * 1000) / (self.qpc_freq as u128)) as u64;
        self.epoch_wall_ms.saturating_add(elapsed_ms)
    }

    pub fn map_source_time_ms(&self, source_key: &str, source_ts_ms: u64, arrival_recorder_ms: u64) -> u64 {
        let mut guard = match self.source_offsets.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let state = guard
            .entry(source_key.to_string())
            .or_insert(SourceClockState {
                offset_ms: 0,
                initialized: false,
            });
        let raw_diff = (arrival_recorder_ms as i64).saturating_sub(source_ts_ms as i64);
        if !state.initialized {
            state.offset_ms = raw_diff.clamp(-MAX_CLOCK_OFFSET_ABS_MS, MAX_CLOCK_OFFSET_ABS_MS);
            state.initialized = true;
        } else {
            let err = raw_diff.saturating_sub(state.offset_ms);
            if err.abs() > MAX_CLOCK_JUMP_MS {
                state.offset_ms = raw_diff.clamp(-MAX_CLOCK_OFFSET_ABS_MS, MAX_CLOCK_OFFSET_ABS_MS);
            } else if err < 0 {
                let step = err.max(-500);
                state.offset_ms = state.offset_ms.saturating_add(step);
            } else if err > 250 {
                let step = (err / 8).clamp(1, 250);
                state.offset_ms = state.offset_ms.saturating_add(step);
            }
        }
        let mapped = (source_ts_ms as i64).saturating_add(state.offset_ms);
        let mapped_u64 = mapped.max(0) as u64;
        mapped_u64.min(arrival_recorder_ms)
    }

    pub fn reset_source(&self, source_key: &str) {
        if let Ok(mut g) = self.source_offsets.lock() {
            g.remove(source_key);
        }
    }
}

fn wall_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn session_id() -> &'static str {
    TELEMETRY_SESSION_ID.get_or_init(|| format!("s_{}_{}", std::process::id(), wall_now_ms()))
}

pub fn is_hud_derived_event(event: &Event) -> bool {
    let via_hud = event
        .data
        .get("via")
        .and_then(|v| v.as_str())
        .map(|v| {
            let low = v.trim().to_ascii_lowercase();
            low.starts_with("hud_") || low.starts_with("nv12_hud") || low == "hud"
        })
        .unwrap_or(false);
    let src_low = event.source.trim().to_ascii_lowercase();
    via_hud || src_low == "valorant_hud" || src_low.ends_with("_hud") || src_low.contains("hud_sampler")
}

pub fn classify_attribution(event: &Event) -> TelemetryAttribution {
    if let Some(by_local) = event.data.get("by_local").and_then(|v| v.as_bool()) {
        if by_local {
            return TelemetryAttribution::Local;
        }
        if event.data.get("by_teammate").and_then(|v| v.as_bool()) == Some(true) {
            return TelemetryAttribution::Teammate;
        }
        if event.data.get("by_enemy").and_then(|v| v.as_bool()) == Some(true) {
            return TelemetryAttribution::Enemy;
        }
        if let Some(rel) = event.data.get("actor_relation").and_then(|v| v.as_str()) {
            match rel.trim().to_ascii_lowercase().as_str() {
                "teammate" | "ally" | "friendly" => return TelemetryAttribution::Teammate,
                "enemy" | "opponent" | "hostile" => return TelemetryAttribution::Enemy,
                _ => {}
            }
        }
        return TelemetryAttribution::Enemy;
    }
    if let Some(rel) = event.data.get("actor_relation").and_then(|v| v.as_str()) {
        match rel.trim().to_ascii_lowercase().as_str() {
            "local" | "self" => return TelemetryAttribution::Local,
            "teammate" | "ally" | "friendly" => return TelemetryAttribution::Teammate,
            "enemy" | "opponent" | "hostile" => return TelemetryAttribution::Enemy,
            _ => {}
        }
    }
    TelemetryAttribution::Unknown
}

pub fn extract_source_timestamp_ms(event: &Event) -> Option<u64> {
    if let Some(ts) = event
        .data
        .get("occurred_at_ms")
        .or_else(|| event.data.get("source_ts_ms"))
        .or_else(|| event.data.get("log_ts_ms"))
        .and_then(|v| v.as_u64())
        .filter(|&ms| ms > 0)
    {
        return Some(ts);
    }
    if let Some(gt) = event.game_time {
        if gt.is_finite() && gt > 0.0 {
            return Some((gt * 1000.0).round() as u64);
        }
    }
    None
}

pub fn resolve_event_occurrence_ms(event: &Event) -> u64 {
    let default_cfg = crate::recorder::config::RecorderConfig::default();
    resolve_event_occurrence_ms_with_config(event, &default_cfg)
}

/// Resolves an event's true occurrence timestamp (in recorder clock ms) by combining
/// explicit frame/source timestamps with configurable per-source detection latency compensation.
pub fn resolve_event_occurrence_ms_with_config(
    event: &Event,
    config: &crate::recorder::config::RecorderConfig,
) -> u64 {
    let arrival_ms = if event.at_ms > 0 {
        event.at_ms
    } else {
        MasterClock::global().now_recorder_ms()
    };
    let already_compensated = event
        .data
        .get("latency_compensated")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let pts_is_capture_time = event
        .data
        .get("pts_is_capture_time")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let via = event
        .data
        .get("via")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let is_hud = is_hud_derived_event(event);
    let comp_ms = if already_compensated || pts_is_capture_time {
        0
    } else {
        config.source_latency_ms_for(&event.game, &event.source, via, is_hud, &event.kind)
    };

    if let Some(explicit_occ) = event
        .data
        .get("occurred_at_ms")
        .and_then(|v| v.as_u64())
        .filter(|&ms| ms > 0)
    {
        return explicit_occ.min(arrival_ms).saturating_sub(comp_ms);
    }
    if let Some(src_ts) = event
        .data
        .get("source_ts_ms")
        .or_else(|| event.data.get("log_ts_ms"))
        .and_then(|v| v.as_u64())
        .filter(|&ms| ms > 0)
    {
        let key = format!("{}:{}", canonical_game_key(&event.game), event.source);
        return MasterClock::global()
            .map_source_time_ms(&key, src_ts, arrival_ms)
            .saturating_sub(comp_ms);
    }
    arrival_ms.saturating_sub(comp_ms)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CountingMode {
    Additive,
    Cumulative,
    SingleEvent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GameClipRule {
    pub opens_clip: bool,
    pub requires_local_attribution: bool,
    pub allows_assisted_team_objective: bool,
    pub counting_mode: CountingMode,
    pub round_scoped: bool,
    pub streak_reset_ms: u64,
    pub importance_weight: u8,
}

pub fn clip_rule_for_event(game: &str, kind: &str) -> GameClipRule {
    let k = kind.trim().to_ascii_lowercase();
    let policy = highlight_policy_for_game(game);
    let streak_reset_ms = crate::games::event_mapping::combat_timing_profile_for_game(game).streak_window_ms;

    if k.is_empty()
        || k.starts_with("stats.")
        || k.starts_with("round.")
        || k.starts_with("game.")
        || k.starts_with("source.")
        || k.starts_with("presence.")
        || k.starts_with("settings.")
        || k.starts_with("audio.")
        || k.starts_with("recorder.")
        || k.starts_with("clip.")
        || k.starts_with("discord.")
        || k.starts_with("editor.")
        || k.starts_with("manual.")
        || (k.starts_with("match.") && k != "match.mvp")
        || matches!(
            k.as_str(),
            "player.death"
                | "player.assist"
                | "player.flashed"
                | "player.supersonic"
                | "player.demolished"
                | "player_stats"
                | "sport.goal_conceded"
                | "hero.level_up"
                | "replay.hotkey"
                | "bomb.planted"
                | "bomb.defused"
                | "player.mvp"
                | "match.mvp"
                | "statfeed.mvp"
                | "player.headshot"
                | "headshot"
                | "statfeed.demolish"
                | "player.knockdown"
                | "objective.first_blood"
                | "objective.secured"
                | "arc.destroyed"
        )
    {
        return GameClipRule {
            opens_clip: false,
            requires_local_attribution: false,
            allows_assisted_team_objective: false,
            counting_mode: CountingMode::SingleEvent,
            round_scoped: policy.round_scoped,
            streak_reset_ms,
            importance_weight: 1,
        };
    }

    match k.as_str() {
        "player.ace" | "ace" | "pentakill" | "rampage" | "sport.hat_trick" | "hat_trick" | "statfeed.hat_trick" => {
            GameClipRule {
                opens_clip: true,
                requires_local_attribution: true,
                allows_assisted_team_objective: false,
                counting_mode: CountingMode::Cumulative,
                round_scoped: policy.round_scoped,
                streak_reset_ms,
                importance_weight: 10,
            }
        }
        "player.clutch" | "clutch" | "player.round_multikill_win" | "player.squad_wipe" | "squad_wipe" => {
            GameClipRule {
                opens_clip: true,
                requires_local_attribution: true,
                allows_assisted_team_objective: false,
                counting_mode: CountingMode::Cumulative,
                round_scoped: policy.round_scoped,
                streak_reset_ms,
                importance_weight: 9,
            }
        }
        "player.multikill" | "multikill" => GameClipRule {
            opens_clip: true,
            requires_local_attribution: true,
            allows_assisted_team_objective: false,
            counting_mode: CountingMode::Cumulative,
            round_scoped: policy.round_scoped,
            streak_reset_ms,
            importance_weight: 8,
        },
        "player.kill" | "kill" | "workshop.kill" | "champion_kill" | "first_blood" => {
            GameClipRule {
                opens_clip: true,
                requires_local_attribution: true,
                allows_assisted_team_objective: false,
                counting_mode: CountingMode::Additive,
                round_scoped: policy.round_scoped,
                streak_reset_ms,
                importance_weight: 7,
            }
        }
        "boss.defeated" | "quest.completed" => GameClipRule {
            opens_clip: true,
            requires_local_attribution: true,
            allows_assisted_team_objective: false,
            counting_mode: CountingMode::SingleEvent,
            round_scoped: policy.round_scoped,
            streak_reset_ms,
            importance_weight: 6,
        },
        "dragon_kill" | "baron_kill" | "herald_kill" | "horde_kill" | "atakhan_kill" => {
            GameClipRule {
                opens_clip: true,
                requires_local_attribution: true,
                allows_assisted_team_objective: true,
                counting_mode: CountingMode::SingleEvent,
                round_scoped: policy.round_scoped,
                streak_reset_ms,
                importance_weight: 7,
            }
        }
        "sport.goal"
        | "goal"
        | "goal_scored"
        | "sport.epic_save"
        | "save"
        | "epic_save"
        | "savior"
        | "statfeed.goal"
        | "statfeed.aerial_goal"
        | "statfeed.backwards_goal"
        | "statfeed.bicycle_goal"
        | "statfeed.long_goal"
        | "statfeed.overtime_goal"
        | "statfeed.hoops_swish_goal"
        | "statfeed.pool_shot"
        | "statfeed.turtle_goal"
        | "statfeed.double_tap"
        | "statfeed.save"
        | "statfeed.epic_save"
        | "statfeed.savior"
        | "statfeed.extermination" => GameClipRule {
            opens_clip: true,
            requires_local_attribution: true,
            allows_assisted_team_objective: false,
            counting_mode: CountingMode::SingleEvent,
            round_scoped: policy.round_scoped,
            streak_reset_ms,
            importance_weight: 7,
        },
        _ => {
            let is_hl = crate::clips::CanonicalHighlightKind::from_event_kind(&k).is_highlight();
            GameClipRule {
                opens_clip: is_hl,
                requires_local_attribution: true,
                allows_assisted_team_objective: false,
                counting_mode: CountingMode::SingleEvent,
                round_scoped: policy.round_scoped,
                streak_reset_ms,
                importance_weight: if is_hl { 5 } else { 2 },
            }
        }
    }
}

pub struct TelemetryPipeline {
    tx: Sender<TelemetryEnvelope>,
    rx_drop_ref: Receiver<TelemetryEnvelope>,
    dropped_total: AtomicU64,
}

impl TelemetryPipeline {
    pub fn global() -> &'static Self {
        TELEMETRY_PIPELINE.get_or_init(|| Self::spawn_with_dir(resolve_telemetry_dir(), TELEMETRY_CHANNEL_CAPACITY))
    }

    pub fn new_for_test(dir: PathBuf, capacity: usize) -> Self {
        Self::spawn_with_dir(dir, capacity.max(2))
    }

    fn spawn_with_dir(dir: PathBuf, capacity: usize) -> Self {
        let (tx, rx) = crossbeam_channel::bounded::<TelemetryEnvelope>(capacity);
        let rx_drop_ref = rx.clone();
        let _ = std::thread::Builder::new()
            .name("clotch-telemetry-writer".to_string())
            .spawn(move || {
                priority::set_low_priority();
                let _ = std::fs::create_dir_all(&dir);
                let mut seg_idx: u64 = 0;
                let mut written_bytes: u64 = 0;
                let mut writer_opt: Option<BufWriter<File>> = None;
                let mut batch: Vec<TelemetryEnvelope> = Vec::with_capacity(64);

                while let Ok(first) = rx.recv() {
                    batch.clear();
                    batch.push(first);
                    while batch.len() < 64 {
                        match rx.try_recv() {
                            Ok(ev) => batch.push(ev),
                            Err(_) => break,
                        }
                    }

                    if writer_opt.is_none() || written_bytes >= TELEMETRY_MAX_SEGMENT_BYTES {
                        if let Some(mut old_w) = writer_opt.take() {
                            let _ = old_w.flush();
                        }
                        seg_idx = seg_idx.wrapping_add(1);
                        let seg_path = dir.join(format!("telemetry_{}_{}.ndjson", session_id(), seg_idx));
                        if let Ok(f) = OpenOptions::new().create(true).append(true).open(&seg_path) {
                            written_bytes = f.metadata().map(|m| m.len()).unwrap_or(0);
                            writer_opt = Some(BufWriter::with_capacity(32 * 1024, f));
                        }
                    }

                    if let Some(ref mut w) = writer_opt {
                        for env in batch.drain(..) {
                            if let Ok(line) = serde_json::to_string(&env) {
                                if writeln!(w, "{line}").is_ok() {
                                    written_bytes = written_bytes.saturating_add(line.len() as u64 + 1);
                                }
                            }
                        }
                        let _ = w.flush();
                    }
                }
            });
        Self {
            tx,
            rx_drop_ref,
            dropped_total: AtomicU64::new(0),
        }
    }

    pub fn submit(&self, env: TelemetryEnvelope) -> bool {
        match self.tx.try_send(env) {
            Ok(()) => true,
            Err(TrySendError::Full(incoming)) => {
                if incoming.importance >= 6 {
                    if let Ok(evicted) = self.rx_drop_ref.try_recv() {
                        if evicted.importance <= incoming.importance {
                            self.dropped_total.fetch_add(1, Ordering::Relaxed);
                            diag::record_telemetry_drop();
                            if self.tx.try_send(incoming).is_ok() {
                                return true;
                            }
                        } else {
                            let _ = self.tx.try_send(evicted);
                        }
                    }
                }
                self.dropped_total.fetch_add(1, Ordering::Relaxed);
                diag::record_telemetry_drop();
                false
            }
            Err(TrySendError::Disconnected(_)) => {
                self.dropped_total.fetch_add(1, Ordering::Relaxed);
                diag::record_telemetry_drop();
                false
            }
        }
    }

    pub fn dropped_count(&self) -> u64 {
        self.dropped_total.load(Ordering::Relaxed)
    }
}

fn resolve_telemetry_dir() -> PathBuf {
    #[cfg(test)]
    {
        let dir = std::env::temp_dir()
            .join("clotch_unit_tests")
            .join(format!("telemetry_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        return dir;
    }
    #[cfg(not(test))]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            if !local.is_empty() {
                return PathBuf::from(local).join("Clotch").join("telemetry");
            }
        }
        #[cfg(not(windows))]
        {
            if let Some(xdg) = std::env::var_os("XDG_STATE_HOME") {
                if !xdg.is_empty() {
                    return PathBuf::from(xdg).join("clotch").join("telemetry");
                }
            }
            if let Some(home) = std::env::var_os("HOME") {
                if !home.is_empty() {
                    return PathBuf::from(home).join(".local").join("state").join("clotch").join("telemetry");
                }
            }
        }
        std::env::temp_dir().join("Clotch").join("telemetry")
    }
}

pub fn build_envelope(event: &Event, match_id: Option<String>) -> TelemetryEnvelope {
    build_envelope_with_config(event, match_id, None)
}

pub fn build_envelope_with_config(
    event: &Event,
    match_id: Option<String>,
    config: Option<&crate::recorder::config::RecorderConfig>,
) -> TelemetryEnvelope {
    let canonical_game = canonical_game_key(&event.game);
    let source_tier = if is_hud_derived_event(event) {
        "hud_experimental".to_string()
    } else {
        descriptor_for_game(&canonical_game)
            .map(|d| match d.automation_tier {
                AutomationTier::Official => "official",
                AutomationTier::LogBased => "log_based",
                AutomationTier::PostRound => "post_round",
                AutomationTier::VisualHud | AutomationTier::HybridHud => "log_or_hybrid",
                AutomationTier::ManualOnly => "manual_only",
            })
            .unwrap_or("generic")
            .to_string()
    };
    let rule = clip_rule_for_event(&canonical_game, &event.kind);
    let occurred_at_ms = match config {
        Some(cfg) => resolve_event_occurrence_ms_with_config(event, cfg),
        None => resolve_event_occurrence_ms(event),
    };
    TelemetryEnvelope {
        schema_version: TELEMETRY_SCHEMA_VERSION,
        seq: TELEMETRY_SEQ.fetch_add(1, Ordering::Relaxed),
        game_id: canonical_game,
        session_id: session_id().to_string(),
        match_id: match_id.or_else(|| {
            event
                .data
                .get("match_id")
                .and_then(|v| v.as_str())
                .map(String::from)
        }),
        source_name: event.source.to_string(),
        source_tier,
        kind: event.kind.clone(),
        occurred_at_ms,
        wall_clock_ms: wall_now_ms(),
        source_reported_ms: extract_source_timestamp_ms(event),
        attribution: classify_attribution(event),
        confidence: event.confidence,
        importance: rule.importance_weight,
        payload: event.data.clone(),
    }
}

pub fn record_event(event: &Event, match_id: Option<String>) -> u64 {
    record_event_with_config(event, match_id, None)
}

pub fn record_event_with_config(
    event: &Event,
    match_id: Option<String>,
    config: Option<&crate::recorder::config::RecorderConfig>,
) -> u64 {
    let env = build_envelope_with_config(event, match_id, config);
    let occurred_ms = env.occurred_at_ms;
    #[cfg(not(test))]
    {
        let _ = TelemetryPipeline::global().submit(env);
    }
    #[cfg(test)]
    let _ = env;
    occurred_ms
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn test_test_paths_isolated_from_localappdata() {
        let t_dir = resolve_telemetry_dir();
        assert!(
            t_dir.to_string_lossy().contains("clotch_unit_tests"),
            "telemetry dir in tests must stay under temp test dir, got {:?}",
            t_dir
        );
        let l_path = diag::resolve_log_path();
        assert!(
            l_path.to_string_lossy().contains("clotch_unit_tests"),
            "diag log path in tests must stay under temp test dir, got {:?}",
            l_path
        );
        let ev = crate::tracker::Event {
            seq: 1,
            dedup_key: None,
            at_ms: 12_345,
            game: Arc::from("valorant"),
            source: Arc::from("log"),
            kind: "player.kill".to_string(),
            game_time: None,
            confidence: Confidence::Confirmed,
            data: json!({"by_local": true}),
            pid: None,
        };
        let ts = record_event_with_config(&ev, None, None);
        assert!(ts > 0);
    }

    #[test]
    fn test_master_clock_mapping_and_clock_jump() {
        let clock = MasterClock::new();
        let mapped_1 = clock.map_source_time_ms("valorant:log", 1_000, 50_000);
        assert_eq!(mapped_1, 50_000);
        let mapped_2 = clock.map_source_time_ms("valorant:log", 1_500, 53_000);
        assert!(mapped_2 >= 50_500 && mapped_2 <= 51_000);
        let mapped_jump = clock.map_source_time_ms("valorant:log", 2_000, 90_000);
        assert_eq!(mapped_jump, 90_000);
    }

    #[test]
    fn test_telemetry_overflow_drops_and_preserves_unknown_kinds() {
        let (tx, rx) = crossbeam_channel::bounded::<TelemetryEnvelope>(2);
        let pipe = TelemetryPipeline {
            tx,
            rx_drop_ref: rx,
            dropped_total: AtomicU64::new(0),
        };
        let make_env = |kind: &str, imp: u8| TelemetryEnvelope {
            schema_version: TELEMETRY_SCHEMA_VERSION,
            seq: 1,
            game_id: "valorant".to_string(),
            session_id: "s_test".to_string(),
            match_id: None,
            source_name: "log".to_string(),
            source_tier: "log_based".to_string(),
            kind: kind.to_string(),
            occurred_at_ms: 10_000,
            wall_clock_ms: 10_000,
            source_reported_ms: None,
            attribution: TelemetryAttribution::Unknown,
            confidence: Confidence::Confirmed,
            importance: imp,
            payload: json!({ "custom_field": 42 }),
        };
        assert!(pipe.submit(make_env("stats.snapshot", 1)));
        assert!(pipe.submit(make_env("custom.unknown_event", 2)));
        assert!(!pipe.submit(make_env("stats.tick", 1)));
        assert_eq!(pipe.dropped_count(), 1);
        assert!(pipe.submit(make_env("player.ace", 10)));
        assert_eq!(pipe.dropped_count(), 2);
    }

    #[test]
    fn test_hud_event_detection_and_attribution() {
        let ev = Event {
            seq: 1,
            dedup_key: None,
            at_ms: 10_000,
            game: Arc::from("valorant"),
            source: Arc::from("valorant_hud"),
            kind: "player.kill".to_string(),
            game_time: None,
            confidence: Confidence::Confirmed,
            data: json!({ "via": "hud_ocr", "by_local": true }),
            pid: Some(12),
        };
        assert!(is_hud_derived_event(&ev));
        assert_eq!(classify_attribution(&ev), TelemetryAttribution::Local);
    }

    #[test]
    fn test_resolve_event_occurrence_latency_compensation_and_no_double_sub() {
        let mut cfg = crate::recorder::config::RecorderConfig::default();
        cfg.source_latency_hud_ms = 750;
        cfg.source_latency_sports_hud_ms = 3_600;
        cfg.source_latency_log_ms = 400;
        cfg.source_latency_poll_ms = 300;
        cfg.source_latency_rules.insert("valorant:log".to_string(), 550);

        let hud_ev = Event {
            seq: 1,
            dedup_key: None,
            at_ms: 50_000,
            game: Arc::from("valorant"),
            source: Arc::from("valorant_hud"),
            kind: "player.kill".to_string(),
            game_time: None,
            confidence: Confidence::Inferred,
            data: json!({ "via": "hud_banner", "by_local": true }),
            pid: Some(10),
        };
        assert_eq!(resolve_event_occurrence_ms_with_config(&hud_ev, &cfg), 50_000 - 750);

        let rl_hud_ev = Event {
            seq: 2,
            dedup_key: None,
            at_ms: 50_000,
            game: Arc::from("rocket_league"),
            source: Arc::from("hud_sampler"),
            kind: "sport.goal".to_string(),
            game_time: None,
            confidence: Confidence::Inferred,
            data: json!({
                "via": "hud_banner",
                "occurred_at_ms": 49_200,
                "latency_compensated": false
            }),
            pid: Some(11),
        };
        assert_eq!(resolve_event_occurrence_ms_with_config(&rl_hud_ev, &cfg), 49_200 - 3_600);

        let already_comp_ev = Event {
            seq: 3,
            dedup_key: None,
            at_ms: 50_000,
            game: Arc::from("rocket_league"),
            source: Arc::from("hud_sampler"),
            kind: "sport.goal".to_string(),
            game_time: None,
            confidence: Confidence::Inferred,
            data: json!({
                "via": "hud_banner",
                "occurred_at_ms": 46_000,
                "latency_compensated": true
            }),
            pid: Some(11),
        };
        assert_eq!(resolve_event_occurrence_ms_with_config(&already_comp_ev, &cfg), 46_000);

        let val_log_ev = Event {
            seq: 4,
            dedup_key: None,
            at_ms: 50_000,
            game: Arc::from("valorant"),
            source: Arc::from("log"),
            kind: "player.kill".to_string(),
            game_time: None,
            confidence: Confidence::Confirmed,
            data: json!({ "via": "log" }),
            pid: Some(10),
        };
        assert_eq!(resolve_event_occurrence_ms_with_config(&val_log_ev, &cfg), 50_000 - 550);

        let manual_ev = Event {
            seq: 5,
            dedup_key: None,
            at_ms: 50_000,
            game: Arc::from("valorant"),
            source: Arc::from("hotkey"),
            kind: "manual.clip".to_string(),
            game_time: None,
            confidence: Confidence::Confirmed,
            data: json!({}),
            pid: None,
        };
        assert_eq!(resolve_event_occurrence_ms_with_config(&manual_ev, &cfg), 50_000);

        let pts_capture_ev = Event {
            seq: 6,
            dedup_key: None,
            at_ms: 60_500,
            game: Arc::from("valorant"),
            source: Arc::from("valorant_hud"),
            kind: "player.kill".to_string(),
            game_time: None,
            confidence: Confidence::Inferred,
            data: json!({
                "via": "hud_banner",
                "occurred_at_ms": 60_000,
                "pts_is_capture_time": true,
                "latency_compensated": false
            }),
            pid: Some(10),
        };
        assert_eq!(resolve_event_occurrence_ms_with_config(&pts_capture_ev, &cfg), 60_000);

        for non_opener in [
            "bomb.planted",
            "bomb.defused",
            "player.mvp",
            "match.mvp",
            "statfeed.mvp",
            "player.headshot",
            "headshot",
            "statfeed.demolish",
            "player.knockdown",
            "objective.secured",
        ] {
            assert!(!clip_rule_for_event("cs2", non_opener).opens_clip);
        }
        assert!(clip_rule_for_event("cs2", "player.kill").opens_clip);
    }
}

static CFR_SLOTS_TOTAL: AtomicU64 = AtomicU64::new(0);
static CFR_FRAMES_NEW: AtomicU64 = AtomicU64::new(0);
static CFR_FRAMES_REPEATED: AtomicU64 = AtomicU64::new(0);
static CFR_GRID_RESYNCS: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CfrTelemetrySnapshot {
    pub slots_total: u64,
    pub frames_new: u64,
    pub frames_repeated: u64,
    pub grid_resyncs: u64,
}

pub fn record_cfr_slot_new() {
    CFR_SLOTS_TOTAL.fetch_add(1, Ordering::Relaxed);
    CFR_FRAMES_NEW.fetch_add(1, Ordering::Relaxed);
}

pub fn record_cfr_slot_repeated() {
    CFR_SLOTS_TOTAL.fetch_add(1, Ordering::Relaxed);
    CFR_FRAMES_REPEATED.fetch_add(1, Ordering::Relaxed);
}

pub fn record_cfr_grid_resync() {
    CFR_GRID_RESYNCS.fetch_add(1, Ordering::Relaxed);
}

pub fn cfr_telemetry_snapshot() -> CfrTelemetrySnapshot {
    CfrTelemetrySnapshot {
        slots_total: CFR_SLOTS_TOTAL.load(Ordering::Relaxed),
        frames_new: CFR_FRAMES_NEW.load(Ordering::Relaxed),
        frames_repeated: CFR_FRAMES_REPEATED.load(Ordering::Relaxed),
        grid_resyncs: CFR_GRID_RESYNCS.load(Ordering::Relaxed),
    }
}

pub fn reset_cfr_telemetry() {
    CFR_SLOTS_TOTAL.store(0, Ordering::Relaxed);
    CFR_FRAMES_NEW.store(0, Ordering::Relaxed);
    CFR_FRAMES_REPEATED.store(0, Ordering::Relaxed);
    CFR_GRID_RESYNCS.store(0, Ordering::Relaxed);
}
