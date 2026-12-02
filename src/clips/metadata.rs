#![allow(dead_code, unused_imports)]
use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub const DEFAULT_THUMB_CACHE_QUOTA_BYTES: u64 = 256 * 1024 * 1024;
pub const THUMB_TARGET_WIDTH: u32 = 320;
pub const THUMB_TARGET_HEIGHT: u32 = 180;
pub const THUMBNAIL_CACHE_WIDTH: u32 = THUMB_TARGET_WIDTH;
pub const THUMBNAIL_CACHE_HEIGHT: u32 = THUMB_TARGET_HEIGHT;
pub const CLIP_LIBRARY_INDEX_SCHEMA_VERSION: u32 = 2;

fn default_stem_names() -> Vec<String> {
    Vec::new()
}

fn default_stem_sample_rates() -> Vec<u32> {
    Vec::new()
}

pub fn sanitize_stem_id(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .strip_suffix(".exe")
        .or_else(|| raw.trim().strip_suffix(".EXE"))
        .unwrap_or(raw.trim());
    let mut out = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if (ch == '_' || ch == '-' || ch.is_whitespace()) && !out.ends_with('_') && !out.is_empty() {
            out.push('_');
        }
    }
    let clean = out.trim_matches('_').to_string();
    if clean.is_empty() {
        "app".to_string()
    } else {
        clean
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CanonicalHighlightKind {
    Manual = 1,
    Kill = 2,
    Goal = 3,
    Save = 4,
    HatTrick = 5,
    Multikill = 6,
    MultikillWin = 7,
    SquadWipe = 8,
    Clutch = 9,
    Ace = 10,
}

impl Default for CanonicalHighlightKind {
    fn default() -> Self {
        Self::Manual
    }
}

impl Serialize for CanonicalHighlightKind {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_tag())
    }
}

impl<'de> Deserialize<'de> for CanonicalHighlightKind {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let opt = Option::<String>::deserialize(deserializer)?;
        Ok(match opt {
            Some(s) => Self::from_event_kind(&s),
            None => Self::Manual,
        })
    }
}

impl CanonicalHighlightKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ace => "ace",
            Self::Clutch => "clutch",
            Self::SquadWipe => "squad_wipe",
            Self::MultikillWin => "multikill_win",
            Self::Multikill => "multikill",
            Self::HatTrick => "hat_trick",
            Self::Save => "save",
            Self::Goal => "goal",
            Self::Kill => "kill",
            Self::Manual => "manual",
        }
    }

    pub fn as_tag(self) -> &'static str {
        self.as_str()
    }

    pub fn as_event_kind(self) -> &'static str {
        match self {
            Self::Ace => "player.ace",
            Self::Clutch => "player.clutch",
            Self::SquadWipe => "player.squad_wipe",
            Self::MultikillWin => "player.round_multikill_win",
            Self::Multikill => "player.multikill",
            Self::HatTrick => "sport.hat_trick",
            Self::Save => "sport.epic_save",
            Self::Goal => "sport.goal",
            Self::Kill => "player.kill",
            Self::Manual => "manual",
        }
    }

    pub fn display_tag(self) -> &'static str {
        match self {
            Self::Ace => "Ace",
            Self::Clutch => "Clutch",
            Self::SquadWipe => "Squad Wipe",
            Self::MultikillWin => "Multikill Win",
            Self::Multikill => "Multikill",
            Self::HatTrick => "Hat Trick",
            Self::Save => "Save",
            Self::Goal => "Goal",
            Self::Kill => "Kill",
            Self::Manual => "Manual",
        }
    }

    pub fn priority_rank(self) -> u8 {
        match self {
            Self::Ace => 60,
            Self::Clutch => 50,
            Self::SquadWipe => 46,
            Self::MultikillWin => 45,
            Self::Multikill => 40,
            Self::HatTrick => 35,
            Self::Save => 32,
            Self::Goal => 30,
            Self::Kill => 20,
            Self::Manual => 10,
        }
    }

    pub fn is_highlight(self) -> bool {
        !matches!(self, Self::Manual)
    }

    pub fn from_event_kind(raw: &str) -> Self {
        Self::from_event_kind_with_kills(raw, 0)
    }

    pub fn from_event_kind_with_kills(raw: &str, kill_count: u32) -> Self {
        let low = raw.trim().to_lowercase();
        let is_sports = matches!(
            low.as_str(),
            "sport.goal"
                | "goal"
                | "goal_scored"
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
                | "sport.epic_save"
                | "statfeed.epic_save"
                | "statfeed.save"
                | "statfeed.savior"
                | "save"
                | "epic_save"
                | "sport.hat_trick"
                | "statfeed.hat_trick"
                | "hat_trick"
                | "hattrick"
        );
        if kill_count >= 5 && !is_sports {
            return Self::Ace;
        }
        let base = match low.as_str() {
            "player.ace"
            | "ace"
            | "pentakill"
            | "penta"
            | "5k"
            | "rampage" => Self::Ace,
            "sport.hat_trick"
            | "statfeed.hat_trick"
            | "hattrick"
            | "hat_trick" => Self::HatTrick,
            "sport.epic_save"
            | "statfeed.epic_save"
            | "statfeed.save"
            | "statfeed.savior"
            | "save"
            | "epic_save" => Self::Save,
            "player.clutch"
            | "clutch"
            | "statfeed.overtime_goal" => Self::Clutch,
            "team_wipe"
            | "squad_wipe"
            | "player.squad_wipe" => Self::SquadWipe,
            "player.round_multikill_win"
            | "round_multikill_win"
            | "multikill_win" => Self::MultikillWin,
            "player.multikill"
            | "multikill"
            | "multi"
            | "doublekill"
            | "triplekill"
            | "quadrakill"
            | "2k"
            | "3k"
            | "4k" => {
                if kill_count >= 5 && !is_sports {
                    Self::Ace
                } else {
                    Self::Multikill
                }
            }
            "sport.goal"
            | "goal"
            | "goal_scored"
            | "statfeed.goal"
            | "statfeed.aerial_goal"
            | "statfeed.backwards_goal"
            | "statfeed.bicycle_goal"
            | "statfeed.long_goal"
            | "statfeed.hoops_swish_goal"
            | "statfeed.pool_shot"
            | "statfeed.turtle_goal"
            | "statfeed.double_tap" => Self::Goal,
            "player.kill"
            | "kill"
            | "workshop.kill"
            | "champion_kill"
            | "first_blood"
            | "1stblood" => Self::Kill,
            "manual"
            | "manual.clip"
            | "replay.hotkey"
            | "replay"
            | "manual.direct_clip"
            | "direct.clip"
            | "direct"
            | "clip"
            | "player.headshot"
            | "headshot"
            | "hs"
            | "player.assist"
            | "assist"
            | "player.knockdown"
            | "knockdown"
            | "knock"
            | "statfeed.demolish"
            | "statfeed.extermination"
            | "objective.first_blood"
            | "objective.secured"
            | "dragon_kill"
            | "baron_kill"
            | "herald_kill"
            | "horde_kill"
            | "atakhan_kill"
            | "obj"
            | "player.mvp"
            | "match.mvp"
            | "statfeed.mvp"
            | "mvp"
            | "bomb.defused"
            | "defuse"
            | "bomb.planted"
            | "plant"
            | "" => Self::Manual,
            other => {
                let tokens: Vec<&str> = other
                    .split(['.', '_', '-'])
                    .filter(|t| !t.is_empty())
                    .collect();
                let has_hat_trick = tokens.contains(&"hattrick")
                    || tokens.windows(2).any(|w| w == ["hat", "trick"]);
                if tokens.contains(&"ace")
                    || tokens.contains(&"penta")
                    || tokens.contains(&"pentakill")
                    || tokens.contains(&"rampage")
                    || has_hat_trick
                {
                    Self::Ace
                } else if other.contains("clutch") || other.contains("wipe") {
                    Self::Clutch
                } else if other.contains("multi")
                    || other.contains("quad")
                    || other.contains("triple")
                    || other.contains("double")
                {
                    Self::Multikill
                } else if other.contains("goal")
                    || other.contains("epic_save")
                    || other.starts_with("statfeed.save")
                    || other.starts_with("sport.save")
                {
                    Self::Goal
                } else if tokens.contains(&"kill") {
                    Self::Kill
                } else {
                    Self::Manual
                }
            }
        };
        let is_non_kill_marker = matches!(
            low.as_str(),
            "bomb.planted"
                | "bomb.defused"
                | "plant"
                | "defuse"
                | "player.mvp"
                | "match.mvp"
                | "statfeed.mvp"
                | "mvp"
                | "player.headshot"
                | "headshot"
                | "hs"
                | "player.assist"
                | "assist"
                | "objective.secured"
                | "objective.first_blood"
                | "statfeed.demolish"
                | "player.knockdown"
                | "knockdown"
        );
        if kill_count >= 2 && base < Self::Multikill && !is_non_kill_marker {
            Self::Multikill
        } else if kill_count >= 1 && base == Self::Manual && !is_non_kill_marker {
            Self::Kill
        } else {
            base
        }
    }
}

pub fn classify_window_for_game(
    game: &str,
    events: &[ClipEventMarker],
    kills: u32,
    inferred_only: bool,
) -> CanonicalHighlightKind {
    use crate::games::definitions::{highlight_policy_for_game, AceRule};
    let policy = highlight_policy_for_game(game);
    let mut best = CanonicalHighlightKind::Manual;
    let mut has_explicit_hat_trick = false;

    for ev in events {
        let low = ev.kind.trim().to_ascii_lowercase();
        let cand = ev.canonical_kind();
        if matches!(
            low.as_str(),
            "sport.hat_trick" | "hat_trick" | "statfeed.hat_trick" | "player.ace" | "ace"
        ) {
            if matches!(
                low.as_str(),
                "sport.hat_trick" | "hat_trick" | "statfeed.hat_trick" | "player.ace"
            ) {
                has_explicit_hat_trick = true;
            }
        }
        if cand == CanonicalHighlightKind::Ace {
            match policy.ace {
                AceRule::RoundWipe(req) | AceRule::StreakKills(req) => {
                    if kills >= req {
                        best = best.max(CanonicalHighlightKind::Ace);
                    } else if kills >= 2 {
                        best = best.max(CanonicalHighlightKind::Multikill);
                    } else {
                        best = best.max(CanonicalHighlightKind::Kill);
                    }
                }
                AceRule::HatTrick(_) => {
                    if matches!(
                        low.as_str(),
                        "sport.hat_trick" | "hat_trick" | "statfeed.hat_trick" | "player.ace"
                    ) {
                        best = best.max(CanonicalHighlightKind::Ace);
                    } else if kills >= 2 {
                        best = best.max(CanonicalHighlightKind::Multikill);
                    } else {
                        best = best.max(CanonicalHighlightKind::Kill);
                    }
                }
                AceRule::Never => {
                    if kills >= 2 {
                        best = best.max(CanonicalHighlightKind::Multikill);
                    } else {
                        best = best.max(CanonicalHighlightKind::Kill);
                    }
                }
            }
        } else if cand > best {
            best = cand;
        }
    }

    match policy.ace {
        AceRule::RoundWipe(req) | AceRule::StreakKills(req) => {
            if kills >= req {
                best = best.max(CanonicalHighlightKind::Ace);
            } else if kills >= 2 && best < CanonicalHighlightKind::Multikill {
                best = CanonicalHighlightKind::Multikill;
            } else if kills == 1 && best == CanonicalHighlightKind::Manual {
                best = CanonicalHighlightKind::Kill;
            }
        }
        AceRule::HatTrick(_) => {
            if has_explicit_hat_trick {
                best = best.max(CanonicalHighlightKind::Ace);
            } else if kills >= 2 && best < CanonicalHighlightKind::Multikill {
                best = CanonicalHighlightKind::Multikill;
            } else if kills == 1 && best == CanonicalHighlightKind::Manual {
                best = CanonicalHighlightKind::Kill;
            }
        }
        AceRule::Never => {
            if best == CanonicalHighlightKind::Ace {
                best = if kills >= 2 {
                    CanonicalHighlightKind::Multikill
                } else {
                    CanonicalHighlightKind::Kill
                };
            }
            if kills >= 2 && best < CanonicalHighlightKind::Multikill {
                best = CanonicalHighlightKind::Multikill;
            } else if kills == 1 && best == CanonicalHighlightKind::Manual {
                best = CanonicalHighlightKind::Kill;
            }
        }
    }

    if inferred_only && best > CanonicalHighlightKind::Multikill {
        CanonicalHighlightKind::Multikill
    } else {
        best
    }
}

fn default_unknown_teammates_alive() -> u8 {
    u8::MAX
}

pub fn is_valid_clutch(
    round_win: bool,
    round_kills: u32,
    clutch_min_kills: u32,
    teammates_alive_at_win: u8,
) -> bool {
    round_win && round_kills >= clutch_min_kills && teammates_alive_at_win == 0
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipEventMarker {
    pub kind: String,
    #[serde(default, alias = "at_ms")]
    pub t_ms: u64,
    #[serde(default)]
    pub relative_t_ms: u64,
    #[serde(default = "default_unknown_teammates_alive")]
    pub teammates_alive_at_win: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headshot: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weapon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kills_delta: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_clutch: Option<bool>,
}

impl ClipEventMarker {
    pub fn new(kind: impl Into<String>, t_ms: u64, window_start_ms: u64) -> Self {
        let rel = t_ms.saturating_sub(window_start_ms);
        Self {
            kind: kind.into(),
            t_ms,
            relative_t_ms: rel,
            teammates_alive_at_win: u8::MAX,
            headshot: None,
            weapon: None,
            kills_delta: None,
            verified_clutch: None,
        }
    }

    pub fn from_relative(kind: impl Into<String>, rel_ms: u64) -> Self {
        Self {
            kind: kind.into(),
            t_ms: rel_ms,
            relative_t_ms: rel_ms,
            teammates_alive_at_win: u8::MAX,
            headshot: None,
            weapon: None,
            kills_delta: None,
            verified_clutch: None,
        }
    }

    pub fn canonical_kind(&self) -> CanonicalHighlightKind {
        CanonicalHighlightKind::from_event_kind(&self.kind)
    }

    pub fn offset_ms(&self) -> u64 {
        if self.relative_t_ms > 0 || self.t_ms == 0 {
            self.relative_t_ms
        } else {
            self.t_ms
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipStemSidecarEntry {
    pub id: String,
    pub executable: String,
    pub display_name: String,
    #[serde(default)]
    pub icon_path: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ClipSidecarMeta {
    #[serde(default)]
    pub display_title: String,
    #[serde(default)]
    pub game: String,
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub event_kind: String,
    #[serde(default)]
    pub primary_highlight: Option<CanonicalHighlightKind>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub events: Vec<ClipEventMarker>,
    #[serde(default)]
    pub map: String,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub weapon: String,
    #[serde(default)]
    pub kills: Option<u32>,
    #[serde(default)]
    pub favorite: bool,
    #[serde(default)]
    pub created_epoch_secs: u64,
    #[serde(default)]
    pub duration_secs: Option<f64>,
    #[serde(default, alias = "has_separate_stems")]
    pub has_separated_stems: Option<bool>,
    #[serde(default = "default_stem_names")]
    pub stem_names: Vec<String>,
    #[serde(default = "default_stem_sample_rates")]
    pub stem_sample_rates: Vec<u32>,
    #[serde(default)]
    pub stems: Vec<ClipStemSidecarEntry>,
    #[serde(default)]
    pub stem_fallback_reason: Option<String>,
    #[serde(default)]
    pub keyframe_timestamps_ms: Vec<u64>,
    #[serde(default)]
    pub video_width: Option<u32>,
    #[serde(default)]
    pub video_height: Option<u32>,
    #[serde(default)]
    pub video_fps: Option<u32>,
    #[serde(default)]
    pub video_codec: Option<String>,
    #[serde(default)]
    pub audio_codec: Option<String>,
    #[serde(default)]
    pub streak_id: Option<u64>,
    #[serde(default)]
    pub priority_rank: Option<u8>,
}

pub fn is_scannable_clip_video_path(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
        return false;
    };
    if ext.eq_ignore_ascii_case("part") || ext.eq_ignore_ascii_case("tmp") {
        return false;
    }
    ext.eq_ignore_ascii_case("mp4") || ext.eq_ignore_ascii_case("mkv")
}

pub type ClipSidecarMetadata = ClipSidecarMeta;
pub type ClipMetadataSidecar = ClipSidecarMeta;

impl ClipSidecarMeta {
    pub fn legacy_four_stems() -> Vec<ClipStemSidecarEntry> {
        vec![
            ClipStemSidecarEntry {
                id: "game".to_string(),
                executable: "game.exe".to_string(),
                display_name: "Game".to_string(),
                icon_path: None,
            },
            ClipStemSidecarEntry {
                id: "discord".to_string(),
                executable: "discord.exe".to_string(),
                display_name: "Discord".to_string(),
                icon_path: None,
            },
            ClipStemSidecarEntry {
                id: "mic".to_string(),
                executable: "microphone".to_string(),
                display_name: "Microphone".to_string(),
                icon_path: None,
            },
            ClipStemSidecarEntry {
                id: "other".to_string(),
                executable: "other.exe".to_string(),
                display_name: "Other".to_string(),
                icon_path: None,
            },
        ]
    }

    pub fn highest_highlight_kind(&self) -> CanonicalHighlightKind {
        use crate::games::definitions::{highlight_policy_for_game, AceRule};
        let mut prim = self.primary_highlight.unwrap_or_else(|| {
            CanonicalHighlightKind::from_event_kind(&self.event_kind)
                .max(CanonicalHighlightKind::from_event_kind(&self.tag))
        });
        let k_cnt = count_verified_kills_in_markers(&self.events, self.kills, prim);
        let policy = highlight_policy_for_game(&self.game);
        let allow_ace = match policy.ace {
            AceRule::RoundWipe(req) | AceRule::StreakKills(req) => k_cnt >= req,
            AceRule::HatTrick(_) => {
                self.events.iter().any(|ev| {
                    matches!(
                        ev.kind.trim().to_ascii_lowercase().as_str(),
                        "sport.hat_trick" | "hat_trick" | "statfeed.hat_trick" | "player.ace"
                    )
                }) || self.tag.eq_ignore_ascii_case("ace")
                    || self.event_kind.eq_ignore_ascii_case("sport.hat_trick")
            }
            AceRule::Never => false,
        };
        let clamp_cand = |c: CanonicalHighlightKind| -> CanonicalHighlightKind {
            let sports = matches!(
                c,
                CanonicalHighlightKind::Goal | CanonicalHighlightKind::Save | CanonicalHighlightKind::HatTrick
            );
            if sports {
                return c;
            }
            if c == CanonicalHighlightKind::Ace && !allow_ace {
                if k_cnt >= 2 {
                    CanonicalHighlightKind::Multikill
                } else if k_cnt >= 1 {
                    CanonicalHighlightKind::Kill
                } else {
                    CanonicalHighlightKind::Manual
                }
            } else if k_cnt == 0
                && matches!(
                    c,
                    CanonicalHighlightKind::Kill
                        | CanonicalHighlightKind::Multikill
                        | CanonicalHighlightKind::MultikillWin
                        | CanonicalHighlightKind::SquadWipe
                        | CanonicalHighlightKind::Clutch
                        | CanonicalHighlightKind::Ace
                )
            {
                CanonicalHighlightKind::Manual
            } else if k_cnt < 2
                && matches!(
                    c,
                    CanonicalHighlightKind::Multikill
                        | CanonicalHighlightKind::MultikillWin
                        | CanonicalHighlightKind::SquadWipe
                )
            {
                if k_cnt >= 1 {
                    CanonicalHighlightKind::Kill
                } else {
                    CanonicalHighlightKind::Manual
                }
            } else {
                c
            }
        };

        let mut best = if !self.events.is_empty() {
            classify_window_for_game(&self.game, &self.events, k_cnt, false)
        } else {
            CanonicalHighlightKind::Manual
        };
        prim = clamp_cand(prim);
        best = best.max(prim);
        best = best.max(clamp_cand(CanonicalHighlightKind::from_event_kind_with_kills(
            &self.event_kind,
            k_cnt,
        )));
        best = best.max(clamp_cand(CanonicalHighlightKind::from_event_kind_with_kills(
            &self.tag,
            k_cnt,
        )));
        for t in &self.tags {
            best = best.max(clamp_cand(CanonicalHighlightKind::from_event_kind_with_kills(
                t, k_cnt,
            )));
        }
        best
    }

    pub fn is_unseparated_fallback(&self) -> bool {
        self.has_separated_stems == Some(false) || self.stem_fallback_reason.is_some()
    }

    pub fn effective_has_separated_stems(&self) -> Option<bool> {
        if self.is_unseparated_fallback() {
            return Some(false);
        }
        let valid_app_stems = self.stems.iter().any(|s| {
            !matches!(s.id.as_str(), "mic" | "microphone" | "unseparated")
                && !s.display_name.eq_ignore_ascii_case("Game / System")
                && !s.display_name.eq_ignore_ascii_case("Unseparated")
        });
        if valid_app_stems {
            return Some(true);
        }
        if !self.stems.is_empty() {
            return Some(false);
        }
        self.has_separated_stems
    }

    pub fn resolved_stems(&self) -> Vec<ClipStemSidecarEntry> {
        if self.is_unseparated_fallback() {
            return Vec::new();
        }
        if !self.stems.is_empty() {
            let filtered: Vec<ClipStemSidecarEntry> = self
                .stems
                .iter()
                .filter(|s| {
                    !s.id.eq_ignore_ascii_case("unseparated")
                        && !s.display_name.eq_ignore_ascii_case("Game / System")
                        && !s.display_name.eq_ignore_ascii_case("Unseparated")
                })
                .cloned()
                .collect();
            if filtered
                .iter()
                .any(|s| !matches!(s.id.as_str(), "mic" | "microphone"))
            {
                return filtered;
            }
            return Vec::new();
        }
        if self.has_separated_stems.unwrap_or(false) && !self.stem_names.is_empty() {
            let game_low = self.game.trim().to_lowercase();
            return self
                .stem_names
                .iter()
                .enumerate()
                .filter(|(i, name)| *i > 0 && !name.eq_ignore_ascii_case("Master") && !name.eq_ignore_ascii_case("Full Mix"))
                .map(|(_, name)| {
                    let low = name.to_lowercase();
                    let id = if low.contains("game") || (!game_low.is_empty() && low == game_low) {
                        "game".to_string()
                    } else if low.contains("discord") {
                        "discord".to_string()
                    } else if low.contains("mic") {
                        "mic".to_string()
                    } else if low.contains("other") {
                        "other".to_string()
                    } else {
                        sanitize_stem_id(name)
                    };
                    let exe = if id == "mic" {
                        "microphone".to_string()
                    } else {
                        format!("{}.exe", sanitize_stem_id(name))
                    };
                    ClipStemSidecarEntry {
                        id,
                        executable: exe,
                        display_name: name.clone(),
                        icon_path: None,
                    }
                })
                .collect();
        }
        Vec::new()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CachedClipIndexEntry {
    pub path_str: String,
    pub file_size_bytes: u64,
    pub mtime_secs: u64,
    pub duration_secs: f64,
    #[serde(default, alias = "has_separated_stems")]
    pub has_separate_stems: bool,
    pub display_title: String,
    pub game: String,
    pub tag: String,
    #[serde(default)]
    pub map: String,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub weapon: String,
    #[serde(default)]
    pub kills: Option<u32>,
    pub favorite: bool,
    #[serde(default)]
    pub stem_names: Vec<String>,
    #[serde(default)]
    pub stem_sample_rates: Vec<u32>,
    #[serde(default)]
    pub stems: Vec<ClipStemSidecarEntry>,
    #[serde(default)]
    pub stem_fallback_reason: Option<String>,
    #[serde(default)]
    pub primary_highlight: CanonicalHighlightKind,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub events: Vec<ClipEventMarker>,
    #[serde(default)]
    pub keyframe_timestamps_ms: Vec<u64>,
    #[serde(default)]
    pub video_width: Option<u32>,
    #[serde(default)]
    pub video_height: Option<u32>,
    #[serde(default)]
    pub video_fps: Option<u32>,
    #[serde(default)]
    pub video_codec: Option<String>,
    #[serde(default)]
    pub audio_codec: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QuarantinedClipIndexEntry {
    pub raw_json: String,
    pub reason: String,
    pub quarantined_epoch_secs: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VersionedClipLibraryIndex {
    pub schema_version: u32,
    pub updated_epoch_secs: u64,
    #[serde(default)]
    pub entries: Vec<CachedClipIndexEntry>,
    #[serde(default)]
    pub quarantined: Vec<QuarantinedClipIndexEntry>,
}

impl Default for VersionedClipLibraryIndex {
    fn default() -> Self {
        Self {
            schema_version: CLIP_LIBRARY_INDEX_SCHEMA_VERSION,
            updated_epoch_secs: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            entries: Vec::new(),
            quarantined: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClipItem {
    pub id: u64,
    pub display_title: String,
    pub game: String,
    pub tag: String,
    pub map: String,
    pub mode: String,
    pub weapon: String,
    pub kills: Option<u32>,
    pub date_label: String,
    pub duration_secs: f64,
    pub duration_label: String,
    pub favorite: bool,
    pub has_separate_stems: bool,
    pub file_path: PathBuf,
    pub thumb_path: PathBuf,
    pub mtime_secs: u64,
    #[serde(default)]
    pub is_pending: bool,
    #[serde(default)]
    pub stem_names: Vec<String>,
    #[serde(default)]
    pub stem_sample_rates: Vec<u32>,
    #[serde(default)]
    pub stems: Vec<ClipStemSidecarEntry>,
    #[serde(default)]
    pub stem_fallback_reason: Option<String>,
    #[serde(default)]
    pub primary_highlight: CanonicalHighlightKind,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub events: Vec<ClipEventMarker>,
}

impl ClipItem {
    pub fn stems(&self) -> Vec<ClipStemSidecarEntry> {
        if !self.has_separate_stems {
            return Vec::new();
        }
        if !self.stems.is_empty() {
            return self.stems.clone();
        }
        if let Some(s) = load_clip_sidecar(&self.file_path) {
            let r = s.resolved_stems();
            if !r.is_empty() {
                return r;
            }
        }
        if self.has_separate_stems && !self.stem_names.is_empty() {
            let game_low = self.game.trim().to_lowercase();
            self.stem_names
                .iter()
                .enumerate()
                .filter(|(i, name)| *i > 0 && !name.eq_ignore_ascii_case("Master") && !name.eq_ignore_ascii_case("Full Mix"))
                .map(|(_, name)| {
                    let low = name.to_lowercase();
                    let id = if low.contains("game") || (!game_low.is_empty() && low == game_low) {
                        "game".to_string()
                    } else if low.contains("discord") {
                        "discord".to_string()
                    } else if low.contains("mic") {
                        "mic".to_string()
                    } else if low.contains("other") {
                        "other".to_string()
                    } else {
                        sanitize_stem_id(name)
                    };
                    let exe = if id == "mic" {
                        "microphone".to_string()
                    } else {
                        format!("{}.exe", sanitize_stem_id(name))
                    };
                    ClipStemSidecarEntry {
                        id,
                        executable: exe,
                        display_name: name.clone(),
                        icon_path: None,
                    }
                })
                .collect()
        } else {
            Vec::new()
        }
    }
}

pub fn write_atomic_json(path: &Path, content: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    let mut tmp = path.to_path_buf();
    let file_name = path.file_name().unwrap_or_default().to_os_string();
    let mut tmp_name = file_name;
    tmp_name.push(".tmp");
    tmp.set_file_name(tmp_name);

    std::fs::write(&tmp, content)?;
    #[cfg(windows)]
    let _ = std::fs::remove_file(path);
    if let Err(_) = std::fs::rename(&tmp, path) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(path, content);
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(())
}

pub fn resolve_app_cache_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("CLOTCH_CACHE_DIR") {
        if !custom.trim().is_empty() {
            let p = PathBuf::from(custom);
            let _ = std::fs::create_dir_all(&p);
            return p;
        }
    }
    #[cfg(test)]
    {
        let p = std::env::temp_dir()
            .join("clotch_unit_tests")
            .join(format!("cache_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&p);
        return p;
    }
    #[cfg(not(test))]
    {
        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            let p = PathBuf::from(local_app_data).join("Clotch");
            let _ = std::fs::create_dir_all(&p);
            return p;
        }
        let fallback = PathBuf::from("ClotchCache");
        let _ = std::fs::create_dir_all(&fallback);
        fallback
    }
}

pub fn resolve_library_dir() -> PathBuf {
    let p = resolve_app_cache_dir().join("library");
    let _ = std::fs::create_dir_all(&p);
    p
}

pub fn resolve_cache_dir() -> PathBuf {
    let p = resolve_app_cache_dir().join("cache");
    let _ = std::fs::create_dir_all(&p);
    p
}

pub fn resolve_tmp_dir() -> PathBuf {
    let p = resolve_app_cache_dir().join("tmp");
    let _ = std::fs::create_dir_all(&p);
    p
}

pub fn resolve_thumbs_cache_dir() -> PathBuf {
    let p = resolve_cache_dir().join("thumbs");
    let _ = std::fs::create_dir_all(&p);
    p
}

pub fn resolve_waveforms_cache_dir() -> PathBuf {
    let p = resolve_cache_dir().join("waveforms");
    let _ = std::fs::create_dir_all(&p);
    p
}

pub fn resolve_filmstrips_cache_dir() -> PathBuf {
    let p = resolve_cache_dir().join("filmstrips");
    let _ = std::fs::create_dir_all(&p);
    p
}

pub fn resolve_icons_cache_dir() -> PathBuf {
    let p = resolve_cache_dir().join("icons");
    let _ = std::fs::create_dir_all(&p);
    p
}

#[cfg(test)]
pub(crate) static CACHE_ENV_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn resolve_clip_meta_cache_dir() -> PathBuf {
    let p = resolve_library_dir().join("clip_meta");
    let _ = std::fs::create_dir_all(&p);
    p
}

pub fn normalize_clip_path_for_id(path: &Path) -> String {
    let raw_str = path.to_string_lossy();
    let stripped = raw_str
        .strip_prefix(r"\\?\UNC\")
        .map(|s| format!(r"\\{s}"))
        .or_else(|| {
            raw_str
                .strip_prefix(r"\\?\")
                .or_else(|| raw_str.strip_prefix(r"\?\"))
                .map(str::to_string)
        })
        .unwrap_or_else(|| raw_str.to_string());
    stripped.replace('\\', "/").to_lowercase()
}

pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x00000100000001b3;
    let mut hash = OFFSET_BASIS;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

pub fn compute_stable_clip_id(path: &Path) -> u64 {
    let norm = normalize_clip_path_for_id(path);
    fnv1a_64(norm.as_bytes())
}

pub fn resolve_clip_sidecar_path(video_path: &Path) -> PathBuf {
    let cid = compute_stable_clip_id(video_path);
    resolve_clip_meta_cache_dir().join(format!("{cid:016x}.json"))
}

pub fn legacy_cache_clip_sidecar_path(video_path: &Path) -> PathBuf {
    let cid = compute_stable_clip_id(video_path);
    resolve_app_cache_dir().join("clip_meta").join(format!("{cid:016x}.json"))
}

pub fn sidecar_path_for_clip(video_path: &Path) -> PathBuf {
    resolve_clip_sidecar_path(video_path)
}

pub fn legacy_sidecar_path_for_clip(video_path: &Path) -> PathBuf {
    video_path.with_extension("json")
}

pub fn load_clip_sidecar(video_path: &Path) -> Option<ClipSidecarMeta> {
    migrate_or_read_clip_sidecar(video_path)
}

pub fn save_clip_sidecar(video_path: &Path, meta: &ClipSidecarMeta) -> io::Result<PathBuf> {
    let cache_sidecar = resolve_clip_sidecar_path(video_path);
    let serialized = serde_json::to_string_pretty(meta)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    write_atomic_json(&cache_sidecar, &serialized)?;
    let legacy = legacy_sidecar_path_for_clip(video_path);
    if legacy.exists() {
        let _ = std::fs::remove_file(&legacy);
    }
    let legacy_cache = legacy_cache_clip_sidecar_path(video_path);
    if legacy_cache != cache_sidecar && legacy_cache.exists() {
        let _ = std::fs::remove_file(&legacy_cache);
    }
    Ok(cache_sidecar)
}

pub fn resolve_thumb_cache_path(video_path: &Path, mtime_secs: u64) -> PathBuf {
    let cid = compute_stable_clip_id(video_path);
    resolve_thumbs_cache_dir().join(format!("{cid:016x}_{mtime_secs}.jpg"))
}

pub fn query_thumbnail_cache_disk_bytes(cache_dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(cache_dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        if let Ok(meta) = entry.metadata() {
            if meta.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

pub fn clear_thumbnail_disk_cache(cache_dir: &Path) -> io::Result<u64> {
    if !cache_dir.exists() {
        return Ok(0);
    }
    let mut freed = 0u64;
    for entry in std::fs::read_dir(cache_dir)?.flatten() {
        let p = entry.path();
        if let Ok(meta) = entry.metadata() {
            if meta.is_file() {
                let len = meta.len();
                if std::fs::remove_file(&p).is_ok() {
                    freed = freed.saturating_add(len);
                }
            }
        }
    }
    Ok(freed)
}

pub fn enforce_thumbnail_disk_quota(cache_dir: &Path, quota_bytes: u64) -> (u64, usize) {
    let Ok(entries) = std::fs::read_dir(cache_dir) else {
        return (0, 0);
    };
    let mut files: Vec<(PathBuf, u64, u128, String)> = Vec::new();
    let mut total_bytes = 0u64;
    let mut evicted = 0usize;

    for entry in entries.flatten() {
        let p = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let ext = p
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext == "rgba" {
            let jpg_peer = p.with_extension("jpg");
            if jpg_peer.exists() {
                let _ = std::fs::remove_file(&p);
                evicted += 1;
                continue;
            }
        }
        if ext != "jpg" && ext != "jpeg" && ext != "webp" && ext != "rgba" {
            continue;
        }
        let len = meta.len();
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let fname = p
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        total_bytes = total_bytes.saturating_add(len);
        files.push((p, len, mtime_ns, fname));
    }

    if total_bytes <= quota_bytes {
        return (total_bytes, evicted);
    }

    files.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.3.cmp(&b.3)));

    for (path, len, _, _) in files {
        if total_bytes <= quota_bytes {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total_bytes = total_bytes.saturating_sub(len);
            evicted += 1;
        }
    }

    (total_bytes, evicted)
}

pub fn encode_and_store_thumbnail_jpeg(
    thumb_path: &Path,
    width: u32,
    height: u32,
    rgba: &[u8],
    quota_bytes: u64,
) -> io::Result<u64> {
    if width != THUMB_TARGET_WIDTH || height != THUMB_TARGET_HEIGHT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "thumbnail dimensions must match fixed compact target size",
        ));
    }
    let expected = (width as usize) * (height as usize) * 4;
    if rgba.len() != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid RGBA byte length for thumbnail",
        ));
    }
    if let Some(parent) = thumb_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let img = image::RgbaImage::from_raw(width, height, rgba.to_vec()).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "failed to construct RgbaImage")
    })?;
    let dynamic = image::DynamicImage::ImageRgba8(img).into_rgb8();
    let mut encoded = Vec::with_capacity(24 * 1024);
    let mut cursor = io::Cursor::new(&mut encoded);
    dynamic
        .write_to(&mut cursor, image::ImageFormat::Jpeg)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;

    let tmp_path = thumb_path.with_extension("jpg.tmp");
    std::fs::write(&tmp_path, &encoded)?;
    if let Err(e) = std::fs::rename(&tmp_path, thumb_path) {
        let _ = std::fs::write(thumb_path, &encoded);
        let _ = std::fs::remove_file(&tmp_path);
        let _ = e;
    }
    let legacy_rgba = thumb_path.with_extension("rgba");
    if legacy_rgba.exists() {
        let _ = std::fs::remove_file(&legacy_rgba);
    }
    if let Some(parent) = thumb_path.parent() {
        static THUMB_QUOTA_TICK: std::sync::atomic::AtomicU32 =
            std::sync::atomic::AtomicU32::new(0);
        let tick = THUMB_QUOTA_TICK.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if quota_bytes != DEFAULT_THUMB_CACHE_QUOTA_BYTES || tick % 8 == 0 {
            let _ = enforce_thumbnail_disk_quota(parent, quota_bytes);
        }
    }
    Ok(encoded.len() as u64)
}

fn read_cached_thumbnail_image(thumb_path: &Path) -> Option<image::DynamicImage> {
    if !thumb_path.exists() {
        if let Some(fname) = thumb_path.file_name() {
            let legacy_thumb = resolve_app_cache_dir().join("thumbs").join(fname);
            if legacy_thumb.exists() {
                if let Some(parent) = thumb_path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                if std::fs::rename(&legacy_thumb, thumb_path).is_err() {
                    let _ = std::fs::copy(&legacy_thumb, thumb_path);
                }
            }
        }
    }
    if thumb_path.exists() {
        if let Ok(bytes) = std::fs::read(thumb_path) {
            if let Ok(decoded) = image::load_from_memory(&bytes) {
                return Some(decoded);
            }
        }
    }
    None
}

pub fn load_cached_thumbnail_rgba(
    thumb_path: &Path,
    expected_w: u32,
    expected_h: u32,
) -> Option<Vec<u8>> {
    load_cached_thumbnail_with_mode(thumb_path, expected_w, expected_h, false)
}

pub fn load_cached_thumbnail_preserve_aspect(
    thumb_path: &Path,
    expected_w: u32,
    expected_h: u32,
) -> Option<Vec<u8>> {
    load_cached_thumbnail_with_mode(thumb_path, expected_w, expected_h, true)
}

pub fn load_cached_thumbnail_bounded_aspect(
    thumb_path: &Path,
    max_w: u32,
    max_h: u32,
) -> Option<(u32, u32, Vec<u8>)> {
    if let Some(decoded) = read_cached_thumbnail_image(thumb_path) {
        let src_w = decoded.width().max(1);
        let src_h = decoded.height().max(1);
        let (target_w, target_h) = if src_w <= max_w && src_h <= max_h {
            ((src_w.max(32) & !1).max(2), (src_h.max(32) & !1).max(2))
        } else {
            let scale = (max_w as f64 / src_w as f64).min(max_h as f64 / src_h as f64);
            let tw = (((src_w as f64 * scale).round() as u32).max(32) & !1).min(max_w);
            let th = (((src_h as f64 * scale).round() as u32).max(32) & !1).min(max_h);
            (tw.max(2), th.max(2))
        };
        let rgba_img = if src_w == target_w && src_h == target_h {
            decoded.into_rgba8()
        } else {
            decoded
                .resize_exact(target_w, target_h, image::imageops::FilterType::Triangle)
                .into_rgba8()
        };
        let raw = rgba_img.into_raw();
        let expected_bytes = (target_w as usize) * (target_h as usize) * 4;
        if raw.len() == expected_bytes {
            return Some((target_w, target_h, raw));
        }
    }
    load_cached_thumbnail_with_mode(thumb_path, max_w, max_h, false)
        .map(|raw| (max_w, max_h, raw))
}

fn load_cached_thumbnail_with_mode(
    thumb_path: &Path,
    expected_w: u32,
    expected_h: u32,
    strict_aspect: bool,
) -> Option<Vec<u8>> {
    let expected_bytes = (expected_w as usize) * (expected_h as usize) * 4;
    if let Some(decoded) = read_cached_thumbnail_image(thumb_path) {
        if strict_aspect {
            let dw = decoded.width().max(1) as f64;
            let dh = decoded.height().max(1) as f64;
            let ew = expected_w.max(1) as f64;
            let eh = expected_h.max(1) as f64;
            if ((dw / dh) - (ew / eh)).abs() > 0.06 {
                return None;
            }
        }
        let rgba_img = if decoded.width() == expected_w && decoded.height() == expected_h {
            decoded.into_rgba8()
        } else {
            decoded
                .resize_exact(
                    expected_w,
                    expected_h,
                    image::imageops::FilterType::Triangle,
                )
                .into_rgba8()
        };
        let raw = rgba_img.into_raw();
        if raw.len() == expected_bytes {
            return Some(raw);
        }
    }
    let legacy_rgba = thumb_path.with_extension("rgba");
    if legacy_rgba.exists() {
        if let Ok(raw) = std::fs::read(&legacy_rgba) {
            if raw.len() == expected_bytes {
                let _ = encode_and_store_thumbnail_jpeg(
                    thumb_path,
                    expected_w,
                    expected_h,
                    &raw,
                    DEFAULT_THUMB_CACHE_QUOTA_BYTES,
                );
                let _ = std::fs::remove_file(&legacy_rgba);
                return Some(raw);
            } else {
                let _ = std::fs::remove_file(&legacy_rgba);
            }
        }
    }
    None
}

pub fn is_cs2_exclusive_map_or_mode(game: &str, map: &str, mode: &str, weapon: &str) -> (bool, bool, bool) {
    let g_low = game.trim().to_ascii_lowercase();
    let is_cs = g_low == "cs2" || g_low.contains("counter-strike") || g_low.contains("counter_strike");
    if is_cs {
        return (false, false, false);
    }
    let m_low = map.trim().to_ascii_lowercase();
    let bad_map = m_low.starts_with("ar_")
        || m_low.starts_with("de_")
        || m_low.starts_with("cs_")
        || m_low.starts_with("dz_")
        || m_low.starts_with("gd_");
    let md_low = mode.trim().to_ascii_lowercase();
    let bad_mode = matches!(
        md_low.as_str(),
        "gungameprogressive" | "gungametrbomb" | "scrimcomp2v2"
    );
    let w_low = weapon.trim().to_ascii_lowercase();
    let bad_weapon = w_low.starts_with("weapon_");
    (bad_map, bad_mode, bad_weapon)
}

pub fn count_verified_kills_in_markers(
    events: &[ClipEventMarker],
    stored_kills: Option<u32>,
    _primary: CanonicalHighlightKind,
) -> u32 {
    let has_canonical = events.iter().any(|ev| {
        matches!(
            ev.kind.trim().to_ascii_lowercase().as_str(),
            "player.kill" | "kill" | "first_blood"
        )
    });
    let has_any_kill = has_canonical
        || events.iter().any(|ev| {
            matches!(
                ev.kind.trim().to_ascii_lowercase().as_str(),
                "workshop.kill" | "champion_kill"
            )
        });
    let marker_kills = events
        .iter()
        .filter(|ev| {
            let low = ev.kind.trim().to_ascii_lowercase();
            if has_canonical {
                matches!(low.as_str(), "player.kill" | "kill" | "first_blood")
            } else {
                matches!(low.as_str(), "workshop.kill" | "champion_kill")
            }
        })
        .map(|ev| ev.kills_delta.unwrap_or(1))
        .sum::<u32>();
    let explicit_streak = events
        .iter()
        .filter(|ev| {
            matches!(
                ev.kind.trim().to_ascii_lowercase().as_str(),
                "player.multikill" | "multikill" | "player.ace" | "ace" | "pentakill" | "rampage" | "player.squad_wipe" | "squad_wipe"
            )
        })
        .filter_map(|ev| ev.kills_delta)
        .max()
        .unwrap_or(0);
    let has_summary_hl = events.iter().any(|ev| {
        matches!(
            ev.kind.trim().to_ascii_lowercase().as_str(),
            "player.multikill" | "multikill" | "player.ace" | "ace" | "pentakill" | "rampage" | "player.squad_wipe" | "squad_wipe"
        )
    });
    if has_any_kill {
        if explicit_streak >= 2 {
            marker_kills.max(explicit_streak)
        } else if has_summary_hl {
            marker_kills.max(stored_kills.filter(|&k| k >= 2 && k <= 10).unwrap_or(0))
        } else {
            marker_kills
        }
    } else if events.is_empty() {
        stored_kills.filter(|&k| k <= 10).unwrap_or(0)
    } else {
        explicit_streak.max(if has_summary_hl {
            stored_kills.filter(|&k| k >= 2 && k <= 10).unwrap_or(0)
        } else {
            0
        })
    }
}

pub fn count_verified_headshots_in_markers(events: &[ClipEventMarker], verified_kills: u32) -> u32 {
    if verified_kills == 0 {
        return 0;
    }
    let mut kill_hs_times: Vec<u64> = Vec::new();
    let mut count = 0u32;
    for ev in events {
        let low = ev.kind.trim().to_ascii_lowercase();
        let is_kill = matches!(
            low.as_str(),
            "player.kill" | "kill" | "first_blood" | "workshop.kill" | "champion_kill"
        );
        if is_kill && ev.headshot == Some(true) {
            count = count.saturating_add(1);
            kill_hs_times.push(ev.t_ms);
        }
    }
    for ev in events {
        let low = ev.kind.trim().to_ascii_lowercase();
        if matches!(low.as_str(), "player.headshot" | "headshot" | "hs") {
            let already_counted = kill_hs_times
                .iter()
                .any(|&t| t.abs_diff(ev.t_ms) <= 500);
            if !already_counted {
                count = count.saturating_add(1);
                kill_hs_times.push(ev.t_ms);
            }
        }
    }
    count.min(verified_kills)
}

pub fn has_verified_clutch_in_markers(
    events: &[ClipEventMarker],
    game: &str,
    verified_kills: u32,
) -> bool {
    let policy = crate::games::definitions::highlight_policy_for_game(game);
    if !policy.clutch_supported || verified_kills < policy.clutch_min_kills.max(1) {
        return false;
    }
    events.iter().any(|ev| {
        let low = ev.kind.trim().to_ascii_lowercase();
        if !matches!(low.as_str(), "player.clutch" | "clutch") {
            return false;
        }
        if ev.verified_clutch == Some(false) {
            return false;
        }
        if ev.verified_clutch == Some(true) || ev.teammates_alive_at_win == 0 {
            return true;
        }
        ev.teammates_alive_at_win == u8::MAX && verified_kills >= 2
    })
}

pub fn sanitize_clip_metadata_fields(
    game: &str,
    map: &mut String,
    mode: &mut String,
    weapon: &mut String,
    kills: &mut Option<u32>,
    tag: &mut String,
    primary_highlight: &mut CanonicalHighlightKind,
    display_title: &mut String,
    events: &[ClipEventMarker],
) {
    enforce_clip_metadata_invariants(
        game,
        map,
        mode,
        weapon,
        kills,
        tag,
        primary_highlight,
        display_title,
        events,
    );
}

pub fn enforce_clip_metadata_invariants(
    game: &str,
    map: &mut String,
    mode: &mut String,
    weapon: &mut String,
    kills: &mut Option<u32>,
    tag: &mut String,
    primary_highlight: &mut CanonicalHighlightKind,
    display_title: &mut String,
    events: &[ClipEventMarker],
) {
    let (bad_map, bad_mode, bad_weapon) = is_cs2_exclusive_map_or_mode(game, map, mode, weapon);
    if bad_map {
        map.clear();
    }
    if bad_mode {
        mode.clear();
    }
    if bad_weapon {
        weapon.clear();
    }
    let is_sports = matches!(
        *primary_highlight,
        CanonicalHighlightKind::Goal | CanonicalHighlightKind::Save | CanonicalHighlightKind::HatTrick
    );
    if is_sports {
        if *kills == Some(0) {
            *kills = None;
        }
        return;
    }

    let eff_kills = count_verified_kills_in_markers(events, *kills, *primary_highlight);
    let _ = count_verified_headshots_in_markers(events, eff_kills);
    *kills = if eff_kills > 0 { Some(eff_kills) } else { None };

    use crate::games::definitions::{highlight_policy_for_game, AceRule};
    let policy = highlight_policy_for_game(game);
    let ace_allowed = match policy.ace {
        AceRule::RoundWipe(req) | AceRule::StreakKills(req) => eff_kills >= req,
        AceRule::HatTrick(_) => events.iter().any(|ev| {
            matches!(
                ev.kind.trim().to_ascii_lowercase().as_str(),
                "sport.hat_trick" | "hat_trick" | "statfeed.hat_trick" | "player.ace"
            )
        }),
        AceRule::Never => false,
    };
    let clutch_ok = has_verified_clutch_in_markers(events, game, eff_kills);

    let prev = *primary_highlight;
    let next = if eff_kills == 0 {
        if matches!(
            prev,
            CanonicalHighlightKind::Kill
                | CanonicalHighlightKind::Multikill
                | CanonicalHighlightKind::MultikillWin
                | CanonicalHighlightKind::SquadWipe
                | CanonicalHighlightKind::Clutch
                | CanonicalHighlightKind::Ace
        ) {
            CanonicalHighlightKind::Manual
        } else {
            prev
        }
    } else if eff_kills == 1 {
        match prev {
            CanonicalHighlightKind::Clutch if clutch_ok => CanonicalHighlightKind::Clutch,
            CanonicalHighlightKind::Multikill
            | CanonicalHighlightKind::MultikillWin
            | CanonicalHighlightKind::SquadWipe
            | CanonicalHighlightKind::Clutch
            | CanonicalHighlightKind::Ace
            | CanonicalHighlightKind::Manual => CanonicalHighlightKind::Kill,
            other => other,
        }
    } else {
        match prev {
            CanonicalHighlightKind::Ace if !ace_allowed => CanonicalHighlightKind::Multikill,
            CanonicalHighlightKind::Clutch if !clutch_ok => CanonicalHighlightKind::Multikill,
            CanonicalHighlightKind::Manual | CanonicalHighlightKind::Kill => {
                CanonicalHighlightKind::Multikill
            }
            other => other,
        }
    };

    if next != prev || eff_kills == 0 && !tag.eq_ignore_ascii_case("manual") && next == CanonicalHighlightKind::Manual {
        let old_tag = prev.as_tag();
        let new_tag = next.as_tag();
        *primary_highlight = next;
        *tag = new_tag.to_string();
        for candidate in [old_tag, "ace", "multikill", "clutch", "kill", "multikill_win", "squad_wipe"] {
            let needle = format!(" {candidate},");
            let repl = format!(" {new_tag},");
            if display_title.contains(&needle) {
                *display_title = display_title.replace(&needle, &repl);
                break;
            }
            let suffix = format!(" {candidate}");
            let s_repl = format!(" {new_tag}");
            if display_title.ends_with(&suffix) {
                *display_title = display_title.replace(&suffix, &s_repl);
                break;
            }
        }
    }
}

fn normalize_loaded_sidecar(mut parsed: ClipSidecarMeta) -> ClipSidecarMeta {
    let eff = parsed.effective_has_separated_stems();
    parsed.has_separated_stems = eff;
    if parsed.stems.is_empty() && eff == Some(true) && !parsed.stem_names.is_empty() {
        parsed.stems = parsed.resolved_stems();
    }
    let marker_kills = parsed
        .events
        .iter()
        .filter(|ev| matches!(ev.kind.trim().to_ascii_lowercase().as_str(), "player.kill" | "kill"))
        .count() as u32;
    let best = if !parsed.events.is_empty() {
        classify_window_for_game(
            &parsed.game,
            &parsed.events,
            parsed.kills.unwrap_or(marker_kills),
            false,
        )
    } else {
        parsed.highest_highlight_kind()
    };
    if parsed.primary_highlight.is_none() && (best.is_highlight() || !parsed.tag.is_empty() || !parsed.event_kind.is_empty()) {
        parsed.primary_highlight = Some(best);
    }
    let mut prim = parsed.primary_highlight.unwrap_or(best);
    sanitize_clip_metadata_fields(
        &parsed.game,
        &mut parsed.map,
        &mut parsed.mode,
        &mut parsed.weapon,
        &mut parsed.kills,
        &mut parsed.tag,
        &mut prim,
        &mut parsed.display_title,
        &parsed.events,
    );
    if parsed.primary_highlight.is_some() {
        parsed.primary_highlight = Some(prim);
    }
    parsed
}

pub fn quarantine_corrupt_sidecar_file(bad_path: &Path, reason: &str) {
    let quarantine_dir = resolve_library_dir().join("quarantine");
    let _ = std::fs::create_dir_all(&quarantine_dir);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let fname = bad_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("corrupt.json");
    let target = quarantine_dir.join(format!("{now}_{fname}"));
    if std::fs::rename(bad_path, &target).is_err() {
        let _ = std::fs::copy(bad_path, &target);
        let _ = std::fs::remove_file(bad_path);
    }
    let _ = reason;
}

pub fn migrate_or_read_clip_sidecar(video_path: &Path) -> Option<ClipSidecarMeta> {
    let cache_sidecar = resolve_clip_sidecar_path(video_path);
    let legacy_cache = legacy_cache_clip_sidecar_path(video_path);
    let legacy_sidecar = video_path.with_extension("json");

    if cache_sidecar.exists() {
        if let Ok(raw) = std::fs::read_to_string(&cache_sidecar) {
            match serde_json::from_str::<ClipSidecarMeta>(&raw) {
                Ok(parsed) => {
                    let norm = normalize_loaded_sidecar(parsed);
                    if legacy_sidecar.exists() {
                        let _ = std::fs::remove_file(&legacy_sidecar);
                    }
                    if legacy_cache != cache_sidecar && legacy_cache.exists() {
                        let _ = std::fs::remove_file(&legacy_cache);
                    }
                    return Some(norm);
                }
                Err(err) => {
                    quarantine_corrupt_sidecar_file(&cache_sidecar, &err.to_string());
                }
            }
        }
    }

    if legacy_cache != cache_sidecar && legacy_cache.exists() {
        if let Ok(raw) = std::fs::read_to_string(&legacy_cache) {
            match serde_json::from_str::<ClipSidecarMeta>(&raw) {
                Ok(parsed) => {
                    let norm = normalize_loaded_sidecar(parsed);
                    if let Ok(serialized) = serde_json::to_string_pretty(&norm) {
                        if write_atomic_json(&cache_sidecar, &serialized).is_ok() {
                            let _ = std::fs::remove_file(&legacy_cache);
                        }
                    }
                    if legacy_sidecar.exists() {
                        let _ = std::fs::remove_file(&legacy_sidecar);
                    }
                    return Some(norm);
                }
                Err(err) => {
                    quarantine_corrupt_sidecar_file(&legacy_cache, &err.to_string());
                }
            }
        }
    }

    if legacy_sidecar.exists() {
        if let Ok(raw) = std::fs::read_to_string(&legacy_sidecar) {
            match serde_json::from_str::<ClipSidecarMeta>(&raw) {
                Ok(parsed) => {
                    let norm = normalize_loaded_sidecar(parsed);
                    if let Ok(serialized) = serde_json::to_string_pretty(&norm) {
                        if write_atomic_json(&cache_sidecar, &serialized).is_ok() {
                            if let Ok(verify_raw) = std::fs::read_to_string(&cache_sidecar) {
                                if serde_json::from_str::<ClipSidecarMeta>(&verify_raw).is_ok() {
                                    let _ = std::fs::remove_file(&legacy_sidecar);
                                }
                            }
                        }
                    }
                    return Some(norm);
                }
                Err(err) => {
                    quarantine_corrupt_sidecar_file(&legacy_sidecar, &err.to_string());
                }
            }
        }
    }

    None
}

pub fn migrate_legacy_sidecars_in_dir(clips_dir: &Path, cancel: &AtomicBool) -> usize {
    let mut migrated = 0usize;
    let mut stack = vec![clips_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if cancel.load(Ordering::Acquire) {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if cancel.load(Ordering::Acquire) {
                break;
            }
            let p = entry.path();
            if p.is_dir() {
                let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if !name.starts_with('.')
                    && !name.eq_ignore_ascii_case("clip_meta")
                    && !name.eq_ignore_ascii_case("library")
                    && !name.eq_ignore_ascii_case("cache")
                    && !name.eq_ignore_ascii_case("tmp")
                {
                    stack.push(p);
                }
                continue;
            }
            if p.extension().and_then(|s| s.to_str()).map(|e| e.eq_ignore_ascii_case("json")).unwrap_or(false) {
                let mp4 = p.with_extension("mp4");
                let mkv = p.with_extension("mkv");
                let video_opt = if mp4.exists() {
                    Some(mp4)
                } else if mkv.exists() {
                    Some(mkv)
                } else {
                    None
                };
                if let Some(video_path) = video_opt {
                    if migrate_or_read_clip_sidecar(&video_path).is_some() {
                        migrated += 1;
                    }
                } else {
                    quarantine_corrupt_sidecar_file(&p, "orphan_json_in_clips_folder");
                }
            }
        }
    }
    migrated
}

pub fn resolve_clips_index_path() -> PathBuf {
    resolve_library_dir().join("clips_index.json")
}

pub fn legacy_clips_index_path() -> PathBuf {
    resolve_app_cache_dir().join("clips_index.json")
}

pub fn resolve_library_quarantine_path() -> PathBuf {
    resolve_library_dir().join("quarantined_clips_index.json")
}

pub fn load_versioned_clip_index() -> VersionedClipLibraryIndex {
    let index_path = resolve_clips_index_path();
    let legacy_path = legacy_clips_index_path();
    let raw_opt = if index_path.exists() {
        std::fs::read_to_string(&index_path).ok()
    } else if legacy_path.exists() {
        let r = std::fs::read_to_string(&legacy_path).ok();
        let _ = std::fs::remove_file(&legacy_path);
        r
    } else {
        None
    };

    let Some(raw) = raw_opt else {
        return VersionedClipLibraryIndex::default();
    };

    if let Ok(mut v2) = serde_json::from_str::<VersionedClipLibraryIndex>(&raw) {
        v2.schema_version = CLIP_LIBRARY_INDEX_SCHEMA_VERSION;
        #[cfg(not(test))]
        {
            let before = v2.entries.len();
            v2.entries.retain(|e| {
                let p = Path::new(&e.path_str);
                p.is_file()
                    && std::fs::metadata(p)
                        .map(|m| m.len() >= 4096)
                        .unwrap_or(false)
            });
            if v2.entries.len() != before {
                if let Ok(json_str) = serde_json::to_string_pretty(&v2) {
                    let _ = write_atomic_json(&index_path, &json_str);
                }
            }
        }
        return v2;
    }

    if let Ok(v1_entries) = serde_json::from_str::<Vec<CachedClipIndexEntry>>(&raw) {
        let migrated = VersionedClipLibraryIndex {
            schema_version: CLIP_LIBRARY_INDEX_SCHEMA_VERSION,
            updated_epoch_secs: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            entries: v1_entries,
            quarantined: Vec::new(),
        };
        if let Ok(json_str) = serde_json::to_string_pretty(&migrated) {
            let _ = write_atomic_json(&index_path, &json_str);
        }
        return migrated;
    }

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut recovered_entries = Vec::new();
    let mut quarantined = Vec::new();

    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
        let arr_opt = val
            .as_array()
            .or_else(|| val.get("entries").and_then(|e| e.as_array()));
        if let Some(arr) = arr_opt {
            for item_val in arr {
                match serde_json::from_value::<CachedClipIndexEntry>(item_val.clone()) {
                    Ok(entry) => recovered_entries.push(entry),
                    Err(err) => quarantined.push(QuarantinedClipIndexEntry {
                        raw_json: item_val.to_string(),
                        reason: err.to_string(),
                        quarantined_epoch_secs: now,
                    }),
                }
            }
        } else {
            quarantined.push(QuarantinedClipIndexEntry {
                raw_json: raw,
                reason: "root JSON is neither array nor VersionedClipLibraryIndex".to_string(),
                quarantined_epoch_secs: now,
            });
        }
    } else {
        quarantined.push(QuarantinedClipIndexEntry {
            raw_json: raw,
            reason: "malformed JSON syntax in clips_index.json".to_string(),
            quarantined_epoch_secs: now,
        });
    }

    if !quarantined.is_empty() {
        let q_path = resolve_library_quarantine_path();
        if let Ok(q_str) = serde_json::to_string_pretty(&quarantined) {
            let _ = write_atomic_json(&q_path, &q_str);
        }
    }

    let recovered = VersionedClipLibraryIndex {
        schema_version: CLIP_LIBRARY_INDEX_SCHEMA_VERSION,
        updated_epoch_secs: now,
        entries: recovered_entries,
        quarantined,
    };
    if let Ok(json_str) = serde_json::to_string_pretty(&recovered) {
        let _ = write_atomic_json(&index_path, &json_str);
    }
    recovered
}

pub fn save_clip_index(entries: &[CachedClipIndexEntry]) -> io::Result<()> {
    let index_path = resolve_clips_index_path();
    let existing_quarantined = if index_path.exists() {
        std::fs::read_to_string(&index_path)
            .ok()
            .and_then(|s| serde_json::from_str::<VersionedClipLibraryIndex>(&s).ok())
            .map(|v| v.quarantined)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let envelope = VersionedClipLibraryIndex {
        schema_version: CLIP_LIBRARY_INDEX_SCHEMA_VERSION,
        updated_epoch_secs: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        entries: entries.to_vec(),
        quarantined: existing_quarantined,
    };
    let json_str = serde_json::to_string_pretty(&envelope)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    write_atomic_json(&index_path, &json_str)
}

pub fn load_cached_clips_from_index() -> Vec<ClipItem> {
    let envelope = load_versioned_clip_index();
    let entries = envelope.entries;
    let mut items = Vec::with_capacity(entries.len());
    let mut seen_ids = HashSet::with_capacity(entries.len());

    for e in entries {
        let p = PathBuf::from(&e.path_str);
        if !p.exists() {
            continue;
        }
        let cid = compute_stable_clip_id(&p);
        if !seen_ids.insert(cid) {
            continue;
        }
        let thumb_path = resolve_thumb_cache_path(&p, e.mtime_secs);
        let dur_secs = e.duration_secs.max(1.0);
        let mut display_title = e.display_title;
        let mut map = e.map;
        let mut mode = e.mode;
        let mut weapon = e.weapon;
        let mut kills = e.kills;
        let mut tag = e.tag;
        let mut primary_highlight = e.primary_highlight;
        sanitize_clip_metadata_fields(
            &e.game,
            &mut map,
            &mut mode,
            &mut weapon,
            &mut kills,
            &mut tag,
            &mut primary_highlight,
            &mut display_title,
            &e.events,
        );
        items.push(ClipItem {
            id: cid,
            display_title,
            game: e.game,
            tag,
            map,
            mode,
            weapon,
            kills,
            date_label: super::library::format_relative_mtime(e.mtime_secs),
            duration_secs: dur_secs,
            duration_label: super::library::format_mm_ss(dur_secs),
            favorite: e.favorite,
            has_separate_stems: e.has_separate_stems,
            file_path: p,
            thumb_path,
            mtime_secs: e.mtime_secs,
            is_pending: false,
            stem_names: e.stem_names,
            stem_sample_rates: e.stem_sample_rates,
            stems: e.stems,
            stem_fallback_reason: e.stem_fallback_reason,
            primary_highlight,
            tags: e.tags,
            events: e.events,
        });
    }
    items.sort_by(|a, b| b.mtime_secs.cmp(&a.mtime_secs));
    items
}

pub fn persist_clip_sidecar(clip: &ClipItem) {
    let sidecar_path = resolve_clip_sidecar_path(&clip.file_path);
    let legacy_path = clip.file_path.with_extension("json");
    if legacy_path.exists() {
        let _ = std::fs::remove_file(&legacy_path);
    }
    let mut meta = std::fs::read_to_string(&sidecar_path)
        .ok()
        .and_then(|s| serde_json::from_str::<ClipSidecarMeta>(&s).ok())
        .unwrap_or_default();
    meta.display_title = clip.display_title.clone();
    meta.game = clip.game.clone();
    meta.tag = clip.tag.clone();
    if clip.primary_highlight != CanonicalHighlightKind::Manual || meta.primary_highlight.is_none() {
        let inferred = if clip.primary_highlight != CanonicalHighlightKind::Manual {
            clip.primary_highlight
        } else {
            CanonicalHighlightKind::from_event_kind_with_kills(&clip.tag, clip.kills.unwrap_or(0))
        };
        meta.primary_highlight = Some(inferred);
    }
    if meta.event_kind.is_empty() {
        if let Some(prim) = meta.primary_highlight {
            meta.event_kind = prim.as_event_kind().to_string();
        }
    }
    if !clip.tags.is_empty() {
        meta.tags = clip.tags.clone();
    }
    if !clip.events.is_empty() {
        meta.events = clip.events.clone();
    }
    if !clip.map.is_empty() {
        meta.map = clip.map.clone();
    }
    if !clip.mode.is_empty() {
        meta.mode = clip.mode.clone();
    }
    if !clip.weapon.is_empty() {
        meta.weapon = clip.weapon.clone();
    }
    if clip.kills.is_some() {
        meta.kills = clip.kills;
    }
    meta.favorite = clip.favorite;
    meta.duration_secs = Some(clip.duration_secs);
    meta.has_separated_stems = Some(clip.has_separate_stems);
    if !clip.stems.is_empty() {
        meta.stems = clip.stems.clone();
    } else if meta.stems.is_empty() && clip.has_separate_stems {
        meta.stems = clip.stems();
    }
    if clip.stem_fallback_reason.is_some() {
        meta.stem_fallback_reason = clip.stem_fallback_reason.clone();
    }
    if !clip.stem_names.is_empty() {
        meta.stem_names = clip.stem_names.clone();
    } else if clip.has_separate_stems && meta.stem_names.is_empty() && !meta.stems.is_empty() {
        let mut names = vec!["Master".to_string()];
        for s in &meta.stems {
            names.push(s.display_name.clone());
        }
        meta.stem_names = names;
    }
    if !clip.stem_sample_rates.is_empty() {
        meta.stem_sample_rates = clip.stem_sample_rates.clone();
    } else if meta.stem_sample_rates.is_empty() {
        let count = if clip.has_separate_stems {
            (meta.stems.len() + 1).max(2)
        } else {
            1
        };
        meta.stem_sample_rates = vec![48_000; count];
    }
    if meta.created_epoch_secs == 0 {
        meta.created_epoch_secs = clip.mtime_secs;
    }
    let _ = save_clip_sidecar(&clip.file_path, &meta);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stable_clip_id() {
        let p1 = Path::new(r"\\?\C:\Clips\Valorant\Val_Kill_123456.MP4");
        let p2 = Path::new(r"c:/clips/valorant/val_kill_123456.mp4");
        assert_eq!(compute_stable_clip_id(p1), compute_stable_clip_id(p2));
        assert_eq!(compute_stable_clip_id(p1), fnv1a_64(b"c:/clips/valorant/val_kill_123456.mp4"));
    }

    #[test]
    fn test_sidecar_migration() {
        let tmp = std::env::temp_dir().join("clotch_sidecar_mig_test");
        let _ = std::fs::remove_dir_all(&tmp);
        if std::fs::create_dir_all(&tmp).is_ok() {
            let _env_guard = CACHE_ENV_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("CLOTCH_CACHE_DIR", &tmp);

            let vid_dir = tmp.join("videos");
            let _ = std::fs::create_dir_all(&vid_dir);
            let vid_path = vid_dir.join("CS2_Ace_000111.mp4");
            let _ = std::fs::write(&vid_path, b"fake_video");
            let legacy_json = vid_path.with_extension("json");
            let _ = std::fs::write(
                &legacy_json,
                r#"{"display_title":"CS2 Ace","game":"CS2","has_separate_stems":true}"#,
            );

            let cancel = AtomicBool::new(false);
            let count = migrate_legacy_sidecars_in_dir(&vid_dir, &cancel);
            assert_eq!(count, 1);
            assert!(!legacy_json.exists());
            let central = resolve_clip_sidecar_path(&vid_path);
            assert!(central.exists());

            let loaded = migrate_or_read_clip_sidecar(&vid_path);
            assert!(loaded.is_some());
            let item = loaded.unwrap();
            assert_eq!(item.effective_has_separated_stems(), Some(true));
            assert_eq!(item.game, "CS2");

            std::env::remove_var("CLOTCH_CACHE_DIR");
            let _ = std::fs::remove_dir_all(&tmp);
        }
    }

    #[test]
    fn test_library_index_migration() {
        let tmp = std::env::temp_dir().join("clotch_index_quarantine_test");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let _env_guard = CACHE_ENV_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("CLOTCH_CACHE_DIR", &tmp);

        let index_path = resolve_clips_index_path();
        let mixed_json = r#"[
            {
                "path_str": "C:/Clips/CS2/CS2_ace_100.mp4",
                "file_size_bytes": 4096,
                "mtime_secs": 1700000100,
                "duration_secs": 12.5,
                "has_separate_stems": true,
                "display_title": "CS2 Ace",
                "game": "CS2",
                "tag": "ace",
                "favorite": true
            },
            {
                "path_str": 99999,
                "broken_field": true
            }
        ]"#;
        write_atomic_json(&index_path, mixed_json).unwrap();

        let loaded = load_versioned_clip_index();
        assert_eq!(loaded.schema_version, CLIP_LIBRARY_INDEX_SCHEMA_VERSION);
        assert_eq!(loaded.entries.len(), 1);
        assert_eq!(loaded.entries[0].game, "CS2");
        assert_eq!(loaded.quarantined.len(), 1);
        assert!(resolve_library_quarantine_path().exists());

        std::env::remove_var("CLOTCH_CACHE_DIR");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_sidecar_roundtrip_with_old_clips_lacking_stems() {
        let raw_legacy = r#"{
            "display_title": "Old Clip",
            "game": "cs2",
            "tag": "Replay",
            "created_epoch_secs": 1700000000,
            "has_separate_stems": false
        }"#;

        let parsed: Result<ClipSidecarMeta, _> = serde_json::from_str(raw_legacy);
        assert!(parsed.is_ok());
        let meta = parsed.unwrap();
        assert_eq!(meta.display_title, "Old Clip");
        assert_eq!(meta.effective_has_separated_stems(), Some(false));
        assert!(meta.stems.is_empty());
        assert!(meta.resolved_stems().is_empty());
        assert_eq!(meta.stem_fallback_reason, None);

        let serialized = serde_json::to_string(&meta);
        assert!(serialized.is_ok());
        let re_parsed: Result<ClipSidecarMeta, _> = serde_json::from_str(&serialized.unwrap());
        assert!(re_parsed.is_ok());
        let meta2 = re_parsed.unwrap();
        assert_eq!(meta2.display_title, "Old Clip");
        assert_eq!(meta2.effective_has_separated_stems(), Some(false));
        assert!(meta2.stems.is_empty());
    }

    #[test]
    fn test_sidecar_roundtrip_with_dynamic_stems() {
        let mut meta = ClipSidecarMeta::default();
        meta.display_title = "Modern Clip".to_string();
        meta.game = "Valorant".to_string();
        meta.has_separated_stems = Some(true);
        meta.stems = vec![
            ClipStemSidecarEntry {
                id: "game".to_string(),
                executable: "valorant-win64-shipping.exe".to_string(),
                display_name: "Valorant".to_string(),
                icon_path: Some("icons/valorant.png".to_string()),
            },
            ClipStemSidecarEntry {
                id: "discord".to_string(),
                executable: "discord.exe".to_string(),
                display_name: "Discord".to_string(),
                icon_path: Some("icons/discord.png".to_string()),
            },
            ClipStemSidecarEntry {
                id: "spotify".to_string(),
                executable: "spotify.exe".to_string(),
                display_name: "Spotify".to_string(),
                icon_path: Some("icons/spotify.png".to_string()),
            },
        ];

        let serialized = serde_json::to_string(&meta);
        assert!(serialized.is_ok());
        let re_parsed: Result<ClipSidecarMeta, _> = serde_json::from_str(&serialized.unwrap());
        assert!(re_parsed.is_ok());
        let meta2 = re_parsed.unwrap();
        assert_eq!(meta2.stems.len(), 3);
        assert_eq!(meta2.stems[0].display_name, "Valorant");
        assert_eq!(meta2.stems[1].display_name, "Discord");
        assert_eq!(meta2.stems[2].display_name, "Spotify");
    }

    #[test]
    fn test_thumbnail_cache_key_changes_when_mtime_changes() {
        let p = Path::new(r"C:\Clips\CS2\CS2_Kill_100.mp4");
        let k1 = resolve_thumb_cache_path(p, 1_700_000_000);
        let k2 = resolve_thumb_cache_path(p, 1_700_000_005);
        assert_ne!(k1, k2);
        assert_eq!(
            k1.extension().and_then(|s| s.to_str()),
            Some("jpg")
        );
    }

    #[test]
    fn test_thumbnail_lru_eviction() {
        let dir = std::env::temp_dir().join("clotch_thumb_lru_quota_test");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);

        let f1 = dir.join("0001_100.jpg");
        let f2 = dir.join("0002_200.jpg");
        let f3 = dir.join("0003_300.jpg");

        let payload = vec![0x55u8; 1000];
        let _ = std::fs::write(&f1, &payload);
        std::thread::sleep(std::time::Duration::from_millis(25));
        let _ = std::fs::write(&f2, &payload);
        std::thread::sleep(std::time::Duration::from_millis(25));
        let _ = std::fs::write(&f3, &payload);

        let (rem_bytes, evicted) = enforce_thumbnail_disk_quota(&dir, 2100);
        assert_eq!(evicted, 1);
        assert!(rem_bytes <= 2100);
        assert!(!f1.exists());
        assert!(f2.exists());
        assert!(f3.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_cached_thumbnail_bounded_aspect_roundtrip() {
        let dir = std::env::temp_dir().join("clotch_thumb_bounded_aspect_test");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let jpg_path = dir.join("sample_thumb.jpg");
        let rgba = vec![120u8; (THUMB_TARGET_WIDTH as usize) * (THUMB_TARGET_HEIGHT as usize) * 4];
        let written = encode_and_store_thumbnail_jpeg(
            &jpg_path,
            THUMB_TARGET_WIDTH,
            THUMB_TARGET_HEIGHT,
            &rgba,
            DEFAULT_THUMB_CACHE_QUOTA_BYTES,
        )
        .expect("store jpeg");
        assert!(written > 0);
        let (w, h, out) =
            load_cached_thumbnail_bounded_aspect(&jpg_path, THUMB_TARGET_WIDTH, THUMB_TARGET_HEIGHT)
                .expect("load cached thumb without probing video");
        assert_eq!(w, THUMB_TARGET_WIDTH);
        assert_eq!(h, THUMB_TARGET_HEIGHT);
        assert_eq!(out.len(), (w as usize) * (h as usize) * 4);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
#[cfg(test)]
mod clutch_and_squad_wipe_tests {
    use super::*;

    #[test]
    fn test_clutch_definition_and_multikill_win_mapping() {
        assert!(is_valid_clutch(true, 2, 2, 0));
        assert!(!is_valid_clutch(true, 2, 2, 1));
        assert!(!is_valid_clutch(true, 2, 2, u8::MAX));
        assert!(!is_valid_clutch(false, 3, 2, 0));
        assert!(!is_valid_clutch(true, 1, 2, 0));

        assert_eq!(
            CanonicalHighlightKind::from_event_kind("player.round_multikill_win"),
            CanonicalHighlightKind::MultikillWin
        );
        assert_eq!(
            CanonicalHighlightKind::from_event_kind("squad_wipe"),
            CanonicalHighlightKind::SquadWipe
        );
        assert_ne!(
            CanonicalHighlightKind::from_event_kind("squad_wipe"),
            CanonicalHighlightKind::Ace
        );
    }

    #[test]
    fn test_metadata_invariants_reject_zero_kill_and_0628_inflation() {
        for non_kill in [
            "bomb.planted",
            "bomb.defused",
            "player.mvp",
            "match.mvp",
            "statfeed.mvp",
            "player.headshot",
            "headshot",
            "player.assist",
            "assist",
            "objective.secured",
            "objective.first_blood",
            "statfeed.demolish",
            "player.knockdown",
        ] {
            assert_eq!(
                CanonicalHighlightKind::from_event_kind(non_kill),
                CanonicalHighlightKind::Manual,
                "{non_kill} must not map to Kill"
            );
        }

        let mut map = String::new();
        let mut mode = String::new();
        let mut weapon = String::new();
        let mut kills_0624 = Some(1);
        let mut tag_0624 = "kill".to_string();
        let mut prim_0624 = CanonicalHighlightKind::Kill;
        let mut title_0624 = "CS2 kill, Dec 01 06:24".to_string();
        let ev_0624 = vec![ClipEventMarker::new("bomb.planted", 10_000, 2_000)];
        enforce_clip_metadata_invariants(
            "CS2",
            &mut map,
            &mut mode,
            &mut weapon,
            &mut kills_0624,
            &mut tag_0624,
            &mut prim_0624,
            &mut title_0624,
            &ev_0624,
        );
        assert_eq!(kills_0624, None);
        assert_eq!(prim_0624, CanonicalHighlightKind::Manual);
        assert_eq!(tag_0624, "manual");
        assert!(title_0624.contains("manual"), "got {title_0624}");

        let mut kills_0628 = Some(2);
        let mut tag_0628 = "multikill".to_string();
        let mut prim_0628 = CanonicalHighlightKind::Multikill;
        let mut title_0628 = "cs2 multikill, Dec 01 06:28".to_string();
        let mut k_marker = ClipEventMarker::new("player.kill", 10_000, 2_000);
        k_marker.headshot = Some(true);
        k_marker.kills_delta = Some(1);
        let ev_0628 = vec![
            k_marker,
            ClipEventMarker::new("round.over", 10_000, 2_000),
            ClipEventMarker::new("player.mvp", 10_000, 2_000),
        ];
        enforce_clip_metadata_invariants(
            "CS2",
            &mut map,
            &mut mode,
            &mut weapon,
            &mut kills_0628,
            &mut tag_0628,
            &mut prim_0628,
            &mut title_0628,
            &ev_0628,
        );
        assert_eq!(kills_0628, Some(1));
        assert_eq!(prim_0628, CanonicalHighlightKind::Kill);
        assert_eq!(tag_0628, "kill");
        assert!(title_0628.contains(" kill,"), "got {title_0628}");
        assert_eq!(count_verified_headshots_in_markers(&ev_0628, 1), 1);

        let hs_extra = vec![
            ClipEventMarker::new("player.headshot", 1_000, 0),
            ClipEventMarker::new("player.headshot", 2_000, 0),
        ];
        assert_eq!(count_verified_headshots_in_markers(&hs_extra, 0), 0);
        assert_eq!(count_verified_headshots_in_markers(&hs_extra, 1), 1);
    }
}
