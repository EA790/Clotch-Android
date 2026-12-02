#![allow(dead_code, unused_imports)]
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::HashMap;

pub use super::aggregation::{GameSession, KeybindTelemetrySummary, TelemetryPayload};

pub fn is_placeholder_or_noise_token(s: &str) -> bool {
    let trimmed = s.trim();
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("unassigned")
        || trimmed.eq_ignore_ascii_case("flex")
        || trimmed.eq_ignore_ascii_case("standard loadout")
        || trimmed.eq_ignore_ascii_case("primary loadout")
        || trimmed.eq_ignore_ascii_case("vandal / phantom")
        || trimmed.eq_ignore_ascii_case("ak-47 / m4a1-s")
        || trimmed.eq_ignore_ascii_case("unknown")
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("null")
        || trimmed.eq_ignore_ascii_case("agent")
        || trimmed.eq_ignore_ascii_case("player")
        || trimmed.eq_ignore_ascii_case("tactical")
        || trimmed == "0"
        || trimmed == "1"
}

fn deserialize_opt_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<String>::deserialize(deserializer)?;
    Ok(opt.and_then(|s| {
        let trimmed = s.trim();
        if is_placeholder_or_noise_token(trimmed) {
            None
        } else {
            Some(trimmed.to_string())
        }
    }))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HitPercentages {
    pub headshots: Option<u32>,
    pub bodyshots: Option<u32>,
    pub legshots: Option<u32>,
    pub headshot_pct: Option<f64>,
    pub bodyshot_pct: Option<f64>,
    pub legshot_pct: Option<f64>,
}

pub const PLAUSIBLE_PER_ROUND_ACS_CEILING: u32 = 600;
pub const VALORANT_ESTIMATED_SECS_PER_ROUND: u64 = 105;
pub const CS2_ESTIMATED_SECS_PER_ROUND: u64 = 105;
pub const DEFAULT_ESTIMATED_SECS_PER_ROUND: u64 = 105;
pub const VALORANT_MAX_TOTAL_COMBAT_SCORE: u32 = 50_000;
pub const DEFAULT_MAX_TOTAL_COMBAT_SCORE: u32 = 50_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScoreKind {
    #[default]
    Unknown,
    MatchTotal,
    PerRoundAverage,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcsSource {
    #[default]
    Unavailable,
    Estimated,
    Computed,
    Reported,
}

impl AcsSource {
    pub fn precedence(self) -> u8 {
        match self {
            Self::Unavailable => 0,
            Self::Estimated => 1,
            Self::Computed => 2,
            Self::Reported => 3,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GameStatsCapabilities {
    pub has_combat_score: bool,
    pub has_rounds: bool,
    pub has_kda: bool,
    pub estimated_secs_per_round: u64,
    pub max_valid_combat_score: u32,
}

pub fn game_stats_capabilities(game: &str) -> GameStatsCapabilities {
    let g = game.trim().to_ascii_lowercase();
    if g == "valorant" {
        return GameStatsCapabilities {
            has_combat_score: true,
            has_rounds: true,
            has_kda: true,
            estimated_secs_per_round: VALORANT_ESTIMATED_SECS_PER_ROUND,
            max_valid_combat_score: VALORANT_MAX_TOTAL_COMBAT_SCORE,
        };
    }
    if matches!(g.as_str(), "cs2" | "counter-strike 2" | "counter_strike_2") {
        return GameStatsCapabilities {
            has_combat_score: false,
            has_rounds: true,
            has_kda: true,
            estimated_secs_per_round: CS2_ESTIMATED_SECS_PER_ROUND,
            max_valid_combat_score: DEFAULT_MAX_TOTAL_COMBAT_SCORE,
        };
    }
    if matches!(
        g.as_str(),
        "lol" | "league_of_legends" | "league of legends" | "dota2" | "dota 2"
    ) {
        return GameStatsCapabilities {
            has_combat_score: false,
            has_rounds: false,
            has_kda: true,
            estimated_secs_per_round: 0,
            max_valid_combat_score: DEFAULT_MAX_TOTAL_COMBAT_SCORE,
        };
    }
    if is_sports_or_football_game(&g) {
        return GameStatsCapabilities {
            has_combat_score: false,
            has_rounds: false,
            has_kda: false,
            estimated_secs_per_round: 0,
            max_valid_combat_score: DEFAULT_MAX_TOTAL_COMBAT_SCORE,
        };
    }
    GameStatsCapabilities {
        has_combat_score: false,
        has_rounds: false,
        has_kda: true,
        estimated_secs_per_round: DEFAULT_ESTIMATED_SECS_PER_ROUND,
        max_valid_combat_score: DEFAULT_MAX_TOTAL_COMBAT_SCORE,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AcsAggregate {
    pub value: Option<f64>,
    pub sample_count: u32,
    pub estimated_count: u32,
    pub weighted_by_rounds: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormattedAcs {
    pub text: String,
    pub tooltip: Option<&'static str>,
    pub visible: bool,
}

pub fn format_acs_number(value: f64) -> String {
    if !value.is_finite() {
        return "N/A".to_string();
    }
    let rounded = (value * 10.0).round() / 10.0;
    let formatted = format!("{rounded:.1}");
    formatted.strip_suffix(".0").unwrap_or(&formatted).to_string()
}

pub fn format_acs_for_match(game: &str, acs: Option<f32>, source: AcsSource) -> FormattedAcs {
    if !game_stats_capabilities(game).has_combat_score {
        return FormattedAcs {
            text: "—".to_string(),
            tooltip: Some("Not provided by this game"),
            visible: false,
        };
    }
    let valid_val = acs.filter(|v| v.is_finite() && *v > 0.0);
    match (valid_val, source) {
        (Some(v), AcsSource::Reported) => FormattedAcs {
            text: format_acs_number(v as f64),
            tooltip: Some("Reported by game telemetry"),
            visible: true,
        },
        (Some(v), AcsSource::Computed) => FormattedAcs {
            text: format_acs_number(v as f64),
            tooltip: Some("Computed from combat score and rounds played"),
            visible: true,
        },
        (Some(v), AcsSource::Estimated) => FormattedAcs {
            text: format!("{}≈", format_acs_number(v as f64)),
            tooltip: Some("Estimated from match duration"),
            visible: true,
        },
        (_, AcsSource::Unavailable) | (None, _) => FormattedAcs {
            text: "N/A".to_string(),
            tooltip: Some("Combat score was not reported for this match"),
            visible: true,
        },
    }
}

pub fn format_acs_aggregate(game_filter: Option<&str>, agg: &AcsAggregate) -> FormattedAcs {
    if let Some(g) = game_filter {
        if !g.is_empty()
            && !g.eq_ignore_ascii_case("all")
            && !game_stats_capabilities(g).has_combat_score
        {
            return FormattedAcs {
                text: "—".to_string(),
                tooltip: Some("Not provided by this game"),
                visible: false,
            };
        }
    }
    if let Some(v) = agg.value.filter(|v| v.is_finite() && *v > 0.0) {
        if agg.estimated_count > 0 {
            FormattedAcs {
                text: format!("{}≈", format_acs_number(v)),
                tooltip: Some("Estimated from match duration"),
                visible: true,
            }
        } else {
            FormattedAcs {
                text: format_acs_number(v),
                tooltip: None,
                visible: true,
            }
        }
    } else {
        FormattedAcs {
            text: "N/A".to_string(),
            tooltip: Some("No combat score samples in this window"),
            visible: true,
        }
    }
}

pub fn is_verified_acs_for_achievement(rec: &MatchStatsRecord) -> Option<f32> {
    if !game_stats_capabilities(&rec.game).has_combat_score {
        return None;
    }
    match rec.acs_source {
        AcsSource::Reported | AcsSource::Computed => {
            rec.acs.filter(|v| v.is_finite() && *v > 0.0)
        }
        AcsSource::Estimated | AcsSource::Unavailable => None,
    }
}

pub fn compute_acs_aggregate(
    records: &[MatchStatsRecord],
    game_filter: Option<&str>,
    include_estimated: bool,
) -> AcsAggregate {
    let mut sample_count = 0u32;
    let mut estimated_count = 0u32;
    let mut unweighted_sum = 0.0f64;
    let mut weighted_combat_total = 0.0f64;
    let mut weighted_rounds = 0u64;
    let mut weighted_matches = 0u32;

    for rec in records {
        if let Some(gf) = game_filter {
            if !gf.is_empty()
                && !gf.eq_ignore_ascii_case("all")
                && !rec.game.eq_ignore_ascii_case(gf)
            {
                continue;
            }
        }
        if !game_stats_capabilities(&rec.game).has_combat_score {
            continue;
        }
        if rec.acs_source == AcsSource::Unavailable {
            continue;
        }
        if rec.acs_source == AcsSource::Estimated && !include_estimated {
            continue;
        }
        let Some(acs_val) = rec.acs.filter(|v| v.is_finite() && *v > 0.0) else {
            continue;
        };
        sample_count = sample_count.saturating_add(1);
        if rec.acs_source == AcsSource::Estimated {
            estimated_count = estimated_count.saturating_add(1);
        }
        unweighted_sum += acs_val as f64;

        let rounds_opt = rec.rounds_played.filter(|&r| r > 0).or_else(|| {
            match (rec.score_for, rec.score_against) {
                (Some(sf), Some(sa)) if sf >= 0 && sa >= 0 && sf + sa > 0 => Some((sf + sa) as u32),
                _ => None,
            }
        });
        if let Some(rounds) = rounds_opt {
            let match_total = match (rec.score_kind, rec.combat_score) {
                (ScoreKind::MatchTotal, Some(raw)) if raw > 0 => raw as f64,
                _ => (acs_val as f64) * (rounds as f64),
            };
            weighted_combat_total += match_total;
            weighted_rounds = weighted_rounds.saturating_add(rounds as u64);
            weighted_matches = weighted_matches.saturating_add(1);
        }
    }

    if sample_count == 0 {
        return AcsAggregate::default();
    }

    if weighted_rounds > 0 && weighted_matches == sample_count {
        AcsAggregate {
            value: Some(weighted_combat_total / (weighted_rounds as f64)),
            sample_count,
            estimated_count,
            weighted_by_rounds: true,
        }
    } else {
        AcsAggregate {
            value: Some(unweighted_sum / (sample_count as f64)),
            sample_count,
            estimated_count,
            weighted_by_rounds: false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MatchStatsRecord {
    pub match_id: String,
    pub game: String,
    pub map: String,
    pub mode: String,
    #[serde(default, deserialize_with = "deserialize_opt_string")]
    pub hero_or_team: Option<String>,
    pub started_at_ms: u64,
    pub ended_at_ms: u64,
    pub duration_secs: u64,
    pub kills: u32,
    pub deaths: u32,
    pub assists: u32,
    pub headshots: u32,
    #[serde(default)]
    pub bodyshots: Option<u32>,
    #[serde(default)]
    pub legshots: Option<u32>,
    #[serde(default)]
    pub damage_dealt: Option<u32>,
    #[serde(default)]
    pub combat_score: Option<u32>,
    #[serde(default)]
    pub shots_fired: Option<u32>,
    #[serde(default, deserialize_with = "deserialize_opt_string")]
    pub favorite_weapon: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_string")]
    pub player_identity: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_string")]
    pub rank_or_tier: Option<String>,
    pub multikills: u32,
    pub aces: u32,
    pub clutches: u32,
    pub mvps: u32,
    pub goals: u32,
    pub goals_conceded: u32,
    pub saves: u32,
    pub objectives: u32,
    pub won: Option<bool>,
    pub score_for: Option<i64>,
    pub score_against: Option<i64>,
    pub kd_ratio: f64,
    #[serde(default)]
    pub headshot_kill_pct: Option<f64>,
    #[serde(default)]
    pub rounds_played: Option<u32>,
    #[serde(default)]
    pub score_kind: ScoreKind,
    #[serde(default)]
    pub acs: Option<f32>,
    #[serde(default)]
    pub acs_source: AcsSource,
}

impl MatchStatsRecord {
    pub fn genre(&self) -> crate::games::definitions::GameGenreTemplate {
        crate::games::definitions::genre_template_for_game(&self.game)
    }

    pub fn is_sports(&self) -> bool {
        is_sports_or_football_game(&self.game)
            || matches!(
                self.genre(),
                crate::games::definitions::GameGenreTemplate::Sports
            )
    }

    pub fn is_moba(&self) -> bool {
        matches!(
            self.genre(),
            crate::games::definitions::GameGenreTemplate::Moba
        )
    }

    pub fn is_rpg(&self) -> bool {
        matches!(
            self.genre(),
            crate::games::definitions::GameGenreTemplate::Rpg
        )
    }

    pub fn is_extraction(&self) -> bool {
        matches!(
            self.genre(),
            crate::games::definitions::GameGenreTemplate::Extraction
        )
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GamePeriodStats {
    pub game: String,
    pub matches_played: u32,
    pub total_duration_secs: u64,
    pub wins: u32,
    pub losses: u32,
    pub win_rate_pct: f64,
    pub kills: u32,
    pub deaths: u32,
    pub assists: u32,
    pub kd_ratio: f64,
    pub clutches: u32,
    pub aces: u32,
    pub headshots: u32,
    pub bodyshots: Option<u32>,
    pub legshots: Option<u32>,
    pub headshot_pct: Option<f64>,
    pub bodyshot_pct: Option<f64>,
    pub legshot_pct: Option<f64>,
    pub headshot_kill_pct: Option<f64>,
    pub damage_dealt: Option<u32>,
    pub avg_combat_score: Option<f64>,
    #[serde(default)]
    pub acs_aggregate: AcsAggregate,
    pub multikills: u32,
    pub mvps: u32,
    pub goals: u32,
    pub goals_conceded: u32,
    pub saves: u32,
    pub shots_fired: Option<u32>,
    pub objectives: u32,
    pub favorite_map: Option<String>,
    pub favorite_hero_or_team: Option<String>,
    pub favorite_weapon: Option<String>,
    pub hero_counts: HashMap<String, u32>,
    pub weapon_counts: HashMap<String, u32>,
    pub map_counts: HashMap<String, u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MonthlyStatsSummary {
    pub window_days: u32,
    pub generated_at_ms: u64,
    pub total_matches: u32,
    pub total_duration_secs: u64,
    pub wins: u32,
    pub losses: u32,
    pub win_rate_pct: f64,
    pub total_kills: u32,
    pub total_deaths: u32,
    pub total_assists: u32,
    pub overall_kd: f64,
    pub total_clutches: u32,
    pub total_aces: u32,
    pub total_headshots: u32,
    pub total_bodyshots: Option<u32>,
    pub total_legshots: Option<u32>,
    pub headshot_pct: Option<f64>,
    pub bodyshot_pct: Option<f64>,
    pub legshot_pct: Option<f64>,
    pub headshot_kill_pct: Option<f64>,
    pub total_damage_dealt: Option<u32>,
    pub avg_combat_score: Option<f64>,
    #[serde(default)]
    pub acs_aggregate: AcsAggregate,
    pub total_multikills: u32,
    pub total_mvps: u32,
    pub total_goals: u32,
    pub total_goals_conceded: u32,
    pub total_saves: u32,
    pub total_shots_fired: Option<u32>,
    pub total_objectives: u32,
    pub favorite_hero_or_team: Option<String>,
    pub favorite_weapon: Option<String>,
    pub favorite_map: Option<String>,
    pub per_game: HashMap<String, GamePeriodStats>,
    pub recent_matches: Vec<MatchStatsRecord>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct GameAggregateStats {
    pub total_duration_minutes: u64,
    pub total_sessions: u64,
    pub first_seen_timestamp: u64,
    pub last_seen_timestamp: u64,
    pub total_kills: u64,
    pub total_deaths: u64,
    pub total_assists: u64,
    pub total_mvps: u64,
    pub total_goals: u64,
    pub total_saves: u64,
}

pub fn compute_kd(kills: u32, deaths: u32) -> f64 {
    let k = kills as f64;
    let d = (deaths.max(1)) as f64;
    ((k / d) * 100.0).round() / 100.0
}

pub fn compute_win_rate(wins: u32, losses: u32) -> f64 {
    let decided = wins + losses;
    if decided == 0 {
        0.0
    } else {
        (((wins as f64) / (decided as f64)) * 1000.0).round() / 10.0
    }
}

pub fn compute_hit_percentages(
    headshots: Option<u32>,
    bodyshots: Option<u32>,
    legshots: Option<u32>,
) -> HitPercentages {
    match (headshots, bodyshots, legshots) {
        (Some(hs), Some(bs), Some(ls)) => {
            let total_hits = hs.saturating_add(bs).saturating_add(ls);
            if total_hits == 0 {
                HitPercentages {
                    headshots: Some(hs),
                    bodyshots: Some(bs),
                    legshots: Some(ls),
                    headshot_pct: None,
                    bodyshot_pct: None,
                    legshot_pct: None,
                }
            } else {
                let hs_pct = (((hs as f64) / (total_hits as f64)) * 1000.0).round() / 10.0;
                let ls_pct = (((ls as f64) / (total_hits as f64)) * 1000.0).round() / 10.0;
                let bs_pct = (((100.0 - hs_pct - ls_pct) * 10.0).round() / 10.0).clamp(0.0, 100.0);
                HitPercentages {
                    headshots: Some(hs),
                    bodyshots: Some(bs),
                    legshots: Some(ls),
                    headshot_pct: Some(hs_pct),
                    bodyshot_pct: Some(bs_pct),
                    legshot_pct: Some(ls_pct),
                }
            }
        }
        (hs, bs, ls) => HitPercentages {
            headshots: hs,
            bodyshots: bs,
            legshots: ls,
            headshot_pct: None,
            bodyshot_pct: None,
            legshot_pct: None,
        },
    }
}

pub fn compute_headshot_kill_percentage(headshots: u32, kills: u32) -> Option<f64> {
    if kills == 0 || headshots > kills {
        None
    } else {
        Some((((headshots as f64) / (kills as f64)) * 1000.0).round() / 10.0)
    }
}

pub fn is_sports_or_football_game(game: &str) -> bool {
    let g_key = crate::games::definitions::canonical_game_key(game);
    matches!(
        g_key.as_str(),
        "fc26" | "fc27" | "efootball" | "ea_sports_fc" | "rocket_league" | "rematch" | "fifa" | "nba2k"
    ) || matches!(
        crate::games::definitions::genre_template_for_game(&g_key),
        crate::games::definitions::GameGenreTemplate::Sports
    )
}

pub fn is_non_game_or_desktop_app(game: &str) -> bool {
    let low = game.trim().to_lowercase();
    low.is_empty()
        || matches!(
            low.as_str(),
            "desktop"
                | "discord"
                | "youtube"
                | "chrome"
                | "msedge"
                | "edge"
                | "firefox"
                | "brave"
                | "opera"
                | "vivaldi"
                | "spotify"
                | "vlc"
                | "obs"
                | "obs64"
                | "streamlabs"
                | "explorer"
                | "system"
                | "unknown"
                | "unknowngame"
                | "applicationframehost"
                | "dwm"
                | "shell"
                | "code"
                | "vscode"
                | "devenv"
                | "notepad"
                | "terminal"
                | "windowsterminal"
                | "powershell"
                | "cmd"
                | "telegram"
                | "whatsapp"
                | "slack"
                | "teams"
                | "zoom"
                | "steam"
                | "epicgameslauncher"
                | "riotclientservices"
                | "riot client"
                | "ea app"
                | "battle.net"
                | "ubisoft connect"
        )
}

pub fn normalize_game_mode(game: &str, raw_mode: &str) -> String {
    let trimmed = raw_mode.trim();
    if is_non_game_or_desktop_app(game) {
        if trimmed.eq_ignore_ascii_case("manual") || trimmed.eq_ignore_ascii_case("replay") {
            return "Manual Capture".to_string();
        }
        return "Desktop Capture".to_string();
    }
    if trimmed.is_empty() {
        return String::new();
    }
    let low = trimmed.to_lowercase();
    if matches!(
        low.as_str(),
        "ingame"
            | "in_game"
            | "in game"
            | "menus"
            | "mainmenu"
            | "main_menu"
            | "lobby"
            | "unknown"
            | "none"
            | "null"
            | "playing"
            | "live"
            | "init"
            | "startup"
            | "transition"
            | "waitingtoconnect"
            | "characterselect"
            | "pregame"
            | "postgame"
            | "gameover"
            | "manual"
            | "replay"
            | "highlight"
    ) {
        return String::new();
    }
    let g_low = crate::games::definitions::canonical_game_key(game);
    match low.as_str() {
        "swiftplay" | "swift_play" | "swift play" | "ingameswiftplay" => "Swiftplay".to_string(),
        "unrated" => "Unrated".to_string(),
        "standard" if g_low == "valorant" => "Unrated".to_string(),
        "standard" => "Standard".to_string(),
        "competitive" | "comp" => "Competitive".to_string(),
        "spikerush" | "spike_rush" | "spike rush" | "ingamespikerush" => "Spike Rush".to_string(),
        "deathmatch" | "dm" | "ffa" | "ingamedeathmatch" => "Deathmatch".to_string(),
        "hurm" | "tdm" | "team_deathmatch" | "team deathmatch" | "ingamehurm" => {
            "Team Deathmatch".to_string()
        }
        "ggteam" | "escalation" => "Escalation".to_string(),
        "onefa" | "replication" => "Replication".to_string(),
        "snowball" | "snowballfight" => "Snowball Fight".to_string(),
        "newmap" => "New Map".to_string(),
        "premier" => "Premier".to_string(),
        "custom" | "customgame" | "custom_game" | "ingamecustomgame" => "Custom".to_string(),
        "shootingrange"
        | "shooting_range"
        | "shooting range"
        | "range"
        | "poveglia"
        | "practice"
        | "ingameshootingrange" => "Shooting Range".to_string(),
        "skirmish" | "ingameskirmish" => "Skirmish".to_string(),
        "scrimcomp2v2" | "wingman" => "Wingman".to_string(),
        "gungameprogressive" | "armsrace" | "arms_race" | "arms race" => "Arms Race".to_string(),
        "gungametrbomb" | "demolition" => "Demolition".to_string(),
        "casual" => "Casual".to_string(),
        "ranked" => "Ranked".to_string(),
        "ranked_solo" | "ranked solo" | "soloq" => "Ranked Solo".to_string(),
        "ranked_flex" | "ranked flex" => "Ranked Flex".to_string(),
        "aram" => "ARAM".to_string(),
        "arena" => "Arena".to_string(),
        "all_pick" | "all pick" => "All Pick".to_string(),
        "turbo" => "Turbo".to_string(),
        "1v1" | "duel" => "1v1".to_string(),
        "2v2" | "doubles" => "2v2".to_string(),
        "3v3" => "3v3".to_string(),
        "4v4" | "chaos" => "4v4".to_string(),
        _ => trimmed.to_string(),
    }
}

pub fn clean_weapon_display_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if is_placeholder_or_noise_token(trimmed) {
        return String::new();
    }
    let low = trimmed.to_lowercase();
    let stripped = low.strip_prefix("weapon_").unwrap_or(&low);
    if matches!(
        stripped,
        "octane"
            | "fennec"
            | "dominus"
            | "batmobile"
            | "takumi"
            | "breakout"
            | "merc"
            | "scarab"
            | "dingo"
    ) {
        return String::new();
    }
    match stripped {
        "ak47" | "ak-47" | "ak_47" => "AK-47".to_string(),
        "m4a1_silencer" | "m4a1-s" | "m4a1s" => "M4A1-S".to_string(),
        "m4a1" | "m4a4" => "M4A4".to_string(),
        "awp" => "AWP".to_string(),
        "deagle" | "desert_eagle" | "desert eagle" => "Desert Eagle".to_string(),
        "usp_silencer" | "usp-s" | "usps" => "USP-S".to_string(),
        "glock" | "glock-18" | "glock18" => "Glock-18".to_string(),
        "mp9" => "MP9".to_string(),
        "mac10" | "mac-10" => "MAC-10".to_string(),
        "galilar" | "galil_ar" | "galil ar" | "galil" => "Galil AR".to_string(),
        "famas" | "famass" => "FAMAS".to_string(),
        "ssg08" | "ssg 08" | "scout" => "SSG 08".to_string(),
        "p250" => "P250".to_string(),
        "fiveseven" | "five-seven" => "Five-SeveN".to_string(),
        "tec9" | "tec-9" => "Tec-9".to_string(),
        "aug" => "AUG".to_string(),
        "sg556" | "sg553" | "sg 553" => "SG 553".to_string(),
        "vandal" => "Vandal".to_string(),
        "phantom" => "Phantom".to_string(),
        "operator" => "Operator".to_string(),
        "sheriff" => "Sheriff".to_string(),
        "ghost" => "Ghost".to_string(),
        "classic" => "Classic".to_string(),
        "spectre" => "Spectre".to_string(),
        "stinger" => "Stinger".to_string(),
        "bulldog" => "Bulldog".to_string(),
        "guardian" => "Guardian".to_string(),
        "marshal" => "Marshal".to_string(),
        "outlaw" => "Outlaw".to_string(),
        "judge" => "Judge".to_string(),
        "bucky" => "Bucky".to_string(),
        "frenzy" => "Frenzy".to_string(),
        "shorty" => "Shorty".to_string(),
        "ares" => "Ares".to_string(),
        "odin" => "Odin".to_string(),
        _ => trimmed.to_string(),
    }
}

pub fn clean_hero_display_name(game: &str, raw: &str) -> String {
    let trimmed = raw.trim();
    if is_placeholder_or_noise_token(trimmed) {
        return String::new();
    }
    let g_low = crate::games::definitions::canonical_game_key(game);
    if g_low != "cs2"
        && (trimmed.eq_ignore_ascii_case("ct")
            || trimmed.eq_ignore_ascii_case("t")
            || trimmed.eq_ignore_ascii_case("blue")
            || trimmed.eq_ignore_ascii_case("orange")
            || trimmed.eq_ignore_ascii_case("red")
            || trimmed.eq_ignore_ascii_case("allies")
            || trimmed.eq_ignore_ascii_case("axis")
            || trimmed.eq_ignore_ascii_case("attacker")
            || trimmed.eq_ignore_ascii_case("defender")
            || trimmed.eq_ignore_ascii_case("order")
            || trimmed.eq_ignore_ascii_case("chaos"))
    {
        return String::new();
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
    if g_low == "valorant" {
        if let Some(norm) =
            crate::games::event_mapping::ValorantTracker::normalize_valorant_agent(trimmed)
        {
            return norm.to_string();
        }
        return String::new();
    }
    if g_low == "cs2" {
        if trimmed.eq_ignore_ascii_case("ct") || trimmed.eq_ignore_ascii_case("counter-terrorist") {
            return "CT".to_string();
        }
        if trimmed.eq_ignore_ascii_case("t") || trimmed.eq_ignore_ascii_case("terrorist") {
            return "T".to_string();
        }
        return String::new();
    }
    trimmed.to_string()
}

pub fn role_column_label_for_game(game: &str) -> &'static str {
    let g_key = crate::games::definitions::canonical_game_key(game);
    match g_key.as_str() {
        "valorant" => "TOP AGENT",
        "lol" => "TOP CHAMPION",
        "dota2" | "overwatch2" | "marvel_rivals" => "TOP HERO",
        "apex_legends" => "TOP LEGEND",
        "rainbow_six_siege" => "TOP OPERATOR",
        "cs2" => "PRIMARY SIDE / ROLE",
        "rocket_league" | "forza" | "forza_horizon_5" | "f1" | "need_for_speed" => "SIGNATURE CAR",
        "fc26" | "fc27" | "efootball" | "ea_sports_fc" | "fifa" | "nba2k" => "FAVORITE CLUB",
        "arc_raiders" | "escape_from_tarkov" | "pubg" | "rust" => "PRIMARY LOADOUT / RAIDER",
        _ => match crate::games::definitions::genre_template_for_game(&g_key) {
            crate::games::definitions::GameGenreTemplate::Rpg => "PRIMARY CLASS / BUILD",
            crate::games::definitions::GameGenreTemplate::Sports => "FAVORITE CLUB / CAR",
            crate::games::definitions::GameGenreTemplate::Moba => "TOP HERO / CHAMPION",
            crate::games::definitions::GameGenreTemplate::Extraction => "PRIMARY LOADOUT",
            crate::games::definitions::GameGenreTemplate::Shooter => "PRIMARY AGENT / HERO",
        },
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatDataSource {
    MatchTelemetryOnly,
    ClipHighlightsOnly,
    MatchAndClipsReconciled,
}

impl Default for StatDataSource {
    fn default() -> Self {
        Self::MatchAndClipsReconciled
    }
}

impl StatDataSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::MatchTelemetryOnly => "Match Telemetry",
            Self::ClipHighlightsOnly => "Clip Highlights",
            Self::MatchAndClipsReconciled => "Reconciled (Matches + Clips)",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EvaluatedStatDescriptor {
    pub id: String,
    pub label: String,
    pub value: f64,
    pub formatted: String,
    pub source: StatDataSource,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ClipStatsBreakdown {
    pub game: String,
    pub genre: crate::games::definitions::GameGenreTemplate,
    pub window_days: u32,
    pub data_source: StatDataSource,
    pub clip_count: u32,
    pub total_clips: u32,
    pub total_duration_secs: f64,
    pub match_count: u32,
    pub descriptors: Vec<EvaluatedStatDescriptor>,
    pub per_map: HashMap<String, u32>,
    pub per_weapon_or_hero: HashMap<String, u32>,
    #[serde(default)]
    pub per_weapon: HashMap<String, u32>,
    #[serde(default)]
    pub per_hero: HashMap<String, u32>,
    pub per_mode: HashMap<String, u32>,
    pub per_session_counts: Vec<u32>,
    pub personal_bests: HashMap<String, u32>,
    pub trend_delta_pct: Option<f64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hit_percentages() {
        let unknown_zones = compute_hit_percentages(Some(4), None, None);
        assert_eq!(unknown_zones.headshots, Some(4));
        assert_eq!(unknown_zones.bodyshots, None);
        assert_eq!(unknown_zones.legshots, None);
        assert_eq!(unknown_zones.headshot_pct, None);
        assert_eq!(unknown_zones.bodyshot_pct, None);
        assert_eq!(unknown_zones.legshot_pct, None);

        let hs_kill_pct = compute_headshot_kill_percentage(4, 10);
        assert_eq!(hs_kill_pct, Some(40.0));
        assert_eq!(compute_headshot_kill_percentage(0, 0), None);
        assert_eq!(compute_headshot_kill_percentage(25, 10), None);

        let known_zones = compute_hit_percentages(Some(5), Some(10), Some(5));
        assert_eq!(known_zones.headshot_pct, Some(25.0));
        assert_eq!(known_zones.bodyshot_pct, Some(50.0));
        assert_eq!(known_zones.legshot_pct, Some(25.0));
    }
}
#[cfg(test)]
mod acs_aggregation_tests {
    use super::*;

    fn make_val_rec(
        combat_score: Option<u32>,
        rounds: Option<u32>,
        score_kind: ScoreKind,
        acs: Option<f32>,
        source: AcsSource,
    ) -> MatchStatsRecord {
        let mut r = MatchStatsRecord::default();
        r.game = "valorant".to_string();
        r.combat_score = combat_score;
        r.rounds_played = rounds;
        r.score_kind = score_kind;
        r.acs = acs;
        r.acs_source = source;
        r
    }

    #[test]
    fn test_acs_aggregate_weighted_unweighted_single_and_empty() {
        let empty = compute_acs_aggregate(&[], None, true);
        assert_eq!(empty.value, None);
        assert_eq!(empty.sample_count, 0);
        assert_eq!(empty.estimated_count, 0);

        let single = make_val_rec(
            Some(250),
            Some(20),
            ScoreKind::PerRoundAverage,
            Some(250.0),
            AcsSource::Reported,
        );
        let agg_single = compute_acs_aggregate(&[single.clone()], Some("valorant"), true);
        assert_eq!(agg_single.sample_count, 1);
        assert!(agg_single.weighted_by_rounds);
        assert!((agg_single.value.unwrap() - 250.0).abs() < 0.01);

        let m1 = make_val_rec(
            Some(2600),
            Some(10),
            ScoreKind::MatchTotal,
            Some(260.0),
            AcsSource::Computed,
        );
        let m2 = make_val_rec(
            Some(4400),
            Some(20),
            ScoreKind::MatchTotal,
            Some(220.0),
            AcsSource::Computed,
        );
        let agg_weighted = compute_acs_aggregate(&[m1.clone(), m2], Some("valorant"), true);
        assert!(agg_weighted.weighted_by_rounds);
        assert_eq!(agg_weighted.sample_count, 2);
        assert!((agg_weighted.value.unwrap() - (7000.0 / 30.0)).abs() < 0.01);

        let m_no_rounds = make_val_rec(
            Some(200),
            None,
            ScoreKind::PerRoundAverage,
            Some(200.0),
            AcsSource::Reported,
        );
        let agg_unweighted = compute_acs_aggregate(&[m1, m_no_rounds], Some("valorant"), true);
        assert!(!agg_unweighted.weighted_by_rounds);
        assert!((agg_unweighted.value.unwrap() - 230.0).abs() < 0.01);
    }

    #[test]
    fn test_acs_aggregate_estimated_toggle_and_mixed_games() {
        let reported = make_val_rec(
            Some(240),
            Some(20),
            ScoreKind::PerRoundAverage,
            Some(240.0),
            AcsSource::Reported,
        );
        let estimated = make_val_rec(
            Some(5400),
            None,
            ScoreKind::MatchTotal,
            Some(260.0),
            AcsSource::Estimated,
        );
        let mut cs2 = MatchStatsRecord::default();
        cs2.game = "cs2".to_string();
        cs2.combat_score = Some(1500);
        cs2.acs = None;
        cs2.acs_source = AcsSource::Unavailable;

        let records = vec![reported.clone(), estimated.clone(), cs2];

        let with_est = compute_acs_aggregate(&records, None, true);
        assert_eq!(with_est.sample_count, 2);
        assert_eq!(with_est.estimated_count, 1);
        assert!((with_est.value.unwrap() - 250.0).abs() < 0.01);

        let without_est = compute_acs_aggregate(&records, None, false);
        assert_eq!(without_est.sample_count, 1);
        assert_eq!(without_est.estimated_count, 0);
        assert!((without_est.value.unwrap() - 240.0).abs() < 0.01);

        let cs2_only = compute_acs_aggregate(&records, Some("cs2"), true);
        assert_eq!(cs2_only.sample_count, 0);
        assert_eq!(cs2_only.value, None);

        assert_eq!(is_verified_acs_for_achievement(&reported), Some(240.0));
        assert_eq!(is_verified_acs_for_achievement(&estimated), None);
    }

    #[test]
    fn test_format_acs_provenance_states() {
        let rep = format_acs_for_match("valorant", Some(245.0), AcsSource::Reported);
        assert_eq!(rep.text, "245");
        assert!(rep.visible);

        let comp = format_acs_for_match("valorant", Some(245.34), AcsSource::Computed);
        assert_eq!(comp.text, "245.3");
        assert!(comp.visible);

        let est = format_acs_for_match("valorant", Some(257.14), AcsSource::Estimated);
        assert_eq!(est.text, "257.1≈");
        assert_eq!(est.tooltip, Some("Estimated from match duration"));
        assert!(est.visible);

        let unavail = format_acs_for_match("valorant", None, AcsSource::Unavailable);
        assert_eq!(unavail.text, "N/A");
        assert!(unavail.tooltip.is_some());
        assert!(unavail.visible);

        let cs2 = format_acs_for_match("cs2", None, AcsSource::Unavailable);
        assert_eq!(cs2.text, "—");
        assert_eq!(cs2.tooltip, Some("Not provided by this game"));
        assert!(!cs2.visible);
    }
}
