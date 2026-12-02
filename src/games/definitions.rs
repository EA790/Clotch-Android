use std::io;
use std::path::{Path, PathBuf};
use serde::{Deserialize, Serialize};
use crate::tracker::event_bus::{set_experimental_hud_pixel_enabled, SourceError};

pub const CS2_GSI_PORT: u16 = 3000;
pub const DOTA2_GSI_PORT: u16 = 3001;
pub const APEX_LIVEAPI_PORT: u16 = 3002;
pub const ROCKET_LEAGUE_PORT: u16 = 49123;
pub const ROCKET_LEAGUE_WEB_PORT: u16 = 49124;

pub const COD_EXECUTABLES: &[&str] = &[
    "cod.exe",
    "cod25-cod.exe",
    "cod24-cod.exe",
    "cod23-cod.exe",
    "cod22-cod.exe",
    "blackops7.exe",
    "blackops6.exe",
    "blackopscoldwar.exe",
    "mp24-cod.exe",
    "sp24-cod.exe",
    "modernwarfare.exe",
    "modernwarfareii.exe",
    "modernwarfareiii.exe",
    "mw2.exe",
    "mw3.exe",
    "warzone.exe",
    "vanguard.exe",
    "iw8_ship.exe",
    "t9_ship.exe",
    "s4_ship.exe",
    "s2_mp64_ship.exe",
];

pub const COD_EXTRA_EXECUTABLES: &[&str] = COD_EXECUTABLES;

pub const FC26_EXECUTABLES: &[&str] = &[
    "fc26.exe",
    "fc26_trial.exe",
    "easportsfc26.exe",
];

pub const FC27_EXECUTABLES: &[&str] = &[
    "fc27.exe",
    "fc27_trial.exe",
    "easportsfc27.exe",
];

pub const EFOOTBALL_EXECUTABLES: &[&str] = &[
    "efootball.exe",
    "efootball2026.exe",
    "efootball2027.exe",
    "pes2021.exe",
];

pub const BATTLEFIELD_EXECUTABLES: &[&str] = &[
    "bf2042.exe",
    "bf6.exe",
    "bf6_win64.exe",
    "bf6-win64-shipping.exe",
    "battlefield6.exe",
    "bfv.exe",
    "bf1.exe",
    "bf4.exe",
    "bf3.exe",
    "bfh.exe",
    "battlefield2042.exe",
    "battlefieldv.exe",
    "battlefield1.exe",
    "battlefield4.exe",
    "battlefield3.exe",
];

pub const R6_EXECUTABLES: &[&str] = &[
    "rainbowsix.exe",
    "rainbowsix_vulkan.exe",
    "rainbowsix_dx11.exe",
    "rainbowsix_be.exe",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutomationTier {
    Official,
    LogBased,
    PostRound,
    VisualHud,
    HybridHud,
    ManualOnly,
}

impl AutomationTier {
    pub fn allows_automatic_kills(self) -> bool {
        !matches!(self, Self::ManualOnly)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Official => "Official",
            Self::LogBased => "LogBased",
            Self::PostRound => "PostRound",
            Self::VisualHud => "VisualHud",
            Self::HybridHud => "HybridHud",
            Self::ManualOnly => "ManualOnly",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HudGameProfile {
    Valorant,
    Overwatch2,
    CallOfDuty,
    Battlefield,
    RocketLeague,
    ApexLegends,
    Fortnite,
    RainbowSixSiege,
    TheFinals,
    ArcRaiders,
    MarvelRivals,
    EaSportsFc,
    EFootball,
}

impl HudGameProfile {
    pub const fn game_key(self) -> &'static str {
        match self {
            Self::Valorant => "valorant",
            Self::Overwatch2 => "overwatch_2",
            Self::CallOfDuty => "call_of_duty",
            Self::Battlefield => "battlefield",
            Self::RocketLeague => "rocket_league",
            Self::ApexLegends => "apex_legends",
            Self::Fortnite => "fortnite",
            Self::RainbowSixSiege => "rainbow_six_siege",
            Self::TheFinals => "the_finals",
            Self::ArcRaiders => "arc_raiders",
            Self::MarvelRivals => "marvel_rivals",
            Self::EaSportsFc => "ea_sports_fc",
            Self::EFootball => "efootball",
        }
    }
}

pub use crate::core::config::CONFIG_IO_LOCK;

pub fn primary_config_file_path() -> PathBuf {
    if let Some(custom) = std::env::var_os("CLOTCH_EXPERIMENTAL_CONFIG_PATH") {
        let p = PathBuf::from(custom);
        if !p.as_os_str().is_empty() {
            return p;
        }
    }
    #[cfg(test)]
    {
        let dir = std::env::temp_dir()
            .join("clotch_unit_tests")
            .join(format!("exp_cfg_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        return dir.join("clotch_config.toml");
    }
    #[cfg(not(test))]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            let dir = PathBuf::from(appdata).join("Clotch");
            let _ = std::fs::create_dir_all(&dir);
            let target = dir.join("clotch_config.toml");
            if !target.exists() {
                if let Some(local_appdata) = std::env::var_os("LOCALAPPDATA") {
                    let legacy_a = PathBuf::from(&local_appdata).join("Clotch").join("clotch_config.toml");
                    let legacy_b = PathBuf::from(local_appdata)
                        .join("Clotch")
                        .join("config")
                        .join("clotch_config.toml");
                    let legacy = if legacy_b.exists() { legacy_b } else { legacy_a };
                    if legacy.exists() {
                        let _ = std::fs::copy(&legacy, &target);
                    }
                }
            }
            return target;
        }
        if let Some(local_appdata) = std::env::var_os("LOCALAPPDATA") {
            let dir = PathBuf::from(local_appdata).join("Clotch");
            let _ = std::fs::create_dir_all(&dir);
            return dir.join("clotch_config.toml");
        }
        PathBuf::from("clotch_config.toml")
    }
}

pub fn resolve_experimental_hud_pixel_config_path() -> PathBuf {
    primary_config_file_path()
}

pub fn load_experimental_hud_pixel_flag_from(path: &Path) -> bool {
    if let Ok(v) = std::env::var("CLOTCH_ENABLE_EXPERIMENTAL_HUD_PIXEL") {
        let t = v.trim().to_ascii_lowercase();
        let enabled = matches!(t.as_str(), "true" | "1" | "yes" | "on" | "enabled");
        set_experimental_hud_pixel_enabled(enabled);
        return enabled;
    }
    let _lock = CONFIG_IO_LOCK.lock();
    let mut unified_val: Option<bool> = None;
    let mut legacy_val: Option<bool> = None;
    if let Ok(raw) = std::fs::read_to_string(path) {
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = trimmed.split_once('=') {
                let key = k.trim();
                let parsed = matches!(
                    v.trim().trim_matches('"').to_ascii_lowercase().as_str(),
                    "true" | "1" | "yes" | "on" | "enabled"
                );
                if key.eq_ignore_ascii_case("auto_clip_visual_detection") {
                    unified_val = Some(parsed);
                } else if key.eq_ignore_ascii_case("experimental_hud_pixel") {
                    legacy_val = Some(parsed);
                }
            }
        }
    }
    let enabled = unified_val
        .or(legacy_val)
        .unwrap_or_else(|| crate::recorder::config::RecorderConfig::default().auto_clip_visual_detection);
    set_experimental_hud_pixel_enabled(enabled);
    enabled
}

pub fn load_experimental_hud_pixel_flag() -> bool {
    let path = resolve_experimental_hud_pixel_config_path();
    load_experimental_hud_pixel_flag_from(&path)
}

pub fn persist_experimental_hud_pixel_flag_to(path: &Path, enabled: bool) -> io::Result<PathBuf> {
    let _lock = CONFIG_IO_LOCK.lock();
    set_experimental_hud_pixel_enabled(enabled);
    let val_str = if enabled { "true" } else { "false" };
    let current = std::fs::read_to_string(path).unwrap_or_default();
    let mut out_lines = Vec::new();
    let mut updated = false;
    for line in current.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty()
            && !trimmed.starts_with('#')
            && !trimmed.starts_with(';')
            && !trimmed.starts_with('[')
        {
            if let Some((k, _)) = trimmed.split_once('=') {
                let key = k.trim();
                if key.eq_ignore_ascii_case("auto_clip_visual_detection")
                    || key.eq_ignore_ascii_case("experimental_hud_pixel")
                {
                    if !updated {
                        out_lines.push(format!("auto_clip_visual_detection = {val_str}"));
                        updated = true;
                    }
                    continue;
                }
            }
        }
        out_lines.push(line.to_string());
    }
    if !updated {
        out_lines.push(format!("auto_clip_visual_detection = {val_str}"));
    }
    let mut final_text = out_lines.join("\n");
    if !final_text.ends_with('\n') {
        final_text.push('\n');
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, &final_text)?;
    std::fs::rename(&tmp, path)?;
    Ok(path.to_path_buf())
}

pub fn persist_experimental_hud_pixel_flag(enabled: bool) -> io::Result<PathBuf> {
    let path = resolve_experimental_hud_pixel_config_path();
    persist_experimental_hud_pixel_flag_to(&path, enabled)
}

pub const GSI_TEMPLATE: &str = r#""Clotch"
{
    "uri"        "http://127.0.0.1:__PORT__/gsi"
    "timeout"    "5.0"
    "buffer"     "0.05"
    "throttle"   "0.05"
    "heartbeat"  "5.0"
    "auth"
    {
        "token"  "__TOKEN__"
    }
    "data"
    {
        "provider"             "1"
        "map"                  "1"
        "map_round_wins"       "1"
        "round"                "1"
        "player_id"            "1"
        "player_state"         "1"
        "player_weapons"       "1"
        "player_match_stats"   "1"
        "player_position"      "1"
        "allplayers_id"        "1"
        "allplayers_state"     "1"
        "allplayers_match_stats" "1"
        "allplayers_weapons"   "1"
        "allplayers_position"  "1"
        "phase_countdowns"     "1"
        "allgrenades"          "1"
        "bomb"                 "1"
    }
}
"#;

pub fn validate_token(token: &str) -> Result<String, SourceError> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return Err(SourceError::Other("GSI token must not be empty".into()));
    }
    if trimmed.len() > 256
        || trimmed
            .chars()
            .any(|c| c == '"' || c == '\\' || c.is_control())
    {
        return Err(SourceError::Other(
            "GSI token contains invalid characters".into(),
        ));
    }
    Ok(trimmed.to_owned())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatAggregationKind {
    Count,
    Sum,
    Max,
    Streak,
    PerMinute,
    Ratio,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GameGenreTemplate {
    #[default]
    Shooter,
    Sports,
    Moba,
    Extraction,
    Rpg,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatDescriptor {
    pub id: String,
    pub label: String,
    pub source_event_kinds: Vec<String>,
    pub aggregation: StatAggregationKind,
    #[serde(default)]
    pub denominator_event_kinds: Vec<String>,
}

pub fn genre_template_for_game(game: &str) -> GameGenreTemplate {
    match canonical_game_key(game).as_str() {
        "rocket_league" | "fc26" | "fc27" | "efootball" | "ea_sports_fc" | "fifa" | "nba2k"
        | "forza" | "forza_horizon_5" | "f1" | "need_for_speed" | "assetto_corsa" => {
            GameGenreTemplate::Sports
        }
        "lol" | "dota2" | "smite" | "deadlock" | "heroes_of_the_storm" => GameGenreTemplate::Moba,
        "arc_raiders" | "pubg" | "rust" | "escape_from_tarkov" | "tarkov" | "hunt_showdown"
        | "dayz" => GameGenreTemplate::Extraction,
        "elden_ring" | "cyberpunk_2077" | "cyberpunk" | "witcher_3" | "the_witcher_3"
        | "gta_v" | "gtav" | "gta5" | "rdr2" | "red_dead_redemption_2" | "baldurs_gate_3"
        | "bg3" | "dark_souls" | "sekiro" | "black_myth_wukong" | "wukong" | "monster_hunter"
        | "diablo_iv" | "diablo_4" | "path_of_exile" | "poe" | "genshin_impact" | "skyrim"
        | "fallout" | "minecraft" | "palworld" | "valheim" | "terraria" | "helldivers_2"
        | "ark" | "roblox" | "assassin_s_creed" | "god_of_war" | "hogwarts_legacy" => {
            GameGenreTemplate::Rpg
        }
        _ => GameGenreTemplate::Shooter,
    }
}

pub use crate::games::event_mapping::FootballTitle;

pub fn genre_for_game(game: &str) -> GameGenreTemplate {
    genre_template_for_game(game)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AceRule {
    RoundWipe(u32),
    StreakKills(u32),
    HatTrick(u32),
    Never,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HighlightPolicy {
    pub ace: AceRule,
    pub round_scoped: bool,
    pub pre_roll_ms: u64,
    pub post_roll_ms: u64,
    pub chain_gap_ms: u64,
    pub max_chain_ms: u64,
    pub settle_delay_ms: u64,
    pub multikill_min: u32,
    pub clutch_min_kills: u32,
    pub clutch_supported: bool,
    pub hud_confirm_ticks: u32,
}

pub fn highlight_policy_for_game(game: &str) -> HighlightPolicy {
    let key = canonical_game_key(game);
    match key.as_str() {
        "cs2" | "valorant" | "rainbow_six_siege" => HighlightPolicy {
            ace: AceRule::RoundWipe(5),
            round_scoped: true,
            pre_roll_ms: 8_000,
            post_roll_ms: 5_000,
            chain_gap_ms: 15_000,
            max_chain_ms: 90_000,
            settle_delay_ms: 2_500,
            multikill_min: 2,
            clutch_min_kills: if key == "rainbow_six_siege" { 2 } else { 1 },
            clutch_supported: true,
            hud_confirm_ticks: 2,
        },
        "lol" | "dota2" => HighlightPolicy {
            ace: AceRule::StreakKills(5),
            round_scoped: false,
            pre_roll_ms: 8_000,
            post_roll_ms: 5_000,
            chain_gap_ms: 15_000,
            max_chain_ms: 90_000,
            settle_delay_ms: 2_500,
            multikill_min: 2,
            clutch_min_kills: 0,
            clutch_supported: false,
            hud_confirm_ticks: 2,
        },
        "overwatch2" | "marvel_rivals" | "default" => HighlightPolicy {
            ace: AceRule::StreakKills(5),
            round_scoped: false,
            pre_roll_ms: 8_000,
            post_roll_ms: 5_000,
            chain_gap_ms: 12_000,
            max_chain_ms: 90_000,
            settle_delay_ms: 2_200,
            multikill_min: 2,
            clutch_min_kills: 0,
            clutch_supported: false,
            hud_confirm_ticks: 2,
        },
        "rocket_league" | "fc26" | "fc27" | "efootball" => HighlightPolicy {
            ace: AceRule::Never,
            round_scoped: false,
            pre_roll_ms: 8_000,
            post_roll_ms: 5_000,
            chain_gap_ms: 10_000,
            max_chain_ms: 60_000,
            settle_delay_ms: 2_500,
            multikill_min: 2,
            clutch_min_kills: 0,
            clutch_supported: false,
            hud_confirm_ticks: 3,
        },
        _ => HighlightPolicy {
            ace: AceRule::Never,
            round_scoped: false,
            pre_roll_ms: 8_000,
            post_roll_ms: 5_000,
            chain_gap_ms: 12_000,
            max_chain_ms: 90_000,
            settle_delay_ms: 2_500,
            multikill_min: 2,
            clutch_min_kills: 0,
            clutch_supported: false,
            hud_confirm_ticks: 2,
        },
    }
}

pub fn canonical_game_key(game: &str) -> String {
    let lower = game.trim().to_ascii_lowercase();
    match lower.as_str() {
        "counter-strike 2" | "counter_strike_2" | "csgo" => "cs2".to_string(),
        "dota 2" | "dota" => "dota2".to_string(),
        "league of legends" | "league_of_legends" => "lol".to_string(),
        "rocket league" | "rl" => "rocket_league".to_string(),
        "overwatch 2" | "overwatch" | "ow2" => "overwatch2".to_string(),
        "call_of_duty" | "call of duty" | "cod" | "black ops 6" | "black_ops_6" | "mw3" | "mw2" => {
            "warzone".to_string()
        }
        "apex" | "apex legends" => "apex_legends".to_string(),
        "r6" | "rainbow six siege" | "rainbow six" => "rainbow_six_siege".to_string(),
        "the finals" | "thefinals" => "the_finals".to_string(),
        "arc raiders" | "arcraiders" => "arc_raiders".to_string(),
        "marvel rivals" | "marvelrivals" => "marvel_rivals".to_string(),
        "ea sports fc 26" | "ea fc 26" | "fifa 26" => "fc26".to_string(),
        "ea sports fc 27" | "ea fc 27" | "fifa 27" => "fc27".to_string(),
        "efootball 2026" | "efootball 2027" | "pes" => "efootball".to_string(),
        "battlefield 2042"
        | "battlefield 6"
        | "battlefield 4"
        | "battlefield 3"
        | "bf2042"
        | "bf6"
        | "bfv"
        | "bf1"
        | "bf4"
        | "bf3"
        | "bfh"
        | "battlefield v"
        | "battlefield 1" => "battlefield".to_string(),
        "elden ring" => "elden_ring".to_string(),
        "cyberpunk 2077" | "cyberpunk" => "cyberpunk_2077".to_string(),
        "the witcher 3" | "witcher 3" => "witcher_3".to_string(),
        "grand theft auto v" | "gta 5" | "gta v" | "gtav" | "gta5" => "gta_v".to_string(),
        "red dead redemption 2" => "rdr2".to_string(),
        "baldur's gate 3" | "baldurs gate 3" | "bg3" => "baldurs_gate_3".to_string(),
        "black myth: wukong" | "black myth wukong" | "wukong" => "black_myth_wukong".to_string(),
        "forza horizon 5" | "forza horizon" | "forza" => "forza_horizon_5".to_string(),
        "escape from tarkov" | "tarkov" => "escape_from_tarkov".to_string(),
        "diablo 4" | "diablo iv" => "diablo_iv".to_string(),
        "path of exile" | "poe" => "path_of_exile".to_string(),
        other => other.replace(' ', "_"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GameCategory {
    TacticalShooter,
    Shooter,
    Sports,
    Moba,
    Extraction,
    Rpg,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatEvalFormula {
    CountEvents,
    SumField(&'static str),
    MaxField(&'static str),
    RatePerMinute(&'static str),
    RatioPercent {
        numerator_kind: &'static str,
        denominator_kind: &'static str,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatSchema {
    pub id: &'static str,
    pub label: &'static str,
    pub formula: StatEvalFormula,
    pub event_kinds: &'static [&'static str],
    pub highlight_kinds: &'static [crate::clips::CanonicalHighlightKind],
    pub unit_suffix: &'static str,
}

pub fn stat_schemas_for_genre(genre: GameGenreTemplate) -> Vec<StatSchema> {
    use crate::clips::CanonicalHighlightKind;
    match genre {
        GameGenreTemplate::Shooter => vec![
            StatSchema {
                id: "kills",
                label: "Kills",
                formula: StatEvalFormula::SumField("kills"),
                event_kinds: &["player.kill", "kill", "player.headshot", "headshot"],
                highlight_kinds: &[
                    CanonicalHighlightKind::Kill,
                    CanonicalHighlightKind::Multikill,
                    CanonicalHighlightKind::Ace,
                ],
                unit_suffix: "",
            },
            StatSchema {
                id: "aces",
                label: "Aces",
                formula: StatEvalFormula::CountEvents,
                event_kinds: &["player.ace", "ace"],
                highlight_kinds: &[CanonicalHighlightKind::Ace],
                unit_suffix: "",
            },
            StatSchema {
                id: "clutches",
                label: "Clutches",
                formula: StatEvalFormula::CountEvents,
                event_kinds: &["player.clutch", "clutch", "player.round_multikill_win"],
                highlight_kinds: &[CanonicalHighlightKind::Clutch],
                unit_suffix: "",
            },
            StatSchema {
                id: "multikills",
                label: "Multikills",
                formula: StatEvalFormula::CountEvents,
                event_kinds: &["player.multikill", "multikill"],
                highlight_kinds: &[CanonicalHighlightKind::Multikill],
                unit_suffix: "",
            },
            StatSchema {
                id: "peak_clip_kills",
                label: "Best Clip Kills",
                formula: StatEvalFormula::MaxField("kills"),
                event_kinds: &["player.kill", "kill", "player.ace", "ace"],
                highlight_kinds: &[],
                unit_suffix: "",
            },
            StatSchema {
                id: "kills_per_min",
                label: "Kills / Min",
                formula: StatEvalFormula::RatePerMinute("kills"),
                event_kinds: &["player.kill", "kill"],
                highlight_kinds: &[],
                unit_suffix: "/m",
            },
            StatSchema {
                id: "headshot_ratio",
                label: "HS Ratio",
                formula: StatEvalFormula::RatioPercent {
                    numerator_kind: "player.headshot",
                    denominator_kind: "player.kill",
                },
                event_kinds: &["player.headshot", "headshot"],
                highlight_kinds: &[],
                unit_suffix: "%",
            },
        ],
        GameGenreTemplate::Sports => vec![
            StatSchema {
                id: "goals",
                label: "Goals",
                formula: StatEvalFormula::CountEvents,
                event_kinds: &["sport.goal", "goal", "goal_scored", "statfeed.goal"],
                highlight_kinds: &[CanonicalHighlightKind::Goal],
                unit_suffix: "",
            },
            StatSchema {
                id: "hat_tricks",
                label: "Hat Tricks",
                formula: StatEvalFormula::CountEvents,
                event_kinds: &["sport.hat_trick", "statfeed.hat_trick", "hat_trick"],
                highlight_kinds: &[CanonicalHighlightKind::HatTrick],
                unit_suffix: "",
            },
            StatSchema {
                id: "saves",
                label: "Epic Saves",
                formula: StatEvalFormula::CountEvents,
                event_kinds: &["sport.epic_save", "statfeed.epic_save", "statfeed.save", "save"],
                highlight_kinds: &[CanonicalHighlightKind::Save],
                unit_suffix: "",
            },
            StatSchema {
                id: "clutches",
                label: "Overtime Winners",
                formula: StatEvalFormula::CountEvents,
                event_kinds: &["player.clutch", "clutch"],
                highlight_kinds: &[CanonicalHighlightKind::Clutch],
                unit_suffix: "",
            },
        ],
        GameGenreTemplate::Moba => vec![
            StatSchema {
                id: "takedowns",
                label: "Champion Kills",
                formula: StatEvalFormula::SumField("kills"),
                event_kinds: &["player.kill", "champion_kill", "kill"],
                highlight_kinds: &[
                    CanonicalHighlightKind::Kill,
                    CanonicalHighlightKind::Multikill,
                    CanonicalHighlightKind::Ace,
                ],
                unit_suffix: "",
            },
            StatSchema {
                id: "pentakills",
                label: "Pentakills / Rampages",
                formula: StatEvalFormula::CountEvents,
                event_kinds: &["player.ace", "ace", "pentakill", "rampage"],
                highlight_kinds: &[CanonicalHighlightKind::Ace],
                unit_suffix: "",
            },
            StatSchema {
                id: "multikills",
                label: "Multikills",
                formula: StatEvalFormula::CountEvents,
                event_kinds: &["player.multikill", "multikill"],
                highlight_kinds: &[CanonicalHighlightKind::Multikill],
                unit_suffix: "",
            },
            StatSchema {
                id: "objectives",
                label: "Major Objectives",
                formula: StatEvalFormula::CountEvents,
                event_kinds: &[
                    "objective.secured",
                    "dragon_kill",
                    "baron_kill",
                    "herald_kill",
                ],
                highlight_kinds: &[],
                unit_suffix: "",
            },
        ],
        GameGenreTemplate::Extraction => vec![
            StatSchema {
                id: "eliminations",
                label: "Eliminations",
                formula: StatEvalFormula::SumField("kills"),
                event_kinds: &["player.kill", "kill", "player.knockdown"],
                highlight_kinds: &[
                    CanonicalHighlightKind::Kill,
                    CanonicalHighlightKind::Multikill,
                    CanonicalHighlightKind::Ace,
                ],
                unit_suffix: "",
            },
            StatSchema {
                id: "squad_wipes",
                label: "Squad Wipes",
                formula: StatEvalFormula::CountEvents,
                event_kinds: &["player.clutch", "clutch", "player.ace", "ace"],
                highlight_kinds: &[CanonicalHighlightKind::Clutch, CanonicalHighlightKind::Ace],
                unit_suffix: "",
            },
            StatSchema {
                id: "objectives",
                label: "Safe Extractions & Bosses",
                formula: StatEvalFormula::CountEvents,
                event_kinds: &["objective.secured"],
                highlight_kinds: &[],
                unit_suffix: "",
            },
            StatSchema {
                id: "best_raid_kills",
                label: "Best Raid Eliminations",
                formula: StatEvalFormula::MaxField("kills"),
                event_kinds: &["player.kill", "kill"],
                highlight_kinds: &[],
                unit_suffix: "",
            },
        ],
        GameGenreTemplate::Rpg => vec![
            StatSchema {
                id: "kills",
                label: "Eliminations",
                formula: StatEvalFormula::SumField("kills"),
                event_kinds: &["player.kill", "kill", "boss.defeated"],
                highlight_kinds: &[
                    CanonicalHighlightKind::Kill,
                    CanonicalHighlightKind::Multikill,
                    CanonicalHighlightKind::Ace,
                ],
                unit_suffix: "",
            },
            StatSchema {
                id: "objectives",
                label: "Bosses & Quests",
                formula: StatEvalFormula::CountEvents,
                event_kinds: &["objective.secured", "boss.defeated", "quest.completed", "player.ace"],
                highlight_kinds: &[CanonicalHighlightKind::Ace],
                unit_suffix: "",
            },
            StatSchema {
                id: "clutches",
                label: "Triumphs & Clutches",
                formula: StatEvalFormula::CountEvents,
                event_kinds: &["player.clutch", "clutch", "player.mvp"],
                highlight_kinds: &[CanonicalHighlightKind::Clutch],
                unit_suffix: "",
            },
            StatSchema {
                id: "multikills",
                label: "Combo Streaks",
                formula: StatEvalFormula::CountEvents,
                event_kinds: &["player.multikill", "multikill"],
                highlight_kinds: &[CanonicalHighlightKind::Multikill],
                unit_suffix: "",
            },
            StatSchema {
                id: "peak_clip_kills",
                label: "Peak Encounter Elims",
                formula: StatEvalFormula::MaxField("kills"),
                event_kinds: &["player.kill", "kill"],
                highlight_kinds: &[],
                unit_suffix: "",
            },
        ],
    }
}

pub fn stat_schemas_for_game(game: &str) -> Vec<StatSchema> {
    stat_schemas_for_genre(genre_template_for_game(game))
}

pub fn stat_descriptors_for_genre(genre: GameGenreTemplate) -> Vec<StatDescriptor> {
    stat_schemas_for_genre(genre)
        .into_iter()
        .map(|s| {
            let (aggregation, denominator_event_kinds) = match s.formula {
                StatEvalFormula::CountEvents => (StatAggregationKind::Count, Vec::new()),
                StatEvalFormula::SumField(_) => (StatAggregationKind::Sum, Vec::new()),
                StatEvalFormula::MaxField(_) => (StatAggregationKind::Max, Vec::new()),
                StatEvalFormula::RatePerMinute(_) => (StatAggregationKind::PerMinute, Vec::new()),
                StatEvalFormula::RatioPercent { denominator_kind, .. } => (
                    StatAggregationKind::Ratio,
                    vec![denominator_kind.to_string()],
                ),
            };
            StatDescriptor {
                id: s.id.to_string(),
                label: s.label.to_string(),
                source_event_kinds: s.event_kinds.iter().map(|k| (*k).to_string()).collect(),
                aggregation,
                denominator_event_kinds,
            }
        })
        .collect()
}

pub fn stat_descriptors_for_game(game: &str) -> Vec<StatDescriptor> {
    stat_descriptors_for_genre(genre_template_for_game(game))
}

#[derive(Clone, Copy, Debug)]
pub struct GameDescriptor {
    pub id: &'static str,
    pub display_name: &'static str,
    pub executables: &'static [&'static str],
    pub automation_tier: AutomationTier,
    pub log_combat_available: bool,
}

pub const GAME_DESCRIPTORS: &[GameDescriptor] = &[
    GameDescriptor { id: "cs2", display_name: "Counter-Strike 2", executables: &["cs2.exe"], automation_tier: AutomationTier::Official, log_combat_available: true },
    GameDescriptor { id: "dota2", display_name: "Dota 2", executables: &["dota2.exe"], automation_tier: AutomationTier::Official, log_combat_available: true },
    GameDescriptor { id: "lol", display_name: "League of Legends", executables: &["league of legends.exe"], automation_tier: AutomationTier::Official, log_combat_available: true },
    GameDescriptor { id: "apex_legends", display_name: "Apex Legends", executables: &["r5apex.exe", "r5apex_dx12.exe"], automation_tier: AutomationTier::HybridHud, log_combat_available: true },
    GameDescriptor { id: "rocket_league", display_name: "Rocket League", executables: &["rocketleague.exe"], automation_tier: AutomationTier::HybridHud, log_combat_available: true },
    GameDescriptor { id: "valorant", display_name: "VALORANT", executables: &["valorant-win64-shipping.exe", "valorant.exe"], automation_tier: AutomationTier::HybridHud, log_combat_available: true },
    GameDescriptor { id: "rainbow_six_siege", display_name: "Rainbow Six Siege", executables: R6_EXECUTABLES, automation_tier: AutomationTier::HybridHud, log_combat_available: true },
    GameDescriptor { id: "fc26", display_name: "EA SPORTS FC 26", executables: FC26_EXECUTABLES, automation_tier: AutomationTier::HybridHud, log_combat_available: true },
    GameDescriptor { id: "fc27", display_name: "EA SPORTS FC 27", executables: FC27_EXECUTABLES, automation_tier: AutomationTier::HybridHud, log_combat_available: true },
    GameDescriptor { id: "efootball", display_name: "eFootball", executables: EFOOTBALL_EXECUTABLES, automation_tier: AutomationTier::HybridHud, log_combat_available: true },
    GameDescriptor { id: "battlefield", display_name: "Battlefield", executables: BATTLEFIELD_EXECUTABLES, automation_tier: AutomationTier::VisualHud, log_combat_available: false },
    GameDescriptor { id: "warzone", display_name: "Call of Duty", executables: COD_EXECUTABLES, automation_tier: AutomationTier::HybridHud, log_combat_available: true },
    GameDescriptor { id: "fortnite", display_name: "Fortnite", executables: &["fortniteclient-win64-shipping.exe", "fortniteclient-win64-shipping_eac.exe", "fortniteclient-win64-shipping_be.exe"], automation_tier: AutomationTier::HybridHud, log_combat_available: true },
    GameDescriptor { id: "overwatch2", display_name: "Overwatch 2", executables: &["overwatch.exe"], automation_tier: AutomationTier::HybridHud, log_combat_available: true },
    GameDescriptor { id: "the_finals", display_name: "THE FINALS", executables: &["discovery.exe", "discovery-d.exe", "discovery-win64-shipping.exe", "thefinals.exe"], automation_tier: AutomationTier::HybridHud, log_combat_available: true },
    GameDescriptor { id: "arc_raiders", display_name: "ARC Raiders", executables: &["pioneergame.exe", "pioneergame-win64-shipping.exe", "arcraiders.exe", "arcraiders-win64-shipping.exe"], automation_tier: AutomationTier::HybridHud, log_combat_available: true },
    GameDescriptor { id: "marvel_rivals", display_name: "Marvel Rivals", executables: &["marvel-win64-shipping.exe", "marvel.exe", "marvelrivals.exe"], automation_tier: AutomationTier::HybridHud, log_combat_available: true },
    GameDescriptor { id: "elden_ring", display_name: "Elden Ring", executables: &["eldenring.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "cyberpunk_2077", display_name: "Cyberpunk 2077", executables: &["cyberpunk2077.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "witcher_3", display_name: "The Witcher 3", executables: &["witcher3.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "gta_v", display_name: "Grand Theft Auto V", executables: &["gta5.exe", "gta5_enhanced.exe", "fivem.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "rdr2", display_name: "Red Dead Redemption 2", executables: &["rdr2.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "baldurs_gate_3", display_name: "Baldur's Gate 3", executables: &["bg3.exe", "bg3_dx11.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "dark_souls", display_name: "Dark Souls", executables: &["darksoulsiii.exe", "darksoulsremastered.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "sekiro", display_name: "Sekiro", executables: &["sekiro.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "black_myth_wukong", display_name: "Black Myth: Wukong", executables: &["b1-win64-shipping.exe", "b1.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "monster_hunter", display_name: "Monster Hunter", executables: &["monsterhunterworld.exe", "monsterhunterrise.exe", "monsterhunterwilds.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "diablo_iv", display_name: "Diablo IV", executables: &["diablo iv.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "path_of_exile", display_name: "Path of Exile", executables: &["pathofexile.exe", "pathofexilesteam.exe", "pathofexile_x64.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "genshin_impact", display_name: "Genshin Impact", executables: &["genshinimpact.exe", "yuanshen.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "skyrim", display_name: "Skyrim", executables: &["skyrimse.exe", "tesv.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "fallout", display_name: "Fallout", executables: &["fallout4.exe", "fallout76.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "minecraft", display_name: "Minecraft", executables: &["minecraft.windows.exe", "lunarclient.exe", "badlionclient.exe", "feather.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "palworld", display_name: "Palworld", executables: &["palworld-win64-shipping.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "valheim", display_name: "Valheim", executables: &["valheim.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "terraria", display_name: "Terraria", executables: &["terraria.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "helldivers_2", display_name: "Helldivers 2", executables: &["helldivers2.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "ark", display_name: "ARK", executables: &["shootergame.exe", "arkascended.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "roblox", display_name: "Roblox", executables: &["robloxplayerbeta.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "assassin_s_creed", display_name: "Assassin's Creed", executables: &["acvalhalla.exe", "acmirage.exe", "acshadows.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "god_of_war", display_name: "God of War", executables: &["gow.exe", "gowr.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "hogwarts_legacy", display_name: "Hogwarts Legacy", executables: &["hogwartslegacy.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "pubg", display_name: "PUBG", executables: &["tslgame.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "rust", display_name: "Rust", executables: &["rustclient.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "escape_from_tarkov", display_name: "Escape from Tarkov", executables: &["escapefromtarkov.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "hunt_showdown", display_name: "Hunt: Showdown", executables: &["huntgame.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "dayz", display_name: "DayZ", executables: &["dayz_x64.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "smite", display_name: "SMITE", executables: &["smite.exe", "hemingway-win64-shipping.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "deadlock", display_name: "Deadlock", executables: &["project8.exe", "deadlock.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "heroes_of_the_storm", display_name: "Heroes of the Storm", executables: &["heroesofthestorm_x64.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "nba2k", display_name: "NBA 2K", executables: &["nba2k25.exe", "nba2k24.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "forza_horizon_5", display_name: "Forza Horizon 5", executables: &["forzahorizon5.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "f1", display_name: "F1", executables: &["f1_24.exe", "f1_25.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "need_for_speed", display_name: "Need for Speed", executables: &["needforspeedunbound.exe", "needforspeedheat.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
    GameDescriptor { id: "assetto_corsa", display_name: "Assetto Corsa", executables: &["acs.exe", "ac2-win64-shipping.exe"], automation_tier: AutomationTier::ManualOnly, log_combat_available: false },
];

pub fn all_known_game_executables() -> Vec<&'static str> {
    let mut out = Vec::new();
    for desc in GAME_DESCRIPTORS {
        out.extend_from_slice(desc.executables);
    }
    out
}

pub fn descriptor_for_game(game: &str) -> Option<&'static GameDescriptor> {
    let key = canonical_game_key(game);
    GAME_DESCRIPTORS.iter().find(|d| {
        d.id == key || d.display_name.eq_ignore_ascii_case(game.trim())
    })
}

pub fn is_log_combat_available(game: &str) -> bool {
    descriptor_for_game(game)
        .map(|d| d.log_combat_available)
        .unwrap_or(false)
}

pub fn is_launcher_or_helper_executable(exe_name: &str) -> bool {
    let low = exe_name.trim().to_ascii_lowercase();
    let stem = low.strip_suffix(".exe").unwrap_or(&low);
    matches!(
        stem,
        "valorant"
            | "riotclientservices"
            | "riotclientux"
            | "riotclientuxrender"
            | "leagueclient"
            | "leagueclientux"
            | "leagueclientuxrender"
            | "fortnitelauncher"
            | "epicgameslauncher"
            | "eadesktop"
            | "origin"
            | "steam"
            | "steamwebhelper"
            | "battlenet"
            | "ubisoftconnect"
            | "upc"
    ) || [
        "launcher",
        "bootstrap",
        "updater",
        "patcher",
        "crash",
        "webhelper",
        "cef",
        "helper",
        "easyanticheat",
        "battleye",
        "vanguard",
        "vgtray",
        "riotclient",
    ]
    .iter()
    .any(|kw| stem.contains(kw))
}

pub fn is_shipping_game_executable(exe_name: &str) -> bool {
    let low = exe_name.trim().to_ascii_lowercase();
    low.contains("win64-shipping")
        || low.contains("win32-shipping")
        || low.contains("-shipping")
}

#[cfg(test)]
mod capability_tests {
    use super::*;

    #[test]
    fn test_valorant_log_combat_enabled() {
        assert!(is_log_combat_available("valorant"));
        assert!(is_log_combat_available("VALORANT"));
        assert!(is_log_combat_available("cs2"));
        assert!(is_log_combat_available("apex_legends"));
        let val_desc = descriptor_for_game("valorant").expect("valorant descriptor");
        assert!(val_desc.log_combat_available);
    }

    #[test]
    fn test_hud_default_matches_recorder_config_and_descriptors_expanded() {
        let missing = std::env::temp_dir().join("clotch_nonexistent_hud_cfg.toml");
        assert_eq!(
            load_experimental_hud_pixel_flag_from(&missing),
            crate::recorder::config::RecorderConfig::default().auto_clip_visual_detection
        );
        assert!(descriptor_for_game("Elden Ring").is_some());
        assert!(descriptor_for_game("Cyberpunk 2077").is_some());
        assert_eq!(COD_EXECUTABLES, COD_EXTRA_EXECUTABLES);
        let bf = descriptor_for_game("battlefield").expect("battlefield descriptor");
        assert_eq!(bf.automation_tier, AutomationTier::VisualHud);
        assert!(!bf.log_combat_available);
        assert!(is_launcher_or_helper_executable("valorant.exe"));
        assert!(is_launcher_or_helper_executable("LeagueClient.exe"));
        assert!(!is_launcher_or_helper_executable("VALORANT-Win64-Shipping.exe"));
        assert!(is_shipping_game_executable("VALORANT-Win64-Shipping.exe"));
        assert!(!is_shipping_game_executable("LeagueClient.exe"));
    }

    #[test]
    fn test_highlight_policy_table_covers_all_descriptors() {
        for desc in GAME_DESCRIPTORS {
            let p = highlight_policy_for_game(desc.id);
            assert!(p.pre_roll_ms > 0);
            assert!(p.post_roll_ms > 0);
            assert!(p.chain_gap_ms > 0);
            assert!(p.max_chain_ms >= p.pre_roll_ms + p.post_roll_ms);
            assert!(p.settle_delay_ms > 0);
            assert!(p.multikill_min >= 2);
            assert!(p.hud_confirm_ticks >= 2);
        }
        assert!(highlight_policy_for_game("cs2").clutch_supported);
        assert_eq!(highlight_policy_for_game("rainbow_six_siege").clutch_min_kills, 2);
        assert!(!highlight_policy_for_game("fortnite").clutch_supported);
    }
}
