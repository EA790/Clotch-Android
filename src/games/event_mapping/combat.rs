#![allow(dead_code, unused_imports)]
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::tracker::event_bus::{now_ms, Confidence, Event, EventSink, SourceError};
use crate::games::definitions::*;
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FallbackMatchTier {
    TierA,
    TierB,
    TierC,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FallbackCombatKind {
    Kill,
    Death,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FallbackCombatHit {
    pub tier: FallbackMatchTier,
    pub kind: FallbackCombatKind,
}

static TIER_B_KILL_RE: OnceLock<Regex> = OnceLock::new();
static TIER_B_DEATH_RE: OnceLock<Regex> = OnceLock::new();
static TIER_C_PLAYER_ID_RE: OnceLock<Regex> = OnceLock::new();

const FALLBACK_KILL_KEYWORDS: &[&str] = &[
    "kill", "killed", "eliminated", "elimination", "frag", "fragged", "slain", "takedown", "ko",
];
const FALLBACK_DEATH_KEYWORDS: &[&str] = &[
    "died", "death", "killed_by", "eliminated_by", "slain_by", "localplayerdied",
];
const FALLBACK_WEAPON_TOKENS: &[&str] = &[
    "vandal", "phantom", "operator", "sheriff", "spectre", "ak47", "ak-47", "m4a1", "m4a4", "awp",
    "deagle", "scar", "pump", "shotgun", "sniper", "rifle", "smg", "pistol", "knife", "r301",
    "r-301", "flatline", "wingman", "kar98", "mp5", "famas", "ar15", "bow", "sword", "blaster",
    "cannon", "carbine", "lmg", "dmr", "revolver",
];

fn tier_b_kill_regex() -> &'static Regex {
    TIER_B_KILL_RE.get_or_init(|| {
        compile_re(
            r"(?i)(?:(?:\b(?:kill(?:ed|ing)?|eliminat(?:ed|ion)|frag(?:ged)?|slain|takedown|ko)\b).*?(?:\b(?:actor|killer|attacker|victim|target|enemy\w*|player(?:s)?\b|local\w*|by|from)\b|->)|(?:\b(?:actor|killer|attacker|victim|target|enemy\w*|player(?:s)?\b|local\w*)\b).*?(?:\b(?:kill(?:ed|ing)?|eliminat(?:ed|ion)|frag(?:ged)?|slain|takedown|ko)\b))",
        )
    })
}

fn tier_b_death_regex() -> &'static Regex {
    TIER_B_DEATH_RE.get_or_init(|| {
        compile_re(
            r"(?i)(?:\b(?:killed[\s_-]+by|eliminated[\s_-]+by|slain[\s_-]+by|suicide|fall[\s_-]+damage)\b|(?:\b(?:died|death|fell)\b).*?(?:\b(?:actor|killer|attacker|victim|local|player|enemy|by|from)\b|<-)|(?:\b(?:local|victim|player)\b).*?\b(?:died|death|fell)\b)",
        )
    })
}

fn tier_c_player_id_regex() -> &'static Regex {
    TIER_C_PLAYER_ID_RE.get_or_init(|| {
        compile_re(r"(?i)(?:\b(?:player|pid|uid|id|actor|victim)[_:=#-][A-Za-z0-9_-]{2,24}\b|[A-Za-z0-9_]{2,20}#[A-Za-z0-9]{3,5})")
    })
}

pub(crate) fn has_explicit_local_attribution(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("localplayer")
        || lower.contains("local_player")
        || lower.contains("mekill")
        || lower.contains("medied")
        || lower.contains("by_local")
        || lower.contains("actor=local")
        || lower.contains("actor=self")
        || lower.contains("attacker=me")
        || lower.contains("attacker=local")
        || lower.contains("playkillbanner")
        || lower.contains("killbannerdata")
        || lower.contains("bark_kill")
        || lower.contains("bark_headshot")
        || lower.contains("bark_ace")
        || lower.contains("bark_clutch")
}

pub(crate) fn is_non_local_or_noise_combat_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    const ALWAYS_NOISE_TOKENS: &[&str] = &[
        "spectat",
        "teammate",
        "friendly",
        "precache",
        "tooltip",
        "localization",
        "ui_sound",
        "chatmessage",
        "by_local=false",
        "by_local: false",
        "by_local\":false",
        "attacker=enemy",
        "attacker=teammate",
        "victim=teammate",
        "attacker=other",
        "killer=enemy",
        "killer=teammate",
    ];
    if ALWAYS_NOISE_TOKENS.iter().any(|tok| lower.contains(tok)) {
        return true;
    }
    if has_explicit_local_attribution(line) {
        return false;
    }
    const NON_LOCAL_TOKENS: &[&str] = &[
        "killfeed",
        "announcer",
        "otherplayer",
        "remoteplayer",
        "killed by",
        "eliminated by",
        "slain by",
        "enemykilledlocal",
        "teammatekill",
    ];
    NON_LOCAL_TOKENS.iter().any(|tok| lower.contains(tok))
}

pub fn match_combat_fallback_chain(
    tracker_name: &str,
    line: &str,
    tier_a_kill: bool,
    tier_a_death: bool,
) -> Option<FallbackCombatHit> {
    if tier_a_death {
        return Some(FallbackCombatHit {
            tier: FallbackMatchTier::TierA,
            kind: FallbackCombatKind::Death,
        });
    }
    if tier_a_kill {
        return Some(FallbackCombatHit {
            tier: FallbackMatchTier::TierA,
            kind: FallbackCombatKind::Kill,
        });
    }
    if is_non_local_or_noise_combat_line(line) {
        return None;
    }
    if tier_b_death_regex().is_match(line) {
        if crate::recorder::diag::should_emit_diag() {
            crate::recorder::diag::log_line(
                "REGEX_FALLBACK_DEBUG",
                &format!("tracker={tracker_name} tier=TierB kind=death"),
            );
        }
        return Some(FallbackCombatHit {
            tier: FallbackMatchTier::TierB,
            kind: FallbackCombatKind::Death,
        });
    }
    if tier_b_kill_regex().is_match(line) && has_explicit_local_attribution(line) {
        if crate::recorder::diag::should_emit_diag() {
            crate::recorder::diag::log_line(
                "REGEX_FALLBACK_DEBUG",
                &format!("tracker={tracker_name} tier=TierB kind=kill"),
            );
        }
        return Some(FallbackCombatHit {
            tier: FallbackMatchTier::TierB,
            kind: FallbackCombatKind::Kill,
        });
    }
    let lower = line.to_ascii_lowercase();
    let has_weapon = FALLBACK_WEAPON_TOKENS.iter().any(|w| lower.contains(w));
    let has_player_id = tier_c_player_id_regex().is_match(line);
    if has_weapon && has_player_id {
        if FALLBACK_DEATH_KEYWORDS.iter().any(|k| lower.contains(k)) {
            if crate::recorder::diag::should_emit_diag() {
                crate::recorder::diag::log_line(
                    "REGEX_FALLBACK_DEBUG",
                    &format!("tracker={tracker_name} tier=TierC kind=death"),
                );
            }
            return Some(FallbackCombatHit {
                tier: FallbackMatchTier::TierC,
                kind: FallbackCombatKind::Death,
            });
        }
        if FALLBACK_KILL_KEYWORDS.iter().any(|k| lower.contains(k))
            && has_explicit_local_attribution(line)
        {
            if crate::recorder::diag::should_emit_diag() {
                crate::recorder::diag::log_line(
                    "REGEX_FALLBACK_DEBUG",
                    &format!("tracker={tracker_name} tier=TierC kind=kill"),
                );
            }
            return Some(FallbackCombatHit {
                tier: FallbackMatchTier::TierC,
                kind: FallbackCombatKind::Kill,
            });
        }
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CombatTimingProfile {
    pub game: &'static str,
    pub streak_window_ms: u64,
    pub round_max_ms: u64,
    pub multikill_threshold: u32,
    pub ace_threshold: u32,
    pub clutch_min_kills: u32,
    pub log_merge_window_ms: u64,
    pub non_log_debounce_ms: u64,
}

pub const COMBAT_TIMING_PROFILES: &[CombatTimingProfile] = &[
    CombatTimingProfile {
        game: "cs2",
        streak_window_ms: 25_000,
        round_max_ms: 125_000,
        multikill_threshold: 2,
        ace_threshold: 5,
        clutch_min_kills: 1,
        log_merge_window_ms: 250,
        non_log_debounce_ms: 550,
    },
    CombatTimingProfile {
        game: "valorant",
        streak_window_ms: 15_000,
        round_max_ms: 125_000,
        multikill_threshold: 2,
        ace_threshold: 5,
        clutch_min_kills: 1,
        log_merge_window_ms: 250,
        non_log_debounce_ms: 250,
    },
    CombatTimingProfile {
        game: "rainbow_six_siege",
        streak_window_ms: 15_000,
        round_max_ms: 180_000,
        multikill_threshold: 2,
        ace_threshold: 5,
        clutch_min_kills: 1,
        log_merge_window_ms: 250,
        non_log_debounce_ms: 250,
    },
    CombatTimingProfile {
        game: "dota2",
        streak_window_ms: 12_000,
        round_max_ms: 120_000,
        multikill_threshold: 2,
        ace_threshold: 5,
        clutch_min_kills: 2,
        log_merge_window_ms: 250,
        non_log_debounce_ms: 250,
    },
    CombatTimingProfile {
        game: "lol",
        streak_window_ms: 12_000,
        round_max_ms: 120_000,
        multikill_threshold: 2,
        ace_threshold: 5,
        clutch_min_kills: 2,
        log_merge_window_ms: 250,
        non_log_debounce_ms: 250,
    },
    CombatTimingProfile {
        game: "overwatch2",
        streak_window_ms: 12_000,
        round_max_ms: 120_000,
        multikill_threshold: 2,
        ace_threshold: 5,
        clutch_min_kills: 1,
        log_merge_window_ms: 250,
        non_log_debounce_ms: 250,
    },
    CombatTimingProfile {
        game: "marvel_rivals",
        streak_window_ms: 12_000,
        round_max_ms: 120_000,
        multikill_threshold: 2,
        ace_threshold: 5,
        clutch_min_kills: 1,
        log_merge_window_ms: 250,
        non_log_debounce_ms: 250,
    },
    CombatTimingProfile {
        game: "the_finals",
        streak_window_ms: 12_000,
        round_max_ms: 120_000,
        multikill_threshold: 2,
        ace_threshold: 5,
        clutch_min_kills: 1,
        log_merge_window_ms: 250,
        non_log_debounce_ms: 250,
    },
    CombatTimingProfile {
        game: "warzone",
        streak_window_ms: 12_000,
        round_max_ms: 25_000,
        multikill_threshold: 2,
        ace_threshold: 5,
        clutch_min_kills: 1,
        log_merge_window_ms: 250,
        non_log_debounce_ms: 250,
    },
    CombatTimingProfile {
        game: "battlefield",
        streak_window_ms: 12_000,
        round_max_ms: 25_000,
        multikill_threshold: 2,
        ace_threshold: 5,
        clutch_min_kills: 1,
        log_merge_window_ms: 250,
        non_log_debounce_ms: 250,
    },
    CombatTimingProfile {
        game: "apex_legends",
        streak_window_ms: 12_000,
        round_max_ms: 25_000,
        multikill_threshold: 2,
        ace_threshold: 5,
        clutch_min_kills: 1,
        log_merge_window_ms: 250,
        non_log_debounce_ms: 250,
    },
    CombatTimingProfile {
        game: "fortnite",
        streak_window_ms: 12_000,
        round_max_ms: 25_000,
        multikill_threshold: 2,
        ace_threshold: 5,
        clutch_min_kills: 1,
        log_merge_window_ms: 250,
        non_log_debounce_ms: 250,
    },
    CombatTimingProfile {
        game: "arc_raiders",
        streak_window_ms: 12_000,
        round_max_ms: 25_000,
        multikill_threshold: 2,
        ace_threshold: 5,
        clutch_min_kills: 1,
        log_merge_window_ms: 250,
        non_log_debounce_ms: 250,
    },
    CombatTimingProfile {
        game: "rocket_league",
        streak_window_ms: 120_000,
        round_max_ms: 300_000,
        multikill_threshold: 100,
        ace_threshold: u32::MAX,
        clutch_min_kills: 100,
        log_merge_window_ms: 250,
        non_log_debounce_ms: 250,
    },
    CombatTimingProfile {
        game: "fc26",
        streak_window_ms: 180_000,
        round_max_ms: 360_000,
        multikill_threshold: 100,
        ace_threshold: u32::MAX,
        clutch_min_kills: 100,
        log_merge_window_ms: 250,
        non_log_debounce_ms: 250,
    },
    CombatTimingProfile {
        game: "fc27",
        streak_window_ms: 180_000,
        round_max_ms: 360_000,
        multikill_threshold: 100,
        ace_threshold: u32::MAX,
        clutch_min_kills: 100,
        log_merge_window_ms: 250,
        non_log_debounce_ms: 250,
    },
    CombatTimingProfile {
        game: "efootball",
        streak_window_ms: 180_000,
        round_max_ms: 360_000,
        multikill_threshold: 100,
        ace_threshold: u32::MAX,
        clutch_min_kills: 100,
        log_merge_window_ms: 250,
        non_log_debounce_ms: 250,
    },
];

pub fn combat_timing_profile_for_game(game: &str) -> CombatTimingProfile {
    let lower = game.trim().to_ascii_lowercase();
    let canonical = match lower.as_str() {
        "counter-strike 2" | "counter_strike_2" => "cs2",
        "dota 2" => "dota2",
        "league of legends" | "league_of_legends" => "lol",
        "rocket league" => "rocket_league",
        "overwatch 2" => "overwatch2",
        "call_of_duty" | "call of duty" | "cod" => "warzone",
        "apex" | "apex legends" => "apex_legends",
        "r6" | "rainbow six siege" => "rainbow_six_siege",
        "the finals" => "the_finals",
        "arc raiders" => "arc_raiders",
        "marvel rivals" => "marvel_rivals",
        "ea sports fc 26" => "fc26",
        "ea sports fc 27" => "fc27",
        other => other,
    };
    COMBAT_TIMING_PROFILES
        .iter()
        .copied()
        .find(|p| p.game == canonical)
        .unwrap_or(CombatTimingProfile {
            game: "default",
            streak_window_ms: 12_000,
            round_max_ms: 125_000,
            multikill_threshold: 2,
            ace_threshold: 5,
            clutch_min_kills: 1,
            log_merge_window_ms: 250,
            non_log_debounce_ms: 250,
        })
}

#[derive(Clone, Debug, PartialEq)]
pub struct EmittedEvent {
    pub kind: String,
    pub confidence: Confidence,
    pub dedup_key: Option<String>,
    pub data: Value,
}


#[derive(Clone, Debug)]
pub(crate) struct PendingCrossKill {
    pub(crate) source_family: &'static str,
    pub(crate) at_instant: Option<Instant>,
    pub(crate) epoch_ms: u64,
    pub(crate) headshot: bool,
}

fn kill_source_family(via: &str) -> &'static str {
    let low = via.trim().to_ascii_lowercase();
    if low == "hud" || low.starts_with("hud_") || low.starts_with("nv12_hud") {
        "hud"
    } else if low.starts_with("log") {
        "log"
    } else {
        "other"
    }
}

pub(crate) struct CombatHighlightTracker {
    pub(crate) timing: CombatTimingProfile,
    pub(crate) round_kills: u32,
    pub(crate) streak_kills: u32,
    pub(crate) total_kills: u32,
    pub(crate) total_deaths: u32,
    pub(crate) total_assists: u32,
    pub(crate) total_headshots: u32,
    pub(crate) total_multikills: u32,
    pub(crate) total_aces: u32,
    pub(crate) total_clutches: u32,
    pub(crate) current_round: u32,
    pub(crate) in_match: bool,
    pub(crate) current_map: String,
    pub(crate) current_mode: String,
    pub(crate) ace_emitted: bool,
    pub(crate) clutch_emitted: bool,
    pub(crate) died_in_round: bool,
    pub(crate) last_kill_at: Option<Instant>,
    pub(crate) last_kill_epoch_ms: Option<u64>,
    pub(crate) last_kill_via: String,
    pub(crate) last_kill_was_headshot: bool,
    pub(crate) round_first_kill_epoch_ms: Option<u64>,
    pub(crate) streak_first_kill_epoch_ms: Option<u64>,
    pub(crate) last_round_start_ms: Option<u64>,
    pub(crate) round_max_ms: u64,
    pub(crate) round_start_id: u32,
    pub(crate) teammates_alive_at_win: u8,
    pub(crate) hud_suppressed_until: Option<Instant>,
    pub(crate) post_round_ended_at: Option<Instant>,
    pub(crate) pending_cross_kills: std::collections::VecDeque<PendingCrossKill>,
    pub(crate) seq: u64,
}

impl Default for CombatHighlightTracker {
    fn default() -> Self {
        Self::for_game("default")
    }
}

impl CombatHighlightTracker {
    pub fn for_game(game: &str) -> Self {
        Self {
            timing: combat_timing_profile_for_game(game),
            round_kills: 0,
            streak_kills: 0,
            total_kills: 0,
            total_deaths: 0,
            total_assists: 0,
            total_headshots: 0,
            total_multikills: 0,
            total_aces: 0,
            total_clutches: 0,
            current_round: 1,
            in_match: false,
            current_map: String::new(),
            current_mode: String::new(),
            ace_emitted: false,
            clutch_emitted: false,
            died_in_round: false,
            last_kill_at: None,
            last_kill_epoch_ms: None,
            last_kill_via: String::new(),
            last_kill_was_headshot: false,
            round_first_kill_epoch_ms: None,
            streak_first_kill_epoch_ms: None,
            last_round_start_ms: None,
            round_max_ms: combat_timing_profile_for_game(game).round_max_ms,
            round_start_id: 1,
            teammates_alive_at_win: u8::MAX,
            hud_suppressed_until: None,
            post_round_ended_at: None,
            pending_cross_kills: std::collections::VecDeque::new(),
            seq: 0,
        }
    }

    pub(crate) fn active_sequence_start_ms(&self) -> u64 {
        self.round_first_kill_epoch_ms
            .or(self.streak_first_kill_epoch_ms)
            .unwrap_or_else(now_ms)
    }

    pub(crate) fn set_round_max_ms(&mut self, round_max_ms: u64) {
        self.round_max_ms = round_max_ms.max(1_000);
    }

    pub(crate) fn check_round_safety_reset(&mut self, now_epoch_ms: u64) -> bool {
        if let Some(start_ms) = self.last_round_start_ms {
            if now_epoch_ms.saturating_sub(start_ms) > self.round_max_ms {
                self.reset_round();
                self.last_round_start_ms = Some(now_epoch_ms);
                if crate::recorder::diag::should_emit_diag() {
                    crate::recorder::diag::log_line(
                        "ROUND_SAFETY_RESET_DEBUG",
                        &format!(
                            "game={} round={} reason=safety_reset",
                            self.timing.game, self.current_round
                        ),
                    );
                }
                return true;
            }
        } else {
            self.last_round_start_ms = Some(now_epoch_ms);
        }
        false
    }

    pub(crate) fn can_emit_ace(&self, event_round_id: u32) -> bool {
        let policy = highlight_policy_for_game(self.timing.game);
        if matches!(policy.ace, AceRule::Never) {
            return false;
        }
        let threshold = match policy.ace {
            AceRule::RoundWipe(n) | AceRule::StreakKills(n) | AceRule::HatTrick(n) => n as u32,
            AceRule::Never => self.timing.ace_threshold,
        };
        let count = if policy.round_scoped {
            self.round_kills
        } else {
            self.round_kills.max(self.streak_kills)
        };
        count >= threshold
            && (!policy.round_scoped || event_round_id == self.round_start_id)
            && !self.ace_emitted
    }

    pub(crate) fn reset_round(&mut self) {
        self.round_kills = 0;
        self.streak_kills = 0;
        self.ace_emitted = false;
        self.clutch_emitted = false;
        self.died_in_round = false;
        self.last_kill_at = None;
        self.last_kill_epoch_ms = None;
        self.round_first_kill_epoch_ms = None;
        self.streak_first_kill_epoch_ms = None;
        self.last_round_start_ms = None;
        self.round_start_id = self.current_round;
        self.teammates_alive_at_win = u8::MAX;
        self.hud_suppressed_until = None;
        self.post_round_ended_at = None;
        self.pending_cross_kills.clear();
    }

    pub(crate) fn suppress_hud_for(&mut self, duration: std::time::Duration, now: Instant) {
        let until = now + duration;
        self.hud_suppressed_until = Some(match self.hud_suppressed_until {
            Some(prev) if prev > until => prev,
            _ => until,
        });
    }

    pub(crate) fn clear_hud_suppression(&mut self) {
        self.hud_suppressed_until = None;
        self.post_round_ended_at = None;
    }

    pub(crate) fn in_soft_quiet_window(&self, now: Instant) -> bool {
        if self.hud_suppressed_until.is_some_and(|until| now < until) {
            return true;
        }
        if let Some(ended_at) = self.post_round_ended_at {
            let elapsed = now.saturating_duration_since(ended_at);
            if elapsed >= std::time::Duration::from_millis(3_500)
                && elapsed <= std::time::Duration::from_millis(12_000)
            {
                return true;
            }
        }
        false
    }

    pub(crate) fn reset_match(&mut self) {
        self.reset_round();
        self.total_kills = 0;
        self.total_deaths = 0;
        self.total_assists = 0;
        self.total_headshots = 0;
        self.total_multikills = 0;
        self.total_aces = 0;
        self.total_clutches = 0;
        self.current_round = 1;
    }

    pub(crate) fn emit_ace(
        &mut self,
        count: u32,
        dedup_prefix: &str,
        mut extra: Value,
    ) -> EmittedEvent {
        self.ace_emitted = true;
        self.total_aces = self.total_aces.saturating_add(1);
        self.seq = self.seq.wrapping_add(1);
        let seq_start_ms = self.active_sequence_start_ms();
        if let Some(obj) = extra.as_object_mut() {
            obj.entry("by_local".to_string())
                .or_insert_with(|| json!(true));
            obj.entry("round".to_string())
                .or_insert_with(|| json!(self.current_round));
            obj.entry("round_kills".to_string())
                .or_insert_with(|| json!(self.round_kills.max(count)));
            obj.entry("count".to_string())
                .or_insert_with(|| json!(count));
            obj.entry("sequence_start_ms".to_string())
                .or_insert_with(|| json!(seq_start_ms));
            if !self.current_map.is_empty() {
                obj.entry("map".to_string())
                    .or_insert_with(|| json!(self.current_map));
            }
            if !self.current_mode.is_empty() {
                obj.entry("mode".to_string())
                    .or_insert_with(|| json!(self.current_mode));
            }
        }
        EmittedEvent {
            kind: "player.ace".into(),
            confidence: Confidence::Confirmed,
            dedup_key: Some(format!("{dedup_prefix}:{}:{}", self.current_round, self.seq)),
            data: extra,
        }
    }

    pub(crate) fn emit_clutch(
        &mut self,
        count: u32,
        dedup_prefix: &str,
        mut extra: Value,
    ) -> EmittedEvent {
        self.clutch_emitted = true;
        self.total_clutches = self.total_clutches.saturating_add(1);
        self.seq = self.seq.wrapping_add(1);
        let seq_start_ms = self.active_sequence_start_ms();
        if let Some(obj) = extra.as_object_mut() {
            obj.entry("by_local".to_string())
                .or_insert_with(|| json!(true));
            obj.entry("round".to_string())
                .or_insert_with(|| json!(self.current_round));
            obj.entry("round_kills".to_string())
                .or_insert_with(|| json!(self.round_kills.max(count)));
            obj.entry("count".to_string())
                .or_insert_with(|| json!(self.round_kills.max(count)));
            obj.entry("sequence_start_ms".to_string())
                .or_insert_with(|| json!(seq_start_ms));
            if !self.current_map.is_empty() {
                obj.entry("map".to_string())
                    .or_insert_with(|| json!(self.current_map));
            }
            if !self.current_mode.is_empty() {
                obj.entry("mode".to_string())
                    .or_insert_with(|| json!(self.current_mode));
            }
        }
        EmittedEvent {
            kind: "player.clutch".into(),
            confidence: Confidence::Confirmed,
            dedup_key: Some(format!("{dedup_prefix}:{}:{}", self.current_round, self.seq)),
            data: extra,
        }
    }

    pub(crate) fn emit_multikill(
        &mut self,
        count: u32,
        dedup_prefix: &str,
        mut extra: Value,
    ) -> EmittedEvent {
        self.total_multikills = self.total_multikills.saturating_add(1);
        self.seq = self.seq.wrapping_add(1);
        let seq_start_ms = self.active_sequence_start_ms();
        if let Some(obj) = extra.as_object_mut() {
            obj.entry("by_local".to_string())
                .or_insert_with(|| json!(true));
            obj.entry("round".to_string())
                .or_insert_with(|| json!(self.current_round));
            obj.entry("round_kills".to_string())
                .or_insert_with(|| json!(self.round_kills.max(count)));
            obj.entry("count".to_string()).or_insert_with(|| json!(count));
            obj.entry("sequence_start_ms".to_string())
                .or_insert_with(|| json!(seq_start_ms));
            if !self.current_map.is_empty() {
                obj.entry("map".to_string())
                    .or_insert_with(|| json!(self.current_map));
            }
            if !self.current_mode.is_empty() {
                obj.entry("mode".to_string())
                    .or_insert_with(|| json!(self.current_mode));
            }
        }
        EmittedEvent {
            kind: "player.multikill".into(),
            confidence: Confidence::Confirmed,
            dedup_key: Some(format!("{dedup_prefix}:{}:{}:{}", self.current_round, count, self.seq)),
            data: extra,
        }
    }

    pub(crate) fn record_death(&mut self, via: &str) -> EmittedEvent {
        self.total_deaths = self.total_deaths.saturating_add(1);
        self.died_in_round = true;
        self.streak_kills = 0;
        self.streak_first_kill_epoch_ms = None;
        self.seq = self.seq.wrapping_add(1);
        let conf = if via == "log" {
            Confidence::Confirmed
        } else {
            Confidence::Inferred
        };
        EmittedEvent {
            kind: "player.death".into(),
            confidence: conf,
            dedup_key: Some(format!("cdeath:{}:{}", self.seq, self.total_deaths)),
            data: json!({
                "count": 1,
                "total": self.total_deaths,
                "round": self.current_round,
                "map": self.current_map,
                "mode": self.current_mode,
                "via": via,
            }),
        }
    }

    pub(crate) fn record_assist(&mut self, via: &str) -> EmittedEvent {
        self.total_assists = self.total_assists.saturating_add(1);
        self.seq = self.seq.wrapping_add(1);
        let conf = if via == "log" {
            Confidence::Confirmed
        } else {
            Confidence::Inferred
        };
        EmittedEvent {
            kind: "player.assist".into(),
            confidence: conf,
            dedup_key: Some(format!("cassist:{}:{}", self.seq, self.total_assists)),
            data: json!({
                "count": 1,
                "total": self.total_assists,
                "round": self.current_round,
                "map": self.current_map,
                "mode": self.current_mode,
                "via": via,
            }),
        }
    }

    pub(crate) fn record_knockdown(&mut self, via: &str, _now: Instant) -> Vec<EmittedEvent> {
        self.seq = self.seq.wrapping_add(1);
        let cur_ms = now_ms();
        vec![EmittedEvent {
            kind: "player.knockdown".into(),
            confidence: Confidence::Confirmed,
            dedup_key: Some(format!("knock:{}:{}", self.timing.game, self.seq)),
            data: json!({
                "via": via,
                "knockdown": true,
                "by_local": true,
                "sequence_start_ms": self.round_first_kill_epoch_ms.unwrap_or(cur_ms),
            }),
        }]
    }

    pub(crate) fn record_kill(
        &mut self,
        headshot: bool,
        via: &str,
        now: Instant,
    ) -> Vec<EmittedEvent> {
        self.record_kill_internal(headshot, via, Some(now), now_ms())
    }

    pub(crate) fn record_kill_at_epoch(
        &mut self,
        headshot: bool,
        via: &str,
        cur_epoch_ms: u64,
    ) -> Vec<EmittedEvent> {
        self.last_kill_at = None;
        self.record_kill_internal(headshot, via, None, cur_epoch_ms)
    }

    pub(crate) fn record_kill_with_epoch(
        &mut self,
        headshot: bool,
        via: &str,
        now: Instant,
        cur_epoch_ms: u64,
    ) -> Vec<EmittedEvent> {
        self.record_kill_internal(headshot, via, Some(now), cur_epoch_ms)
    }

    fn record_kill_internal(
        &mut self,
        headshot: bool,
        via: &str,
        now_opt: Option<Instant>,
        cur_epoch_ms: u64,
    ) -> Vec<EmittedEvent> {
        if via == "log" || via == "gsi" {
            self.clear_hud_suppression();
        }
        self.check_round_safety_reset(cur_epoch_ms);
        let now = now_opt.unwrap_or_else(Instant::now);
        let use_instant = now_opt.is_some();
        let elapsed_ms_opt = if let (true, Some(last)) = (use_instant, self.last_kill_at) {
            Some(now.saturating_duration_since(last).as_millis() as u64)
        } else {
            self.last_kill_epoch_ms
                .map(|prev_ms| cur_epoch_ms.saturating_sub(prev_ms))
        };

        const CROSS_SOURCE_MERGE_WINDOW_MS: u64 = 1_600;
        let cur_family = kill_source_family(via);
        self.pending_cross_kills.retain(|p| {
            let age_ms = match (use_instant, p.at_instant) {
                (true, Some(prev_t)) => now.saturating_duration_since(prev_t).as_millis() as u64,
                _ => cur_epoch_ms.abs_diff(p.epoch_ms),
            };
            age_ms <= CROSS_SOURCE_MERGE_WINDOW_MS
        });

        let mut merged = false;
        let mut upgraded_to_hs = false;

        if cur_family == "hud" || cur_family == "log" {
            let opposite = if cur_family == "hud" { "log" } else { "hud" };
            let mut matched_idx = None;
            for (idx, pending) in self.pending_cross_kills.iter().enumerate() {
                if pending.source_family == opposite {
                    let diff_ms = match (use_instant, pending.at_instant) {
                        (true, Some(prev_t)) => {
                            if now >= prev_t {
                                now.duration_since(prev_t).as_millis() as u64
                            } else {
                                prev_t.duration_since(now).as_millis() as u64
                            }
                        }
                        _ => cur_epoch_ms.abs_diff(pending.epoch_ms),
                    };
                    if diff_ms <= CROSS_SOURCE_MERGE_WINDOW_MS {
                        matched_idx = Some(idx);
                        break;
                    }
                }
            }
            if let Some(idx) = matched_idx {
                if let Some(prev) = self.pending_cross_kills.remove(idx) {
                    merged = true;
                    upgraded_to_hs = !prev.headshot && headshot;
                }
            }
        }

        if !merged {
            if let Some(elapsed_ms) = elapsed_ms_opt {
                if (!use_instant || self.last_kill_at.is_some())
                    && via.starts_with("log")
                    && self.last_kill_via.starts_with("log")
                    && elapsed_ms <= self.timing.log_merge_window_ms
                    && self.last_kill_was_headshot != headshot
                {
                    merged = true;
                    upgraded_to_hs = !self.last_kill_was_headshot && headshot;
                    if let Some(last_pending) = self
                        .pending_cross_kills
                        .iter_mut()
                        .rev()
                        .find(|p| p.source_family == "log")
                    {
                        last_pending.headshot |= headshot;
                    }
                } else {
                    if crate::tracker::is_cooldown_filter_enabled()
                        && (!use_instant || self.last_kill_at.is_some())
                        && !via.starts_with("log")
                        && !self.last_kill_via.starts_with("log")
                        && elapsed_ms < self.timing.non_log_debounce_ms
                    {
                        if crate::recorder::engine::diag::should_emit_diag() {
                            crate::recorder::engine::diag::log_event_suppression(
                                self.timing.game,
                                "player.kill",
                                via,
                                "cooldown",
                                &crate::tracker::current_live_phase(),
                                &format!(
                                    "elapsed_ms={elapsed_ms} debounce_ms={}",
                                    self.timing.non_log_debounce_ms
                                ),
                            );
                        }
                        return Vec::new();
                    }
                    if elapsed_ms > self.timing.streak_window_ms {
                        self.streak_kills = 0;
                        self.streak_first_kill_epoch_ms = None;
                    }
                    if elapsed_ms > self.timing.round_max_ms {
                        self.round_kills = 0;
                        self.ace_emitted = false;
                        self.clutch_emitted = false;
                        self.round_first_kill_epoch_ms = None;
                        self.pending_cross_kills.clear();
                    }
                }
            }
        }

        if !merged && (cur_family == "hud" || cur_family == "log") {
            while self.pending_cross_kills.len() >= 16 {
                self.pending_cross_kills.pop_front();
            }
            self.pending_cross_kills.push_back(PendingCrossKill {
                source_family: cur_family,
                at_instant: now_opt,
                epoch_ms: cur_epoch_ms,
                headshot,
            });
        }

        if self.round_first_kill_epoch_ms.is_none() {
            self.round_first_kill_epoch_ms = Some(cur_epoch_ms);
        }
        if self.streak_first_kill_epoch_ms.is_none() {
            self.streak_first_kill_epoch_ms = Some(cur_epoch_ms);
        }
        let seq_start_ms = self
            .round_first_kill_epoch_ms
            .or(self.streak_first_kill_epoch_ms)
            .unwrap_or(cur_epoch_ms);

        self.last_kill_at = now_opt.or(self.last_kill_at);
        self.last_kill_epoch_ms = Some(cur_epoch_ms);
        self.last_kill_via = via.to_string();
        self.last_kill_was_headshot = headshot || (merged && self.last_kill_was_headshot);
        self.seq = self.seq.wrapping_add(1);

        if !merged {
            self.round_kills = self.round_kills.saturating_add(1);
            self.streak_kills = self.streak_kills.saturating_add(1);
            self.total_kills = self.total_kills.saturating_add(1);
        }
        if upgraded_to_hs {
            self.total_headshots = self.total_headshots.saturating_add(1);
        }

        let mut out = Vec::new();
        let conf = if via == "log" || via == "workshop_and_hud" {
            Confidence::Confirmed
        } else {
            Confidence::Inferred
        };
        let highlight_conf = if via.starts_with("hud_") || via.starts_with("nv12_hud") {
            conf
        } else {
            Confidence::Confirmed
        };

        out.push(EmittedEvent {
            kind: "player.kill".into(),
            confidence: conf,
            dedup_key: Some(format!("ckill:{}:{}", self.seq, self.total_kills)),
            data: json!({
                "count": 1,
                "total": self.total_kills,
                "round_kills": self.round_kills,
                "streak_kills": self.streak_kills,
                "headshot": self.last_kill_was_headshot,
                "merged": merged,
                "round": self.current_round,
                "map": self.current_map,
                "mode": self.current_mode,
                "sequence_start_ms": seq_start_ms,
                "at_ms": cur_epoch_ms,
                "via": via,
                "by_local": true,
            }),
        });

        if self.last_kill_was_headshot && (!merged || upgraded_to_hs) {
            if !merged {
                self.total_headshots = self.total_headshots.saturating_add(1);
            }
            out.push(EmittedEvent {
                kind: "player.headshot".into(),
                confidence: conf,
                dedup_key: Some(format!("chs:{}:{}", self.seq, self.total_kills)),
                data: json!({
                    "count": 1,
                    "round_kills": self.round_kills,
                    "round": self.current_round,
                    "sequence_start_ms": seq_start_ms,
                    "at_ms": cur_epoch_ms,
                    "merged": merged,
                    "via": via,
                    "by_local": true,
                }),
            });
        }

        let is_round_based_tactical = matches!(
            self.timing.game,
            "cs2" | "valorant" | "rainbow_six_siege"
        );
        let multi = if is_round_based_tactical {
            self.round_kills.max(self.streak_kills)
        } else {
            self.streak_kills
        };
        if !merged && multi >= self.timing.multikill_threshold {
            self.total_multikills = self.total_multikills.saturating_add(1);
            out.push(EmittedEvent {
                kind: "player.multikill".into(),
                confidence: highlight_conf,
                dedup_key: Some(format!("cmk:{}:{}:{}", self.current_round, multi, self.seq)),
                data: json!({
                    "count": multi,
                    "round_kills": self.round_kills,
                    "streak_kills": self.streak_kills,
                    "round": self.current_round,
                    "sequence_start_ms": seq_start_ms,
                    "at_ms": cur_epoch_ms,
                    "via": via,
                    "by_local": true,
                }),
            });
        }

        let ace_allowed = self.can_emit_ace(self.current_round);
        if !merged && ace_allowed {
            self.ace_emitted = true;
            self.total_aces = self.total_aces.saturating_add(1);
            out.push(EmittedEvent {
                kind: "player.ace".into(),
                confidence: highlight_conf,
                dedup_key: Some(format!("cace:{}:{}", self.current_round, self.seq)),
                data: json!({
                    "count": multi,
                    "round_kills": self.round_kills,
                    "round": self.current_round,
                    "sequence_start_ms": seq_start_ms,
                    "at_ms": cur_epoch_ms,
                    "via": via,
                    "by_local": true,
                }),
            });
        }

        out
    }

    pub(crate) fn record_round_end(
        &mut self,
        round_label: Option<&str>,
        round_won: Option<bool>,
    ) -> Vec<EmittedEvent> {
        let alive = self.teammates_alive_at_win;
        self.record_round_end_with_teammates(round_label, round_won, alive)
    }

    pub(crate) fn record_round_end_with_teammates(
        &mut self,
        round_label: Option<&str>,
        round_won: Option<bool>,
        teammates_alive_at_win: u8,
    ) -> Vec<EmittedEvent> {
        let mut out = Vec::new();
        if let Some(r_str) = round_label {
            if let Ok(r_num) = r_str.parse::<u32>() {
                self.current_round = r_num;
            }
        }
        let rk = self.round_kills;
        let seq_start_ms = self
            .round_first_kill_epoch_ms
            .or(self.streak_first_kill_epoch_ms)
            .unwrap_or_else(now_ms);
        let clutch_qualifies = if self.timing.game != "cs2" && teammates_alive_at_win == u8::MAX {
            !self.died_in_round
                && rk >= self.timing.clutch_min_kills.max(2)
                && round_won == Some(true)
                && !self.clutch_emitted
        } else {
            !self.died_in_round
                && !self.clutch_emitted
                && crate::clips::is_valid_clutch(
                    round_won == Some(true),
                    rk,
                    self.timing.clutch_min_kills.max(2),
                    teammates_alive_at_win,
                )
        };
        if clutch_qualifies {
            self.clutch_emitted = true;
            self.total_clutches = self.total_clutches.saturating_add(1);
            self.seq = self.seq.wrapping_add(1);
            out.push(EmittedEvent {
                kind: "player.clutch".into(),
                confidence: Confidence::Confirmed,
                dedup_key: Some(format!("cclutch:{}:{}", self.current_round, self.seq)),
                data: json!({
                    "count": rk,
                    "round_kills": rk,
                    "round": self.current_round,
                    "won": round_won,
                    "teammates_alive_at_win": teammates_alive_at_win,
                    "verified_clutch": true,
                    "alive_teammates": teammates_alive_at_win,
                    "sequence_start_ms": seq_start_ms,
                    "by_local": true,
                }),
            });
        }
        if !self.died_in_round && rk >= 3 && round_won == Some(true) {
            self.seq = self.seq.wrapping_add(1);
            out.push(EmittedEvent {
                kind: "player.round_multikill_win".into(),
                confidence: Confidence::Confirmed,
                dedup_key: Some(format!("crmw:{}:{}", self.current_round, self.seq)),
                data: json!({
                    "count": rk,
                    "round_kills": rk,
                    "round": self.current_round,
                    "won": round_won,
                    "sequence_start_ms": seq_start_ms,
                    "by_local": true,
                }),
            });
        }
        let _ = seq_start_ms;
        out.push(EmittedEvent {
            kind: "round.end".into(),
            confidence: Confidence::Confirmed,
            dedup_key: None,
            data: json!({
                "round": round_label.unwrap_or(""),
                "round_number": self.current_round,
                "round_kills": rk,
                "won": round_won,
            }),
        });
        self.current_round = self.current_round.saturating_add(1);
        self.reset_round();
        self.post_round_ended_at = Some(Instant::now());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn test_soft_quiet_window_hint_non_blocking() {
        let mut tracker = CombatHighlightTracker::for_game("valorant");
        let base = Instant::now();
        assert!(!tracker.in_soft_quiet_window(base));

        tracker.suppress_hud_for(Duration::from_millis(14_000), base);
        assert!(tracker.in_soft_quiet_window(base + Duration::from_millis(1_000)));
        assert!(!tracker.in_soft_quiet_window(base + Duration::from_millis(14_500)));

        tracker.clear_hud_suppression();
        let _ = tracker.record_round_end(Some("4"), Some(true));
        let ended = tracker.post_round_ended_at.expect("round end must record timestamp");
        assert!(!tracker.in_soft_quiet_window(ended + Duration::from_millis(1_000)));
        assert!(tracker.in_soft_quiet_window(ended + Duration::from_millis(4_500)));
        assert!(!tracker.in_soft_quiet_window(ended + Duration::from_millis(13_000)));

        let log_ev = tracker.record_kill(false, "log", base);
        assert!(log_ev.iter().any(|e| e.kind == "player.kill"));
        let hud_ev = tracker.record_kill(false, "hud_banner", base + Duration::from_millis(200));
        assert!(hud_ev.iter().any(|e| e.kind == "player.kill"));
    }

    #[test]
    fn test_cross_source_valorant_kills_do_not_double_count_or_fake_ace() {
        let mut tracker = CombatHighlightTracker::for_game("valorant");
        tracker.current_round = 3;
        tracker.round_start_id = 3;
        let base = Instant::now();
        let mut multikill_counts = Vec::new();
        let mut ace_emitted = false;

        for (idx, offset_ms) in [0u64, 8_000, 16_000].iter().enumerate() {
            let hud_t = base + Duration::from_millis(*offset_ms);
            let log_t = base + Duration::from_millis(*offset_ms + 450);
            for ev in tracker.record_kill(idx == 0, "hud_banner", hud_t) {
                if ev.kind == "player.multikill" {
                    multikill_counts.push(ev.data.get("count").and_then(|v| v.as_u64()).unwrap_or(0));
                }
                if ev.kind == "player.ace" {
                    ace_emitted = true;
                }
            }
            for ev in tracker.record_kill(idx == 0, "log", log_t) {
                if ev.kind == "player.multikill" {
                    multikill_counts.push(ev.data.get("count").and_then(|v| v.as_u64()).unwrap_or(0));
                }
                if ev.kind == "player.ace" {
                    ace_emitted = true;
                }
            }
        }

        assert_eq!(tracker.round_kills, 3);
        assert_eq!(tracker.total_kills, 3);
        assert!(!ace_emitted);
        assert!(!tracker.ace_emitted);
        assert_eq!(tracker.total_aces, 0);
        assert_eq!(multikill_counts, vec![2, 3]);
    }

    #[test]
    fn test_cross_source_rapid_burst_out_of_order_and_headshot_upgrade() {
        let mut tracker = CombatHighlightTracker::for_game("valorant");
        tracker.current_round = 1;
        tracker.round_start_id = 1;

        let e_h1 = tracker.record_kill_at_epoch(false, "hud_banner", 10_000);
        let e_h2 = tracker.record_kill_at_epoch(false, "hud_banner", 10_500);
        let e_l1 = tracker.record_kill_at_epoch(true, "log", 10_800);
        let e_l2 = tracker.record_kill_at_epoch(false, "log", 11_200);

        assert_eq!(tracker.round_kills, 2);
        assert_eq!(tracker.total_kills, 2);
        assert_eq!(tracker.total_headshots, 1);
        assert_eq!(tracker.total_multikills, 1);
        assert!(e_l1.iter().any(|e| e.kind == "player.headshot"));
        assert!(!e_l2.iter().any(|e| e.kind == "player.multikill"));
        assert!(e_h1.iter().any(|e| e.kind == "player.kill"));
        assert!(e_h2.iter().any(|e| e.kind == "player.multikill"));
    }
}

