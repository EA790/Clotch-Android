#![allow(dead_code, unused_imports)]
use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sysinfo::{ProcessRefreshKind, System, UpdateKind};
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

pub(crate) const BACKOFF_MIN: Duration = Duration::from_millis(500);
pub(crate) const BACKOFF_MAX: Duration = Duration::from_secs(15);
pub(crate) const BACKOFF_RESET_AFTER: Duration = Duration::from_secs(30);
pub(crate) const SHUTDOWN_GRACE: Duration = Duration::from_millis(250);
pub(crate) const MAX_BUFFER: usize = 4 * 1024 * 1024;
pub(crate) const MAX_LINE_LEN: usize = 64 * 1024;
pub(crate) const MAX_HTTP_BODY: usize = 512 * 1024;
pub(crate) const DEDUP_WINDOW_SIZE: usize = 512;

static EXPERIMENTAL_HUD_PIXEL_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(true);

pub fn is_experimental_hud_pixel_enabled() -> bool {
    EXPERIMENTAL_HUD_PIXEL_ENABLED.load(std::sync::atomic::Ordering::Acquire)
}

pub fn set_experimental_hud_pixel_enabled(enabled: bool) {
    EXPERIMENTAL_HUD_PIXEL_ENABLED.store(enabled, std::sync::atomic::Ordering::Release);
}

macro_rules! event_filter_switch {
    ($static_name:ident, $getter:ident, $setter:ident) => {
        static $static_name: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(true);

        pub fn $getter() -> bool {
            $static_name.load(std::sync::atomic::Ordering::Acquire)
        }

        pub fn $setter(enabled: bool) {
            $static_name.store(enabled, std::sync::atomic::Ordering::Release);
        }
    };
}

event_filter_switch!(
    FILTER_HUD_SUPPRESSION_ENABLED,
    is_hud_suppression_filter_enabled,
    set_hud_suppression_filter_enabled
);
event_filter_switch!(
    FILTER_STATS_CONNECTED_HUD_SUPPRESSION_ENABLED,
    is_stats_connected_hud_suppression_filter_enabled,
    set_stats_connected_hud_suppression_filter_enabled
);
event_filter_switch!(
    FILTER_PRESENCE_IN_MATCH_GATE_ENABLED,
    is_presence_in_match_gate_filter_enabled,
    set_presence_in_match_gate_filter_enabled
);
event_filter_switch!(
    FILTER_COOLDOWN_ENABLED,
    is_cooldown_filter_enabled,
    set_cooldown_filter_enabled
);
event_filter_switch!(
    FILTER_DEDUP_ENABLED,
    is_dedup_filter_enabled,
    set_dedup_filter_enabled
);
event_filter_switch!(
    FILTER_WINDOW_LOCK_ENABLED,
    is_window_lock_filter_enabled,
    set_window_lock_filter_enabled
);
event_filter_switch!(
    FILTER_COMBAT_NOISE_ENABLED,
    is_combat_noise_filter_enabled,
    set_combat_noise_filter_enabled
);

static HUD_SAMPLING_HEARTBEAT_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

pub fn touch_hud_sampling_heartbeat() {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    HUD_SAMPLING_HEARTBEAT_MS.store(now, std::sync::atomic::Ordering::Release);
}

pub fn is_hud_sampling_needed() -> bool {
    if !is_experimental_hud_pixel_enabled() {
        return false;
    }
    let last = HUD_SAMPLING_HEARTBEAT_MS.load(std::sync::atomic::Ordering::Acquire);
    if last == 0 {
        return false;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    now.saturating_sub(last) <= 2_500
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    Unavailable,
    Inferred,
    Confirmed,
}

impl Default for Confidence {
    fn default() -> Self {
        Self::Confirmed
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "payload_type", rename_all = "snake_case")]
pub enum TypedEventPayload {
    Empty,
    CombatKill {
        headshot: bool,
        via: String,
        round_kills: u32,
        streak: u32,
        at_ms: u64,
    },
    Multikill {
        kills: u32,
        streak: u32,
        via: String,
        at_ms: u64,
    },
    Clutch {
        kills: u32,
        via: String,
        at_ms: u64,
    },
    Goal {
        scorer: Option<String>,
        team_goals: u32,
        at_ms: u64,
    },
    Json(Value),
}

impl TypedEventPayload {
    pub fn to_json_value(&self) -> Value {
        match self {
            Self::Empty => Value::Null,
            Self::CombatKill {
                headshot,
                via,
                round_kills,
                streak,
                at_ms,
            } => json!({
                "headshot": *headshot,
                "via": via,
                "round_kills": *round_kills,
                "streak": *streak,
                "at_ms": *at_ms,
            }),
            Self::Multikill {
                kills,
                streak,
                via,
                at_ms,
            } => json!({
                "kills": *kills,
                "streak": *streak,
                "via": via,
                "at_ms": *at_ms,
            }),
            Self::Clutch { kills, via, at_ms } => json!({
                "kills": *kills,
                "via": via,
                "at_ms": *at_ms,
            }),
            Self::Goal {
                scorer,
                team_goals,
                at_ms,
            } => json!({
                "scorer": scorer,
                "team_goals": *team_goals,
                "at_ms": *at_ms,
            }),
            Self::Json(v) => v.clone(),
        }
    }

    pub fn at_ms(&self) -> Option<u64> {
        match self {
            Self::CombatKill { at_ms, .. }
            | Self::Multikill { at_ms, .. }
            | Self::Clutch { at_ms, .. }
            | Self::Goal { at_ms, .. } => Some(*at_ms).filter(|&ms| ms > 0),
            Self::Json(v) => v.get("at_ms").and_then(Value::as_u64).filter(|&ms| ms > 0),
            Self::Empty => None,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Event {
    pub seq: u64,
    pub dedup_key: Option<String>,
    pub at_ms: u64,
    pub game: Arc<str>,
    pub source: Arc<str>,
    pub kind: String,
    pub game_time: Option<f64>,
    #[serde(default)]
    pub confidence: Confidence,
    pub data: Value,
    pub pid: Option<u32>,
}

impl Event {
    pub fn resolved_data(&self) -> Value {
        self.data.clone()
    }
}

pub(crate) const DEDUP_TTL_MS: u64 = 1_200;
pub(crate) const CROSS_SOURCE_DEDUP_MS: u64 = 1_600;
pub(crate) const CROSS_SOURCE_SPORTS_GOAL_DEDUP_MS: u64 = 5_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CrossSourceVerdict {
    Accept,
    UpgradeOnly { ref_ts_ms: u64 },
    DropDuplicate,
}

#[derive(Clone, Debug)]
struct CrossSourceRecord {
    ts_ms: u64,
    source_group: String,
    confidence: Confidence,
    hud_pts_ms: Option<u64>,
    paired: bool,
    victim: Option<String>,
    weapon: Option<String>,
    headshot: Option<bool>,
    verified_clutch: Option<bool>,
}

#[derive(Default)]
struct CrossSourceAttrs {
    victim: Option<String>,
    weapon: Option<String>,
    headshot: Option<bool>,
    verified_clutch: Option<bool>,
}

fn extract_victim_key(data: Option<&Value>) -> Option<String> {
    let raw = data?
        .get("victim")
        .or_else(|| data?.get("victim_name"))
        .and_then(Value::as_str)?;
    let trimmed = raw.trim().to_ascii_lowercase();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn extract_nonempty_str(data: Option<&Value>, key: &str) -> Option<String> {
    let raw = data?.get(key).and_then(Value::as_str)?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn extract_bool_attr(data: Option<&Value>, key: &str) -> Option<bool> {
    data?.get(key).and_then(Value::as_bool)
}

fn extract_counter_delta(data: Option<&Value>) -> i64 {
    data.and_then(|d| d.get("counter_delta"))
        .and_then(Value::as_i64)
        .unwrap_or(1)
}

fn victims_compatible(existing: Option<&str>, incoming: Option<&str>) -> bool {
    !matches!((existing, incoming), (Some(a), Some(b)) if a != b)
}

pub(crate) fn canonical_event_family(kind: &str) -> Option<(&'static str, u64)> {
    match kind.trim().to_ascii_lowercase().as_str() {
        "player.kill" | "kill" => Some(("kill", CROSS_SOURCE_DEDUP_MS)),
        "player.knockdown" | "knockdown" => Some(("knockdown", CROSS_SOURCE_DEDUP_MS)),
        "player.death" | "death" => Some(("death", CROSS_SOURCE_DEDUP_MS)),
        "player.assist" | "assist" => Some(("assist", CROSS_SOURCE_DEDUP_MS)),
        "player.multikill" | "multikill" => Some(("multikill", CROSS_SOURCE_DEDUP_MS)),
        "sport.goal" | "goal" => Some(("goal", CROSS_SOURCE_SPORTS_GOAL_DEDUP_MS)),
        "objective.secured" => Some(("objective", CROSS_SOURCE_DEDUP_MS)),
        "player.ace" | "ace" | "pentakill" | "rampage" => Some(("ace", 15_000)),
        "player.clutch" | "clutch" => Some(("clutch", 15_000)),
        _ => None,
    }
}

fn cross_source_family_key(game_norm: &str, family: &str, data: Option<&Value>) -> String {
    if family == "multikill" {
        if let Some(count) = data.and_then(|d| {
            d.get("count")
                .or_else(|| d.get("round_kills"))
                .or_else(|| d.get("streak_kills"))
                .and_then(Value::as_u64)
        }) {
            return format!("{game_norm}:multikill:{count}");
        }
    }
    format!("{game_norm}:{family}")
}

pub(crate) fn source_group_key(source: &str, is_hud: bool, data: &Value) -> String {
    if is_hud {
        return "hud".to_string();
    }
    if let Some(via) = data.get("via").and_then(Value::as_str) {
        let v = via.trim().to_ascii_lowercase();
        if v.starts_with("log") {
            return "log".to_string();
        }
        if !v.is_empty() {
            return v;
        }
    }
    let s = source.trim().to_ascii_lowercase();
    if s.is_empty() {
        "unknown".to_string()
    } else {
        s
    }
}

pub(crate) struct DedupWindow {
    entries: HashMap<String, u64>,
    order: std::collections::VecDeque<(String, u64)>,
    cross_source: HashMap<String, std::collections::VecDeque<CrossSourceRecord>>,
    cross_order: std::collections::VecDeque<String>,
    capacity: usize,
    ttl_ms: u64,
}

impl DedupWindow {
    pub(crate) fn new(capacity: usize) -> Self {
        Self::with_ttl(capacity, DEDUP_TTL_MS)
    }

    pub(crate) fn with_ttl(capacity: usize, ttl_ms: u64) -> Self {
        let cap = capacity.max(16);
        Self {
            entries: HashMap::with_capacity(cap),
            order: std::collections::VecDeque::with_capacity(cap),
            cross_source: HashMap::with_capacity(cap / 2),
            cross_order: std::collections::VecDeque::with_capacity(cap / 2),
            capacity: cap,
            ttl_ms,
        }
    }

    pub(crate) fn check_and_insert(&mut self, key: &str) -> bool {
        self.check_and_insert_at(key, now_ms())
    }

    pub(crate) fn check_and_insert_at(&mut self, key: &str, at_ms: u64) -> bool {
        if let Some(&prev_ms) = self.entries.get(key) {
            if at_ms >= prev_ms && at_ms.saturating_sub(prev_ms) <= self.ttl_ms {
                return false;
            }
        }
        while self.order.len() >= self.capacity {
            if let Some((oldest_key, oldest_ms)) = self.order.pop_front() {
                if self.entries.get(&oldest_key).copied() == Some(oldest_ms) {
                    self.entries.remove(&oldest_key);
                }
            }
        }
        let owned = key.to_owned();
        self.entries.insert(owned.clone(), at_ms);
        self.order.push_back((owned, at_ms));
        true
    }

    pub(crate) fn check_cross_source(
        &mut self,
        game: &str,
        kind: &str,
        source_group: &str,
        confidence: Confidence,
        ts_ms: u64,
        hud_pts_ms: Option<u64>,
    ) -> CrossSourceVerdict {
        self.check_cross_source_with_data(
            game,
            kind,
            source_group,
            confidence,
            ts_ms,
            hud_pts_ms,
            None,
        )
    }

    pub(crate) fn check_cross_source_with_data(
        &mut self,
        game: &str,
        kind: &str,
        source_group: &str,
        confidence: Confidence,
        ts_ms: u64,
        hud_pts_ms: Option<u64>,
        data_opt: Option<&Value>,
    ) -> CrossSourceVerdict {
        self.check_cross_source_inner(
            game,
            kind,
            source_group,
            confidence,
            ts_ms,
            hud_pts_ms,
            data_opt,
        )
        .0
    }

    fn check_cross_source_inner(
        &mut self,
        game: &str,
        kind: &str,
        source_group: &str,
        confidence: Confidence,
        ts_ms: u64,
        hud_pts_ms: Option<u64>,
        data_opt: Option<&Value>,
    ) -> (CrossSourceVerdict, CrossSourceAttrs) {
        let Some((family, win_ms)) = canonical_event_family(kind) else {
            return (CrossSourceVerdict::Accept, CrossSourceAttrs::default());
        };
        let game_norm = crate::games::definitions::canonical_game_key(game);
        let key = cross_source_family_key(&game_norm, family, data_opt);
        let retain_span = win_ms.saturating_mul(2);
        let incoming_victim = extract_victim_key(data_opt);
        let incoming_weapon = extract_nonempty_str(data_opt, "weapon");
        let incoming_headshot = extract_bool_attr(data_opt, "headshot");
        let incoming_verified_clutch = extract_bool_attr(data_opt, "verified_clutch");
        let incoming_delta = extract_counter_delta(data_opt);

        if incoming_delta < 2 {
            if let Some(queue) = self.cross_source.get_mut(&key) {
                queue.retain(|r| ts_ms.abs_diff(r.ts_ms) <= retain_span);
                if let Some(prev) = queue.iter_mut().find(|r| {
                    !r.paired
                        && r.source_group != source_group
                        && ts_ms.abs_diff(r.ts_ms) <= win_ms
                        && victims_compatible(r.victim.as_deref(), incoming_victim.as_deref())
                }) {
                    prev.paired = true;
                    let old_conf = prev.confidence;
                    let carry = CrossSourceAttrs {
                        victim: prev.victim.clone(),
                        weapon: prev.weapon.clone(),
                        headshot: prev.headshot,
                        verified_clutch: prev.verified_clutch,
                    };
                    let earliest_ts = [prev.hud_pts_ms, Some(prev.ts_ms), hud_pts_ms]
                        .into_iter()
                        .flatten()
                        .min()
                        .unwrap_or(prev.ts_ms);
                    if prev.victim.is_none() {
                        prev.victim = incoming_victim;
                    }
                    if prev.weapon.is_none() {
                        prev.weapon = incoming_weapon;
                    }
                    if prev.headshot.is_none() {
                        prev.headshot = incoming_headshot;
                    }
                    if prev.verified_clutch.is_none() {
                        prev.verified_clutch = incoming_verified_clutch;
                    }
                    if confidence > old_conf {
                        prev.confidence = confidence;
                        prev.source_group = source_group.to_string();
                        prev.hud_pts_ms = Some(earliest_ts);
                        return (CrossSourceVerdict::UpgradeOnly { ref_ts_ms: earliest_ts }, carry);
                    }
                    return (CrossSourceVerdict::DropDuplicate, CrossSourceAttrs::default());
                }
            }
        }

        if !self.cross_source.contains_key(&key) {
            while self.cross_source.len() >= self.capacity {
                if let Some(old_k) = self.cross_order.pop_front() {
                    self.cross_source.remove(&old_k);
                } else {
                    break;
                }
            }
            self.cross_order.push_back(key.clone());
        }
        let queue = self
            .cross_source
            .entry(key)
            .or_insert_with(std::collections::VecDeque::new);
        while queue.len() >= 32 {
            queue.pop_front();
        }
        queue.push_back(CrossSourceRecord {
            ts_ms,
            source_group: source_group.to_string(),
            confidence,
            hud_pts_ms,
            paired: false,
            victim: incoming_victim,
            weapon: incoming_weapon,
            headshot: incoming_headshot,
            verified_clutch: incoming_verified_clutch,
        });
        (CrossSourceVerdict::Accept, CrossSourceAttrs::default())
    }

    pub(crate) fn clear_game_prefix(&mut self, game: &str) {
        let prefix = format!("{game}:player.");
        self.entries.retain(|k, _| !k.starts_with(&prefix));
        self.order.retain(|(k, _)| !k.starts_with(&prefix));
        let norm_prefix = format!("{}:", crate::games::definitions::canonical_game_key(game));
        self.cross_source.retain(|k, _| !k.starts_with(&norm_prefix));
        self.cross_order.retain(|k| !k.starts_with(&norm_prefix));
    }
}

pub(crate) struct BusState {
    seq: u64,
    dedup: DedupWindow,
    live_pids: HashMap<Arc<str>, u32>,
}

impl BusState {
    #[allow(clippy::too_many_arguments)]
    fn should_emit_after_dedup(
        &mut self,
        game: &str,
        kind: &str,
        source: &str,
        is_hud: bool,
        confidence: Confidence,
        dedup_key: Option<&str>,
        event_at_ms: u64,
        data: &mut Value,
    ) -> bool {
        self.should_emit_after_dedup_from(
            game,
            kind,
            source,
            is_hud,
            confidence,
            dedup_key,
            event_at_ms,
            data,
            std::panic::Location::caller(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn should_emit_after_dedup_from(
        &mut self,
        game: &str,
        kind: &str,
        source: &str,
        is_hud: bool,
        confidence: Confidence,
        dedup_key: Option<&str>,
        event_at_ms: u64,
        data: &mut Value,
        caller: &'static std::panic::Location<'static>,
    ) -> bool {
        if matches!(kind, "round.start" | "match.start") {
            self.dedup.clear_game_prefix(game);
        }
        if !is_dedup_filter_enabled() {
            return true;
        }
        if let Some(key) = dedup_key {
            let scoped_key = format!("{game}:{kind}:{key}");
            if !self.dedup.check_and_insert_at(&scoped_key, event_at_ms) {
                if crate::recorder::engine::diag::should_emit_diag() {
                    crate::recorder::engine::diag::log_event_suppression_from(
                        game,
                        kind,
                        source,
                        "dedup",
                        &crate::tracker::current_live_phase(),
                        &format!("dedup_key={scoped_key}"),
                        caller,
                    );
                }
                return false;
            }
        }
        let cross_ts_ms = data
            .get("occurred_at_ms")
            .and_then(Value::as_u64)
            .filter(|&ms| ms > 0)
            .unwrap_or(event_at_ms);
        let hud_pts_ms = if is_hud {
            data.get("first_frame_pts_ms")
                .or_else(|| data.get("occurred_at_ms"))
                .and_then(Value::as_u64)
                .filter(|&ms| ms > 0)
        } else {
            None
        };
        let src_group = source_group_key(source, is_hud, data);
        let (verdict, carry) = self.dedup.check_cross_source_inner(
            game,
            kind,
            &src_group,
            confidence,
            cross_ts_ms,
            hud_pts_ms,
            Some(data),
        );
        match verdict {
            CrossSourceVerdict::Accept => true,
            CrossSourceVerdict::UpgradeOnly { ref_ts_ms } => {
                if let Some(obj) = data.as_object_mut() {
                    obj.insert("cross_source_duplicate".to_string(), json!(true));
                    obj.insert("dedup_ref_occurred_at_ms".to_string(), json!(ref_ts_ms));
                    if !obj.contains_key("victim") {
                        if let Some(v) = carry.victim {
                            obj.insert("victim".to_string(), json!(v));
                        }
                    }
                    if !obj.contains_key("weapon") {
                        if let Some(w) = carry.weapon {
                            obj.insert("weapon".to_string(), json!(w));
                        }
                    }
                    if !obj.contains_key("headshot") {
                        if let Some(hs) = carry.headshot {
                            obj.insert("headshot".to_string(), json!(hs));
                        }
                    }
                    if !obj.contains_key("verified_clutch") {
                        if let Some(vc) = carry.verified_clutch {
                            obj.insert("verified_clutch".to_string(), json!(vc));
                        }
                    }
                }
                true
            }
            CrossSourceVerdict::DropDuplicate => {
                if crate::recorder::engine::diag::should_emit_diag() {
                    crate::recorder::engine::diag::log_event_suppression_from(
                        game,
                        kind,
                        source,
                        "cross_source_dedup",
                        &crate::tracker::current_live_phase(),
                        &format!("source_group={src_group}"),
                        caller,
                    );
                }
                false
            }
        }
    }
}

pub(crate) struct Bus {
    tx: broadcast::Sender<Event>,
    state: Mutex<BusState>,
}

impl Bus {
    fn new(capacity: usize) -> Self {
        let (tx, _) = broadcast::channel(capacity.max(16));
        Self {
            tx,
            state: Mutex::new(BusState {
                seq: 0,
                dedup: DedupWindow::new(DEDUP_WINDOW_SIZE),
                live_pids: HashMap::new(),
            }),
        }
    }
}

#[derive(Clone)]
pub struct EventSink {
    bus: Arc<Bus>,
    game: Arc<str>,
    source: Arc<str>,
}

impl EventSink {
    pub fn game(&self) -> &str {
        self.game.as_ref()
    }

    #[track_caller]
    pub fn emit(&self, kind: impl Into<String>, game_time: Option<f64>, data: Value) {
        self.emit_detailed_with_pid_from(
            kind,
            game_time,
            Confidence::Confirmed,
            None,
            data,
            None,
            std::panic::Location::caller(),
        );
    }

    #[track_caller]
    pub fn emit_with_pid(
        &self,
        kind: impl Into<String>,
        pid: Option<u32>,
        game_time: Option<f64>,
        data: Value,
    ) {
        self.emit_detailed_with_pid_from(
            kind,
            game_time,
            Confidence::Confirmed,
            None,
            data,
            pid,
            std::panic::Location::caller(),
        );
    }

    #[track_caller]
    pub fn emit_inferred(&self, kind: impl Into<String>, game_time: Option<f64>, data: Value) {
        self.emit_detailed_with_pid_from(
            kind,
            game_time,
            Confidence::Inferred,
            None,
            data,
            None,
            std::panic::Location::caller(),
        );
    }

    #[track_caller]
    pub fn emit_detailed(
        &self,
        kind: impl Into<String>,
        game_time: Option<f64>,
        confidence: Confidence,
        dedup_key: Option<String>,
        data: Value,
    ) {
        self.emit_detailed_with_pid_from(
            kind,
            game_time,
            confidence,
            dedup_key,
            data,
            None,
            std::panic::Location::caller(),
        );
    }

    #[track_caller]
    pub fn emit_detailed_with_pid(
        &self,
        kind: impl Into<String>,
        game_time: Option<f64>,
        confidence: Confidence,
        dedup_key: Option<String>,
        data: Value,
        pid: Option<u32>,
    ) {
        self.emit_detailed_with_pid_from(
            kind,
            game_time,
            confidence,
            dedup_key,
            data,
            pid,
            std::panic::Location::caller(),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_detailed_with_pid_from(
        &self,
        kind: impl Into<String>,
        game_time: Option<f64>,
        confidence: Confidence,
        dedup_key: Option<String>,
        mut data: Value,
        pid: Option<u32>,
        caller: &'static std::panic::Location<'static>,
    ) {
        let is_hud_pixel = data
            .get("via")
            .and_then(Value::as_str)
            .map(|v| v.starts_with("hud_") || v.starts_with("nv12_hud"))
            .unwrap_or(false)
            || self.source.as_ref() == "valorant_hud"
            || self.source.as_ref().ends_with("_hud");

        let kind_str = kind.into();
        let effective_confidence = if is_hud_pixel {
            if !is_experimental_hud_pixel_enabled() {
                if crate::recorder::engine::diag::should_emit_diag() {
                    crate::recorder::engine::diag::log_event_suppression_from(
                        &self.game,
                        &kind_str,
                        &self.source,
                        "hud_suppressed",
                        &crate::tracker::current_live_phase(),
                        "detail=experimental_hud_pixel_disabled",
                        caller,
                    );
                }
                return;
            }
            Confidence::Inferred
        } else {
            confidence
        };

        let event_at_ms = data
            .get("at_ms")
            .and_then(Value::as_u64)
            .filter(|&ms| ms > 0)
            .unwrap_or_else(now_ms);

        let mut state = match self.bus.state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if !state.should_emit_after_dedup_from(
            &self.game,
            &kind_str,
            &self.source,
            is_hud_pixel,
            effective_confidence,
            dedup_key.as_deref(),
            event_at_ms,
            &mut data,
            caller,
        ) {
            return;
        }
        let resolved_pid = pid.or_else(|| state.live_pids.get(&self.game).copied());
        let seq = state.seq;
        state.seq = state.seq.wrapping_add(1);
        let conf_str = match effective_confidence {
            Confidence::Confirmed => "confirmed",
            Confidence::Inferred => "inferred",
            Confidence::Unavailable => "unavailable",
        };
        crate::dev_probe::record_bus_event(
            seq,
            &self.game,
            &self.source,
            &kind_str,
            conf_str,
            resolved_pid,
            &data,
            caller,
        );
        let _ = self.bus.tx.send(Event {
            seq,
            dedup_key,
            at_ms: event_at_ms,
            game: self.game.clone(),
            source: self.source.clone(),
            kind: kind_str,
            game_time,
            confidence: effective_confidence,
            data,
            pid: resolved_pid,
        });
    }

    #[track_caller]
    pub fn emit_typed(
        &self,
        kind: impl Into<String>,
        game_time: Option<f64>,
        confidence: Confidence,
        dedup_key: Option<String>,
        payload: TypedEventPayload,
    ) {
        let caller = std::panic::Location::caller();
        let mut data = payload.to_json_value();
        let kind_str = kind.into();
        let event_at_ms = payload.at_ms().unwrap_or_else(now_ms);
        let is_hud_pixel = data
            .get("via")
            .and_then(Value::as_str)
            .map(|v| v.starts_with("hud_") || v.starts_with("nv12_hud"))
            .unwrap_or(false)
            || self.source.as_ref() == "valorant_hud"
            || self.source.as_ref().ends_with("_hud");
        let mut state = match self.bus.state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if !state.should_emit_after_dedup_from(
            &self.game,
            &kind_str,
            &self.source,
            is_hud_pixel,
            confidence,
            dedup_key.as_deref(),
            event_at_ms,
            &mut data,
            caller,
        ) {
            return;
        }
        let resolved_pid = state.live_pids.get(&self.game).copied();
        let seq = state.seq;
        state.seq = state.seq.wrapping_add(1);
        let conf_str = match confidence {
            Confidence::Confirmed => "confirmed",
            Confidence::Inferred => "inferred",
            Confidence::Unavailable => "unavailable",
        };
        crate::dev_probe::record_bus_event(
            seq,
            &self.game,
            &self.source,
            &kind_str,
            conf_str,
            resolved_pid,
            &data,
            caller,
        );
        let _ = self.bus.tx.send(Event {
            seq,
            dedup_key,
            at_ms: event_at_ms,
            game: self.game.clone(),
            source: self.source.clone(),
            kind: kind_str,
            game_time,
            confidence,
            data,
            pid: resolved_pid,
        });
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn active_pid(&self) -> Option<u32> {
        self.bus
            .state
            .lock()
            .ok()
            .and_then(|st| st.live_pids.get(&self.game).copied())
    }
}

pub use crate::core::error::SourceError;

#[async_trait]
pub trait EventSource: Send + Sync + 'static {
    fn name(&self) -> &str;
    fn is_supported(&self) -> bool {
        true
    }
    async fn run(&self, sink: EventSink, cancel: CancellationToken) -> Result<(), SourceError>;
}

#[derive(Clone)]
pub struct Registration {
    game: Arc<str>,
    processes: Vec<String>,
    source: Arc<dyn EventSource>,
}

impl Registration {
    pub fn new(game: impl Into<Arc<str>>, source: impl EventSource) -> Self {
        Self {
            game: game.into(),
            processes: Vec::new(),
            source: Arc::new(source),
        }
    }

    pub fn when_running<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.processes = names
            .into_iter()
            .map(|n| n.as_ref().to_lowercase())
            .collect();
        self
    }

    pub fn game(&self) -> &str {
        &self.game
    }

    pub fn processes(&self) -> &[String] {
        &self.processes
    }

    pub fn source_name(&self) -> &str {
        self.source.name()
    }

    pub fn is_supported(&self) -> bool {
        self.source.is_supported()
    }
}

pub(crate) struct Slot {
    pub(crate) reg: Registration,
    pub(crate) task: Option<(CancellationToken, JoinHandle<()>)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ProcessScanSnapshot {
    pub procs: HashMap<String, u32>,
    pub windowed_pids: std::collections::HashSet<u32>,
}

pub(crate) fn select_preferred_target_pid<S: AsRef<str>>(
    process_names: &[S],
    procs: &HashMap<String, u32>,
    windowed_pids: &std::collections::HashSet<u32>,
) -> Option<u32> {
    let mut best: Option<((bool, bool, bool, std::cmp::Reverse<usize>), u32)> = None;
    for (idx, name_ref) in process_names.iter().enumerate() {
        let name = name_ref.as_ref();
        let Some(&pid) = procs.get(name) else {
            continue;
        };
        let direct_win = windowed_pids.contains(&pid);
        let not_launcher = !crate::games::definitions::is_launcher_or_helper_executable(name);
        let is_shipping = crate::games::definitions::is_shipping_game_executable(name);
        let score = (direct_win, not_launcher, is_shipping, std::cmp::Reverse(idx));
        if best.as_ref().is_none_or(|(b_score, _)| score > *b_score) {
            best = Some((score, pid));
        }
    }
    best.map(|(_, pid)| pid)
}

pub struct EventReader {
    pub(crate) bus: Arc<Bus>,
    registrations: Vec<Registration>,
    scan_interval: Duration,
}

impl EventReader {
    pub fn new(capacity: usize) -> Self {
        Self {
            bus: Arc::new(Bus::new(capacity)),
            registrations: Vec::new(),
            scan_interval: Duration::from_millis(2500),
        }
    }

    pub fn scan_interval(&mut self, every: Duration) -> &mut Self {
        self.scan_interval = every.max(Duration::from_millis(250));
        self
    }

    pub fn register(&mut self, registration: Registration) -> &mut Self {
        self.registrations.push(registration);
        self
    }

    pub fn registrations(&self) -> &[Registration] {
        &self.registrations
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.bus.tx.subscribe()
    }

    pub fn sink(&self, game: impl Into<Arc<str>>, source: impl Into<Arc<str>>) -> EventSink {
        EventSink {
            bus: self.bus.clone(),
            game: game.into(),
            source: source.into(),
        }
    }

    pub fn spawn(self, cancel: CancellationToken) -> JoinHandle<()> {
        tokio::spawn(self.run(cancel))
    }

    async fn run(self, cancel: CancellationToken) {
        let Self {
            bus,
            registrations,
            scan_interval,
        } = self;

        let mut watched_names = std::collections::HashSet::new();
        for reg in &registrations {
            for proc_name in &reg.processes {
                let lower = proc_name.trim().to_lowercase();
                if !lower.is_empty() {
                    if let Some(stripped) = lower.strip_suffix(".exe") {
                        watched_names.insert(stripped.to_string());
                    } else {
                        watched_names.insert(format!("{lower}.exe"));
                    }
                    watched_names.insert(lower);
                }
            }
        }

        let gated = !watched_names.is_empty();
        let mut watcher_rx: Option<watch::Receiver<ProcessScanSnapshot>> = None;
        let mut watcher_handle: Option<std::thread::JoinHandle<()>> = None;

        if gated {
            match spawn_process_watcher(scan_interval, watched_names, cancel.clone()) {
                Ok((rx, handle)) => {
                    watcher_rx = Some(rx);
                    watcher_handle = Some(handle);
                }
                Err(e) => {
                    EventSink {
                        bus: bus.clone(),
                        game: Arc::from("system"),
                        source: Arc::from("reader"),
                    }
                    .emit(
                        "reader.error",
                        None,
                        json!({ "message": format!("failed to spawn process watcher: {e}") }),
                    );
                }
            }
        }

        let mut slots: Vec<Slot> = registrations
            .into_iter()
            .map(|reg| Slot { reg, task: None })
            .collect();
        let mut live: std::collections::HashSet<Arc<str>> = std::collections::HashSet::new();

        {
            let init_snap = snapshot(&watcher_rx);
            reconcile_snapshot(&bus, &mut slots, &init_snap.procs, &init_snap.windowed_pids, &mut live, &cancel).await;
        }

        loop {
            let alive = tokio::select! {
                _ = cancel.cancelled() => break,
                ok = changed(&mut watcher_rx) => ok,
            };
            if !alive {
                watcher_rx = None;
            }
            let cur_snap = snapshot(&watcher_rx);
            reconcile_snapshot(&bus, &mut slots, &cur_snap.procs, &cur_snap.windowed_pids, &mut live, &cancel).await;
        }

        for slot in &slots {
            if let Some((token, _)) = &slot.task {
                token.cancel();
            }
        }
        for slot in slots {
            if let Some((_, mut handle)) = slot.task {
                if timeout(SHUTDOWN_GRACE, &mut handle).await.is_err() {
                    handle.abort();
                }
            }
        }
        drop(watcher_handle);
    }
}

async fn changed(rx: &mut Option<watch::Receiver<ProcessScanSnapshot>>) -> bool {
    match rx {
        Some(r) => r.changed().await.is_ok(),
        None => std::future::pending().await,
    }
}

fn snapshot(rx: &Option<watch::Receiver<ProcessScanSnapshot>>) -> ProcessScanSnapshot {
    rx.as_ref().map(|r| r.borrow().clone()).unwrap_or_default()
}

pub(crate) async fn reconcile(
    bus: &Arc<Bus>,
    slots: &mut [Slot],
    procs: &HashMap<String, u32>,
    live: &mut std::collections::HashSet<Arc<str>>,
    parent: &CancellationToken,
) {
    let empty_windowed = std::collections::HashSet::new();
    reconcile_snapshot(bus, slots, procs, &empty_windowed, live, parent).await;
}

pub(crate) async fn reconcile_snapshot(
    bus: &Arc<Bus>,
    slots: &mut [Slot],
    procs: &HashMap<String, u32>,
    windowed_pids: &std::collections::HashSet<u32>,
    live: &mut std::collections::HashSet<Arc<str>>,
    parent: &CancellationToken,
) {
    let mut active_games: std::collections::HashSet<Arc<str>> = std::collections::HashSet::new();
    let mut game_pids: HashMap<Arc<str>, u32> = HashMap::new();
    for slot in slots.iter_mut() {
        let gated = !slot.reg.processes.is_empty();
        let target_pid = select_preferred_target_pid(&slot.reg.processes, procs, windowed_pids);
        let active = !gated || target_pid.is_some();
        if gated && active {
            active_games.insert(slot.reg.game.clone());
            if let Some(pid) = target_pid {
                game_pids.insert(slot.reg.game.clone(), pid);
            }
        }

        if let Some((_, ref handle)) = slot.task {
            if handle.is_finished() {
                if let Some((_, finished_handle)) = slot.task.take() {
                    let _ = finished_handle.await;
                }
            }
        }

        match (active, slot.task.is_some()) {
            (true, false) => {
                let token = parent.child_token();
                let sink = EventSink {
                    bus: bus.clone(),
                    game: slot.reg.game.clone(),
                    source: Arc::from(slot.reg.source.name()),
                };
                let handle = tokio::spawn(supervise(slot.reg.source.clone(), sink, token.clone()));
                slot.task = Some((token, handle));
            }
            (false, true) => {
                if let Some((token, mut handle)) = slot.task.take() {
                    token.cancel();
                    if timeout(SHUTDOWN_GRACE, &mut handle).await.is_err() {
                        handle.abort();
                        let _ = handle.await;
                    }
                }
            }
            _ => {}
        }
    }

    let fg_pid = foreground_pid_windows();
    let mut started: Vec<Arc<str>> = active_games.difference(live).cloned().collect();
    started.sort_by_key(|g| {
        let is_fg = fg_pid.is_some() && game_pids.get(g).copied() == fg_pid;
        (is_fg, g.to_string())
    });
    let stopped: Vec<Arc<str>> = live.difference(&active_games).cloned().collect();
    let continuing: Vec<Arc<str>> = active_games.intersection(live).cloned().collect();

    for game in started {
        let pid = game_pids.get(&game).copied();
        if let Some(p) = pid {
            if let Ok(mut st) = bus.state.lock() {
                st.live_pids.insert(game.clone(), p);
            }
        }
        let data = if let Some(p) = pid {
            json!({ "pid": p })
        } else {
            Value::Null
        };
        EventSink {
            bus: bus.clone(),
            game,
            source: Arc::from("reader"),
        }
        .emit_with_pid("game.started", pid, None, data);
    }

    for game in continuing {
        if let Some(&new_pid) = game_pids.get(&game) {
            let changed_pid = match bus.state.lock() {
                Ok(mut st) => {
                    let prev = st.live_pids.insert(game.clone(), new_pid);
                    prev != Some(new_pid)
                }
                Err(_) => false,
            };
            if changed_pid {
                EventSink {
                    bus: bus.clone(),
                    game,
                    source: Arc::from("reader"),
                }
                .emit_with_pid(
                    "game.pid_updated",
                    Some(new_pid),
                    None,
                    json!({ "pid": new_pid }),
                );
            }
        }
    }

    for game in stopped {
        if let Ok(mut st) = bus.state.lock() {
            st.live_pids.remove(&game);
        }
        EventSink {
            bus: bus.clone(),
            game,
            source: Arc::from("reader"),
        }
        .emit("game.stopped", None, Value::Null);
    }
    *live = active_games;
}

async fn supervise(source: Arc<dyn EventSource>, sink: EventSink, cancel: CancellationToken) {
    let mut delay = BACKOFF_MIN;
    loop {
        if cancel.is_cancelled() {
            return;
        }
        let started = Instant::now();
        let outcome = {
            let run = source.run(sink.clone(), cancel.clone());
            tokio::pin!(run);
            tokio::select! {
                r = &mut run => r,
                _ = cancel.cancelled() => {
                    let _ = timeout(SHUTDOWN_GRACE, &mut run).await;
                    return;
                }
            }
        };
        if cancel.is_cancelled() {
            return;
        }
        match outcome {
            Ok(()) => {
                if !source.is_supported() {
                    return;
                }
                sink.emit(
                    "source.stopped_unexpectedly",
                    None,
                    json!({ "restarting": true }),
                );
            }
            Err(SourceError::Unsupported(reason)) => {
                sink.emit_detailed(
                    "source.unsupported",
                    None,
                    Confidence::Unavailable,
                    Some("unsupported_notice".into()),
                    json!({ "reason": reason }),
                );
                cancel.cancelled().await;
                return;
            }
            Err(e) => {
                sink.emit("source.error", None, json!({ "message": e.to_string() }));
            }
        }
        if started.elapsed() > BACKOFF_RESET_AFTER {
            delay = BACKOFF_MIN;
        }
        if !pause(&cancel, delay).await {
            return;
        }
        delay = (delay * 2).min(BACKOFF_MAX);
    }
}

pub(crate) async fn pause(cancel: &CancellationToken, d: Duration) -> bool {
    tokio::select! {
        _ = cancel.cancelled() => false,
        _ = sleep(d) => true,
    }
}

pub struct CompiledGameMatcher {
    exe_to_game: HashMap<String, String>,
    title_rules: Vec<(String, String)>,
}

impl CompiledGameMatcher {
    pub fn compile(exe_entries: &[(&str, &str)], title_entries: &[(&str, &str)]) -> Self {
        let mut exe_to_game = HashMap::with_capacity(exe_entries.len());
        for &(exe, game) in exe_entries {
            exe_to_game.insert(exe.trim().to_ascii_lowercase(), game.to_string());
        }
        let title_rules = title_entries
            .iter()
            .map(|&(pat, game)| (pat.trim().to_ascii_lowercase(), game.to_string()))
            .collect();
        Self {
            exe_to_game,
            title_rules,
        }
    }

    pub fn match_exe(&self, exe_name: &str) -> Option<&str> {
        self.exe_to_game
            .get(&exe_name.trim().to_ascii_lowercase())
            .map(String::as_str)
    }

    pub fn match_title(&self, window_title: &str) -> Option<&str> {
        let low = window_title.to_ascii_lowercase();
        self.title_rules
            .iter()
            .find(|(pat, _)| !pat.is_empty() && low.contains(pat))
            .map(|(_, g)| g.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedProcessIdentity {
    pub exe_name: String,
    pub creation_time_100ns: u64,
    pub partial: bool,
}

#[derive(Default)]
pub struct PidExeCache {
    entries: HashMap<u32, CachedProcessIdentity>,
}

impl PidExeCache {
    pub fn get(&self, pid: u32, creation_time_100ns: u64) -> Option<&CachedProcessIdentity> {
        self.entries
            .get(&pid)
            .filter(|e| e.creation_time_100ns == creation_time_100ns)
    }

    pub fn insert(&mut self, pid: u32, identity: CachedProcessIdentity) {
        self.entries.insert(pid, identity);
    }

    pub fn invalidate(&mut self, pid: u32) {
        self.entries.remove(&pid);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForegroundDebounceState {
    debounce_ms: u64,
    active_game: Option<String>,
    pending_game: Option<String>,
    pending_since_ms: u64,
}

impl ForegroundDebounceState {
    pub fn new(debounce_ms: u64) -> Self {
        Self {
            debounce_ms,
            active_game: None,
            pending_game: None,
            pending_since_ms: 0,
        }
    }

    pub fn on_foreground(&mut self, game: Option<String>, now_ms: u64) -> Option<String> {
        if game == self.active_game {
            self.pending_game = None;
            return None;
        }
        if game.is_none() {
            self.pending_game = None;
            return None;
        }
        if self.pending_game != game {
            self.pending_game = game;
            self.pending_since_ms = now_ms;
            return None;
        }
        if now_ms.saturating_sub(self.pending_since_ms) >= self.debounce_ms {
            self.active_game = self.pending_game.take();
            return self.active_game.clone();
        }
        None
    }

    pub fn on_tracked_process_exited(&mut self, game: &str) -> bool {
        if self.active_game.as_deref() == Some(game) {
            self.active_game = None;
            true
        } else {
            false
        }
    }

    pub fn active_game(&self) -> Option<&str> {
        self.active_game.as_deref()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReconcilePolicy {
    pub hook_installed: bool,
    pub has_active_session: bool,
}

impl ReconcilePolicy {
    pub fn poll_interval(&self) -> Duration {
        if !self.hook_installed {
            Duration::from_secs(2)
        } else if self.has_active_session {
            Duration::from_secs(1)
        } else {
            Duration::from_secs(5)
        }
    }
}

fn spawn_process_watcher(
    every: Duration,
    watched_names: std::collections::HashSet<String>,
    cancel: CancellationToken,
) -> io::Result<(
    watch::Receiver<ProcessScanSnapshot>,
    std::thread::JoinHandle<()>,
)> {
    let mut system = System::new();
    let (tx, rx) = watch::channel(scan_with_windowed(&mut system, &watched_names));
    let signal = Arc::new((Mutex::new(false), Condvar::new()));
    let signal_clone = signal.clone();
    let cancel_for_signal = cancel.clone();

    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            cancel_for_signal.cancelled().await;
            let (lock, cvar) = &*signal_clone;
            if let Ok(mut stopped) = lock.lock() {
                *stopped = true;
                cvar.notify_all();
            }
        });
    }

    let handle = std::thread::Builder::new()
        .name("skirrmish-process-scan".into())
        .spawn(move || {
            crate::recorder::priority::set_low_priority();
            let (lock, cvar) = &*signal;
            while !cancel.is_cancelled() && !tx.is_closed() {
                if let Ok(guard) = lock.lock() {
                    if *guard || cancel.is_cancelled() {
                        break;
                    }
                    let policy = ReconcilePolicy {
                        hook_installed: true,
                        has_active_session: !tx.borrow().procs.is_empty(),
                    };
                    let wait_dur = every.max(policy.poll_interval());
                    let _ = cvar.wait_timeout_while(guard, wait_dur, |stopped| {
                        !*stopped && !cancel.is_cancelled()
                    });
                } else {
                    break;
                }
                if cancel.is_cancelled() || tx.is_closed() {
                    break;
                }
                let found = scan_with_windowed(&mut system, &watched_names);
                tx.send_if_modified(|cur| {
                    if *cur == found {
                        false
                    } else {
                        *cur = found;
                        true
                    }
                });
            }
        })?;
    Ok((rx, handle))
}

#[cfg(windows)]
#[repr(C)]
struct ToolhelpProcEntry32W {
    dw_size: u32,
    cnt_usage: u32,
    th32_process_id: u32,
    th32_default_heap_id: usize,
    th32_module_id: u32,
    cnt_threads: u32,
    th32_parent_process_id: u32,
    pc_pri_class_base: i32,
    dw_flags: u32,
    sz_exe_file: [u16; 260],
}

#[cfg(windows)]
fn query_process_name_toolhelp32(pid: u32) -> Option<String> {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    #[link(name = "kernel32")]
    extern "system" {
        fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> isize;
        fn Process32FirstW(h_snapshot: isize, lppe: *mut ToolhelpProcEntry32W) -> i32;
        fn Process32NextW(h_snapshot: isize, lppe: *mut ToolhelpProcEntry32W) -> i32;
    }
    unsafe {
        let snap = CreateToolhelp32Snapshot(0x00000002, 0);
        if snap == -1 || snap == 0 {
            return None;
        }
        let mut entry: ToolhelpProcEntry32W = std::mem::zeroed();
        entry.dw_size = std::mem::size_of::<ToolhelpProcEntry32W>() as u32;
        let mut found = None;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                if entry.th32_process_id == pid {
                    let end = entry
                        .sz_exe_file
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(entry.sz_exe_file.len());
                    let name = String::from_utf16_lossy(&entry.sz_exe_file[..end]);
                    if !name.is_empty() {
                        found = Some(name);
                    }
                    break;
                }
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        let _ = CloseHandle(HANDLE(snap as *mut std::ffi::c_void));
        found
    }
}

#[cfg(windows)]
fn any_process_matching_toolhelp32(watched: &std::collections::HashSet<String>) -> bool {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    #[link(name = "kernel32")]
    extern "system" {
        fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> isize;
        fn Process32FirstW(h_snapshot: isize, lppe: *mut ToolhelpProcEntry32W) -> i32;
        fn Process32NextW(h_snapshot: isize, lppe: *mut ToolhelpProcEntry32W) -> i32;
    }
    unsafe {
        let snap = CreateToolhelp32Snapshot(0x00000002, 0);
        if snap == -1 || snap == 0 {
            return false;
        }
        let mut entry: ToolhelpProcEntry32W = std::mem::zeroed();
        entry.dw_size = std::mem::size_of::<ToolhelpProcEntry32W>() as u32;
        let mut matched = false;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                let end = entry
                    .sz_exe_file
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.sz_exe_file.len());
                let name = String::from_utf16_lossy(&entry.sz_exe_file[..end]).to_lowercase();
                if !name.is_empty() {
                    let stem = name.strip_suffix(".exe").unwrap_or(&name);
                    if watched.contains(&name) || watched.contains(stem) {
                        matched = true;
                        break;
                    }
                }
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        let _ = CloseHandle(HANDLE(snap as *mut std::ffi::c_void));
        matched
    }
}

#[cfg(windows)]
fn query_process_name_windows(pid: u32) -> Option<String> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::core::PWSTR;

    unsafe {
        if let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            let mut buf = [0u16; 1024];
            let mut size = buf.len() as u32;
            let res = QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_FORMAT(0),
                PWSTR(buf.as_mut_ptr()),
                &mut size,
            );
            let _ = CloseHandle(handle);
            if res.is_ok() && size > 0 {
                let path_str = String::from_utf16_lossy(&buf[..size as usize]);
                if let Some(name) = std::path::Path::new(&path_str).file_name().and_then(|f| f.to_str()) {
                    return Some(name.to_string());
                }
            }
        }
    }
    query_process_name_toolhelp32(pid)
}

#[cfg(windows)]
fn foreground_pid_windows() -> Option<u32> {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid != 0 {
            Some(pid)
        } else {
            None
        }
    }
}

#[cfg(not(windows))]
fn foreground_pid_windows() -> Option<u32> {
    None
}

#[cfg(windows)]
fn windowed_pids_windows() -> std::collections::HashSet<u32> {
    use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClientRect, GetWindowLongW, GetWindowThreadProcessId, IsIconic,
        IsWindowVisible, GWL_EXSTYLE, WS_EX_TOOLWINDOW,
    };

    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let set = unsafe { &mut *(lparam.0 as *mut std::collections::HashSet<u32>) };
        unsafe {
            if IsWindowVisible(hwnd).as_bool() {
                let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
                if (ex_style & WS_EX_TOOLWINDOW.0) == 0 {
                    let is_minimized = IsIconic(hwnd).as_bool();
                    let mut rect = RECT::default();
                    let size_ok = GetClientRect(hwnd, &mut rect).is_ok()
                        && (rect.right - rect.left) >= 640
                        && (rect.bottom - rect.top) >= 480;
                    if is_minimized || size_ok {
                        let mut pid = 0u32;
                        GetWindowThreadProcessId(hwnd, Some(&mut pid));
                        if pid != 0 {
                            set.insert(pid);
                        }
                    }
                }
            }
        }
        BOOL(1)
    }

    let mut set = std::collections::HashSet::new();
    unsafe {
        let _ = EnumWindows(Some(enum_cb), LPARAM(&mut set as *mut _ as isize));
    }
    set
}

#[cfg(not(windows))]
fn windowed_pids_windows() -> std::collections::HashSet<u32> {
    std::collections::HashSet::new()
}

fn extract_proton_or_wine_exe(proc_entry: &sysinfo::Process) -> Option<String> {
    for arg in proc_entry.cmd() {
        let lower = arg.to_lowercase();
        if lower.ends_with(".exe") {
            let normalized = arg.replace('\\', "/");
            if let Some(fname) = std::path::Path::new(&normalized)
                .file_name()
                .and_then(|s| s.to_str())
            {
                let f_low = fname.to_lowercase();
                if !matches!(
                    f_low.as_str(),
                    "wineboot.exe"
                        | "wineserver.exe"
                        | "services.exe"
                        | "plugplay.exe"
                        | "svchost.exe"
                        | "rpcss.exe"
                        | "conhost.exe"
                        | "tabtip.exe"
                        | "explorer.exe"
                        | "steam.exe"
                ) {
                    return Some(f_low);
                }
            }
        }
    }
    None
}

#[cfg(windows)]
fn enumerate_processes_toolhelp32() -> Vec<(String, u32, u32)> {
    #[repr(C)]
    struct ProcessEntry32W {
        dw_size: u32,
        cnt_usage: u32,
        th32_process_id: u32,
        th32_default_heap_id: usize,
        th32_module_id: u32,
        cnt_threads: u32,
        th32_parent_process_id: u32,
        pc_pri_class_base: i32,
        dw_flags: u32,
        sz_exe_file: [u16; 260],
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> isize;
        fn Process32FirstW(h_snapshot: isize, lppe: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(h_snapshot: isize, lppe: *mut ProcessEntry32W) -> i32;
    }
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    let mut out = Vec::with_capacity(256);
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == 0 || snap == -1 {
            return out;
        }
        let mut pe = std::mem::zeroed::<ProcessEntry32W>();
        pe.dw_size = std::mem::size_of::<ProcessEntry32W>() as u32;
        if Process32FirstW(snap, &mut pe) != 0 {
            loop {
                let nul = pe
                    .sz_exe_file
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(pe.sz_exe_file.len());
                if nul > 0 && pe.th32_process_id != 0 {
                    let name = String::from_utf16_lossy(&pe.sz_exe_file[..nul]).to_lowercase();
                    out.push((name, pe.th32_process_id, pe.th32_parent_process_id));
                }
                if Process32NextW(snap, &mut pe) == 0 {
                    break;
                }
            }
        }
        let _ = CloseHandle(HANDLE(snap as *mut std::ffi::c_void));
    }
    out
}

fn scan(
    system: &mut System,
    watched_names: &std::collections::HashSet<String>,
) -> HashMap<String, u32> {
    scan_with_windowed(system, watched_names).procs
}

fn scan_with_windowed(
    system: &mut System,
    watched_names: &std::collections::HashSet<String>,
) -> ProcessScanSnapshot {
    let mut matched_candidates: Vec<(String, u32)> = Vec::new();
    let mut parent_of: HashMap<u32, u32> = HashMap::new();
    let mut seen_pids: std::collections::HashSet<u32> = std::collections::HashSet::new();
    let filter_active = !watched_names.is_empty();

    let matches_watch = |resolved: &str| -> bool {
        if !filter_active {
            return true;
        }
        let with_exe = if resolved.ends_with(".exe") {
            resolved.to_string()
        } else {
            format!("{resolved}.exe")
        };
        let without_exe = resolved.strip_suffix(".exe").unwrap_or(resolved);
        watched_names.contains(&with_exe)
            || watched_names.contains(without_exe)
            || watched_names.contains(resolved)
    };

    #[cfg(windows)]
    {
        for (exe_lower, pid_u32, ppid_u32) in enumerate_processes_toolhelp32() {
            parent_of.insert(pid_u32, ppid_u32);
            seen_pids.insert(pid_u32);
            if !exe_lower.is_empty() && matches_watch(&exe_lower) {
                matched_candidates.push((exe_lower, pid_u32));
            }
        }
    }

    if cfg!(not(windows)) || seen_pids.is_empty() {
        system.refresh_processes_specifics(
            ProcessRefreshKind::new()
                .with_exe(UpdateKind::OnlyIfNotSet)
                .with_cmd(UpdateKind::OnlyIfNotSet),
        );

        for (&pid, p) in system.processes() {
            let pid_u32 = pid.as_u32();
            if let Some(ppid) = p.parent() {
                parent_of.entry(pid_u32).or_insert(ppid.as_u32());
            }
            if seen_pids.contains(&pid_u32) {
                continue;
            }
            let raw_name = p.name().to_lowercase();
            let mut candidate_name = p
                .exe()
                .and_then(|e| e.file_name())
                .and_then(|f| f.to_str())
                .map(|s| s.to_lowercase());

            if candidate_name.is_none()
                && (raw_name.is_empty() || !filter_active || watched_names.contains(&raw_name))
            {
                #[cfg(windows)]
                {
                    candidate_name = query_process_name_windows(pid_u32).map(|s| s.to_lowercase());
                }
            }

            let mut resolved = candidate_name.unwrap_or_else(|| raw_name.clone());
            if matches!(
                resolved.as_str(),
                "wine64-preloader"
                    | "wine-preloader"
                    | "wine"
                    | "wine64"
                    | "reaper"
                    | "pressure-vessel-adverb"
                    | "proton"
            ) {
                if let Some(wine_exe) = extract_proton_or_wine_exe(p) {
                    resolved = wine_exe;
                }
            }

            if resolved.is_empty() || !matches_watch(&resolved) {
                continue;
            }
            matched_candidates.push((resolved, pid_u32));
        }
    }

    if matched_candidates.is_empty() {
        return ProcessScanSnapshot::default();
    }

    let windowed = windowed_pids_windows();
    let enforce_windowed = cfg!(windows) && !windowed.is_empty();
    let mut windowed_tree: std::collections::HashSet<u32> = windowed.clone();
    if enforce_windowed {
        for &wpid in &windowed {
            let mut cur = wpid;
            for _ in 0..4 {
                if let Some(&ppid) = parent_of.get(&cur) {
                    if ppid == 0 || ppid == cur {
                        break;
                    }
                    windowed_tree.insert(ppid);
                    cur = ppid;
                } else {
                    break;
                }
            }
        }
    }

    let mut procs = HashMap::with_capacity(matched_candidates.len() * 2);
    let mut matched_windowed = std::collections::HashSet::new();

    for (lower, pid_u32) in matched_candidates {
        let direct_win = windowed.contains(&pid_u32);
        let tree_win = direct_win
            || windowed_tree.contains(&pid_u32)
            || parent_of
                .get(&pid_u32)
                .map(|pp| *pp != 0 && windowed_tree.contains(pp))
                .unwrap_or(false);
        if enforce_windowed && !tree_win {
            continue;
        }
        if direct_win {
            matched_windowed.insert(pid_u32);
        }
        let mut insert_key = |k: String| match procs.get(&k).copied() {
            Some(existing_pid) if windowed.contains(&existing_pid) && !direct_win => {}
            _ => {
                procs.insert(k, pid_u32);
            }
        };

        if let Some(stripped) = lower.strip_suffix(".exe") {
            insert_key(stripped.to_string());
        } else {
            insert_key(format!("{lower}.exe"));
        }
        insert_key(lower);
    }

    ProcessScanSnapshot {
        procs,
        windowed_pids: matched_windowed,
    }
}

pub fn expected_executables_for_game(game: &str) -> &'static [&'static str] {
    crate::games::definitions::descriptor_for_game(game)
        .map(|d| d.executables)
        .unwrap_or(&[])
}

pub fn is_pid_alive_os(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(windows)]
    unsafe {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
        #[link(name = "kernel32")]
        extern "system" {
            fn GetExitCodeProcess(hprocess: *mut std::ffi::c_void, lpexitcode: *mut u32) -> i32;
        }
        if let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            let mut exit_code: u32 = 0;
            let ok = GetExitCodeProcess(handle.0, &mut exit_code) != 0;
            let _ = CloseHandle(handle);
            return ok && exit_code == 259;
        }
        query_process_name_toolhelp32(pid).is_some()
    }
    #[cfg(not(windows))]
    {
        std::path::Path::new(&format!("/proc/{pid}")).exists()
    }
}

pub fn is_game_process_alive(game: &str, pid: Option<u32>) -> bool {
    if let Some(p) = pid {
        if p > 0 {
            return is_pid_alive_os(p);
        }
    }
    let exes = expected_executables_for_game(game);
    if exes.is_empty() {
        return false;
    }
    let mut watched = std::collections::HashSet::new();
    for &e in exes {
        watched.insert(e.to_lowercase());
        if let Some(s) = e.strip_suffix(".exe") {
            watched.insert(s.to_lowercase());
        }
    }
    #[cfg(windows)]
    {
        any_process_matching_toolhelp32(&watched)
    }
    #[cfg(not(windows))]
    {
        let mut sys = System::new();
        let found = scan(&mut sys, &watched);
        !found.is_empty()
    }
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
#[cfg(test)]
mod event_driven_detection_tests {
    use super::*;

    #[test]
    fn test_compiled_game_matcher_o1_exe_and_title_fallback() {
        let matcher = CompiledGameMatcher::compile(
            &[("VALORANT-Win64-Shipping.exe", "valorant"), ("cs2.exe", "cs2")],
            &[("counter-strike 2", "cs2")],
        );
        assert_eq!(matcher.match_exe("valorant-win64-shipping.exe"), Some("valorant"));
        assert_eq!(matcher.match_exe("CS2.EXE"), Some("cs2"));
        assert_eq!(matcher.match_exe("notepad.exe"), None);
        assert_eq!(matcher.match_title("Counter-Strike 2 - Mirage"), Some("cs2"));
    }

    #[test]
    fn test_pid_reuse_cache_invalidation() {
        let mut cache = PidExeCache::default();
        cache.insert(
            4242,
            CachedProcessIdentity {
                exe_name: "cs2.exe".to_string(),
                creation_time_100ns: 1000,
                partial: false,
            },
        );
        assert!(cache.get(4242, 1000).is_some());
        assert!(cache.get(4242, 2000).is_none());
        cache.invalidate(4242);
        assert!(cache.get(4242, 1000).is_none());
    }

    #[test]
    fn test_foreground_debounce_and_alt_tab_session_retention() {
        let mut db = ForegroundDebounceState::new(250);
        assert_eq!(db.on_foreground(Some("valorant".to_string()), 1_000), None);
        assert_eq!(db.on_foreground(Some("valorant".to_string()), 1_150), None);
        assert_eq!(
            db.on_foreground(Some("valorant".to_string()), 1_260),
            Some("valorant".to_string())
        );
        assert_eq!(db.on_foreground(None, 2_000), None);
        assert_eq!(db.active_game(), Some("valorant"));
        assert!(db.on_tracked_process_exited("valorant"));
        assert_eq!(db.active_game(), None);
    }

    #[test]
    fn test_reconcile_policy_and_hook_failure_fallback() {
        let hook_idle = ReconcilePolicy {
            hook_installed: true,
            has_active_session: false,
        };
        assert_eq!(hook_idle.poll_interval(), Duration::from_secs(5));

        let hook_active = ReconcilePolicy {
            hook_installed: true,
            has_active_session: true,
        };
        assert_eq!(hook_active.poll_interval(), Duration::from_secs(1));

        let hook_failed = ReconcilePolicy {
            hook_installed: false,
            has_active_session: false,
        };
        assert_eq!(hook_failed.poll_interval(), Duration::from_secs(2));
    }

    #[test]
    fn test_generic_pid_ranking_prefers_windowed_shipping_over_launcher() {
        let mut procs = HashMap::new();
        procs.insert("valorant.exe".to_string(), 1001);
        procs.insert("valorant-win64-shipping.exe".to_string(), 2002);
        let windowed = std::collections::HashSet::from([2002u32]);
        assert_eq!(
            select_preferred_target_pid(&["valorant.exe", "valorant-win64-shipping.exe"], &procs, &windowed),
            Some(2002)
        );

        let no_win = std::collections::HashSet::new();
        assert_eq!(
            select_preferred_target_pid(&["valorant.exe", "valorant-win64-shipping.exe"], &procs, &no_win),
            Some(2002)
        );

        let mut procs_finals = HashMap::new();
        procs_finals.insert("discovery.exe".to_string(), 3001);
        procs_finals.insert("discovery-win64-shipping.exe".to_string(), 3002);
        let finals_win = std::collections::HashSet::from([3002u32]);
        assert_eq!(
            select_preferred_target_pid(
                &["discovery.exe", "discovery-d.exe", "discovery-win64-shipping.exe"],
                &procs_finals,
                &finals_win
            ),
            Some(3002)
        );
    }

    #[test]
    fn test_cross_source_dedupe_preserves_rapid_same_source_and_upgrades_confirmed() {
        let mut dw = DedupWindow::new(64);
        assert_eq!(
            dw.check_cross_source("valorant", "player.kill", "hud", Confidence::Inferred, 50_000, Some(49_800)),
            CrossSourceVerdict::Accept
        );
        assert_eq!(
            dw.check_cross_source("valorant", "player.kill", "log", Confidence::Confirmed, 50_750, None),
            CrossSourceVerdict::UpgradeOnly { ref_ts_ms: 49_800 }
        );
        assert_eq!(
            dw.check_cross_source("valorant", "player.kill", "hud", Confidence::Inferred, 50_900, Some(50_850)),
            CrossSourceVerdict::Accept
        );
        assert_eq!(
            dw.check_cross_source("valorant", "player.kill", "log", Confidence::Confirmed, 51_100, None),
            CrossSourceVerdict::UpgradeOnly { ref_ts_ms: 50_850 }
        );
        assert_eq!(
            dw.check_cross_source("valorant", "player.kill", "hud", Confidence::Inferred, 53_100, Some(53_000)),
            CrossSourceVerdict::Accept
        );

        assert_eq!(
            dw.check_cross_source("rocket_league", "sport.goal", "hud", Confidence::Inferred, 100_000, Some(99_700)),
            CrossSourceVerdict::Accept
        );
        assert_eq!(
            dw.check_cross_source("rocket_league", "sport.goal", "stats_api", Confidence::Confirmed, 103_200, None),
            CrossSourceVerdict::UpgradeOnly { ref_ts_ms: 99_700 }
        );
        assert_eq!(
            dw.check_cross_source("rocket_league", "sport.goal", "hud", Confidence::Inferred, 104_000, Some(103_900)),
            CrossSourceVerdict::Accept
        );
        assert_eq!(
            dw.check_cross_source("valorant", "player.kill", "log", Confidence::Confirmed, 60_000, None),
            CrossSourceVerdict::Accept
        );
        assert_eq!(
            dw.check_cross_source("valorant", "player.kill", "hud", Confidence::Inferred, 60_300, Some(60_250)),
            CrossSourceVerdict::DropDuplicate
        );
    }

    #[test]
    fn test_cross_source_multi_slot_one_to_one_and_multikill_subkey() {
        let mut dw = DedupWindow::new(64);
        assert_eq!(
            dw.check_cross_source("valorant", "player.kill", "hud", Confidence::Inferred, 10_000, Some(9_900)),
            CrossSourceVerdict::Accept
        );
        assert_eq!(
            dw.check_cross_source("valorant", "player.kill", "hud", Confidence::Inferred, 10_500, Some(10_400)),
            CrossSourceVerdict::Accept
        );
        assert_eq!(
            dw.check_cross_source("valorant", "player.kill", "log", Confidence::Confirmed, 10_750, None),
            CrossSourceVerdict::UpgradeOnly { ref_ts_ms: 9_900 }
        );
        assert_eq!(
            dw.check_cross_source("valorant", "player.kill", "log", Confidence::Confirmed, 11_150, None),
            CrossSourceVerdict::UpgradeOnly { ref_ts_ms: 10_400 }
        );

        let mut st = BusState {
            seq: 0,
            dedup: DedupWindow::new(64),
            live_pids: HashMap::new(),
        };
        let mut d_hud_2k = json!({ "count": 2, "via": "hud_banner", "occurred_at_ms": 20_000 });
        assert!(st.should_emit_after_dedup(
            "cod",
            "player.multikill",
            "cod_hud",
            true,
            Confidence::Inferred,
            None,
            20_000,
            &mut d_hud_2k,
        ));
        let mut d_log_2k = json!({ "count": 2, "via": "log", "occurred_at_ms": 20_500 });
        assert!(st.should_emit_after_dedup(
            "cod",
            "player.multikill",
            "cod_log",
            false,
            Confidence::Confirmed,
            None,
            20_500,
            &mut d_log_2k,
        ));
        assert_eq!(
            d_log_2k.get("cross_source_duplicate").and_then(Value::as_bool),
            Some(true)
        );
        let mut d_hud_3k = json!({ "count": 3, "via": "hud_banner", "occurred_at_ms": 20_800 });
        assert!(st.should_emit_after_dedup(
            "cod",
            "player.multikill",
            "cod_hud",
            true,
            Confidence::Inferred,
            None,
            20_800,
            &mut d_hud_3k,
        ));
        assert_ne!(
            d_hud_3k.get("cross_source_duplicate").and_then(Value::as_bool),
            Some(true)
        );
        let mut st2 = BusState {
            seq: 0,
            dedup: DedupWindow::new(64),
            live_pids: HashMap::new(),
        };
        let mut d_log_first = json!({ "count": 2, "via": "log", "occurred_at_ms": 30_000 });
        assert!(st2.should_emit_after_dedup(
            "cod",
            "player.multikill",
            "cod_log",
            false,
            Confidence::Confirmed,
            None,
            30_000,
            &mut d_log_first,
        ));
        let mut d_hud_dup = json!({ "count": 2, "via": "hud_banner", "occurred_at_ms": 30_400 });
        assert!(!st2.should_emit_after_dedup(
            "cod",
            "player.multikill",
            "cod_hud",
            true,
            Confidence::Inferred,
            None,
            30_400,
            &mut d_hud_dup,
        ));
        let mut d_hud_3k_after = json!({ "count": 3, "via": "hud_banner", "occurred_at_ms": 30_600 });
        assert!(st2.should_emit_after_dedup(
            "cod",
            "player.multikill",
            "cod_hud",
            true,
            Confidence::Inferred,
            None,
            30_600,
            &mut d_hud_3k_after,
        ));
    }

    #[test]
    fn test_cross_source_victim_and_counter_delta_identity_rules() {
        let mut dw = DedupWindow::new(64);
        assert_eq!(
            dw.check_cross_source_with_data(
                "valorant",
                "player.kill",
                "log",
                Confidence::Confirmed,
                10_000,
                None,
                Some(&json!({ "victim": "Jett", "counter_delta": 1 })),
            ),
            CrossSourceVerdict::Accept
        );
        assert_eq!(
            dw.check_cross_source_with_data(
                "valorant",
                "player.kill",
                "api",
                Confidence::Confirmed,
                10_200,
                None,
                Some(&json!({ "victim": "Reyna", "counter_delta": 1 })),
            ),
            CrossSourceVerdict::Accept
        );
        assert_eq!(
            dw.check_cross_source_with_data(
                "cs2",
                "player.kill",
                "hud",
                Confidence::Inferred,
                20_000,
                Some(19_800),
                Some(&json!({})),
            ),
            CrossSourceVerdict::Accept
        );
        assert_eq!(
            dw.check_cross_source_with_data(
                "cs2",
                "player.kill",
                "gsi",
                Confidence::Confirmed,
                20_400,
                None,
                Some(&json!({ "counter_delta": 2 })),
            ),
            CrossSourceVerdict::Accept
        );

        let mut st = BusState {
            seq: 0,
            dedup: DedupWindow::new(64),
            live_pids: HashMap::new(),
        };
        let mut hud_ev = json!({
            "via": "hud_banner",
            "occurred_at_ms": 40_000,
            "first_frame_pts_ms": 39_850,
            "weapon": "Vandal",
            "headshot": true
        });
        assert!(st.should_emit_after_dedup(
            "valorant",
            "player.kill",
            "valorant_hud",
            true,
            Confidence::Inferred,
            None,
            40_000,
            &mut hud_ev,
        ));
        let mut log_ev = json!({
            "via": "log",
            "occurred_at_ms": 40_500
        });
        assert!(st.should_emit_after_dedup(
            "valorant",
            "player.kill",
            "valorant_log",
            false,
            Confidence::Confirmed,
            None,
            40_500,
            &mut log_ev,
        ));
        assert_eq!(log_ev["dedup_ref_occurred_at_ms"], json!(39_850));
        assert_eq!(log_ev["weapon"], json!("Vandal"));
        assert_eq!(log_ev["headshot"], json!(true));
    }
}
