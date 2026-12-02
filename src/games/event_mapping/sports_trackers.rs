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
#[serde(rename_all = "snake_case")]
pub enum FootballTitle {
    Fc26,
    Fc27,
    EFootball,
}

impl FootballTitle {
    pub fn game_key(self) -> &'static str {
        match self {
            Self::Fc26 => "fc26",
            Self::Fc27 => "fc27",
            Self::EFootball => "efootball",
        }
    }

    pub fn default_stadium(self) -> &'static str {
        match self {
            Self::Fc26 | Self::Fc27 => "Santiago Bernabeu",
            Self::EFootball => "Allianz Arena",
        }
    }

    pub fn default_mode(self) -> &'static str {
        match self {
            Self::Fc26 | Self::Fc27 => "Ultimate Team Champions",
            Self::EFootball => "eFootball League",
        }
    }
}

pub struct FootballTracker {
    pub(crate) title: FootballTitle,
    pub(crate) combat: CombatHighlightTracker,
    pub(crate) stadium: String,
    pub(crate) mode: String,
    pub(crate) local_team: String,
    pub(crate) opponent_team: String,
    pub(crate) goals_for: u32,
    pub(crate) goals_against: u32,
    pub(crate) player_goals: u32,
    pub(crate) scorer_goals: std::collections::HashMap<String, u32>,
    pub(crate) assists: u32,
    pub(crate) saves: u32,
    pub(crate) in_match: bool,
    pub(crate) in_overtime: bool,
    pub(crate) hat_trick_emitted: bool,
    pub(crate) clutch_emitted: bool,
    pub(crate) seq: u64,
    match_start_re: Regex,
    goal_for_re: Regex,
    goal_against_re: Regex,
    assist_re: Regex,
    save_re: Regex,
    overtime_re: Regex,
    mvp_re: Regex,
    match_end_re: Regex,
}

impl FootballTracker {
    pub fn new(title: FootballTitle) -> Self {
        Self {
            title,
            combat: CombatHighlightTracker::for_game(title.game_key()),
            stadium: String::new(),
            mode: String::new(),
            local_team: String::new(),
            opponent_team: String::new(),
            goals_for: 0,
            goals_against: 0,
            player_goals: 0,
            scorer_goals: std::collections::HashMap::new(),
            assists: 0,
            saves: 0,
            in_match: false,
            in_overtime: false,
            hat_trick_emitted: false,
            clutch_emitted: false,
            seq: 0,
            match_start_re: compile_re(
                r"(?i)(?:MatchStart|KickOff|EnterMatch|StadiumLoaded|LoadStadium|GameFlow.*InMatch|eFootballMatchStart)(?:[^\r\n]*?\b(?:stadium|venue|arena|map)[=:\s]+(?P<stadium>[A-Za-z0-9_-]+))?(?:[^\r\n]*?\b(?:mode|competition)[=:\s]+(?P<mode>[A-Za-z0-9_-]+))?(?:[^\r\n]*?\b(?:team|club|home)[=:\s]+(?P<team>[A-Za-z0-9_-]+))?",
            ),
            goal_for_re: compile_re(
                r"(?i)(?:GoalScored|LocalGoal|UserGoal|PlayerScoredGoal|TeamGoalScored|HomeGoal|ScoreEvent_Goal|PenaltyScored|FreeKickGoal)(?:[^\r\n]*?\b(?:scorer|player)[=:\s]+(?P<scorer>[A-Za-z0-9_-]+))?(?:[^\r\n]*?\b(?:minute|time)[=:\s]+(?P<minute>[0-9+]{1,6}))?",
            ),
            goal_against_re: compile_re(
                r"(?i)(?:GoalConceded|OpponentGoal|ConcededGoal|AwayGoal_Against|ScoreEvent_GoalAgainst)(?:[^\r\n]*?\b(?:minute|time)[=:\s]+(?P<minute>[0-9+]{1,6}))?",
            ),
            assist_re: compile_re(
                r"(?i)(?:GoalAssist|AssistRecorded|LocalAssist|ScoreEvent_Assist)(?:[^\r\n]*?\b(?:player|assister)[=:\s]+(?P<player>[A-Za-z0-9_-]+))?",
            ),
            save_re: compile_re(
                r"(?i)(?:EpicSave|PenaltySave|GoalkeeperSave|SuperSave|ReflexSave|OneOnOneSave)",
            ),
            overtime_re: compile_re(
                r"(?i)(?:ExtraTimeStart|OvertimeStart|PenaltyShootoutStart|GoldenGoalStart)",
            ),
            mvp_re: compile_re(
                r"(?i)(?:ManOfTheMatch|MatchMVP|PlayerOfTheMatch)",
            ),
            match_end_re: compile_re(
                r"(?i)(?:MatchEnd|FullTime|FinalWhistle|MatchComplete)(?:[^\r\n]*?\b(?:won|result)[=:\s]+(?P<won>true|false|1|0|win|loss))?",
            ),
        }
    }

    fn reset_match(&mut self) {
        self.combat.reset_match();
        self.goals_for = 0;
        self.goals_against = 0;
        self.player_goals = 0;
        self.scorer_goals.clear();
        self.assists = 0;
        self.saves = 0;
        self.in_overtime = false;
        self.hat_trick_emitted = false;
        self.clutch_emitted = false;
    }

    pub fn ingest_line(&mut self, line: &str) -> Vec<EmittedEvent> {
        let mut out = Vec::new();
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return out;
        }
        let game_tag = self.title.game_key();

        if let Some(caps) = self.match_start_re.captures(trimmed) {
            let st_raw = caps
                .name("stadium")
                .map(|m| m.as_str().trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| self.title.default_stadium().to_string());
            let st_display = st_raw.replace('_', " ");
            let md = caps
                .name("mode")
                .map(|m| m.as_str().trim().replace('_', " "))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| self.title.default_mode().to_string());
            if let Some(tm) = caps.name("team").map(|m| m.as_str().trim()).filter(|s| !s.is_empty()) {
                self.local_team = tm.replace('_', " ");
            }
            self.reset_match();
            self.in_match = true;
            self.stadium = st_display.clone();
            self.mode = md.clone();
            self.combat.in_match = true;
            self.combat.current_map = st_display.clone();
            self.combat.current_mode = md.clone();
            self.seq = self.seq.wrapping_add(1);
            out.push(EmittedEvent {
                kind: "presence.update".into(),
                confidence: Confidence::Confirmed,
                dedup_key: None,
                data: json!({
                    "map": st_display,
                    "arena": st_display,
                    "stadium": st_raw,
                    "mode": md,
                    "team": self.local_team,
                    "state": "In Match",
                }),
            });
            out.push(EmittedEvent {
                kind: "match.start".into(),
                confidence: Confidence::Confirmed,
                dedup_key: Some(format!("{game_tag}_start:{}", self.seq)),
                data: json!({
                    "map": self.stadium,
                    "arena": self.stadium,
                    "stadium": st_raw,
                    "mode": self.mode,
                    "team": self.local_team,
                    "line": trimmed,
                }),
            });
            return out;
        }

        if let Some(caps) = self.goal_for_re.captures(trimmed) {
            if !self.in_match {
                self.in_match = true;
                if self.stadium.is_empty() {
                    self.stadium = self.title.default_stadium().to_string();
                }
                if self.mode.is_empty() {
                    self.mode = self.title.default_mode().to_string();
                }
            }
            let cur_ms = now_ms();
            if self.combat.round_first_kill_epoch_ms.is_none() {
                self.combat.round_first_kill_epoch_ms = Some(cur_ms);
            }
            let seq_ms = self.combat.active_sequence_start_ms();
            self.goals_for = self.goals_for.saturating_add(1);
            self.player_goals = self.player_goals.saturating_add(1);
            self.combat.round_kills = self.player_goals;
            self.combat.total_kills = self.goals_for;
            self.seq = self.seq.wrapping_add(1);
            let scorer = caps
                .name("scorer")
                .map(|m| m.as_str().trim().replace('_', " "))
                .unwrap_or_default();
            let minute_str = caps
                .name("minute")
                .map(|m| m.as_str().trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "45".to_string());
            let minute_num = minute_str
                .split('+')
                .next()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(45);

            out.push(EmittedEvent {
                kind: "sport.goal".into(),
                confidence: Confidence::Confirmed,
                dedup_key: Some(format!("{game_tag}_goal:{}:{}", self.seq, self.goals_for)),
                data: json!({
                    "count": 1,
                    "goals": self.goals_for,
                    "goals_against": self.goals_against,
                    "scorer": scorer,
                    "minute": minute_str,
                    "minute_num": minute_num,
                    "map": self.stadium,
                    "mode": self.mode,
                    "by_local": true,
                    "sequence_start_ms": seq_ms,
                    "line": trimmed,
                }),
            });

            if self.player_goals >= 2 {
                out.push(self.combat.emit_multikill(
                    self.player_goals,
                    &format!("{game_tag}_brace"),
                    json!({
                        "count": self.player_goals,
                        "scorer": scorer,
                        "map": self.stadium,
                        "mode": self.mode,
                    }),
                ));
            }

            let scorer_key = if scorer.trim().is_empty() {
                "local".to_string()
            } else {
                scorer.trim().to_ascii_lowercase()
            };
            let scorer_count = {
                let entry = self.scorer_goals.entry(scorer_key).or_insert(0);
                *entry = entry.saturating_add(1);
                *entry
            };
            if scorer_count >= 3 && !self.hat_trick_emitted {
                self.hat_trick_emitted = true;
                out.push(EmittedEvent {
                    kind: "sport.hat_trick".into(),
                    confidence: Confidence::Confirmed,
                    dedup_key: Some(format!("{game_tag}_hattrick:{}", self.seq)),
                    data: json!({
                        "count": scorer_count,
                        "scorer": scorer,
                        "map": self.stadium,
                        "mode": self.mode,
                        "sequence_start_ms": seq_ms,
                    }),
                });
                out.push(self.combat.emit_ace(
                    scorer_count,
                    &format!("{game_tag}_ace"),
                    json!({
                        "count": scorer_count,
                        "hat_trick": true,
                        "scorer": scorer,
                        "map": self.stadium,
                    }),
                ));
            }

            if (minute_num >= 85 || self.in_overtime)
                && self.goals_for >= self.goals_against
                && !self.clutch_emitted
            {
                self.clutch_emitted = true;
                out.push(self.combat.emit_clutch(
                    self.player_goals.max(1),
                    &format!("{game_tag}_clutch_goal"),
                    json!({
                        "minute": minute_str,
                        "goals_for": self.goals_for,
                        "goals_against": self.goals_against,
                        "map": self.stadium,
                        "mode": self.mode,
                    }),
                ));
            }
            return out;
        }

        if let Some(caps) = self.goal_against_re.captures(trimmed) {
            self.goals_against = self.goals_against.saturating_add(1);
            self.seq = self.seq.wrapping_add(1);
            let minute = caps
                .name("minute")
                .and_then(|m| m.as_str().parse::<u32>().ok())
                .unwrap_or(45);
            out.push(EmittedEvent {
                kind: "sport.goal_conceded".into(),
                confidence: Confidence::Confirmed,
                dedup_key: Some(format!("{game_tag}_conceded:{}:{}", self.seq, self.goals_against)),
                data: json!({
                    "count": 1,
                    "goals_for": self.goals_for,
                    "goals_against": self.goals_against,
                    "minute": minute,
                    "map": self.stadium,
                }),
            });
            out.push(EmittedEvent {
                kind: "player.death".into(),
                confidence: Confidence::Confirmed,
                dedup_key: Some(format!("{game_tag}_death:{}:{}", self.seq, self.goals_against)),
                data: json!({
                    "count": 1,
                    "total": self.goals_against,
                    "minute": minute,
                    "map": self.stadium,
                }),
            });
            return out;
        }

        if self.assist_re.is_match(trimmed) {
            self.assists = self.assists.saturating_add(1);
            self.seq = self.seq.wrapping_add(1);
            out.push(EmittedEvent {
                kind: "player.assist".into(),
                confidence: Confidence::Confirmed,
                dedup_key: Some(format!("{game_tag}_assist:{}:{}", self.seq, self.assists)),
                data: json!({
                    "count": 1,
                    "total": self.assists,
                    "map": self.stadium,
                    "mode": self.mode,
                    "line": trimmed,
                }),
            });
            return out;
        }

        if self.save_re.is_match(trimmed) {
            self.saves = self.saves.saturating_add(1);
            self.seq = self.seq.wrapping_add(1);
            out.push(EmittedEvent {
                kind: "sport.epic_save".into(),
                confidence: Confidence::Confirmed,
                dedup_key: Some(format!("{game_tag}_save:{}:{}", self.seq, self.saves)),
                data: json!({
                    "count": 1,
                    "saves": self.saves,
                    "map": self.stadium,
                    "mode": self.mode,
                    "by_local": true,
                    "line": trimmed,
                }),
            });
            return out;
        }

        if self.overtime_re.is_match(trimmed) {
            self.in_overtime = true;
            self.seq = self.seq.wrapping_add(1);
            out.push(EmittedEvent {
                kind: "match.overtime".into(),
                confidence: Confidence::Confirmed,
                dedup_key: Some(format!("{game_tag}_ot:{}", self.seq)),
                data: json!({
                    "map": self.stadium,
                    "goals_for": self.goals_for,
                    "goals_against": self.goals_against,
                }),
            });
            return out;
        }

        if self.mvp_re.is_match(trimmed) {
            self.seq = self.seq.wrapping_add(1);
            out.push(EmittedEvent {
                kind: "player.mvp".into(),
                confidence: Confidence::Confirmed,
                dedup_key: Some(format!("{game_tag}_mvp:{}", self.seq)),
                data: json!({
                    "map": self.stadium,
                    "goals_for": self.goals_for,
                    "assists": self.assists,
                    "saves": self.saves,
                }),
            });
            return out;
        }

        if let Some(caps) = self.match_end_re.captures(trimmed) {
            self.in_match = false;
            self.seq = self.seq.wrapping_add(1);
            let explicit_won = caps.name("won").map(|m| {
                matches!(
                    m.as_str().to_lowercase().as_str(),
                    "true" | "1" | "win"
                )
            });
            let won = explicit_won.or_else(|| {
                if self.goals_for == self.goals_against {
                    None
                } else {
                    Some(self.goals_for > self.goals_against)
                }
            });
            out.push(EmittedEvent {
                kind: "match.end".into(),
                confidence: Confidence::Confirmed,
                dedup_key: Some(format!("{game_tag}_end:{}", self.seq)),
                data: json!({
                    "map": self.stadium,
                    "mode": self.mode,
                    "won": won,
                    "goals_for": self.goals_for,
                    "goals_against": self.goals_against,
                    "assists": self.assists,
                    "saves": self.saves,
                    "line": trimmed,
                }),
            });
            return out;
        }

        out
    }
}

pub fn clean_weapon_display_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some(vw) = ValorantTracker::normalize_valorant_weapon(trimmed) {
        return vw.to_string();
    }
    let low = trimmed.to_lowercase();
    let stripped = low.strip_prefix("weapon_").unwrap_or(&low);
    match stripped {
        "ak47" => "AK-47".to_string(),
        "m4a1_silencer" => "M4A1-S".to_string(),
        "m4a1" => "M4A4".to_string(),
        "awp" => "AWP".to_string(),
        "deagle" => "Desert Eagle".to_string(),
        "usp_silencer" => "USP-S".to_string(),
        "glock" => "Glock-18".to_string(),
        "mp9" => "MP9".to_string(),
        "mac10" => "MAC-10".to_string(),
        "galilar" => "Galil AR".to_string(),
        "famas" => "FAMAS".to_string(),
        "ssg08" => "SSG 08".to_string(),
        "p250" => "P250".to_string(),
        "fiveseven" => "Five-SeveN".to_string(),
        "tec9" => "Tec-9".to_string(),
        "aug" => "AUG".to_string(),
        "sg556" => "SG 553".to_string(),
        _ => trimmed.to_string(),
    }
}

pub fn clean_hero_display_name(game: &str, raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if game.eq_ignore_ascii_case("valorant") {
        if let Some(ag) = ValorantTracker::normalize_valorant_agent(trimmed) {
            return ag.to_string();
        }
    }
    if let Some(rest) = trimmed.strip_prefix("npc_dota_hero_") {
        let mut out = String::new();
        for part in rest.split('_') {
            if !part.is_empty() {
                if !out.is_empty() {
                    out.push(' ');
                }
                let mut chars = part.chars();
                if let Some(first) = chars.next() {
                    out.extend(first.to_uppercase());
                    out.push_str(chars.as_str());
                }
            }
        }
        return out;
    }
    trimmed.to_string()
}

pub fn role_column_label_for_game(game: &str) -> &'static str {
    match game.trim().to_lowercase().as_str() {
        "valorant" => "TOP AGENT",
        "lol" | "league_of_legends" | "league of legends" => "TOP CHAMPION",
        "dota2" | "dota 2" | "overwatch2" | "overwatch 2" | "marvel_rivals" | "marvel rivals" => "TOP HERO",
        "apex_legends" | "apex legends" => "TOP LEGEND",
        "rainbow_six_siege" | "rainbow six siege" => "TOP OPERATOR",
        "cs2" | "counter-strike 2" => "PRIMARY SIDE / ROLE",
        "rocket_league" | "rocket league" => "SIGNATURE CAR",
        "fc26" | "fc27" | "efootball" | "ea sports fc" => "FAVORITE CLUB",
        _ => "PRIMARY AGENT / HERO",
    }
}
