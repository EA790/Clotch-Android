#![allow(dead_code, unused_imports)]
use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::core::identity::{
    discover_all_local_identities, discover_riot_local_identity_sync,
    persist_cached_launcher_identity, LocalLauncherIdentity,
};
use crate::stats::models::{
    clean_hero_display_name, clean_weapon_display_name, compute_headshot_kill_percentage,
    compute_hit_percentages, compute_kd, compute_win_rate, is_non_game_or_desktop_app,
    compute_acs_aggregate, game_stats_capabilities, is_sports_or_football_game, normalize_game_mode,
    AcsSource, GamePeriodStats, MatchStatsRecord, MonthlyStatsSummary, ScoreKind,
    PLAUSIBLE_PER_ROUND_ACS_CEILING,
};
use crate::stats::reports::{compute_year_wrapped, YearWrappedSummary};
use crate::tracker::{
    clear_live_game_state_snapshot, is_experimental_hud_pixel_enabled,
    load_live_game_state_snapshot, persist_live_game_state_snapshot, ActiveMatchAccumulator,
    Confidence, Event, LiveGameStateSnapshot,
};

pub const CURRENT_STATS_SCHEMA_VERSION: u32 = 2;
const CLPK_MAGIC: &[u8; 4] = b"CLPK";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuarantinedStatsEntry {
    pub quarantined_at_ms: u64,
    pub reason: String,
    pub raw_record: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VersionedMatchStatsEnvelope {
    pub schema_version: u32,
    pub matches: Vec<MatchStatsRecord>,
    #[serde(default)]
    pub deleted_match_ids: Vec<String>,
}

struct DebouncedWriteState {
    pending: Option<(PathBuf, String)>,
    requested_seq: u64,
    completed_seq: u64,
    shutdown: bool,
}

struct DebouncedStoreWriter {
    shared: Arc<(Mutex<DebouncedWriteState>, Condvar)>,
    join_handle: Option<std::thread::JoinHandle<()>>,
}

impl DebouncedStoreWriter {
    fn new(debounce_window: Duration) -> Self {
        let shared = Arc::new((
            Mutex::new(DebouncedWriteState {
                pending: None,
                requested_seq: 0,
                completed_seq: 0,
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let worker_shared = Arc::clone(&shared);
        let join_handle = std::thread::Builder::new()
            .name("clotch-stats-writer".to_string())
            .spawn(move || {
                crate::recorder::priority::set_low_priority();
                let (lock, cvar) = &*worker_shared;
                loop {
                    let (target_path, body, seq) = {
                        let mut guard = match lock.lock() {
                            Ok(g) => g,
                            Err(poison) => poison.into_inner(),
                        };
                        while guard.pending.is_none() && !guard.shutdown {
                            guard = match cvar.wait(guard) {
                                Ok(g) => g,
                                Err(poison) => poison.into_inner(),
                            };
                        }
                        if guard.pending.is_none() && guard.shutdown {
                            break;
                        }
                        if !guard.shutdown && !debounce_window.is_zero() {
                            let deadline = Instant::now() + debounce_window;
                            loop {
                                let now = Instant::now();
                                if now >= deadline || guard.shutdown {
                                    break;
                                }
                                let rem = deadline.duration_since(now);
                                guard = match cvar.wait_timeout(guard, rem) {
                                    Ok((g, _)) => g,
                                    Err(poison) => poison.into_inner().0,
                                };
                            }
                        }
                        let Some((p, b)) = guard.pending.take() else {
                            if guard.shutdown {
                                break;
                            }
                            continue;
                        };
                        let s = guard.requested_seq;
                        (p, b, s)
                    };

                    let _ = write_atomic_tmp_rename(&target_path, &body);

                    let mut guard = match lock.lock() {
                        Ok(g) => g,
                        Err(poison) => poison.into_inner(),
                    };
                    if seq > guard.completed_seq {
                        guard.completed_seq = seq;
                    }
                    cvar.notify_all();
                    if guard.shutdown && guard.pending.is_none() {
                        break;
                    }
                }
            })
            .ok();

        Self {
            shared,
            join_handle,
        }
    }

    fn enqueue(&self, path: PathBuf, body: String) {
        let (lock, cvar) = &*self.shared;
        let mut guard = match lock.lock() {
            Ok(g) => g,
            Err(poison) => poison.into_inner(),
        };
        guard.requested_seq = guard.requested_seq.wrapping_add(1);
        guard.pending = Some((path, body));
        cvar.notify_all();
    }

    fn flush(&self, timeout: Duration) {
        let (lock, cvar) = &*self.shared;
        let mut guard = match lock.lock() {
            Ok(g) => g,
            Err(poison) => poison.into_inner(),
        };
        let target_seq = guard.requested_seq;
        let deadline = Instant::now() + timeout;
        while guard.completed_seq < target_seq && !guard.shutdown {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let rem = deadline.duration_since(now);
            guard = match cvar.wait_timeout(guard, rem) {
                Ok((g, _)) => g,
                Err(poison) => poison.into_inner().0,
            };
        }
    }

    fn shutdown(&mut self) {
        let (lock, cvar) = &*self.shared;
        {
            let mut guard = match lock.lock() {
                Ok(g) => g,
                Err(poison) => poison.into_inner(),
            };
            guard.shutdown = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for DebouncedStoreWriter {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn read_store_file_text(path: &Path) -> io::Result<String> {
    let raw = std::fs::read(path)?;
    if raw.starts_with(CLPK_MAGIC) && raw.len() > 4 {
        if let Some(unpacked) = crate::core::config::clotch_pack_decompress(&raw) {
            if let Ok(s) = String::from_utf8(unpacked) {
                return Ok(s);
            }
        }
        let mut decoder = ZlibDecoder::new(&raw[4..]);
        let mut out = String::new();
        decoder.read_to_string(&mut out)?;
        Ok(out)
    } else {
        String::from_utf8(raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }
}

fn write_atomic_tmp_rename(path: &Path, body: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    if path.is_file() {
        let bak = path.with_extension("json.bak");
        if let Ok(meta) = std::fs::metadata(path) {
            if meta.len() > 256 && (!bak.exists() || meta.len() > body.len() as u64) {
                let _ = std::fs::copy(path, &bak);
            }
        }
    }
    let tmp = path.with_extension("json.tmp");
    let is_clpk = path
        .extension()
        .and_then(|e| e.to_str())
        .map_or(false, |ext| ext.eq_ignore_ascii_case("clpk"));
    if is_clpk {
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(body.as_bytes())?;
        let compressed = enc.finish()?;
        let mut payload = Vec::with_capacity(4 + compressed.len());
        payload.extend_from_slice(CLPK_MAGIC);
        payload.extend_from_slice(&compressed);
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&payload)?;
        file.sync_all()?;
    } else {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(body.as_bytes())?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn resolve_local_match_stats_path() -> PathBuf {
    let dir = crate::core::config::unified_data_dir();
    let _ = std::fs::create_dir_all(&dir);
    dir.join("local_match_stats.json")
}

fn candidate_legacy_match_stats_paths(primary: &Path) -> Vec<PathBuf> {
    let default_primary = resolve_local_match_stats_path();
    if primary != default_primary {
        return Vec::new();
    }
    let mut out = Vec::new();
    let root = crate::core::config::unified_app_root_dir();
    for cand in [
        root.join("local_match_stats.json"),
        root.join("local_match_stats.json.bak"),
        root.join("data").join("local_match_stats.json"),
        root.join("data").join("local_match_stats.json.bak"),
    ] {
        if cand != primary && !out.contains(&cand) {
            out.push(cand);
        }
    }
    if let Some(local_appdata) = std::env::var_os("LOCALAPPDATA") {
        let la = PathBuf::from(&local_appdata).join("Clotch");
        for cand in [
            la.join("local_match_stats.json"),
            la.join("local_match_stats.json.bak"),
            la.join("data").join("local_match_stats.json"),
            la.join("data").join("local_match_stats.json.bak"),
        ] {
            if cand != primary && !out.contains(&cand) {
                out.push(cand);
            }
        }
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        let ro = PathBuf::from(&appdata).join("Clotch");
        for cand in [
            ro.join("local_match_stats.json"),
            ro.join("data").join("local_match_stats.json"),
        ] {
            if cand != primary && !out.contains(&cand) {
                out.push(cand);
            }
        }
    }
    out
}

pub fn quarantine_path_for(store_path: &Path) -> PathBuf {
    let stem = store_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("local_match_stats");
    let file_name = format!("{stem}.quarantine.json");
    match store_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(file_name),
        _ => PathBuf::from(file_name),
    }
}

fn is_non_game_app(game: &str) -> bool {
    is_non_game_or_desktop_app(game) || game.trim().eq_ignore_ascii_case("minecraft")
}

fn is_menu_or_invalid_map_name(map: &str) -> bool {
    let low = map.trim().to_lowercase();
    low.contains("main menu")
        || low.contains("mainmenu")
        || low.contains("characterselect")
        || low.contains("uilevel")
        || low.contains("frontend")
        || low.contains("lobby")
        || low.contains("skirmish")
        || low.contains("shooting range")
        || low == "range"
        || low == "init"
        || low == "transition"
        || low == "entry"
        || low == "startup"
}

fn is_ghost_match_record(rec: &MatchStatsRecord) -> bool {
    if rec.match_id.starts_with("clip_session_") || rec.match_id.starts_with("hist_log_") {
        return true;
    }
    if is_non_game_app(&rec.game) || is_menu_or_invalid_map_name(&rec.map) {
        return true;
    }
    if rec.game.eq_ignore_ascii_case("valorant") {
        let m_low = rec.mode.trim().to_lowercase();
        if matches!(
            m_low.as_str(),
            "skirmish" | "custom" | "range" | "shooting range" | "practice" | "warmup"
        ) || m_low.contains("skirmish")
            || m_low.contains("range")
            || m_low.contains("practice")
            || m_low.contains("warmup")
        {
            return true;
        }
        if rec.deaths == 0
            && rec.assists == 0
            && rec.headshots == 0
            && rec.bodyshots.is_none()
            && rec.legshots.is_none()
            && rec.combat_score.is_none()
        {
            return true;
        }
    }
    if matches!(rec.game.as_str(), "battlefield" | "cs2" | "apex_legends" | "overwatch2" | "warzone")
        && (rec.map.is_empty() || rec.map.eq_ignore_ascii_case("standard"))
        && rec.mode.is_empty()
        && rec.won.is_none()
        && rec.score_for.is_none()
        && rec.deaths == 0
        && rec.assists == 0
        && rec.headshots == 0
    {
        return true;
    }
    if is_sports_or_football_game(&rec.game) {
        return false;
    }
    let has_outcome_or_score = rec.won.is_some()
        || rec.score_for.unwrap_or(0) > 0
        || rec.score_against.unwrap_or(0) > 0;
    let has_combat = rec.kills > 0
        || rec.deaths > 0
        || rec.assists > 0
        || rec.headshots > 0
        || rec.damage_dealt.unwrap_or(0) > 0
        || rec.multikills > 0
        || rec.aces > 0
        || rec.clutches > 0
        || rec.mvps > 0
        || rec.objectives > 0
        || rec.goals > 0
        || rec.saves > 0;
    !has_combat && !has_outcome_or_score
}

fn is_cs2_side_only(s: &str) -> bool {
    let t = s.trim();
    t.eq_ignore_ascii_case("ct") || t.eq_ignore_ascii_case("t")
}

fn validate_match_record(record: &MatchStatsRecord) -> Result<(), String> {
    if record.match_id.trim().is_empty() {
        return Err("match_id is empty".to_string());
    }
    if record.game.trim().is_empty() {
        return Err("game identifier is empty".to_string());
    }
    if record.started_at_ms > 0
        && record.ended_at_ms > 0
        && record.ended_at_ms < record.started_at_ms
    {
        return Err(format!(
            "ended_at_ms ({}) precedes started_at_ms ({})",
            record.ended_at_ms, record.started_at_ms
        ));
    }
    Ok(())
}

fn migrate_v1_raw_item(mut raw: Value) -> Value {
    if let Some(obj) = raw.as_object_mut() {
        for key in ["bodyshots", "legshots", "damage_dealt", "combat_score", "shots_fired"] {
            if obj.get(key).and_then(Value::as_u64) == Some(0) {
                obj.insert(key.to_string(), Value::Null);
            }
        }
        for key in ["hero_or_team", "favorite_weapon", "player_identity", "rank_or_tier"] {
            if let Some(s) = obj.get(key).and_then(Value::as_str) {
                let t = s.trim();
                if t.is_empty()
                    || t.eq_ignore_ascii_case("flex")
                    || t.eq_ignore_ascii_case("player")
                    || t.eq_ignore_ascii_case("tactical")
                    || t.eq_ignore_ascii_case("unassigned")
                    || t.eq_ignore_ascii_case("standard loadout")
                    || t.eq_ignore_ascii_case("primary loadout")
                    || t.eq_ignore_ascii_case("vandal / phantom")
                    || t.eq_ignore_ascii_case("ak-47 / m4a1-s")
                    || t == "0"
                    || t == "1"
                {
                    obj.insert(key.to_string(), Value::Null);
                }
            }
        }
    }
    raw
}

pub fn sanitize_match_record(mut rec: MatchStatsRecord) -> MatchStatsRecord {
    rec.game = rec.game.trim().to_lowercase();
    rec.map = rec.map.trim().to_string();
    rec.mode = normalize_game_mode(&rec.game, &rec.mode);
    if let Some(ref h) = rec.hero_or_team {
        let cleaned = clean_hero_display_name(&rec.game, h);
        rec.hero_or_team = if cleaned.is_empty() {
            None
        } else {
            Some(cleaned)
        };
    }
    if let Some(ref w) = rec.favorite_weapon {
        let cleaned_w = clean_weapon_display_name(w);
        rec.favorite_weapon = if cleaned_w.is_empty() {
            None
        } else {
            Some(cleaned_w)
        };
    }

    let caps = game_stats_capabilities(&rec.game);
    let known_rounds = rec.rounds_played.filter(|&r| r > 0).or_else(|| {
        match (rec.score_for, rec.score_against) {
            (Some(sf), Some(sa)) if sf >= 0 && sa >= 0 && sf + sa > 0 => Some((sf + sa) as u32),
            _ => None,
        }
    });
    if rec.rounds_played.is_none() {
        rec.rounds_played = known_rounds;
    }

    if let Some(cs) = rec.combat_score {
        if cs == 0 || cs > caps.max_valid_combat_score {
            rec.combat_score = None;
            rec.acs = None;
            rec.acs_source = AcsSource::Unavailable;
        } else if !caps.has_combat_score {
            rec.acs = None;
            rec.acs_source = AcsSource::Unavailable;
        } else {
            if rec.score_kind == ScoreKind::Unknown {
                rec.score_kind = if cs <= PLAUSIBLE_PER_ROUND_ACS_CEILING {
                    ScoreKind::PerRoundAverage
                } else {
                    ScoreKind::MatchTotal
                };
            }
            match rec.score_kind {
                ScoreKind::PerRoundAverage => {
                    rec.acs = Some(cs as f32);
                    rec.acs_source = AcsSource::Reported;
                }
                ScoreKind::MatchTotal => {
                    if let Some(rounds) = known_rounds {
                        let computed = (cs as f32) / (rounds as f32);
                        if computed.is_finite() && computed > 0.0 {
                            rec.acs = Some(computed);
                            rec.acs_source = AcsSource::Computed;
                        } else {
                            rec.acs = None;
                            rec.acs_source = AcsSource::Unavailable;
                        }
                    } else if rec.duration_secs > 0 && caps.estimated_secs_per_round > 0 {
                        let est_rounds =
                            (rec.duration_secs / caps.estimated_secs_per_round).max(1) as u32;
                        let estimated = (cs as f32) / (est_rounds as f32);
                        if estimated.is_finite() && estimated > 0.0 {
                            rec.acs = Some(estimated);
                            rec.acs_source = AcsSource::Estimated;
                        } else {
                            rec.acs = None;
                            rec.acs_source = AcsSource::Unavailable;
                        }
                    } else {
                        rec.acs = None;
                        rec.acs_source = AcsSource::Unavailable;
                    }
                }
                ScoreKind::Unknown => {
                    rec.acs = None;
                    rec.acs_source = AcsSource::Unavailable;
                }
            }
        }
    } else {
        rec.acs = None;
        rec.acs_source = AcsSource::Unavailable;
    }
    if rec.game == "cs2" {
        if let (Some(sf), Some(sa)) = (rec.score_for, rec.score_against) {
            if sf.max(sa) < 9 && (sf > 0 || sa > 0) {
                rec.won = None;
            }
        }
    }
    if rec.bodyshots.is_none() && rec.legshots.is_none() && rec.headshots > rec.kills {
        rec.headshots = rec.kills;
    }
    if is_sports_or_football_game(&rec.game) {
        rec.kills = 0;
        rec.deaths = 0;
        rec.aces = rec.aces.min(rec.goals / 3);
    } else {
        rec.goals = 0;
        rec.goals_conceded = 0;
        rec.saves = 0;
        rec.aces = if rec.kills >= 5 { rec.aces.min(rec.kills / 5) } else { rec.aces.min(1) };
        let mk_cap = if rec.bodyshots.is_some() {
            (rec.kills / 3).max(if rec.aces > 0 { rec.aces } else { 0 })
        } else {
            (rec.kills / 3).min(8)
        };
        rec.multikills = rec.multikills.min(mk_cap);
        rec.clutches = rec.clutches.min((rec.kills / 2).max(1).min(6));
    }
    rec.kd_ratio = if is_sports_or_football_game(&rec.game) {
        compute_kd(rec.goals, rec.goals_conceded)
    } else {
        compute_kd(rec.kills, rec.deaths)
    };
    rec.headshot_kill_pct = if rec.bodyshots.is_none() && rec.legshots.is_none() {
        compute_headshot_kill_percentage(rec.headshots, rec.kills)
    } else if rec.headshots <= rec.kills {
        compute_headshot_kill_percentage(rec.headshots, rec.kills)
    } else {
        None
    };
    rec
}

fn normalize_loaded_record(rec: MatchStatsRecord) -> MatchStatsRecord {
    sanitize_match_record(rec)
}

fn records_overlap(a: &MatchStatsRecord, b: &MatchStatsRecord) -> bool {
    if !a.game.eq_ignore_ascii_case(&b.game) {
        return false;
    }
    if a.match_id == b.match_id {
        return true;
    }
    let a_official = a.match_id.starts_with("valorant_") && a.match_id.len() > 28;
    let b_official = b.match_id.starts_with("valorant_") && b.match_id.len() > 28;
    if a_official && b_official {
        return false;
    }
    let time_diff = a.ended_at_ms.abs_diff(b.ended_at_ms);
    if (a_official != b_official) && time_diff <= 1_200_000 {
        if a.map.is_empty()
            || b.map.is_empty()
            || a.map.eq_ignore_ascii_case(&b.map)
            || (a.kills == b.kills && a.deaths == b.deaths)
        {
            return true;
        }
    }
    if time_diff <= 120_000
        && !a.map.is_empty()
        && a.map.eq_ignore_ascii_case(&b.map)
        && a.score_for.is_some()
        && a.score_for == b.score_for
        && a.score_against == b.score_against
        && a.kills == b.kills
        && a.deaths == b.deaths
        && a.goals == b.goals
    {
        return true;
    }
    false
}

fn merge_match_records(primary: &MatchStatsRecord, secondary: &MatchStatsRecord) -> MatchStatsRecord {
    let a_official = primary.match_id.starts_with("valorant_") && primary.match_id.len() > 28;
    let b_official = secondary.match_id.starts_with("valorant_") && secondary.match_id.len() > 28;
    let (base, other) = if b_official && !a_official {
        (secondary.clone(), primary)
    } else if a_official && !b_official {
        (primary.clone(), secondary)
    } else if secondary.kills + secondary.deaths + secondary.assists
        > primary.kills + primary.deaths + primary.assists
    {
        (secondary.clone(), primary)
    } else {
        (primary.clone(), secondary)
    };

    let mut out = base;
    if out.map.is_empty() && !other.map.is_empty() {
        out.map = other.map.clone();
    }
    if out.mode.is_empty() && !other.mode.is_empty() {
        out.mode = other.mode.clone();
    }
    if out.hero_or_team.is_none() && other.hero_or_team.is_some() {
        out.hero_or_team = other.hero_or_team.clone();
    }
    if out.favorite_weapon.is_none() && other.favorite_weapon.is_some() {
        out.favorite_weapon = other.favorite_weapon.clone();
    }
    if out.player_identity.is_none() && other.player_identity.is_some() {
        out.player_identity = other.player_identity.clone();
    }
    if out.rank_or_tier.is_none() && other.rank_or_tier.is_some() {
        out.rank_or_tier = other.rank_or_tier.clone();
    }
    if !a_official && !b_official {
        out.kills = out.kills.max(other.kills);
        out.deaths = out.deaths.max(other.deaths);
        out.assists = out.assists.max(other.assists);
        out.headshots = out.headshots.max(other.headshots);
        out.multikills = out.multikills.max(other.multikills);
        out.aces = out.aces.max(other.aces);
        out.clutches = out.clutches.max(other.clutches);
        out.mvps = out.mvps.max(other.mvps);
        out.goals = out.goals.max(other.goals);
        out.goals_conceded = out.goals_conceded.max(other.goals_conceded);
        out.saves = out.saves.max(other.saves);
        out.objectives = out.objectives.max(other.objectives);
    }
    let out_san = sanitize_match_record(out);
    let other_san = sanitize_match_record(other.clone());
    let mut merged = out_san;
    if merged.rounds_played.is_none() && other_san.rounds_played.is_some() {
        merged.rounds_played = other_san.rounds_played;
    }
    if other_san.acs_source.precedence() > merged.acs_source.precedence() {
        merged.combat_score = other_san.combat_score;
        merged.score_kind = other_san.score_kind;
        merged.acs = other_san.acs;
        merged.acs_source = other_san.acs_source;
    } else if merged.combat_score.is_none() && other_san.combat_score.is_some() {
        merged.combat_score = other_san.combat_score;
        merged.score_kind = other_san.score_kind;
    }
    let prev_source = merged.acs_source;
    let prev_acs = merged.acs;
    let mut final_rec = sanitize_match_record(merged);
    if prev_source.precedence() > final_rec.acs_source.precedence() {
        final_rec.acs_source = prev_source;
        final_rec.acs = prev_acs;
    }
    final_rec
}

fn deduplicate_and_clean_history(records: Vec<MatchStatsRecord>) -> (Vec<MatchStatsRecord>, bool) {
    let orig_len = records.len();
    let mut cleaned: Vec<MatchStatsRecord> = Vec::with_capacity(orig_len);
    let mut changed = false;

    for raw_rec in records {
        let rec = normalize_loaded_record(raw_rec.clone());
        if rec != raw_rec {
            changed = true;
        }
        if is_ghost_match_record(&rec) {
            changed = true;
            continue;
        }
        if let Some(existing) = cleaned
            .iter_mut()
            .find(|r| records_overlap(r, &rec))
        {
            *existing = merge_match_records(existing, &rec);
            changed = true;
        } else {
            cleaned.push(rec);
        }
    }
    cleaned.sort_by_key(|r| r.ended_at_ms);
    if cleaned.len() != orig_len {
        changed = true;
    }
    (cleaned, changed)
}

pub struct LocalMatchStatsStore {
    active: HashMap<String, ActiveMatchAccumulator>,
    history: Vec<MatchStatsRecord>,
    quarantined: Vec<QuarantinedStatsEntry>,
    deleted_ids: HashSet<String>,
    schema_version: u32,
    storage_path: Option<PathBuf>,
    seq: u64,
    writer: Option<DebouncedStoreWriter>,
}

impl Default for LocalMatchStatsStore {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalMatchStatsStore {
    pub fn new() -> Self {
        Self {
            active: HashMap::new(),
            history: Vec::new(),
            quarantined: Vec::new(),
            deleted_ids: HashSet::new(),
            schema_version: CURRENT_STATS_SCHEMA_VERSION,
            storage_path: None,
            seq: 0,
            writer: None,
        }
    }

    pub fn load_or_default(path: impl Into<PathBuf>) -> Self {
        let p = path.into();
        let quarantine_file = quarantine_path_for(&p);
        let mut quarantined: Vec<QuarantinedStatsEntry> = read_store_file_text(&quarantine_file)
            .ok()
            .and_then(|s| serde_json::from_str::<Vec<QuarantinedStatsEntry>>(&s).ok())
            .unwrap_or_default();

        let mut history = Vec::new();
        let mut deleted_ids: HashSet<String> = HashSet::new();
        let mut needs_migration_write = false;
        let mut new_quarantined = false;

        if let Ok(raw_text) = read_store_file_text(&p) {
            if !raw_text.trim().is_empty() {
                match serde_json::from_str::<Value>(&raw_text) {
                    Ok(Value::Array(items)) => {
                        needs_migration_write = true;
                        for item in items {
                            let migrated_val = migrate_v1_raw_item(item.clone());
                            match serde_json::from_value::<MatchStatsRecord>(migrated_val) {
                                Ok(rec) => match validate_match_record(&rec) {
                                    Ok(()) => history.push(normalize_loaded_record(rec)),
                                    Err(reason) => {
                                        quarantined.push(QuarantinedStatsEntry {
                                            quarantined_at_ms: now_ms(),
                                            reason,
                                            raw_record: item,
                                        });
                                        new_quarantined = true;
                                    }
                                },
                                Err(err) => {
                                    quarantined.push(QuarantinedStatsEntry {
                                        quarantined_at_ms: now_ms(),
                                        reason: format!("deserialization failed: {err}"),
                                        raw_record: item,
                                    });
                                    new_quarantined = true;
                                }
                            }
                        }
                    }
                    Ok(Value::Object(mut map)) => {
                        let file_version = map
                            .get("schema_version")
                            .and_then(Value::as_u64)
                            .unwrap_or(1) as u32;
                        if file_version < CURRENT_STATS_SCHEMA_VERSION {
                            needs_migration_write = true;
                        }
                        if let Some(Value::Array(del_arr)) = map.remove("deleted_match_ids") {
                            for d in del_arr {
                                if let Some(s) = d.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                                    deleted_ids.insert(s.to_string());
                                }
                            }
                        }
                        if let Some(Value::Array(items)) = map.remove("matches") {
                            for item in items {
                                let candidate = if file_version < CURRENT_STATS_SCHEMA_VERSION {
                                    migrate_v1_raw_item(item.clone())
                                } else {
                                    item.clone()
                                };
                                match serde_json::from_value::<MatchStatsRecord>(candidate) {
                                    Ok(rec) => match validate_match_record(&rec) {
                                        Ok(()) => {
                                            if !deleted_ids.contains(&rec.match_id) {
                                                history.push(normalize_loaded_record(rec));
                                            }
                                        }
                                        Err(reason) => {
                                            quarantined.push(QuarantinedStatsEntry {
                                                quarantined_at_ms: now_ms(),
                                                reason,
                                                raw_record: item,
                                            });
                                            new_quarantined = true;
                                        }
                                    },
                                    Err(err) => {
                                        quarantined.push(QuarantinedStatsEntry {
                                            quarantined_at_ms: now_ms(),
                                            reason: format!("deserialization failed: {err}"),
                                            raw_record: item,
                                        });
                                        new_quarantined = true;
                                    }
                                }
                            }
                        } else {
                            quarantined.push(QuarantinedStatsEntry {
                                quarantined_at_ms: now_ms(),
                                reason: "missing or non-array matches field".to_string(),
                                raw_record: Value::Object(map),
                            });
                            new_quarantined = true;
                        }
                    }
                    Ok(other) => {
                        quarantined.push(QuarantinedStatsEntry {
                            quarantined_at_ms: now_ms(),
                            reason: "unexpected root JSON type".to_string(),
                            raw_record: other,
                        });
                        new_quarantined = true;
                    }
                    Err(err) => {
                        quarantined.push(QuarantinedStatsEntry {
                            quarantined_at_ms: now_ms(),
                            reason: format!("corrupt JSON store: {err}"),
                            raw_record: Value::String(raw_text),
                        });
                        new_quarantined = true;
                    }
                }
            }
        }

        for legacy_path in candidate_legacy_match_stats_paths(&p) {
            if let Ok(legacy_text) = read_store_file_text(&legacy_path) {
                let mut migrated_any = false;
                if !legacy_text.trim().is_empty() {
                    if let Ok(val) = serde_json::from_str::<Value>(&legacy_text) {
                        let items_opt = match val {
                            Value::Array(arr) => Some((1u32, arr)),
                            Value::Object(mut m) => {
                                let fv = m.get("schema_version").and_then(Value::as_u64).unwrap_or(1) as u32;
                                m.remove("matches").and_then(|v| match v {
                                    Value::Array(a) => Some((fv, a)),
                                    _ => None,
                                })
                            }
                            _ => None,
                        };
                        if let Some((fv, arr)) = items_opt {
                            for item in arr {
                                let cand = if fv < CURRENT_STATS_SCHEMA_VERSION {
                                    migrate_v1_raw_item(item)
                                } else {
                                    item
                                };
                                if let Ok(rec) = serde_json::from_value::<MatchStatsRecord>(cand) {
                                    if validate_match_record(&rec).is_ok() && !deleted_ids.contains(&rec.match_id) {
                                        history.push(normalize_loaded_record(rec));
                                        needs_migration_write = true;
                                        migrated_any = true;
                                    }
                                }
                            }
                        }
                    }
                }
                if migrated_any {
                    let migrated_marker = legacy_path.with_extension("json.migrated");
                    let _ = std::fs::rename(&legacy_path, migrated_marker);
                }
            }
        }

        history.retain(|r| !deleted_ids.contains(&r.match_id));
        let (deduped_history, cleaned_changed) = deduplicate_and_clean_history(history);
        history = deduped_history;
        if cleaned_changed {
            needs_migration_write = true;
        }

        if new_quarantined {
            if let Ok(q_body) = serde_json::to_string_pretty(&quarantined) {
                let _ = write_atomic_tmp_rename(&quarantine_file, &q_body);
            }
        }

        let seq = history.len() as u64;
        let store = Self {
            active: HashMap::new(),
            history,
            quarantined,
            deleted_ids,
            schema_version: CURRENT_STATS_SCHEMA_VERSION,
            storage_path: Some(p),
            seq,
            writer: Some(DebouncedStoreWriter::new(Duration::from_millis(25))),
        };
        if needs_migration_write || new_quarantined {
            let _ = store.save_to_disk();
        }
        store
    }

    pub fn schema_version(&self) -> u32 {
        self.schema_version
    }

    pub fn quarantined_records(&self) -> &[QuarantinedStatsEntry] {
        &self.quarantined
    }

    pub fn quarantine_path(&self) -> Option<PathBuf> {
        self.storage_path.as_deref().map(quarantine_path_for)
    }

    fn serialize_envelope(&self) -> io::Result<String> {
        let mut del_vec: Vec<String> = self.deleted_ids.iter().cloned().collect();
        del_vec.sort();
        let env = VersionedMatchStatsEnvelope {
            schema_version: self.schema_version,
            matches: self.history.clone(),
            deleted_match_ids: del_vec,
        };
        serde_json::to_string_pretty(&env)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    fn schedule_debounced_save(&self) {
        let Some(ref p) = self.storage_path else {
            return;
        };
        let Ok(body) = self.serialize_envelope() else {
            return;
        };
        if let Some(ref writer) = self.writer {
            writer.enqueue(p.clone(), body);
        } else {
            let _ = write_atomic_tmp_rename(p, &body);
        }
    }

    pub fn flush_debounced_writer(&self) {
        if let Some(ref writer) = self.writer {
            writer.flush(Duration::from_secs(2));
        }
    }

    pub fn shutdown_writer(&mut self) {
        if let Some(mut writer) = self.writer.take() {
            writer.shutdown();
        }
    }

    pub fn sync_historical_game_logs(&mut self) -> usize {
        let mut added = 0usize;
        let (log_shard, _, log_puuid, _) =
            crate::games::detection::extract_valorant_log_metadata();

        let run_async =
            |fut: std::pin::Pin<Box<dyn std::future::Future<Output = Vec<Value>> + Send>>| -> Vec<Value> {
                std::thread::Builder::new()
                    .name("net-sync-riot".into())
                    .spawn(move || {
                        if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                        {
                            rt.block_on(fut)
                        } else {
                            Vec::new()
                        }
                    })
                    .ok()
                    .and_then(|h| h.join().ok())
                    .unwrap_or_default()
            };

        if let Some((port, password)) = crate::games::detection::read_riot_lockfile_credentials() {
            let log_puuid_c = log_puuid.clone();
            let fetched = run_async(Box::pin(async move {
                let Ok(client) = reqwest::Client::builder()
                    .danger_accept_invalid_certs(true)
                    .no_proxy()
                    .timeout(Duration::from_millis(2500))
                    .build()
                else {
                    return Vec::new();
                };
                let (puuid_opt, rid_opt) =
                    crate::games::adapters::fetch_riot_local_session_identity(
                        &client, port, &password,
                    )
                    .await;
                if let (Some(ref p_id), Some(ref r_id)) = (&puuid_opt, &rid_opt) {
                    if !r_id.trim().is_empty() {
                        persist_cached_launcher_identity(LocalLauncherIdentity {
                            launcher: "Riot Games".to_string(),
                            display_id: r_id.clone(),
                            account_id: p_id.clone(),
                            region_or_tag: "Live Lockfile".to_string(),
                            online_status: "Online".to_string(),
                        });
                    }
                }
                let eff_puuid = puuid_opt.or(log_puuid_c);
                if let Some(my_puuid) = eff_puuid {
                    crate::games::adapters::fetch_valorant_recent_match_details_local(
                        &client,
                        port,
                        &password,
                        &my_puuid,
                        rid_opt.as_deref(),
                    )
                    .await
                } else {
                    Vec::new()
                }
            }));
            for match_val in fetched {
                let ev = Event {
                    seq: 1,
                    dedup_key: None,
                    at_ms: now_ms(),
                    game: Arc::from("valorant"),
                    source: Arc::from("riot_official_api"),
                    kind: "match.official_details".to_string(),
                    game_time: None,
                    confidence: Confidence::Confirmed,
                    data: match_val,
                    pid: None,
                };
                if self.ingest_event_internal(&ev, false).is_some() {
                    added += 1;
                }
            }
        }

        if discover_riot_local_identity_sync().is_none() {
            if let (Some(my_puuid), false) = (log_puuid, log_shard.is_empty()) {
                let _ = std::thread::Builder::new()
                    .name("net-sync-pub".into())
                    .spawn(move || {
                    if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        rt.block_on(async {
                            if let Ok(client) = crate::games::adapters::build_public_http_client(
                                Duration::from_millis(2000),
                            )
                            {
                                let ns_url = format!(
                                    "https://pd.{log_shard}.a.pvp.net/name-service/v2/players"
                                );
                                if let Ok(resp) = client
                                    .put(&ns_url)
                                    .json(&serde_json::json!([&my_puuid]))
                                    .send()
                                    .await
                                {
                                    if let Ok(arr) = resp.json::<Vec<Value>>().await {
                                        if let Some(first) = arr.first() {
                                            let gn = first
                                                .get("GameName")
                                                .and_then(Value::as_str)
                                                .unwrap_or("")
                                                .trim();
                                            let tl = first
                                                .get("TagLine")
                                                .and_then(Value::as_str)
                                                .unwrap_or("")
                                                .trim();
                                            if !gn.is_empty() {
                                                let full_id = if tl.is_empty() {
                                                    gn.to_string()
                                                } else {
                                                    format!("{gn}#{tl}")
                                                };
                                                persist_cached_launcher_identity(
                                                    LocalLauncherIdentity {
                                                        launcher: "Riot Games".to_string(),
                                                        display_id: full_id,
                                                        account_id: my_puuid.clone(),
                                                        region_or_tag: log_shard.to_uppercase(),
                                                        online_status: "Verified Riot NameService"
                                                            .to_string(),
                                                    },
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        });
                    }
                })
                .ok()
                .and_then(|h| h.join().ok());
            }
        }

        for r6_dir in crate::games::detection::locate_r6_match_replay_dirs() {
            let Ok(rd) = std::fs::read_dir(&r6_dir) else {
                continue;
            };
            for entry in rd.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    let folder_name = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_string();
                    let det_id = format!("r6_replay_{folder_name}");
                    if self.history.iter().any(|r| r.match_id == det_id) {
                        continue;
                    }
                    let mut r6_tracker = crate::games::event_mapping::RainbowSixTracker::new();
                    let Ok(sub_rd) = std::fs::read_dir(&path) else {
                        continue;
                    };
                    let mut rec_files: Vec<PathBuf> = sub_rd
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("rec"))
                        .collect();
                    rec_files.sort();
                    let mut mtime_ms = now_ms();
                    let mut had_rounds = false;
                    for rf in rec_files {
                        if let Ok(meta) = std::fs::metadata(&rf) {
                            if let Ok(mod_t) = meta.modified() {
                                if let Ok(dur) = mod_t.duration_since(std::time::UNIX_EPOCH) {
                                    mtime_ms = dur.as_millis() as u64;
                                }
                            }
                        }
                        if let Ok(bytes) = std::fs::read(&rf) {
                            let rname =
                                rf.file_stem().and_then(|s| s.to_str()).unwrap_or("round");
                            for ev in r6_tracker.ingest_replay_round(&folder_name, rname, &bytes) {
                                had_rounds = true;
                                let synthetic = Event {
                                    seq: 1,
                                    dedup_key: ev.dedup_key,
                                    at_ms: mtime_ms,
                                    game: Arc::from("rainbow_six_siege"),
                                    source: Arc::from("r6_replay"),
                                    kind: ev.kind,
                                    game_time: None,
                                    confidence: ev.confidence,
                                    data: ev.data,
                                    pid: None,
                                };
                                let _ = self.ingest_event_internal(&synthetic, false);
                            }
                        }
                    }
                    if had_rounds {
                        if self
                            .finalize_game_internal(
                                "rainbow_six_siege",
                                mtime_ms,
                                None,
                                false,
                                Some(det_id),
                            )
                            .is_some()
                        {
                            added += 1;
                        }
                    }
                }
            }
        }

        let identities = discover_all_local_identities();
        for rec in &mut self.history {
            if rec
                .player_identity
                .as_deref()
                .map(|s| s.trim().is_empty())
                .unwrap_or(true)
            {
                rec.player_identity =
                    crate::core::identity::resolve_identity_for_game(&rec.game, &identities);
            }
        }

        let (cleaned_hist, hist_changed) = deduplicate_and_clean_history(std::mem::take(&mut self.history));
        self.history = cleaned_hist;
        if added > 0 || hist_changed {
            self.schedule_debounced_save();
        }
        added
    }

    pub fn reconcile_clips_into_store(&mut self, _clips: &[crate::clips::ClipItem]) -> usize {
        let before = self.history.len();
        self.history.retain(|r| {
            !r.match_id.starts_with("clip_session_")
                && !r.match_id.starts_with("hist_log_")
                && !is_ghost_match_record(r)
        });
        let removed = before.saturating_sub(self.history.len());
        if removed > 0 {
            self.schedule_debounced_save();
        }
        removed
    }

    pub fn save_to_disk(&self) -> io::Result<()> {
        let Some(ref p) = self.storage_path else {
            return Ok(());
        };
        let body = self.serialize_envelope()?;
        if let Some(ref writer) = self.writer {
            writer.enqueue(p.clone(), body);
            writer.flush(Duration::from_secs(2));
            Ok(())
        } else {
            write_atomic_tmp_rename(p, &body)
        }
    }

    pub fn history(&self) -> &[MatchStatsRecord] {
        &self.history
    }

    pub fn matches_for_game(&self, game: &str, limit: usize) -> Vec<MatchStatsRecord> {
        let g_low = game.trim().to_lowercase();
        self.history
            .iter()
            .rev()
            .filter(|r| r.game.eq_ignore_ascii_case(&g_low))
            .take(limit.max(1))
            .cloned()
            .collect()
    }

    pub fn active_match_snapshot(&self, game: &str) -> Option<MatchStatsRecord> {
        let g_low = game.trim().to_lowercase();
        let acc = self.active.get(&g_low)?;
        let cur_ms = now_ms().max(acc.started_at_ms);
        let eff_kills = if acc.kills > 0 { acc.kills } else { acc.goals };
        let eff_deaths = if acc.deaths > 0 {
            acc.deaths
        } else {
            acc.goals_conceded
        };
        Some(MatchStatsRecord {
            match_id: format!("live_{}", acc.game),
            game: acc.game.clone(),
            map: acc.map.clone(),
            mode: acc.mode.clone(),
            hero_or_team: acc.hero_or_team.clone(),
            started_at_ms: acc.started_at_ms,
            ended_at_ms: cur_ms,
            duration_secs: cur_ms.saturating_sub(acc.started_at_ms) / 1000,
            kills: acc.kills,
            deaths: acc.deaths,
            assists: acc.assists,
            headshots: acc.headshots,
            bodyshots: acc.bodyshots,
            legshots: acc.legshots,
            damage_dealt: acc.damage_dealt,
            combat_score: acc.combat_score,
            shots_fired: acc.shots_fired,
            favorite_weapon: acc.favorite_weapon.clone(),
            player_identity: acc.player_identity.clone(),
            rank_or_tier: acc.rank_or_tier.clone(),
            multikills: acc.multikills,
            aces: acc.aces,
            clutches: acc.clutches,
            mvps: acc.mvps,
            goals: acc.goals,
            goals_conceded: acc.goals_conceded,
            saves: acc.saves,
            objectives: acc.objectives,
            won: acc.won,
            score_for: acc.score_for,
            score_against: acc.score_against,
            kd_ratio: compute_kd(eff_kills, eff_deaths),
            headshot_kill_pct: compute_headshot_kill_percentage(acc.headshots, acc.kills),
            rounds_played: None,
            score_kind: ScoreKind::Unknown,
            acs: None,
            acs_source: AcsSource::Unavailable,
        })
    }

    pub fn ingest_event(&mut self, ev: &Event) -> Option<MatchStatsRecord> {
        self.ingest_event_internal(ev, true)
    }

    fn ingest_event_internal(&mut self, ev: &Event, persist: bool) -> Option<MatchStatsRecord> {
        let game = ev.game.trim().to_lowercase();
        if game.is_empty() || is_non_game_app(&game) {
            return None;
        }
        let is_hud_pixel = ev.source.as_ref() == "valorant_hud"
            || ev.source.as_ref().ends_with("_hud")
            || ev
                .data
                .get("via")
                .and_then(Value::as_str)
                .map(|v| v.starts_with("hud_") || v.starts_with("nv12_hud"))
                .unwrap_or(false);
        if is_hud_pixel && !is_experimental_hud_pixel_enabled() {
            return None;
        }
        if ev.data.get("by_local").and_then(Value::as_bool) == Some(false)
            && ev.data.get("victim_is_local").and_then(Value::as_bool) != Some(true)
            && ev.data.get("assisted_by_local").and_then(Value::as_bool) != Some(true)
        {
            return None;
        }

        let kind = ev.kind.as_str();
        let at_ms = if ev.at_ms > 0 { ev.at_ms } else { now_ms() };

        if kind == "match.official_details" {
            let match_id = ev
                .data
                .get("match_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if match_id.is_empty() {
                return None;
            }
            let kills = ev.data.get("kills").and_then(Value::as_u64).unwrap_or(0) as u32;
            let deaths = ev.data.get("deaths").and_then(Value::as_u64).unwrap_or(0) as u32;
            let assists = ev.data.get("assists").and_then(Value::as_u64).unwrap_or(0) as u32;
            let hs = ev
                .data
                .get("headshots")
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32;
            let bs = ev
                .data
                .get("bodyshots")
                .and_then(Value::as_u64)
                .map(|v| v as u32);
            let ls = ev
                .data
                .get("legshots")
                .and_then(Value::as_u64)
                .map(|v| v as u32);
            let shots_fired = match (bs, ls) {
                (Some(b), Some(l)) => Some(hs.saturating_add(b).saturating_add(l)),
                _ => ev
                    .data
                    .get("shots_fired")
                    .and_then(Value::as_u64)
                    .map(|v| v as u32),
            };
            let hero_clean = clean_hero_display_name(
                &game,
                ev.data.get("hero").and_then(Value::as_str).unwrap_or(""),
            );
            let weapon_clean = clean_weapon_display_name(
                ev.data
                    .get("favorite_weapon")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            );
            let pid_clean = ev
                .data
                .get("player_identity")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let rank_clean = ev
                .data
                .get("rank_or_tier")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let started = ev
                .data
                .get("started_at_ms")
                .and_then(Value::as_u64)
                .unwrap_or(at_ms);
            let ended = ev
                .data
                .get("ended_at_ms")
                .and_then(Value::as_u64)
                .unwrap_or(at_ms);
            let duration_secs = ev
                .data
                .get("duration_secs")
                .and_then(Value::as_u64)
                .unwrap_or_else(|| ended.saturating_sub(started) / 1000);

            let record = normalize_loaded_record(MatchStatsRecord {
                match_id: match_id.clone(),
                game: game.clone(),
                map: ev
                    .data
                    .get("map")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string(),
                mode: ev
                    .data
                    .get("mode")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string(),
                hero_or_team: if hero_clean.is_empty() {
                    None
                } else {
                    Some(hero_clean)
                },
                started_at_ms: started,
                ended_at_ms: ended,
                duration_secs,
                kills,
                deaths,
                assists,
                headshots: hs,
                bodyshots: bs,
                legshots: ls,
                damage_dealt: ev
                    .data
                    .get("damage_dealt")
                    .and_then(Value::as_u64)
                    .map(|v| v as u32),
                combat_score: ev
                    .data
                    .get("combat_score")
                    .and_then(Value::as_u64)
                    .map(|v| v as u32),
                shots_fired,
                favorite_weapon: if weapon_clean.is_empty() {
                    None
                } else {
                    Some(weapon_clean)
                },
                player_identity: pid_clean,
                rank_or_tier: rank_clean,
                multikills: ev
                    .data
                    .get("multikills")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32,
                aces: ev.data.get("aces").and_then(Value::as_u64).unwrap_or(0) as u32,
                clutches: ev.data.get("clutches").and_then(Value::as_u64).unwrap_or(0) as u32,
                mvps: ev.data.get("mvps").and_then(Value::as_u64).unwrap_or(0) as u32,
                goals: 0,
                goals_conceded: 0,
                saves: 0,
                objectives: 0,
                won: ev.data.get("won").and_then(Value::as_bool),
                score_for: ev.data.get("ally_score").and_then(Value::as_i64),
                score_against: ev.data.get("enemy_score").and_then(Value::as_i64),
                kd_ratio: compute_kd(kills, deaths),
                headshot_kill_pct: compute_headshot_kill_percentage(hs, kills),
                rounds_played: ev
                    .data
                    .get("rounds_played")
                    .and_then(Value::as_u64)
                    .filter(|&r| r > 0)
                    .map(|r| r as u32),
                score_kind: match ev.data.get("score_kind").and_then(Value::as_str) {
                    Some("match_total") => ScoreKind::MatchTotal,
                    Some("per_round_average") => ScoreKind::PerRoundAverage,
                    _ => ScoreKind::Unknown,
                },
                acs: None,
                acs_source: AcsSource::Unavailable,
            });

            if is_ghost_match_record(&record) {
                return None;
            }
            if let Some(pos) = self
                .history
                .iter()
                .position(|r| records_overlap(r, &record))
            {
                self.history[pos] = merge_match_records(&self.history[pos], &record);
            } else {
                self.history.push(record.clone());
                self.history.sort_by_key(|r| r.ended_at_ms);
            }
            if persist {
                self.schedule_debounced_save();
            }
            return Some(record);
        }

        if kind == "match.start" {
            let mut prev_finished = None;
            if let Some(existing) = self.active.get(&game) {
                if existing.has_activity {
                    prev_finished = self.finalize_game_internal(&game, at_ms, None, persist, None);
                }
            }
            let mut acc = ActiveMatchAccumulator {
                game: game.clone(),
                started_at_ms: at_ms,
                pid: ev.pid,
                ..Default::default()
            };
            self.apply_metadata(&mut acc, &ev.data);
            self.active.insert(game.clone(), acc);
            if persist {
                if let Some(snap) = self.active.get(&game) {
                    Self::publish_live_snapshot(snap, "INGAME");
                }
            }
            return prev_finished;
        }

        if matches!(kind, "match.end" | "match.leave" | "game.stopped") {
            clear_live_game_state_snapshot();
            if self.active.contains_key(&game) {
                if let Some(acc) = self.active.get_mut(&game) {
                    if ev.pid.is_some() {
                        acc.pid = ev.pid;
                    }
                    Self::apply_metadata_static(acc, &ev.data);
                    acc.ingest_canonical_event(kind, 1);
                    if kind == "match.end" {
                        acc.event_counts.insert("__ended_cleanly".to_string(), 1);
                    }
                    if let Some(tk) = ev.data.get("total_kills").and_then(Value::as_u64) {
                        acc.kills = acc.kills.max(tk as u32);
                        acc.has_activity = true;
                    }
                    if let Some(td) = ev.data.get("total_deaths").and_then(Value::as_u64) {
                        acc.deaths = acc.deaths.max(td as u32);
                        acc.has_activity = true;
                    }
                    if let Some(ta) = ev.data.get("total_assists").and_then(Value::as_u64) {
                        acc.assists = acc.assists.max(ta as u32);
                        acc.has_activity = true;
                    }
                    if let Some(gf) = ev.data.get("goals_for").and_then(Value::as_u64) {
                        acc.goals = acc.goals.max(gf as u32);
                        acc.score_for = Some(gf as i64);
                        acc.has_activity = true;
                    }
                    if let Some(ga) = ev.data.get("goals_against").and_then(Value::as_u64) {
                        acc.goals_conceded = acc.goals_conceded.max(ga as u32);
                        acc.score_against = Some(ga as i64);
                        acc.has_activity = true;
                    }
                }
                let won_opt = ev.data.get("won").and_then(Value::as_bool);
                return self.finalize_game_internal(&game, at_ms, won_opt, persist, None);
            }
            return None;
        }

        let acc = self
            .active
            .entry(game.clone())
            .or_insert_with(|| ActiveMatchAccumulator {
                game: game.clone(),
                started_at_ms: at_ms,
                pid: ev.pid,
                ..Default::default()
            });
        if ev.pid.is_some() {
            acc.pid = ev.pid;
        }
        Self::apply_metadata_static(acc, &ev.data);

        match kind {
            "presence.update" | "player_stats" | "match.map_load" | "update_state" => {
                if let Some(k) = ev.data.get("kills").and_then(Value::as_u64) {
                    let entry = acc.event_counts.entry("__presence_kills".to_string()).or_insert(0);
                    *entry = (*entry).max(k as u32);
                    let pk = *entry;
                    let ik = acc.event_counts.get("__inc_kills").copied().unwrap_or(0);
                    acc.kills = pk.max(ik);
                    if k > 0 {
                        acc.has_activity = true;
                    }
                }
                if let Some(d) = ev.data.get("deaths").and_then(Value::as_u64) {
                    let entry = acc.event_counts.entry("__presence_deaths".to_string()).or_insert(0);
                    *entry = (*entry).max(d as u32);
                    let pd = *entry;
                    let id = acc.event_counts.get("__inc_deaths").copied().unwrap_or(0);
                    acc.deaths = pd.max(id);
                    if d > 0 {
                        acc.has_activity = true;
                    }
                }
                if let Some(a) = ev.data.get("assists").and_then(Value::as_u64) {
                    let entry = acc.event_counts.entry("__presence_assists".to_string()).or_insert(0);
                    *entry = (*entry).max(a as u32);
                    let pa = *entry;
                    let ia = acc.event_counts.get("__inc_assists").copied().unwrap_or(0);
                    acc.assists = pa.max(ia);
                    if a > 0 {
                        acc.has_activity = true;
                    }
                }
                if let Some(m) = ev.data.get("mvps").and_then(Value::as_u64) {
                    acc.mvps = acc.mvps.max(m as u32);
                }
                if let Some(cs) = ev
                    .data
                    .get("acs")
                    .or_else(|| ev.data.get("combat_score"))
                    .and_then(Value::as_u64)
                {
                    if (1..=600).contains(&cs) {
                        acc.combat_score = Some(acc.combat_score.unwrap_or(0).max(cs as u32));
                    }
                }
            }
            "player.kill" => {
                let is_merged = ev
                    .data
                    .get("merged")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if is_merged {
                    if ev.data.get("headshot").and_then(Value::as_bool) == Some(true) {
                        acc.headshots = acc.headshots.saturating_add(1).min(acc.kills.max(1));
                        acc.event_counts
                            .insert("__last_hs_ms".to_string(), (at_ms & 0xFFFF_FFFF) as u32);
                    }
                } else {
                    let count = ev
                        .data
                        .get("count")
                        .and_then(Value::as_u64)
                        .unwrap_or(1)
                        .max(1) as u32;
                    let entry = acc.event_counts.entry("__inc_kills".to_string()).or_insert(0);
                    if let Some(tot) = ev.data.get("total").and_then(Value::as_u64) {
                        *entry = (*entry).max(tot as u32);
                    } else {
                        *entry = entry.saturating_add(count);
                    }
                    let ik = *entry;
                    let pk = acc.event_counts.get("__presence_kills").copied().unwrap_or(0);
                    acc.kills = ik.max(pk);

                    if ev.data.get("headshot").and_then(Value::as_bool) == Some(true) {
                        acc.headshots = acc.headshots.saturating_add(1);
                        let ev_at = ev.data.get("at_ms").and_then(Value::as_u64).unwrap_or(at_ms);
                        acc.event_counts
                            .insert("__last_hs_ms".to_string(), (ev_at & 0xFFFF_FFFF) as u32);
                    } else if let Some(hs_batch) =
                        ev.data.get("headshots_in_batch").and_then(Value::as_u64)
                    {
                        acc.headshots = acc.headshots.saturating_add(hs_batch as u32);
                    }
                    if ev.data.get("legshot").and_then(Value::as_bool) == Some(true) {
                        acc.legshots = Some(acc.legshots.unwrap_or(0).saturating_add(count));
                    } else if let Some(ls) = ev.data.get("legshots").and_then(Value::as_u64) {
                        acc.legshots = Some(acc.legshots.unwrap_or(0).saturating_add(ls as u32));
                    }
                    if ev.data.get("bodyshot").and_then(Value::as_bool) == Some(true) {
                        acc.bodyshots = Some(acc.bodyshots.unwrap_or(0).saturating_add(count));
                    } else if let Some(bs) = ev.data.get("bodyshots").and_then(Value::as_u64) {
                        acc.bodyshots = Some(acc.bodyshots.unwrap_or(0).saturating_add(bs as u32));
                    }
                }
                if let Some(tot_dmg) = ev.data.get("total_damage").and_then(Value::as_u64) {
                    acc.damage_dealt = Some(acc.damage_dealt.unwrap_or(0).max(tot_dmg as u32));
                } else if let Some(rdmg) = ev.data.get("round_dmg").and_then(Value::as_u64) {
                    let r_num = ev
                        .data
                        .get("round")
                        .or_else(|| ev.data.get("rounds_played"))
                        .and_then(Value::as_u64)
                        .unwrap_or(1) as u32;
                    let key = format!("__rdmg_{r_num}");
                    let prev_r = acc.event_counts.get(&key).copied().unwrap_or(0);
                    if (rdmg as u32) > prev_r {
                        let diff = (rdmg as u32) - prev_r;
                        acc.event_counts.insert(key, rdmg as u32);
                        acc.damage_dealt = Some(acc.damage_dealt.unwrap_or(0).saturating_add(diff));
                    }
                } else if let Some(dmg) = ev.data.get("damage").and_then(Value::as_u64) {
                    if !is_merged {
                        acc.damage_dealt =
                            Some(acc.damage_dealt.unwrap_or(0).saturating_add(dmg as u32));
                    }
                }
                acc.has_activity = true;
            }
            "player.death" => {
                let count = ev
                    .data
                    .get("count")
                    .and_then(Value::as_u64)
                    .unwrap_or(1)
                    .max(1) as u32;
                let entry = acc.event_counts.entry("__inc_deaths".to_string()).or_insert(0);
                if let Some(tot) = ev.data.get("total").and_then(Value::as_u64) {
                    *entry = (*entry).max(tot as u32);
                } else {
                    *entry = entry.saturating_add(count);
                }
                let id = *entry;
                let pd = acc.event_counts.get("__presence_deaths").copied().unwrap_or(0);
                acc.deaths = id.max(pd);
                acc.has_activity = true;
            }
            "player.assist" => {
                let count = ev
                    .data
                    .get("count")
                    .and_then(Value::as_u64)
                    .unwrap_or(1)
                    .max(1) as u32;
                let entry = acc.event_counts.entry("__inc_assists".to_string()).or_insert(0);
                if let Some(tot) = ev.data.get("total").and_then(Value::as_u64) {
                    *entry = (*entry).max(tot as u32);
                } else {
                    *entry = entry.saturating_add(count);
                }
                let ia = *entry;
                let pa = acc.event_counts.get("__presence_assists").copied().unwrap_or(0);
                acc.assists = ia.max(pa);
                acc.has_activity = true;
            }
            "player.headshot" => {
                let is_merged = ev
                    .data
                    .get("merged")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let ev_at = ev.data.get("at_ms").and_then(Value::as_u64).unwrap_or(at_ms);
                let last_hs = acc.event_counts.get("__last_hs_ms").copied();
                if !is_merged && last_hs != Some((ev_at & 0xFFFF_FFFF) as u32) {
                    acc.headshots = acc.headshots.saturating_add(1);
                }
                acc.has_activity = true;
            }
            "player.multikill" => {
                let r_num = ev
                    .data
                    .get("round")
                    .or_else(|| ev.data.get("rounds_played"))
                    .and_then(Value::as_u64)
                    .map(|v| (v as u32).max(1));
                if let Some(rn) = r_num {
                    let prev_rn = acc.event_counts.get("__last_mk_round").copied().unwrap_or(0);
                    if rn != prev_rn {
                        acc.event_counts.insert("__last_mk_round".to_string(), rn);
                        acc.multikills = acc.multikills.saturating_add(1);
                    }
                } else {
                    acc.multikills = acc.multikills.saturating_add(1);
                }
                acc.has_activity = true;
            }
            "player.ace" | "sport.hat_trick" => {
                let is_tactical = matches!(
                    game.as_str(),
                    "valorant" | "cs2" | "rainbow_six_siege"
                );
                let rk = ev
                    .data
                    .get("round_kills")
                    .or_else(|| ev.data.get("count"))
                    .and_then(Value::as_u64)
                    .unwrap_or(5) as u32;
                if !is_tactical || rk >= 5 {
                    let r_num = ev
                        .data
                        .get("round")
                        .or_else(|| ev.data.get("rounds_played"))
                        .and_then(Value::as_u64)
                        .map(|v| (v as u32).max(1));
                    if let Some(rn) = r_num {
                        let prev_rn = acc.event_counts.get("__last_ace_round").copied().unwrap_or(0);
                        if rn != prev_rn {
                            acc.event_counts.insert("__last_ace_round".to_string(), rn);
                            acc.aces = acc.aces.saturating_add(1);
                        }
                    } else {
                        acc.aces = acc.aces.saturating_add(1);
                    }
                }
                acc.has_activity = true;
            }
            "player.clutch" => {
                let unverified_round_end = ev.data.get("won").map_or(false, Value::is_null);
                if !unverified_round_end {
                    let r_num = ev
                        .data
                        .get("round")
                        .or_else(|| ev.data.get("rounds_played"))
                        .and_then(Value::as_u64)
                        .map(|v| (v as u32).max(1));
                    if let Some(rn) = r_num {
                        let prev_rn = acc.event_counts.get("__last_clutch_round").copied().unwrap_or(0);
                        if rn != prev_rn {
                            acc.event_counts.insert("__last_clutch_round".to_string(), rn);
                            acc.clutches = acc.clutches.saturating_add(1);
                        }
                    } else {
                        acc.clutches = acc.clutches.saturating_add(1);
                    }
                }
                acc.has_activity = true;
            }
            "player.mvp" | "match.mvp" => {
                if let Some(tot) = ev.data.get("total").and_then(Value::as_u64) {
                    acc.mvps = acc.mvps.max(tot as u32);
                } else {
                    acc.mvps = acc.mvps.saturating_add(1);
                }
                acc.has_activity = true;
            }
            "sport.goal" => {
                let count = ev
                    .data
                    .get("count")
                    .and_then(Value::as_u64)
                    .unwrap_or(1)
                    .max(1) as u32;
                if let Some(tot) = ev.data.get("goals").and_then(Value::as_u64) {
                    acc.goals = acc.goals.max(tot as u32);
                } else {
                    acc.goals = acc.goals.saturating_add(count);
                }
                if let Some(sf) = ev.data.get("shots").and_then(Value::as_u64) {
                    acc.shots_fired = Some(acc.shots_fired.unwrap_or(0).max(sf as u32));
                }
                acc.has_activity = true;
            }
            "sport.goal_conceded" => {
                let count = ev
                    .data
                    .get("count")
                    .and_then(Value::as_u64)
                    .unwrap_or(1)
                    .max(1) as u32;
                if let Some(tot) = ev.data.get("goals_against").and_then(Value::as_u64) {
                    acc.goals_conceded = acc.goals_conceded.max(tot as u32);
                } else {
                    acc.goals_conceded = acc.goals_conceded.saturating_add(count);
                }
                acc.has_activity = true;
            }
            "sport.epic_save" => {
                let count = ev
                    .data
                    .get("count")
                    .and_then(Value::as_u64)
                    .unwrap_or(1)
                    .max(1) as u32;
                if let Some(tot) = ev.data.get("saves").and_then(Value::as_u64) {
                    acc.saves = acc.saves.max(tot as u32);
                } else {
                    acc.saves = acc.saves.saturating_add(count);
                }
                acc.has_activity = true;
            }
            "objective.secured" | "objective.first_blood" | "bomb.planted" | "bomb.defused" => {
                acc.objectives = acc.objectives.saturating_add(1);
                acc.has_activity = true;
            }
            _ => {}
        }

        if persist {
            if let Some(snap) = self.active.get(&game) {
                Self::publish_live_snapshot(snap, "LIVE");
            }
        }

        None
    }

    fn publish_live_snapshot(acc: &ActiveMatchAccumulator, phase: &str) {
        let snap = LiveGameStateSnapshot {
            active_game: acc.game.clone(),
            phase: phase.to_string(),
            map: acc.map.clone(),
            mode: acc.mode.clone(),
            hero_or_agent: acc.hero_or_team.clone().unwrap_or_default(),
            weapon_or_loadout: acc.favorite_weapon.clone().unwrap_or_default(),
            player_identity: acc.player_identity.clone().unwrap_or_default(),
            score_for: acc.score_for,
            score_against: acc.score_against,
            kills: acc.kills,
            deaths: acc.deaths,
            assists: acc.assists,
            headshots: acc.headshots,
            bodyshots: acc.bodyshots,
            legshots: acc.legshots,
            damage_dealt: acc.damage_dealt,
            combat_score: acc.combat_score,
            goals: acc.goals,
            saves: acc.saves,
            updated_at_ms: now_ms(),
            pid: acc.pid,
        };
        if cfg!(test) {
            crate::tracker::persist_live_game_state_snapshot_to(&crate::tracker::resolve_live_game_state_path(), &snap);
        } else {
            persist_live_game_state_snapshot(&snap);
        }
    }

    fn apply_metadata(&self, acc: &mut ActiveMatchAccumulator, data: &Value) {
        Self::apply_metadata_static(acc, data);
    }

    fn apply_metadata_static(acc: &mut ActiveMatchAccumulator, data: &Value) {
        if data.get("by_local").and_then(Value::as_bool) == Some(false) {
            return;
        }
        if let Some(m) = data
            .get("map")
            .or_else(|| data.get("arena"))
            .or_else(|| data.get("stadium"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && !is_menu_or_invalid_map_name(s))
        {
            acc.map = m.to_string();
        }
        if let Some(md) = data
            .get("mode")
            .or_else(|| data.get("queue_id"))
            .or_else(|| data.get("playlist"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let norm_md = normalize_game_mode(&acc.game, md);
            if !norm_md.is_empty() {
                acc.mode = norm_md;
            }
        }
        if acc.game == "cs2" {
            if let Some(tm) = data.get("team").and_then(Value::as_str).map(str::trim) {
                if tm.eq_ignore_ascii_case("CT") {
                    acc.event_counts.insert("__last_cs2_side".to_string(), 1);
                } else if tm.eq_ignore_ascii_case("T") {
                    acc.event_counts.insert("__last_cs2_side".to_string(), 2);
                }
            }
        }
        let primary_char = data
            .get("hero")
            .or_else(|| data.get("champion"))
            .or_else(|| data.get("operator"))
            .or_else(|| data.get("character"))
            .or_else(|| data.get("agent"))
            .or_else(|| data.get("car"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let fallback_team = if primary_char.is_none()
            && (acc.game == "cs2" || is_sports_or_football_game(&acc.game))
            && acc.game != "rocket_league"
        {
            data.get("team")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        } else {
            None
        };
        if let Some(ht) = primary_char.or(fallback_team) {
            let cleaned = clean_hero_display_name(&acc.game, ht);
            if !cleaned.is_empty() {
                let is_authoritative = data.get("via").and_then(Value::as_str) == Some("riot_local")
                    || data.get("official").and_then(Value::as_bool) == Some(true);
                let cnt = acc.hero_counts.entry(cleaned.clone()).or_insert(0);
                *cnt = cnt.saturating_add(1);
                if is_authoritative {
                    acc.hero_or_team = Some(cleaned);
                } else if let Some((best_hero, _)) = acc.hero_counts.iter().max_by(|a, b| {
                    a.1.cmp(b.1).then_with(|| {
                        let a_is_latest = a.0 == &cleaned;
                        let b_is_latest = b.0 == &cleaned;
                        a_is_latest.cmp(&b_is_latest)
                    })
                }) {
                    acc.hero_or_team = Some(best_hero.clone());
                } else {
                    acc.hero_or_team = Some(cleaned);
                }
            }
        }
        if let Some(wp) = data
            .get("weapon")
            .or_else(|| data.get("weapon_0"))
            .or_else(|| data.get("favorite_weapon"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let cleaned_wp = clean_weapon_display_name(wp);
            if !cleaned_wp.is_empty() {
                *acc.weapon_counts.entry(cleaned_wp.clone()).or_insert(0) += 1;
                if let Some((best_w, _)) = acc.weapon_counts.iter().max_by(|a, b| {
                    a.1.cmp(b.1).then_with(|| {
                        let a_is_latest = a.0 == &cleaned_wp;
                        let b_is_latest = b.0 == &cleaned_wp;
                        a_is_latest.cmp(&b_is_latest)
                    })
                }) {
                    acc.favorite_weapon = Some(best_w.clone());
                } else {
                    acc.favorite_weapon = Some(cleaned_wp);
                }
            }
        }
        if let Some(pid_str) = data
            .get("player_identity")
            .or_else(|| data.get("player_name"))
            .or_else(|| data.get("riot_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            acc.player_identity = Some(pid_str.to_string());
        }
        if let Some(w) = data.get("won").and_then(Value::as_bool) {
            acc.won = Some(w);
        }
        if let (Some(ct), Some(t)) = (
            data.get("ct").and_then(Value::as_i64),
            data.get("t").and_then(Value::as_i64),
        ) {
            let last_side = acc.event_counts.get("__last_cs2_side").copied().unwrap_or(0);
            let is_t_side = if last_side == 2 {
                true
            } else if last_side == 1 {
                false
            } else {
                acc.hero_or_team
                    .as_deref()
                    .map(|s| s.eq_ignore_ascii_case("T"))
                    .unwrap_or(false)
            };
            if is_t_side {
                acc.score_for = Some(t);
                acc.score_against = Some(ct);
            } else {
                acc.score_for = Some(ct);
                acc.score_against = Some(t);
            }
        }
        if let (Some(ally), Some(enemy)) = (
            data.get("ally_score").and_then(Value::as_i64),
            data.get("enemy_score").and_then(Value::as_i64),
        ) {
            acc.score_for = Some(ally);
            acc.score_against = Some(enemy);
        }
    }

    pub fn finalize_game(
        &mut self,
        game: &str,
        ended_at_ms: u64,
        explicit_won: Option<bool>,
    ) -> Option<MatchStatsRecord> {
        clear_live_game_state_snapshot();
        self.finalize_game_internal(game, ended_at_ms, explicit_won, true, None)
    }

    fn finalize_game_internal(
        &mut self,
        game: &str,
        ended_at_ms: u64,
        explicit_won: Option<bool>,
        persist: bool,
        forced_id: Option<String>,
    ) -> Option<MatchStatsRecord> {
        let acc = self.active.remove(game)?;
        if is_non_game_app(&acc.game) || is_menu_or_invalid_map_name(&acc.map) {
            return None;
        }
        let total_events = acc.kills
            + acc.deaths
            + acc.assists
            + acc.goals
            + acc.goals_conceded
            + acc.saves
            + acc.objectives
            + acc.mvps
            + acc.aces
            + acc.clutches
            + acc.multikills;
        let has_match_context = if is_sports_or_football_game(&acc.game) {
            acc.has_activity
                || total_events > 0
                || explicit_won.is_some()
                || acc.won.is_some()
                || acc.score_for.is_some()
                || acc.score_against.is_some()
                || !acc.map.is_empty()
        } else {
            total_events > 0 || acc.damage_dealt.unwrap_or(0) > 0 || explicit_won.is_some()
        };
        if !has_match_context {
            return None;
        }

        self.seq = self.seq.wrapping_add(1);
        let end_ms = ended_at_ms.max(acc.started_at_ms);
        let duration_secs = end_ms.saturating_sub(acc.started_at_ms) / 1000;
        let ended_cleanly = acc.event_counts.get("__ended_cleanly").copied().unwrap_or(0) > 0;
        let won = explicit_won.or(acc.won).or_else(|| {
            match (acc.score_for, acc.score_against) {
                (Some(sf), Some(sa)) if sf != sa => {
                    if acc.game == "cs2" || acc.game == "valorant" {
                        if ended_cleanly || sf.max(sa) >= 13 {
                            Some(sf > sa)
                        } else {
                            None
                        }
                    } else if ended_cleanly {
                        Some(sf > sa)
                    } else {
                        None
                    }
                }
                _ => None,
            }
        });
        let is_sports = is_sports_or_football_game(&acc.game);
        let det_key = forced_id.unwrap_or_else(|| {
            if persist {
                format!("{}_{}_{}", acc.game, end_ms, self.seq)
            } else {
                format!(
                    "{}_{}_{}_{}_{}_{}",
                    acc.game, acc.map, acc.started_at_ms, end_ms, acc.kills, acc.deaths
                )
            }
        });
        if self.deleted_ids.contains(&det_key) {
            return None;
        }
        if !persist && self.history.iter().any(|r| r.match_id == det_key) {
            return None;
        }

        let record = normalize_loaded_record(MatchStatsRecord {
            match_id: det_key,
            game: acc.game,
            map: acc.map,
            mode: acc.mode,
            hero_or_team: acc.hero_or_team,
            started_at_ms: acc.started_at_ms,
            ended_at_ms: end_ms,
            duration_secs,
            kills: if is_sports { 0 } else { acc.kills },
            deaths: if is_sports { 0 } else { acc.deaths },
            assists: acc.assists,
            headshots: acc.headshots,
            bodyshots: acc.bodyshots,
            legshots: acc.legshots,
            damage_dealt: acc.damage_dealt,
            combat_score: acc.combat_score,
            shots_fired: acc.shots_fired,
            favorite_weapon: acc.favorite_weapon,
            player_identity: acc.player_identity,
            rank_or_tier: acc.rank_or_tier,
            multikills: acc.multikills,
            aces: acc.aces,
            clutches: acc.clutches,
            mvps: acc.mvps,
            goals: acc.goals,
            goals_conceded: acc.goals_conceded,
            saves: acc.saves,
            objectives: acc.objectives,
            won,
            score_for: acc.score_for,
            score_against: acc.score_against,
            kd_ratio: if is_sports {
                compute_kd(acc.goals, acc.goals_conceded)
            } else {
                compute_kd(acc.kills, acc.deaths)
            },
            headshot_kill_pct: compute_headshot_kill_percentage(acc.headshots, acc.kills),
            rounds_played: None,
            score_kind: ScoreKind::Unknown,
            acs: None,
            acs_source: AcsSource::Unavailable,
        });

        if is_ghost_match_record(&record) {
            return None;
        }

        if let Some(pos) = self
            .history
            .iter()
            .position(|r| records_overlap(r, &record))
        {
            let merged = merge_match_records(&self.history[pos], &record);
            self.history[pos] = merged.clone();
            self.history.sort_by_key(|r| r.ended_at_ms);
            if persist {
                self.schedule_debounced_save();
            }
            return Some(merged);
        }

        self.history.push(record.clone());
        self.history.sort_by_key(|r| r.ended_at_ms);
        if persist {
            self.schedule_debounced_save();
        }
        Some(record)
    }

    pub fn summary_for_days(&self, days: u32, reference_now_ms: u64) -> MonthlyStatsSummary {
        self.summary_for_days_filtered(days, None, reference_now_ms)
    }

    pub fn monthly_summary(&self) -> MonthlyStatsSummary {
        self.summary_for_days(30, now_ms())
    }

    pub fn add_or_update_custom_match(&mut self, mut record: MatchStatsRecord) -> MatchStatsRecord {
        let cur_ms = now_ms();
        if record.ended_at_ms == 0 {
            record.ended_at_ms = cur_ms;
        }
        if record.started_at_ms == 0 {
            let dur_ms = record.duration_secs * 1000;
            record.started_at_ms = record.ended_at_ms.saturating_sub(dur_ms);
        }
        if record.duration_secs == 0 && record.ended_at_ms > record.started_at_ms {
            record.duration_secs = (record.ended_at_ms - record.started_at_ms) / 1000;
        }
        record = normalize_loaded_record(record);
        if record.won.is_none() {
            if let (Some(sf), Some(sa)) = (record.score_for, record.score_against) {
                if sf != sa {
                    record.won = Some(sf > sa);
                }
            }
        }
        if record.match_id.trim().is_empty() {
            self.seq = self.seq.wrapping_add(1);
            record.match_id = format!("{}_{}_{}", record.game, record.ended_at_ms, self.seq);
        }
        self.deleted_ids.remove(&record.match_id);
        if let Some(pos) = self.history.iter().position(|r| r.match_id == record.match_id) {
            self.history[pos] = record.clone();
            self.history.sort_by_key(|r| r.ended_at_ms);
        } else {
            self.history.push(record.clone());
            self.history.sort_by_key(|r| r.ended_at_ms);
        }
        self.schedule_debounced_save();
        record
    }

    pub fn delete_match(&mut self, match_id: &str) -> bool {
        let trimmed = match_id.trim();
        if !trimmed.is_empty() {
            self.deleted_ids.insert(trimmed.to_string());
        }
        let before = self.history.len();
        self.history.retain(|r| r.match_id != trimmed);
        let removed = self.history.len() < before;
        if removed {
            self.schedule_debounced_save();
        }
        removed
    }

    pub fn summary_for_days_filtered(
        &self,
        days: u32,
        game_filter: Option<&str>,
        reference_now_ms: u64,
    ) -> MonthlyStatsSummary {
        self.summary_for_days_filtered_with_options(days, game_filter, reference_now_ms, true)
    }

    pub fn summary_for_days_filtered_with_options(
        &self,
        days: u32,
        game_filter: Option<&str>,
        reference_now_ms: u64,
        include_estimated: bool,
    ) -> MonthlyStatsSummary {
        let window_days = days;
        let cutoff_ms = if days == 0 {
            0
        } else {
            let window_ms = (days as u64).saturating_mul(86_400_000);
            reference_now_ms.saturating_sub(window_ms)
        };
        let g_filter = game_filter
            .map(str::trim)
            .filter(|s| {
                !s.is_empty()
                    && !s.eq_ignore_ascii_case("all")
                    && !s.eq_ignore_ascii_case("all games")
                    && !s.eq_ignore_ascii_case("all played games")
            })
            .map(str::to_lowercase);

        let mut summary = MonthlyStatsSummary {
            window_days,
            generated_at_ms: reference_now_ms,
            ..Default::default()
        };

        let mut overall_hero_stats: HashMap<String, (u32, u32, u64)> = HashMap::new();
        let mut overall_weapon_counts: HashMap<String, u32> = HashMap::new();
        let mut overall_map_counts: HashMap<String, u32> = HashMap::new();
        let mut combat_score_sum = 0u64;
        let mut combat_score_count = 0u64;
        let mut per_game_cs: HashMap<String, (u64, u64)> = HashMap::new();
        let mut per_game_zoned_hs: HashMap<String, u32> = HashMap::new();
        let mut per_game_hs_kills: HashMap<String, (u32, u32)> = HashMap::new();
        let mut summary_hs_kill_num = 0u32;
        let mut summary_hs_kill_den = 0u32;
        let mut per_game_hero_recency: HashMap<(String, String), (u32, u64)> = HashMap::new();
        let mut summary_zoned_headshots = 0u32;
        let mut summary_has_zoned_hits = false;

        let active_identities = discover_all_local_identities();
        for rec in self.history.iter().filter(|r| r.ended_at_ms >= cutoff_ms) {
            if is_ghost_match_record(rec) {
                continue;
            }
            if !crate::core::identity::identity_matches_active_launcher_account(
                &rec.game,
                rec.player_identity.as_deref(),
                &active_identities,
            ) {
                continue;
            }
            let g_entry = summary
                .per_game
                .entry(rec.game.clone())
                .or_insert_with(|| GamePeriodStats {
                    game: rec.game.clone(),
                    ..Default::default()
                });
            g_entry.matches_played += 1;
            g_entry.total_duration_secs += rec.duration_secs;
            match rec.won {
                Some(true) => g_entry.wins += 1,
                Some(false) => g_entry.losses += 1,
                None => {}
            }
            g_entry.kills += rec.kills;
            g_entry.deaths += rec.deaths;
            g_entry.assists += rec.assists;
            g_entry.clutches += rec.clutches;
            g_entry.aces += rec.aces;
            g_entry.headshots += rec.headshots;
            if let (Some(bs), Some(ls)) = (rec.bodyshots, rec.legshots) {
                if rec.headshots.saturating_add(bs).saturating_add(ls) > 0 {
                    *per_game_zoned_hs.entry(rec.game.clone()).or_insert(0) += rec.headshots;
                    g_entry.bodyshots = Some(g_entry.bodyshots.unwrap_or(0).saturating_add(bs));
                    g_entry.legshots = Some(g_entry.legshots.unwrap_or(0).saturating_add(ls));
                }
            } else {
                if let Some(bs) = rec.bodyshots {
                    g_entry.bodyshots = Some(g_entry.bodyshots.unwrap_or(0).saturating_add(bs));
                }
                if let Some(ls) = rec.legshots {
                    g_entry.legshots = Some(g_entry.legshots.unwrap_or(0).saturating_add(ls));
                }
            }
            if let Some(dmg) = rec.damage_dealt {
                g_entry.damage_dealt = Some(g_entry.damage_dealt.unwrap_or(0).saturating_add(dmg));
            }
            if (rec.bodyshots.is_none() && rec.legshots.is_none() || rec.headshots <= rec.kills)
                && rec.kills > 0
            {
                let hsk = per_game_hs_kills.entry(rec.game.clone()).or_insert((0, 0));
                hsk.0 = hsk.0.saturating_add(rec.headshots.min(rec.kills));
                hsk.1 = hsk.1.saturating_add(rec.kills);
            }
            if game_stats_capabilities(&rec.game).has_combat_score
                && rec.acs_source != AcsSource::Unavailable
            {
                if let Some(acs_val) = rec.acs.filter(|v| v.is_finite() && *v > 0.0) {
                    let r_weight = rec.rounds_played.filter(|&r| r > 0).map(u64::from).unwrap_or_else(|| {
                        match (rec.score_for, rec.score_against) {
                            (Some(sf), Some(sa)) if sf + sa > 0 => (sf + sa).max(1) as u64,
                            _ => 1,
                        }
                    });
                    let entry = per_game_cs.entry(rec.game.clone()).or_insert((0, 0));
                    entry.0 += (acs_val.round() as u64) * r_weight;
                    entry.1 += r_weight;
                }
            }
            g_entry.multikills += rec.multikills;
            g_entry.mvps += rec.mvps;
            g_entry.goals += rec.goals;
            g_entry.goals_conceded += rec.goals_conceded;
            g_entry.saves += rec.saves;
            if let Some(sf) = rec.shots_fired {
                g_entry.shots_fired = Some(g_entry.shots_fired.unwrap_or(0).saturating_add(sf));
            }
            g_entry.objectives += rec.objectives;

            let m_clean = rec.map.trim();
            if !m_clean.is_empty() && !m_clean.eq_ignore_ascii_case("unknown") {
                *g_entry.map_counts.entry(m_clean.to_string()).or_insert(0) += 1;
            }
            if let Some(ref hero) = rec.hero_or_team {
                let h_clean = clean_hero_display_name(&rec.game, hero);
                if !h_clean.is_empty() {
                    *g_entry.hero_counts.entry(h_clean.clone()).or_insert(0) += 1;
                    let hr = per_game_hero_recency
                        .entry((rec.game.clone(), h_clean))
                        .or_insert((0, 0));
                    if rec.won == Some(true) {
                        hr.0 += 1;
                    }
                    hr.1 = hr.1.max(rec.ended_at_ms);
                }
            }
            if let Some(ref weapon) = rec.favorite_weapon {
                let w_clean = clean_weapon_display_name(weapon);
                if !w_clean.is_empty() {
                    *g_entry.weapon_counts.entry(w_clean).or_insert(0) += 1;
                }
            }

            if let Some(ref gf) = g_filter {
                if !rec.game.eq_ignore_ascii_case(gf) {
                    continue;
                }
            }

            summary.total_matches += 1;
            summary.total_duration_secs += rec.duration_secs;
            match rec.won {
                Some(true) => summary.wins += 1,
                Some(false) => summary.losses += 1,
                None => {}
            }
            summary.total_kills += rec.kills;
            summary.total_deaths += rec.deaths;
            summary.total_assists += rec.assists;
            summary.total_clutches += rec.clutches;
            summary.total_aces += rec.aces;
            summary.total_headshots += rec.headshots;
            if let (Some(bs), Some(ls)) = (rec.bodyshots, rec.legshots) {
                if rec.headshots.saturating_add(bs).saturating_add(ls) > 0 {
                    summary_zoned_headshots = summary_zoned_headshots.saturating_add(rec.headshots);
                    summary.total_bodyshots =
                        Some(summary.total_bodyshots.unwrap_or(0).saturating_add(bs));
                    summary.total_legshots =
                        Some(summary.total_legshots.unwrap_or(0).saturating_add(ls));
                    summary_has_zoned_hits = true;
                }
            } else {
                if let Some(bs) = rec.bodyshots {
                    summary.total_bodyshots =
                        Some(summary.total_bodyshots.unwrap_or(0).saturating_add(bs));
                }
                if let Some(ls) = rec.legshots {
                    summary.total_legshots =
                        Some(summary.total_legshots.unwrap_or(0).saturating_add(ls));
                }
            }
            if let Some(dmg) = rec.damage_dealt {
                summary.total_damage_dealt =
                    Some(summary.total_damage_dealt.unwrap_or(0).saturating_add(dmg));
            }
            if (rec.bodyshots.is_none() && rec.legshots.is_none() || rec.headshots <= rec.kills)
                && rec.kills > 0
            {
                summary_hs_kill_num =
                    summary_hs_kill_num.saturating_add(rec.headshots.min(rec.kills));
                summary_hs_kill_den = summary_hs_kill_den.saturating_add(rec.kills);
            }
            if game_stats_capabilities(&rec.game).has_combat_score
                && rec.acs_source != AcsSource::Unavailable
            {
                if let Some(acs_val) = rec.acs.filter(|v| v.is_finite() && *v > 0.0) {
                    let r_weight = rec.rounds_played.filter(|&r| r > 0).map(u64::from).unwrap_or_else(|| {
                        match (rec.score_for, rec.score_against) {
                            (Some(sf), Some(sa)) if sf + sa > 0 => (sf + sa).max(1) as u64,
                            _ => 1,
                        }
                    });
                    combat_score_sum += (acs_val.round() as u64) * r_weight;
                    combat_score_count += r_weight;
                }
            }
            summary.total_multikills += rec.multikills;
            summary.total_mvps += rec.mvps;
            summary.total_goals += rec.goals;
            summary.total_goals_conceded += rec.goals_conceded;
            summary.total_saves += rec.saves;
            if let Some(sf) = rec.shots_fired {
                summary.total_shots_fired =
                    Some(summary.total_shots_fired.unwrap_or(0).saturating_add(sf));
            }
            summary.total_objectives += rec.objectives;

            if !m_clean.is_empty() && !m_clean.eq_ignore_ascii_case("unknown") {
                *overall_map_counts.entry(m_clean.to_string()).or_insert(0) += 1;
            }
            if let Some(ref hero) = rec.hero_or_team {
                let h_clean = clean_hero_display_name(&rec.game, hero);
                if !h_clean.is_empty() {
                    let entry = overall_hero_stats.entry(h_clean).or_insert((0, 0, 0));
                    entry.0 += 1;
                    if rec.won == Some(true) {
                        entry.1 += 1;
                    }
                    entry.2 = entry.2.max(rec.ended_at_ms);
                }
            }
            if let Some(ref weapon) = rec.favorite_weapon {
                let w_clean = clean_weapon_display_name(weapon);
                if !w_clean.is_empty() {
                    *overall_weapon_counts.entry(w_clean).or_insert(0) += 1;
                }
            }
        }

        summary.win_rate_pct = compute_win_rate(summary.wins, summary.losses);
        summary.overall_kd = compute_kd(summary.total_kills, summary.total_deaths);
        let summary_hits = compute_hit_percentages(
            if summary_has_zoned_hits {
                Some(summary_zoned_headshots)
            } else if summary.total_bodyshots.is_some() && summary.total_legshots.is_some() {
                Some(summary.total_headshots)
            } else {
                None
            },
            summary.total_bodyshots,
            summary.total_legshots,
        );
        summary.headshot_pct = summary_hits.headshot_pct;
        summary.bodyshot_pct = summary_hits.bodyshot_pct;
        summary.legshot_pct = summary_hits.legshot_pct;
        summary.headshot_kill_pct =
            compute_headshot_kill_percentage(summary_hs_kill_num, summary_hs_kill_den);
        let _ = (combat_score_sum, combat_score_count);
        let summary_acs_agg =
            compute_acs_aggregate(&summary.recent_matches, g_filter.as_deref(), include_estimated);
        summary.acs_aggregate = summary_acs_agg;
        summary.avg_combat_score = summary_acs_agg
            .value
            .map(|v| (v * 10.0).round() / 10.0);

        let has_non_side_hero = overall_hero_stats.keys().any(|k| !is_cs2_side_only(k));
        summary.favorite_hero_or_team = overall_hero_stats
            .into_iter()
            .filter(|(k, _)| {
                !has_non_side_hero || g_filter.as_deref() == Some("cs2") || !is_cs2_side_only(k)
            })
            .max_by(|a, b| {
                a.1 .0
                    .cmp(&b.1 .0)
                    .then_with(|| a.1 .2.cmp(&b.1 .2))
                    .then_with(|| a.1 .1.cmp(&b.1 .1))
                    .then_with(|| b.0.cmp(&a.0))
            })
            .map(|(h, _)| h);
        summary.favorite_weapon = overall_weapon_counts
            .into_iter()
            .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
            .map(|(w, _)| w);
        summary.favorite_map = overall_map_counts
            .into_iter()
            .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
            .map(|(m, _)| m);

        for (game_key, g_stats) in summary.per_game.iter_mut() {
            g_stats.win_rate_pct = compute_win_rate(g_stats.wins, g_stats.losses);
            g_stats.kd_ratio = compute_kd(g_stats.kills, g_stats.deaths);
            let z_hs = per_game_zoned_hs.get(game_key).copied();
            let g_hits = compute_hit_percentages(
                if g_stats.bodyshots.is_some() && g_stats.legshots.is_some() {
                    z_hs.or(Some(g_stats.headshots))
                } else {
                    None
                },
                g_stats.bodyshots,
                g_stats.legshots,
            );
            g_stats.headshot_pct = g_hits.headshot_pct;
            g_stats.bodyshot_pct = g_hits.bodyshot_pct;
            g_stats.legshot_pct = g_hits.legshot_pct;
            let (gh_num, gh_den) = per_game_hs_kills.get(game_key).copied().unwrap_or((0, 0));
            g_stats.headshot_kill_pct = compute_headshot_kill_percentage(gh_num, gh_den);
            let _ = &per_game_cs;
            let game_acs_agg =
                compute_acs_aggregate(&summary.recent_matches, Some(game_key), include_estimated);
            g_stats.acs_aggregate = game_acs_agg;
            g_stats.avg_combat_score = game_acs_agg
                .value
                .map(|v| (v * 10.0).round() / 10.0);
            g_stats.favorite_map = g_stats
                .map_counts
                .iter()
                .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0)))
                .map(|(m, _)| m.clone());
            g_stats.favorite_hero_or_team = g_stats
                .hero_counts
                .iter()
                .max_by(|a, b| {
                    let ar = per_game_hero_recency
                        .get(&(game_key.clone(), a.0.clone()))
                        .copied()
                        .unwrap_or((0, 0));
                    let br = per_game_hero_recency
                        .get(&(game_key.clone(), b.0.clone()))
                        .copied()
                        .unwrap_or((0, 0));
                    a.1.cmp(b.1)
                        .then_with(|| ar.1.cmp(&br.1))
                        .then_with(|| ar.0.cmp(&br.0))
                        .then_with(|| b.0.cmp(a.0))
                })
                .map(|(h, _)| h.clone());
            g_stats.favorite_weapon = g_stats
                .weapon_counts
                .iter()
                .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0)))
                .map(|(w, _)| w.clone());
        }

        summary.recent_matches = self
            .history
            .iter()
            .rev()
            .filter(|r| {
                !is_ghost_match_record(r)
                    && crate::core::identity::identity_matches_active_launcher_account(
                        &r.game,
                        r.player_identity.as_deref(),
                        &active_identities,
                    )
                    && r.ended_at_ms >= cutoff_ms
                    && g_filter
                        .as_ref()
                        .map(|gf| r.game.eq_ignore_ascii_case(gf))
                        .unwrap_or(true)
            })
            .take(100)
            .cloned()
            .collect();

        summary
    }

    pub fn compute_year_wrapped(
        &self,
        year_filter: Option<i32>,
        game_filter: Option<&str>,
    ) -> YearWrappedSummary {
        compute_year_wrapped(&self.history, year_filter, game_filter)
    }

    pub fn discover_local_identities_value() -> Value {
        serde_json::to_value(discover_all_local_identities()).unwrap_or(Value::Null)
    }

    pub fn live_game_state_value() -> Value {
        serde_json::to_value(load_live_game_state_snapshot()).unwrap_or(Value::Null)
    }

    pub fn compute_year_wrapped_value(
        &self,
        year_filter: Option<i32>,
        game_filter: Option<&str>,
    ) -> Value {
        serde_json::to_value(self.compute_year_wrapped(year_filter, game_filter))
            .unwrap_or(Value::Null)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_load_or_default_zeros() {
        let dir = std::env::temp_dir().join(format!("clotch_store_test_{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let store_path = dir.join("local_match_stats.json");

        let legacy_payload = json!([
            {
                "match_id": "fc26_zero_zero",
                "game": "fc26",
                "map": "Santiago Bernabeu",
                "mode": "Ultimate Team",
                "hero_or_team": "Real Madrid",
                "started_at_ms": 1_700_000_000_000u64,
                "ended_at_ms": 1_700_000_900_000u64,
                "duration_secs": 900,
                "kills": 0,
                "deaths": 0,
                "assists": 0,
                "headshots": 0,
                "bodyshots": 0,
                "legshots": 0,
                "damage_dealt": 0,
                "combat_score": 0,
                "shots_fired": 0,
                "favorite_weapon": "",
                "player_identity": "",
                "rank_or_tier": "",
                "multikills": 0,
                "aces": 0,
                "clutches": 0,
                "mvps": 0,
                "goals": 0,
                "goals_conceded": 0,
                "saves": 0,
                "objectives": 0,
                "won": null,
                "score_for": 0,
                "score_against": 0,
                "kd_ratio": 0.0
            },
            {
                "match_id": "val_zero_deaths",
                "game": "valorant",
                "map": "Ascent",
                "mode": "Competitive",
                "hero_or_team": "Jett",
                "started_at_ms": 1_700_001_000_000u64,
                "ended_at_ms": 1_700_002_200_000u64,
                "duration_secs": 1200,
                "kills": 15,
                "deaths": 0,
                "assists": 4,
                "headshots": 6,
                "bodyshots": 0,
                "legshots": 0,
                "damage_dealt": 0,
                "combat_score": 0,
                "shots_fired": 0,
                "favorite_weapon": "Standard Loadout",
                "player_identity": "Player#NA1",
                "rank_or_tier": "",
                "multikills": 2,
                "aces": 0,
                "clutches": 1,
                "mvps": 1,
                "goals": 0,
                "goals_conceded": 0,
                "saves": 0,
                "objectives": 1,
                "won": true,
                "score_for": 13,
                "score_against": 0,
                "kd_ratio": 15.0
            },
            {
                "match_id": "rl_zero_goals",
                "game": "rocket_league",
                "map": "DFH Stadium",
                "mode": "3v3",
                "hero_or_team": "",
                "started_at_ms": 1_700_003_000_000u64,
                "ended_at_ms": 1_700_003_300_000u64,
                "duration_secs": 300,
                "kills": 0,
                "deaths": 0,
                "assists": 0,
                "headshots": 0,
                "bodyshots": 0,
                "legshots": 0,
                "damage_dealt": 0,
                "combat_score": 0,
                "shots_fired": 0,
                "favorite_weapon": "",
                "player_identity": "",
                "rank_or_tier": "",
                "multikills": 0,
                "aces": 0,
                "clutches": 0,
                "mvps": 0,
                "goals": 0,
                "goals_conceded": 1,
                "saves": 0,
                "objectives": 0,
                "won": false,
                "score_for": 0,
                "score_against": 1,
                "kd_ratio": 0.0
            },
            {
                "match_id": "",
                "game": "valorant",
                "map": "Bind",
                "mode": "Competitive",
                "started_at_ms": 2_000,
                "ended_at_ms": 1_000,
                "duration_secs": 0,
                "kills": 0,
                "deaths": 0,
                "assists": 0,
                "headshots": 0,
                "multikills": 0,
                "aces": 0,
                "clutches": 0,
                "mvps": 0,
                "goals": 0,
                "goals_conceded": 0,
                "saves": 0,
                "objectives": 0,
                "won": null,
                "score_for": null,
                "score_against": null,
                "kd_ratio": 0.0
            }
        ]);
        std::fs::write(
            &store_path,
            serde_json::to_string_pretty(&legacy_payload).unwrap(),
        )
        .unwrap();

        let store = LocalMatchStatsStore::load_or_default(&store_path);
        assert_eq!(store.schema_version(), CURRENT_STATS_SCHEMA_VERSION);
        assert_eq!(store.history().len(), 3);
        assert_eq!(store.quarantined_records().len(), 1);
        assert!(store.quarantine_path().unwrap().exists());

        let val_rec = store
            .history()
            .iter()
            .find(|r| r.match_id == "val_zero_deaths")
            .unwrap();
        assert_eq!(val_rec.bodyshots, None);
        assert_eq!(val_rec.legshots, None);
        assert_eq!(val_rec.favorite_weapon, None);
        assert_eq!(val_rec.headshot_kill_pct, Some(40.0));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_live_state_idle() {
        let live_path = std::env::temp_dir().join(format!("clotch_live_trans_{}.json", now_ms()));
        crate::tracker::live_state::set_test_live_state_path_override(Some(live_path.clone()));

        let mut store = LocalMatchStatsStore::new();
        let pid = std::process::id();

        for stop_kind in ["match.end", "match.leave", "game.stopped"] {
            let start_ev = Event {
                seq: 1,
                dedup_key: None,
                at_ms: 1_000,
                game: Arc::from("cs2"),
                source: Arc::from("gsi"),
                kind: "match.start".to_string(),
                game_time: None,
                confidence: Confidence::Confirmed,
                data: json!({ "map": "Dust II", "mode": "Competitive" }),
                pid: Some(pid),
            };
            store.ingest_event(&start_ev);
            let active_snap = crate::tracker::load_live_game_state_snapshot_from(
                &live_path,
                |_, p| p == Some(pid),
            )
            .unwrap();
            assert!(!active_snap.is_idle());

            let end_ev = Event {
                seq: 2,
                dedup_key: None,
                at_ms: 2_000,
                game: Arc::from("cs2"),
                source: Arc::from("gsi"),
                kind: stop_kind.to_string(),
                game_time: None,
                confidence: Confidence::Confirmed,
                data: json!({}),
                pid: Some(pid),
            };
            store.ingest_event(&end_ev);
            let cleared_snap = crate::tracker::load_live_game_state_snapshot_from(
                &live_path,
                |_, _| true,
            )
            .unwrap();
            assert!(cleared_snap.is_idle(), "expected Idle after {stop_kind}");
            assert_eq!(cleared_snap.phase, "IDLE");
        }

        crate::tracker::live_state::set_test_live_state_path_override(None);
        let _ = std::fs::remove_file(&live_path);
    }

    #[test]
    fn test_clip_stats_reconciliation() {
        use crate::clips::{CanonicalHighlightKind, ClipEventMarker, ClipItem};
        use crate::stats::models::StatDataSource;
        use crate::stats::reports::compute_data_driven_clip_stats;

        let now_secs = 1_700_100_000u64;
        let shooter_clip = ClipItem {
            id: 1,
            display_title: "Val Ace".to_string(),
            game: "valorant".to_string(),
            tag: "ace".to_string(),
            map: "Ascent".to_string(),
            mode: "Competitive".to_string(),
            weapon: "Vandal".to_string(),
            kills: Some(5),
            date_label: "Today".to_string(),
            duration_secs: 25.0,
            duration_label: "0:25".to_string(),
            favorite: true,
            has_separate_stems: false,
            file_path: PathBuf::from("C:/Clips/Val_ace_100.mp4"),
            thumb_path: PathBuf::new(),
            mtime_secs: now_secs - 3600,
            is_pending: false,
            stem_names: Vec::new(),
            stem_sample_rates: Vec::new(),
            stems: Vec::new(),
            stem_fallback_reason: None,
            primary_highlight: CanonicalHighlightKind::Ace,
            tags: vec!["ace".to_string(), "highlight".to_string()],
            events: vec![
                ClipEventMarker::new("player.kill", 1000, 0),
                ClipEventMarker::new("player.headshot", 2000, 0),
                ClipEventMarker::new("player.ace", 8000, 0),
            ],
        };

        let sports_clip = ClipItem {
            id: 2,
            display_title: "RL Hat Trick".to_string(),
            game: "rocket_league".to_string(),
            tag: "goal".to_string(),
            map: "DFH Stadium".to_string(),
            mode: "3v3".to_string(),
            weapon: "Octane".to_string(),
            kills: None,
            date_label: "Today".to_string(),
            duration_secs: 18.0,
            duration_label: "0:18".to_string(),
            favorite: false,
            has_separate_stems: false,
            file_path: PathBuf::from("C:/Clips/RL_goal_200.mp4"),
            thumb_path: PathBuf::new(),
            mtime_secs: now_secs - 1800,
            is_pending: false,
            stem_names: Vec::new(),
            stem_sample_rates: Vec::new(),
            stems: Vec::new(),
            stem_fallback_reason: None,
            primary_highlight: CanonicalHighlightKind::Goal,
            tags: vec!["goal".to_string(), "highlight".to_string()],
            events: vec![
                ClipEventMarker::new("sport.goal", 3000, 0),
                ClipEventMarker::new("sport.epic_save", 6000, 0),
                ClipEventMarker::new("sport.hat_trick", 9000, 0),
            ],
        };

        let moba_clip = ClipItem {
            id: 3,
            display_title: "LoL Pentakill".to_string(),
            game: "lol".to_string(),
            tag: "ace".to_string(),
            map: "Summoners Rift".to_string(),
            mode: "Ranked Solo".to_string(),
            weapon: "Jinx".to_string(),
            kills: Some(5),
            date_label: "Today".to_string(),
            duration_secs: 30.0,
            duration_label: "0:30".to_string(),
            favorite: true,
            has_separate_stems: false,
            file_path: PathBuf::from("C:/Clips/LoL_ace_300.mp4"),
            thumb_path: PathBuf::new(),
            mtime_secs: now_secs - 900,
            is_pending: false,
            stem_names: Vec::new(),
            stem_sample_rates: Vec::new(),
            stems: Vec::new(),
            stem_fallback_reason: None,
            primary_highlight: CanonicalHighlightKind::Ace,
            tags: vec!["ace".to_string(), "highlight".to_string()],
            events: vec![
                ClipEventMarker::new("champion_kill", 2000, 0),
                ClipEventMarker::new("pentakill", 10000, 0),
                ClipEventMarker::new("baron_kill", 14000, 0),
            ],
        };

        let clips = vec![shooter_clip.clone(), sports_clip, moba_clip];

        let shooter_stats = compute_data_driven_clip_stats(&clips, &[], Some("valorant"), 7, now_secs);
        assert_eq!(shooter_stats.data_source, StatDataSource::ClipHighlightsOnly);
        assert!(shooter_stats.descriptors.iter().any(|d| d.id == "kills" && d.value >= 5.0));
        assert!(shooter_stats.descriptors.iter().any(|d| d.id == "aces" && d.value == 1.0));
        assert_eq!(shooter_stats.per_map.get("Ascent"), Some(&1));

        let sports_stats = compute_data_driven_clip_stats(&clips, &[], Some("rocket_league"), 30, now_secs);
        assert!(sports_stats.descriptors.iter().any(|d| d.id == "goals" && d.value == 1.0));
        assert!(sports_stats.descriptors.iter().any(|d| d.id == "saves" && d.value == 1.0));
        assert!(sports_stats.descriptors.iter().any(|d| d.id == "hat_tricks" && d.value == 1.0));

        let moba_stats = compute_data_driven_clip_stats(&clips, &[], Some("lol"), 90, now_secs);
        assert!(moba_stats.descriptors.iter().any(|d| d.id == "takedowns" && d.value >= 5.0));
        assert!(moba_stats.descriptors.iter().any(|d| d.id == "pentakills" && d.value == 1.0));
        assert!(moba_stats.descriptors.iter().any(|d| d.id == "objectives" && d.value == 1.0));

        let overlapping_match = MatchStatsRecord {
            match_id: "val_m1".to_string(),
            game: "valorant".to_string(),
            map: "Ascent".to_string(),
            mode: "Competitive".to_string(),
            hero_or_team: Some("Jett".to_string()),
            started_at_ms: (now_secs - 4000) * 1000,
            ended_at_ms: (now_secs - 3000) * 1000,
            duration_secs: 1000,
            kills: 18,
            deaths: 10,
            assists: 4,
            headshots: 7,
            bodyshots: None,
            legshots: None,
            damage_dealt: None,
            combat_score: None,
            shots_fired: None,
            favorite_weapon: Some("Vandal".to_string()),
            player_identity: None,
            rank_or_tier: None,
            multikills: 2,
            aces: 1,
            clutches: 0,
            mvps: 1,
            goals: 0,
            goals_conceded: 0,
            saves: 0,
            objectives: 0,
            won: Some(true),
            score_for: Some(13),
            score_against: Some(8),
            kd_ratio: 1.8,
            headshot_kill_pct: Some(38.9),
            rounds_played: Some(21),
            score_kind: ScoreKind::Unknown,
            acs: None,
            acs_source: AcsSource::Unavailable,
        };

        let reconciled = compute_data_driven_clip_stats(
            &clips,
            &[overlapping_match],
            Some("valorant"),
            0,
            now_secs,
        );
        assert_eq!(reconciled.data_source, StatDataSource::MatchAndClipsReconciled);
        let kills_desc = reconciled.descriptors.iter().find(|d| d.id == "kills").unwrap();
        assert_eq!(kills_desc.value, 18.0);
    }

    #[test]
    fn test_sanitize_score_kind_match_total_vs_per_round_average() {
        let mut total_rec = MatchStatsRecord::default();
        total_rec.game = "valorant".to_string();
        total_rec.combat_score = Some(450);
        total_rec.score_for = Some(13);
        total_rec.score_against = Some(9);
        total_rec.score_kind = ScoreKind::MatchTotal;
        let out_total = sanitize_match_record(total_rec);
        assert_eq!(out_total.combat_score, Some(450));
        assert_eq!(out_total.rounds_played, Some(22));
        assert_eq!(out_total.acs_source, AcsSource::Computed);
        let acs_val = out_total.acs.unwrap();
        assert!((acs_val - (450.0 / 22.0)).abs() < 0.01);

        let mut avg_rec = MatchStatsRecord::default();
        avg_rec.game = "valorant".to_string();
        avg_rec.combat_score = Some(450);
        avg_rec.score_for = Some(13);
        avg_rec.score_against = Some(9);
        avg_rec.score_kind = ScoreKind::PerRoundAverage;
        let out_avg = sanitize_match_record(avg_rec);
        assert_eq!(out_avg.combat_score, Some(450));
        assert_eq!(out_avg.acs, Some(450.0));
        assert_eq!(out_avg.acs_source, AcsSource::Reported);
    }

    #[test]
    fn test_sanitize_high_total_with_and_without_duration_preserves_combat_score() {
        let mut with_dur = MatchStatsRecord::default();
        with_dur.game = "valorant".to_string();
        with_dur.combat_score = Some(5400);
        with_dur.duration_secs = 38 * 60;
        let out_est = sanitize_match_record(with_dur);
        assert_eq!(out_est.combat_score, Some(5400));
        assert_eq!(out_est.score_kind, ScoreKind::MatchTotal);
        assert_eq!(out_est.acs_source, AcsSource::Estimated);
        assert!(out_est.acs.unwrap() > 100.0 && out_est.acs.unwrap() < 400.0);

        let mut no_dur = MatchStatsRecord::default();
        no_dur.game = "valorant".to_string();
        no_dur.combat_score = Some(5400);
        no_dur.duration_secs = 0;
        let out_unavail = sanitize_match_record(no_dur);
        assert_eq!(out_unavail.combat_score, Some(5400));
        assert_eq!(out_unavail.score_kind, ScoreKind::MatchTotal);
        assert_eq!(out_unavail.acs, None);
        assert_eq!(out_unavail.acs_source, AcsSource::Unavailable);
    }

    #[test]
    fn test_non_acs_games_preserve_captured_combat_score_and_disable_ui_flag() {
        for game in ["cs2", "lol", "dota2"] {
            assert!(!game_stats_capabilities(game).has_combat_score);
            let mut rec = MatchStatsRecord::default();
            rec.game = game.to_string();
            rec.combat_score = Some(1850);
            let out = sanitize_match_record(rec);
            assert_eq!(out.combat_score, Some(1850));
            assert_eq!(out.acs, None);
            assert_eq!(out.acs_source, AcsSource::Unavailable);
        }
    }

    #[test]
    fn test_merge_never_downgrades_reported_to_estimated() {
        let mut reported = MatchStatsRecord::default();
        reported.match_id = "m_rep".to_string();
        reported.game = "valorant".to_string();
        reported.combat_score = Some(280);
        reported.score_kind = ScoreKind::PerRoundAverage;
        reported.kills = 15;
        let reported = sanitize_match_record(reported);
        assert_eq!(reported.acs_source, AcsSource::Reported);

        let mut estimated = MatchStatsRecord::default();
        estimated.match_id = "m_est".to_string();
        estimated.game = "valorant".to_string();
        estimated.combat_score = Some(5400);
        estimated.duration_secs = 38 * 60;
        estimated.kills = 20;
        let estimated = sanitize_match_record(estimated);
        assert_eq!(estimated.acs_source, AcsSource::Estimated);

        let merged = merge_match_records(&estimated, &reported);
        assert_eq!(merged.acs_source, AcsSource::Reported);
        assert_eq!(merged.acs, Some(280.0));
        assert_eq!(merged.combat_score, Some(280));
    }

    #[test]
    fn test_legacy_json_deserializes_and_sanitizes_idempotently() {
        let legacy_json = r#"{
            "match_id": "legacy_1",
            "game": "valorant",
            "map": "Ascent",
            "mode": "Competitive",
            "started_at_ms": 1000,
            "ended_at_ms": 2281000,
            "duration_secs": 2280,
            "kills": 21,
            "deaths": 14,
            "assists": 5,
            "headshots": 8,
            "combat_score": 5400,
            "multikills": 2,
            "aces": 0,
            "clutches": 1,
            "mvps": 1,
            "goals": 0,
            "goals_conceded": 0,
            "saves": 0,
            "objectives": 0,
            "won": true,
            "score_for": null,
            "score_against": null,
            "kd_ratio": 1.5
        }"#;
        let parsed: MatchStatsRecord = serde_json::from_str(legacy_json).unwrap();
        let once = sanitize_match_record(parsed);
        let twice = sanitize_match_record(once.clone());
        assert_eq!(once, twice);
        assert_eq!(once.combat_score, Some(5400));
        assert_eq!(once.acs_source, AcsSource::Estimated);
    }
}