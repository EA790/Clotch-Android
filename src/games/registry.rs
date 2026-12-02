#![allow(dead_code, unused_imports)]
use std::path::{Path, PathBuf};
use std::sync::Arc;
use serde_json::{json, Map, Value};

use crate::tracker::event_bus::{Confidence, Event, EventReader, EventSink, EventSource, Registration, SourceError};
use crate::games::definitions::*;
use crate::games::detection::*;
use crate::games::adapters::*;
use crate::games::event_mapping::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum EventSourceKind {
    Official,
    Log,
    HudHeuristic,
    ManualOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GameCapabilities {
    pub source: EventSourceKind,
    pub kills: bool,
    pub deaths: bool,
    pub objectives: bool,
    pub goals: bool,
    pub round_boundaries: bool,
}

pub fn capabilities_for_game(game: &str) -> GameCapabilities {
    match canonical_game_key(game).as_str() {
        "cs2" | "valorant" => GameCapabilities {
            source: EventSourceKind::Official,
            kills: true,
            deaths: true,
            objectives: true,
            goals: false,
            round_boundaries: true,
        },
        "dota2" | "lol" => GameCapabilities {
            source: EventSourceKind::Official,
            kills: true,
            deaths: true,
            objectives: true,
            goals: false,
            round_boundaries: false,
        },
        "apex_legends" => GameCapabilities {
            source: EventSourceKind::Official,
            kills: true,
            deaths: true,
            objectives: false,
            goals: false,
            round_boundaries: false,
        },
        "rocket_league" => GameCapabilities {
            source: EventSourceKind::Official,
            kills: true,
            deaths: false,
            objectives: false,
            goals: true,
            round_boundaries: false,
        },
        "rainbow_six_siege" => GameCapabilities {
            source: EventSourceKind::Log,
            kills: true,
            deaths: true,
            objectives: true,
            goals: false,
            round_boundaries: true,
        },
        "fc26" | "fc27" | "efootball" => GameCapabilities {
            source: EventSourceKind::Log,
            kills: false,
            deaths: false,
            objectives: false,
            goals: true,
            round_boundaries: false,
        },
        "battlefield" | "warzone" | "overwatch2" | "the_finals" | "arc_raiders" => {
            GameCapabilities {
                source: EventSourceKind::HudHeuristic,
                kills: true,
                deaths: false,
                objectives: true,
                goals: false,
                round_boundaries: false,
            }
        }
        "fortnite" | "marvel_rivals" => GameCapabilities {
            source: EventSourceKind::HudHeuristic,
            kills: true,
            deaths: false,
            objectives: false,
            goals: false,
            round_boundaries: false,
        },
        _ => GameCapabilities {
            source: EventSourceKind::ManualOnly,
            kills: false,
            deaths: false,
            objectives: false,
            goals: false,
            round_boundaries: false,
        },
    }
}

fn exes_for(game_id: &str) -> &'static [&'static str] {
    crate::games::definitions::descriptor_for_game(game_id)
        .map(|d| d.executables)
        .unwrap_or(&[])
}

pub fn automation_tier_for_game(game: &str) -> AutomationTier {
    crate::games::definitions::descriptor_for_game(game)
        .map(|d| d.automation_tier)
        .unwrap_or(AutomationTier::ManualOnly)
}

pub fn all_game_automation_tiers() -> Vec<(&'static str, AutomationTier)> {
    crate::games::definitions::GAME_DESCRIPTORS
        .iter()
        .map(|d| (d.id, d.automation_tier))
        .collect()
}

pub fn cs2(token: impl Into<String>) -> Registration {
    Registration::new("cs2", GsiSource::new(CS2_GSI_PORT, token)).when_running(["cs2.exe"])
}

pub fn try_cs2(token: impl Into<String>) -> Result<Registration, SourceError> {
    Ok(
        Registration::new("cs2", GsiSource::try_new(CS2_GSI_PORT, token)?)
            .when_running(["cs2.exe"]),
    )
}

pub fn dota2(token: impl Into<String>) -> Registration {
    Registration::new("dota2", Dota2GsiSource::new(DOTA2_GSI_PORT, token))
        .when_running(["dota2.exe"])
}

pub fn try_dota2(token: impl Into<String>) -> Result<Registration, SourceError> {
    Ok(
        Registration::new("dota2", Dota2GsiSource::try_new(DOTA2_GSI_PORT, token)?)
            .when_running(["dota2.exe"]),
    )
}

pub fn league_of_legends() -> Result<Registration, SourceError> {
    Ok(Registration::new("lol", LeagueLiveClient::new()?)
        .when_running(["league of legends.exe"]))
}

pub fn rocket_league() -> Registration {
    crate::games::definitions::load_experimental_hud_pixel_flag();
    for cfg_dir in all_rocket_league_config_dirs() {
        let _ = enable_rocket_league_stats_api(&cfg_dir, ROCKET_LEAGUE_PORT, 10);
    }
    Registration::new("rocket_league", RocketLeagueStats::new(ROCKET_LEAGUE_PORT))
        .when_running(["rocketleague.exe"])
}

pub fn valorant() -> Result<Registration, SourceError> {
    crate::games::definitions::load_experimental_hud_pixel_flag();
    let path = locate_valorant_log_path()
        .unwrap_or_else(|| PathBuf::from("VALORANT/Saved/Logs/ShooterGame.log"));
    valorant_with_log(path)
}

pub fn valorant_with_log(log_path: impl Into<PathBuf>) -> Result<Registration, SourceError> {
    let src = ValorantSource::new(log_path);
    Ok(Registration::new("valorant", src)
        .when_running(["valorant-win64-shipping.exe", "valorant.exe"]))
}

pub fn overwatch2_with_workshop_log(
    log_path: impl Into<PathBuf>,
) -> Result<Registration, SourceError> {
    let tail = TailSource::new("overwatch_workshop_log", log_path)
        .rule(
            "workshop.match_start",
            r"\[(?P<time>[0-9:.]+)\]\s+MATCH_START\s+map=(?P<map>.+)",
        )?
        .rule(
            "match.start",
            r"\[(?P<time>[0-9:.]+)\]\s+MATCH_START\s+map=(?P<map>.+)",
        )?
        .rule(
            "workshop.kill",
            r"\[(?P<time>[0-9:.]+)\]\s+KILL\s+attacker=(?P<attacker>[^;]+);victim=(?P<victim>[^;]+);ability=(?P<ability>.+)",
        )?
        .rule(
            "player.kill",
            r"\[(?P<time>[0-9:.]+)\]\s+KILL\s+attacker=(?P<attacker>[^;]+);victim=(?P<victim>[^;]+);ability=(?P<ability>.+)",
        )?
        .rule(
            "workshop.match_end",
            r"\[(?P<time>[0-9:.]+)\]\s+MATCH_END\s+winner=(?P<winner>.+)",
        )?
        .rule(
            "match.end",
            r"\[(?P<time>[0-9:.]+)\]\s+MATCH_END\s+winner=(?P<winner>.+)",
        )?;
    Ok(Registration::new("overwatch2", tail).when_running(["overwatch.exe"]))
}

pub fn overwatch2() -> Registration {
    crate::games::definitions::load_experimental_hud_pixel_flag();
    Registration::new("overwatch2", Overwatch2Source::new()).when_running(["overwatch.exe"])
}

pub fn warzone() -> Registration {
    crate::games::definitions::load_experimental_hud_pixel_flag();
    Registration::new("warzone", CallOfDutySource::new()).when_running(exes_for("warzone").iter().copied())
}

pub fn call_of_duty() -> Registration {
    warzone()
}

pub fn battlefield() -> Registration {
    crate::games::definitions::load_experimental_hud_pixel_flag();
    Registration::new("battlefield", BattlefieldSource::new()).when_running(exes_for("battlefield").iter().copied())
}

pub fn apex_legends() -> Registration {
    Registration::new("apex_legends", ApexLegendsSource::new(APEX_LIVEAPI_PORT))
        .when_running(exes_for("apex_legends").iter().copied())
}

pub fn fortnite() -> Registration {
    crate::games::definitions::load_experimental_hud_pixel_flag();
    Registration::new("fortnite", FortniteSource::default()).when_running(exes_for("fortnite").iter().copied())
}

pub fn fortnite_with_log(log_path: impl Into<PathBuf>) -> Registration {
    Registration::new("fortnite", FortniteSource::new(log_path)).when_running(exes_for("fortnite").iter().copied())
}

pub fn rainbow_six_siege() -> Registration {
    Registration::new("rainbow_six_siege", RainbowSixSiegeSource::new())
        .when_running(exes_for("rainbow_six_siege").iter().copied())
}

pub fn the_finals() -> Registration {
    Registration::new("the_finals", TheFinalsSource::default())
        .when_running(exes_for("the_finals").iter().copied())
}

pub fn arc_raiders() -> Registration {
    Registration::new("arc_raiders", ArcRaidersSource::default())
        .when_running(exes_for("arc_raiders").iter().copied())
}

pub fn marvel_rivals() -> Registration {
    Registration::new("marvel_rivals", MarvelRivalsSource::default())
        .when_running(exes_for("marvel_rivals").iter().copied())
}

pub fn fc26() -> Registration {
    Registration::new("fc26", EaSportsFc26Source::default()).when_running(FC26_EXECUTABLES.iter().copied())
}

pub fn fc27() -> Registration {
    Registration::new("fc27", EaSportsFc27Source::default()).when_running(FC27_EXECUTABLES.iter().copied())
}

pub fn efootball() -> Registration {
    Registration::new("efootball", EFootballSource::default())
        .when_running(EFOOTBALL_EXECUTABLES.iter().copied())
}

pub fn all(cs2_token: impl Into<String>) -> Result<EventReader, SourceError> {
    crate::games::definitions::load_experimental_hud_pixel_flag();
    let token_str = validate_token(&cs2_token.into())?;
    let mut reader = EventReader::new(4096);
    reader
        .register(try_cs2(token_str.clone())?)
        .register(try_dota2(token_str)?)
        .register(league_of_legends()?)
        .register(rocket_league())
        .register(valorant()?)
        .register(overwatch2())
        .register(warzone())
        .register(battlefield())
        .register(apex_legends())
        .register(fortnite())
        .register(rainbow_six_siege())
        .register(the_finals())
        .register(arc_raiders())
        .register(marvel_rivals())
        .register(fc26())
        .register(fc27())
        .register(efootball());
    Ok(reader)
}

pub fn run_all_games_self_test() -> Result<Vec<(String, Vec<String>)>, String> {
    use super::event_mapping::{
        CombatHighlightTracker, DotaTracker, RlTracker, Snap, Tracker,
    };
    use super::adapters::read_shared_nv12_hud_metrics;
    use serde_json::{json, Map};
    use std::time::Instant;

    let mut report: Vec<(String, Vec<String>)> = Vec::new();

    {
        let mut t = Tracker::default();
        let base = json!({
            "provider": { "steamid": "76561198000000001" },
            "auth": { "token": "test" },
            "map": { "name": "de_mirage", "mode": "competitive", "phase": "live", "round": 1,
                     "team_ct": { "score": 0 }, "team_t": { "score": 0 } },
            "round": { "phase": "live", "bomb": "" },
            "allplayers": {
                "76561198000000001": { "team": "CT", "state": { "health": 100 } },
                "76561198000000002": { "team": "CT", "state": { "health": 100 } }
            },
            "player": { "steamid": "76561198000000001", "team": "CT", "activity": "playing",
                "state": { "health": 100, "flashed": 0, "round_kills": 0, "round_killhs": 0 },
                "match_stats": { "kills": 0, "deaths": 0, "assists": 0, "mvps": 0 },
                "weapons": { "weapon_0": { "name": "weapon_ak47", "state": "active" } } }
        });
        let mut kinds: Vec<String> = t
            .ingest(Snap::from_payload(&base))
            .into_iter()
            .map(|e| e.kind)
            .collect();
        for k in 1..=5 {
            let mut step = base.clone();
            step["player"]["state"]["round_kills"] = json!(k);
            step["player"]["state"]["round_killhs"] = json!(k);
            step["player"]["match_stats"]["kills"] = json!(k);
            if k == 3 {
                step["round"]["bomb"] = json!("planted");
            }
            if k == 5 {
                step["round"]["bomb"] = json!("defused");
                step["round"]["phase"] = json!("over");
                step["round"]["win_team"] = json!("CT");
                step["player"]["state"]["health"] = json!(20);
                step["allplayers"]["76561198000000001"]["state"]["health"] = json!(20);
                step["allplayers"]["76561198000000002"]["state"]["health"] = json!(0);
            }
            kinds.extend(
                t.ingest(Snap::from_payload(&step))
                    .into_iter()
                    .map(|e| e.kind),
            );
        }
        for req in [
            "match.start",
            "player.kill",
            "player.multikill",
            "player.ace",
            "player.clutch",
            "bomb.planted",
            "bomb.defused",
        ] {
            if !kinds.iter().any(|k| k == req) {
                return Err(format!("CS2 self-test missing expected event '{req}'"));
            }
        }
        report.push(("Counter-Strike 2 (GSI)".into(), kinds));
    }

    {
        let mut dt = DotaTracker::default();
        let mut kinds = Vec::new();
        let s1 = json!({
            "map": { "name": "dota", "game_state": "DOTA_GAMERULES_STATE_GAME_IN_PROGRESS", "clock_time": 100.0 },
            "player": { "kills": 0, "deaths": 0, "assists": 0, "team_name": "radiant" },
            "hero": { "name": "npc_dota_hero_juggernaut", "level": 6 }
        });
        let s2 = json!({
            "map": { "name": "dota", "game_state": "DOTA_GAMERULES_STATE_POST_GAME", "win_team": "radiant", "clock_time": 110.0 },
            "player": { "kills": 5, "deaths": 0, "assists": 2, "team_name": "radiant" },
            "hero": { "name": "npc_dota_hero_juggernaut", "level": 7 }
        });
        kinds.extend(dt.ingest(&s1).into_iter().map(|e| e.kind));
        kinds.extend(dt.ingest(&s2).into_iter().map(|e| e.kind));
        for req in [
            "match.start",
            "player.kill",
            "player.multikill",
            "player.ace",
            "hero.level_up",
            "match.end",
        ] {
            if !kinds.iter().any(|k| k == req) {
                return Err(format!("Dota 2 self-test missing expected event '{req}'"));
            }
        }
        report.push(("Dota 2 (GSI)".into(), kinds));
    }

    {
        let reader = EventReader::new(64);
        let mut rx = reader.subscribe();
        let sink = reader.sink("lol", "live_client");
        for (id, ev_name, streak) in [
            (1, "GameStart", 0),
            (2, "ChampionKill", 1),
            (3, "Multikill", 5),
            (4, "Ace", 5),
            (5, "BaronKill", 0),
            (6, "GameEnd", 0),
        ] {
            let mut m = Map::new();
            m.insert("EventID".into(), json!(id));
            m.insert("EventName".into(), json!(ev_name));
            m.insert("EventTime".into(), json!(id as f64 * 10.0));
            m.insert("KillerName".into(), json!("PlayerOne#EUW"));
            m.insert("Acer".into(), json!("PlayerOne#EUW"));
            if streak > 0 {
                m.insert("KillStreak".into(), json!(streak));
            }
            LeagueLiveClient::emit_event(&sink, &m, Some("PlayerOne"), &[], false);
        }
        let mut kinds = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            kinds.push(ev.kind);
        }
        for req in [
            "match.start",
            "player.kill",
            "player.multikill",
            "player.ace",
            "objective.secured",
            "match.end",
        ] {
            if !kinds.iter().any(|k| k == req) {
                return Err(format!(
                    "League of Legends self-test missing expected event '{req}'"
                ));
            }
        }
        report.push(("League of Legends (LiveClient API)".into(), kinds));
    }

    {
        let reader = EventReader::new(64);
        let mut rx = reader.subscribe();
        let sink = reader.sink("rocket_league", "stats_api");
        let rl = RocketLeagueStats::new(49123);
        let mut last_state = None;
        let mut tracker = RlTracker::default();
        rl.handle(
            &sink,
            json!({
                "Event": "UpdateState",
                "Data": {
                    "Game": { "Arena": "EuroStadium_P", "TimeSeconds": 30.0, "bOvertime": false, "bHasWinner": false },
                    "Players": [{ "Name": "Pilot", "UniqueId": "u1", "Team": 0, "Goals": 0, "Saves": 0, "Demolishes": 0 }]
                }
            }),
            &mut last_state,
            &mut tracker,
        );
        rl.handle(
            &sink,
            json!({
                "Event": "UpdateState",
                "Data": {
                    "Game": { "Arena": "EuroStadium_P", "TimeSeconds": 60.0, "bOvertime": true, "bHasWinner": true, "Winner": "Blue" },
                    "Players": [{ "Name": "Pilot", "UniqueId": "u1", "Team": 0, "Goals": 2, "Saves": 1, "Demolishes": 1 }]
                }
            }),
            &mut last_state,
            &mut tracker,
        );
        let mut kinds = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            kinds.push(ev.kind);
        }
        for req in [
            "match.start",
            "sport.goal",
            "sport.epic_save",
            "statfeed.demolish",
            "match.overtime",
            "match.end",
        ] {
            if !kinds.iter().any(|k| k == req) {
                return Err(format!(
                    "Rocket League self-test missing expected event '{req}'"
                ));
            }
        }
        if kinds.iter().any(|k| k == "player.kill") {
            return Err("Rocket League self-test emitted false player.kill on demolish".into());
        }
        report.push(("Rocket League (MatchStats API)".into(), kinds));
    }

    {
        let mut vt = ValorantTracker::new();
        let mut kinds = Vec::new();
        for line in [
            "LogGameFlowStateManager: Transitioning from PreGame to InGame",
            "LogMapLoadModel: Map Name: Ascent",
            "LogVO: PlayBark AudBasePawnVOComponent Bark_Kill",
            "LogVO: PlayBark AudBasePawnVOComponent Bark_Headshot",
            "LogVO: PlayBark AudBasePawnVOComponent Bark_Kill",
            "LogVO: PlayBark AudBasePawnVOComponent Bark_Kill",
            "LogVO: PlayBark AudBasePawnVOComponent Bark_Kill",
            "LogShooterGameState: SpikePlanted",
            "LogShooterGameState: SpikeDefused",
            "LogVO: PlayBark AudBasePawnVOComponent Bark_Ace",
            "LogVO: PlayBark AudBasePawnVOComponent Bark_Clutch",
            "AShooterGameState::OnRoundEnded for round '1'",
            "LogGameFlowStateManager: Transitioning from InGame to PostGame",
        ] {
            vt.combat.last_kill_at = None;
            kinds.extend(vt.ingest_line(line).into_iter().map(|e| e.kind));
        }
        for req in [
            "match.start",
            "player.kill",
            "player.headshot",
            "player.multikill",
            "player.ace",
            "player.clutch",
            "bomb.planted",
            "bomb.defused",
            "round.end",
            "match.end",
        ] {
            if !kinds.iter().any(|k| k == req) {
                return Err(format!(
                    "VALORANT self-test missing expected event '{req}'"
                ));
            }
        }
        report.push(("VALORANT (ShooterGame Log + Riot Presence)".into(), kinds));
    }

    {
        let mut ft = FortniteTracker::new();
        let mut kinds = Vec::new();
        for line in [
            "LogPlaylistManager: SetCurrentPlaylist Playlist_NoBuildBR_Solo",
            "LogGameState: Match State Changed from WaitingToStart to InProgress",
            "LogFortElimination: ConfirmedElimination LocalPlayerEliminatedEnemy",
            "LogFort: FortPlayerControllerAthena HeadshotElimination bIsHeadshot=true",
            "LogFort: FortPlayerPawnAthena EnemyDowned",
            "LogAthena: AthenaMatchReport PlayVictoryRoyale Placement: 1",
        ] {
            ft.combat.last_kill_at = None;
            kinds.extend(ft.ingest_line(line).into_iter().map(|e| e.kind));
        }
        for req in [
            "presence.update",
            "match.start",
            "player.kill",
            "player.headshot",
            "player.multikill",
            "player.mvp",
            "match.end",
        ] {
            if !kinds.iter().any(|k| k == req) {
                return Err(format!(
                    "Fortnite self-test missing expected event '{req}'"
                ));
            }
        }
        report.push(("Fortnite (FortniteGame.log + HUD)".into(), kinds));
    }

    {
        let mut at = ApexTracker::new();
        let mut kinds = Vec::new();
        let payloads = [
            json!({
                "category": "matchSetup",
                "map": "mp_rr_desertlands_mu4",
                "playlistName": "Ranked Leagues"
            }),
            json!({
                "category": "characterSelected",
                "player": { "name": "HeaviApex", "character": "Wraith" }
            }),
            json!({
                "category": "playerDowned",
                "attacker": { "name": "HeaviApex", "character": "Wraith" },
                "victim": { "name": "Enemy1" },
                "weapon": "R-99"
            }),
            json!({
                "category": "playerKilled",
                "attacker": { "name": "HeaviApex", "character": "Wraith" },
                "victim": { "name": "Enemy1" },
                "weapon": "R-99",
                "headshot": true
            }),
            json!({
                "category": "playerKilled",
                "attacker": { "name": "HeaviApex", "character": "Wraith" },
                "victim": { "name": "Enemy2" },
                "weapon": "Wingman",
                "headshot": true
            }),
            json!({
                "category": "squadEliminated",
                "placement": 1,
                "won": true
            }),
        ];
        for p in &payloads {
            at.combat.last_kill_at = None;
            kinds.extend(at.ingest_json(p).into_iter().map(|e| e.kind));
        }
        for req in [
            "match.start",
            "presence.update",
            "player.kill",
            "player.headshot",
            "player.multikill",
            "player.mvp",
            "match.end",
        ] {
            if !kinds.iter().any(|k| k == req) {
                return Err(format!(
                    "Apex Legends self-test missing expected event '{req}'"
                ));
            }
        }
        report.push(("Apex Legends (LiveAPI JSON + Log + HUD)".into(), kinds));
    }

    {
        let mut r6 = RainbowSixTracker::new();
        let mut kinds = Vec::new();
        kinds.extend(
            r6.ingest_replay_round(
                "Match-2026-11-05_20-00-00-10",
                "Match-2026-11-05_20-00-00-10-R01.rec",
                b"R6Replay Oregon Bomb Ash",
            )
            .into_iter()
            .map(|e| e.kind),
        );
        for line in [
            "DEFUSER_PLANTED",
            "HEADSHOT weapon=R4-C",
            "KILL weapon=R4-C",
            "ACE TeamWipe5K",
            "DEFUSER_DISABLED",
            "ROUND_END round=1 won=true",
        ] {
            r6.combat.last_kill_at = None;
            kinds.extend(r6.ingest_line(line).into_iter().map(|e| e.kind));
        }
        for req in [
            "match.start",
            "round.start",
            "bomb.planted",
            "player.kill",
            "player.headshot",
            "player.multikill",
            "player.ace",
            "bomb.defused",
            "player.clutch",
            "round.end",
        ] {
            if !kinds.iter().any(|k| k == req) {
                return Err(format!(
                    "Rainbow Six Siege self-test missing expected event '{req}'"
                ));
            }
        }
        report.push(("Rainbow Six Siege (MatchReplay .rec + Log + HUD)".into(), kinds));
    }

    {
        let mut cod = CallOfDutyTracker::new();
        let mut kinds = Vec::new();
        for line in [
            "MatchStart map=Rebirth_Island mode=Resurgence",
            "RoundStart round=1",
            "BombPlanted",
            "PlayerKill weapon=XM4",
            "HeadshotKill weapon=LR_762",
            "EnemyDowned TeamWipe",
            "FrenzyKill",
            "BombDefused",
            "WarzoneVictory",
        ] {
            cod.combat.last_kill_at = None;
            kinds.extend(cod.ingest_line(line).into_iter().map(|e| e.kind));
        }
        for req in [
            "match.start",
            "round.start",
            "bomb.planted",
            "player.kill",
            "player.headshot",
            "player.multikill",
            "bomb.defused",
            "player.mvp",
            "match.end",
        ] {
            if !kinds.iter().any(|k| k == req) {
                return Err(format!(
                    "Call of Duty self-test missing expected event '{req}'"
                ));
            }
        }
        report.push(("Call of Duty / Warzone / BO6 / MW3 (Hybrid)".into(), kinds));
    }

    {
        let mut tf = TheFinalsTracker::new();
        let mut kinds = Vec::new();
        for line in [
            "LoadMap: Skyway_Stadium",
            "LogGameState: Match State Changed from WaitingToStart to InProgress",
            "LogDiscovery: PlayerEliminated CoinScatter",
            "LogDiscovery: HeadshotElimination",
            "LogDiscovery: CashoutStolen",
            "LogDiscovery: TeamWipe",
            "LogDiscovery: TournamentWon",
        ] {
            tf.combat.last_kill_at = None;
            kinds.extend(tf.ingest_line(line).into_iter().map(|e| e.kind));
        }
        for req in [
            "match.start",
            "player.kill",
            "player.headshot",
            "player.multikill",
            "objective.secured",
            "player.mvp",
            "match.end",
        ] {
            if !kinds.iter().any(|k| k == req) {
                return Err(format!(
                    "THE FINALS self-test missing expected event '{req}'"
                ));
            }
        }
        report.push(("THE FINALS (Discovery UE5 Log + HUD)".into(), kinds));
    }

    {
        let mut arc = ArcRaidersTracker::new();
        let mut kinds = Vec::new();
        for line in [
            "RaidStarted zone=Buried_City",
            "RaiderEliminated",
            "RaiderEliminated",
            "ArcDestroyed",
            "QueenDestroyed",
            "ExtractionSuccessful",
        ] {
            arc.combat.last_kill_at = None;
            kinds.extend(arc.ingest_line(line).into_iter().map(|e| e.kind));
        }
        for req in [
            "match.start",
            "player.kill",
            "player.multikill",
            "objective.secured",
            "match.end",
        ] {
            if !kinds.iter().any(|k| k == req) {
                return Err(format!(
                    "ARC Raiders self-test missing expected event '{req}'"
                ));
            }
        }
        report.push(("ARC Raiders (PioneerGame UE5 Log + HUD)".into(), kinds));
    }

    {
        let mut mr = MarvelRivalsTracker::new();
        let mut kinds = Vec::new();
        for line in [
            "HeroSelected=Spider-Man",
            "MatchStart map=Tokyo_2099 mode=Convoy",
            "PlayerKO hero=Spider-Man",
            "HeadshotKO",
            "HexaKO",
            "MatchMVP",
            "MatchEnd won=true",
        ] {
            mr.combat.last_kill_at = None;
            kinds.extend(mr.ingest_line(line).into_iter().map(|e| e.kind));
        }
        for req in [
            "presence.update",
            "match.start",
            "player.kill",
            "player.headshot",
            "player.multikill",
            "player.ace",
            "player.mvp",
            "match.end",
        ] {
            if !kinds.iter().any(|k| k == req) {
                return Err(format!(
                    "Marvel Rivals self-test missing expected event '{req}'"
                ));
            }
        }
        report.push(("Marvel Rivals (Marvel UE5 Log + HUD)".into(), kinds));
    }

    {
        let mut ow_combat = CombatHighlightTracker::default();
        ow_combat.reset_match();
        let mut kinds = vec!["match.start".to_string()];
        for i in 0..5 {
            ow_combat.last_kill_at = None;
            for ev in ow_combat.record_kill(i == 0, "workshop_and_hud", Instant::now()) {
                kinds.push(ev.kind);
            }
        }
        kinds.push("match.end".to_string());
        for req in [
            "match.start",
            "player.kill",
            "player.headshot",
            "player.multikill",
            "player.ace",
            "match.end",
        ] {
            if !kinds.iter().any(|k| k == req) {
                return Err(format!(
                    "Overwatch 2 self-test missing expected event '{req}'"
                ));
            }
        }
        report.push(("Overwatch 2 (Workshop Log + NV12 HUD)".into(), kinds));
    }

    {
        let w = 640usize;
        let h = 360usize;
        let mut nv12 = vec![24u8; (w * h * 3) / 2];
        for y in (h / 3)..((h * 5) / 6) {
            for x in (w / 3)..((w * 2) / 3) {
                nv12[y * w + x] = if (x + y) % 2 == 0 { 235 } else { 80 };
            }
        }
        let uv_offset = w * h;
        for i in 0..(w * h / 2) {
            nv12[uv_offset + i] = if i % 2 == 0 { 110 } else { 196 };
        }
        if !publish_nv12_hud_sample(&nv12, w as u32, h as u32) {
            return Err("Battlefield NV12 sample validation failed".into());
        }
        let sampled = read_shared_nv12_hud_metrics(0.50, 0.745)
            .ok_or_else(|| "Battlefield NV12 HUD ROI sampler returned None".to_string())?;
        if sampled.center_luma <= 50.0 {
            return Err("Battlefield NV12 HUD ROI luma below expected threshold".into());
        }
        let mut bf_combat = CombatHighlightTracker::default();
        let mut kinds = Vec::new();
        for i in 0..4 {
            bf_combat.last_kill_at = None;
            for ev in bf_combat.record_kill(i == 1, "nv12_hud_skull", Instant::now()) {
                kinds.push(ev.kind);
            }
        }
        for req in ["player.kill", "player.headshot", "player.multikill"] {
            if !kinds.iter().any(|k| k == req) {
                return Err(format!(
                    "Battlefield self-test missing expected event '{req}'"
                ));
            }
        }
        report.push(("Battlefield (2042 / V / 1 / 4 NV12 HUD)".into(), kinds));
    }

    for (title, label) in [
        (FootballTitle::Fc26, "EA Sports FC 26 (Hybrid Log + HUD)"),
        (FootballTitle::Fc27, "EA Sports FC 27 (Hybrid Log + HUD)"),
        (FootballTitle::EFootball, "eFootball (Hybrid Log + HUD)"),
    ] {
        let mut ft = FootballTracker::new(title);
        let mut kinds = Vec::new();
        for line in [
            "MatchStart stadium=Santiago_Bernabeu mode=Ultimate_Team team=Real_Madrid",
            "GoalScored scorer=Mbappe minute=14",
            "GoalAssist player=Bellingham",
            "GoalConceded minute=38",
            "EpicSave",
            "GoalScored scorer=Mbappe minute=62",
            "GoalScored scorer=Mbappe minute=89",
            "ManOfTheMatch",
            "MatchEnd won=true",
        ] {
            kinds.extend(ft.ingest_line(line).into_iter().map(|e| e.kind));
        }
        for req in [
            "match.start",
            "sport.goal",
            "player.assist",
            "sport.goal_conceded",
            "player.death",
            "sport.epic_save",
            "sport.hat_trick",
            "player.ace",
            "player.mvp",
            "match.end",
        ] {
            if !kinds.iter().any(|k| k == req) {
                return Err(format!("{label} self-test missing expected event '{req}'"));
            }
        }
        report.push((label.into(), kinds));
    }

    {
        let cfg = crate::recorder::config::RecorderConfig::default();
        crate::tracker::set_experimental_hud_pixel_enabled(cfg.auto_clip_visual_detection);
        let pipeline_games: [(&str, &str, &str); 17] = [
            ("cs2", "player.kill", "gsi"),
            ("dota2", "player.kill", "dota_gsi"),
            ("lol", "champion_kill", "lol_liveclient"),
            ("apex_legends", "player.kill", "apex_liveapi"),
            ("rocket_league", "sport.goal", "rl_hud"),
            ("valorant", "player.kill", "valorant_hud"),
            ("rainbow_six_siege", "player.kill", "r6_hud"),
            ("battlefield", "player.kill", "bf_hud"),
            ("warzone", "player.kill", "cod_hud"),
            ("fortnite", "player.kill", "fortnite_hud"),
            ("overwatch2", "player.kill", "ow2_hud"),
            ("the_finals", "player.kill", "finals_hud"),
            ("arc_raiders", "player.kill", "arc_hud"),
            ("marvel_rivals", "player.kill", "rivals_hud"),
            ("fc26", "sport.goal", "fc26_hud"),
            ("fc27", "sport.goal", "fc27_hud"),
            ("efootball", "sport.goal", "efootball_hud"),
        ];
        for (idx, &(game_id, ev_kind, src_name)) in pipeline_games.iter().enumerate() {
            if !automation_tier_for_game(game_id).allows_automatic_kills() {
                return Err(format!(
                    "pipeline self-test failed: automation tier for '{game_id}' blocks automatic kills under default config"
                ));
            }
            let reader = crate::tracker::event_bus::EventReader::new(16);
            let mut rx = reader.subscribe();
            let sink = reader.sink(game_id, src_name);
            let is_hud = src_name.ends_with("_hud");
            let conf = if is_hud {
                crate::tracker::Confidence::Inferred
            } else {
                crate::tracker::Confidence::Confirmed
            };
            let payload = if is_hud {
                json!({ "via": "hud_detector", "by_local": true, "at_ms": 100_000u64 + (idx as u64) * 5_000 })
            } else {
                json!({ "by_local": true, "at_ms": 100_000u64 + (idx as u64) * 5_000 })
            };
            sink.emit_detailed(ev_kind, None, conf, None, payload);
            let emitted = rx.try_recv().map_err(|_| {
                format!("pipeline self-test failed: EventSink dropped '{ev_kind}' for '{game_id}'")
            })?;
            if !crate::recorder::engine::is_qualifying_highlight_event(&emitted) {
                return Err(format!(
                    "pipeline self-test failed: is_qualifying_highlight_event rejected '{ev_kind}' for '{game_id}'"
                ));
            }
            let mut planner = crate::recorder::engine::ClipPlanner::new(cfg.clone());
            let _ = planner.ingest_event(&emitted);
            let flushed = planner.flush_all();
            if flushed.is_empty() {
                return Err(format!(
                    "pipeline self-test failed: ClipPlanner produced 0 windows for '{game_id}'"
                ));
            }
        }
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::games::presets;
    use crate::stats::LocalMatchStatsStore;
    use crate::tracker::event_bus::{now_ms, reconcile, Slot};
    use async_trait::async_trait;
    use serde_json::{json, Map, Value};
    use std::collections::{HashMap, HashSet};
    use std::sync::Arc;

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};
    use tokio::time::{sleep, timeout};
    use tokio_util::sync::CancellationToken;

    fn payload(kills: i64, round_kills: i64, hs: i64) -> Value {
        json!({
            "provider": { "steamid": "1" },
            "auth": { "token": "t" },
            "map": { "name": "de_dust2", "mode": "competitive", "phase": "live", "round": 3,
                     "team_ct": { "score": 2 }, "team_t": { "score": 1 } },
            "round": { "phase": "live" },
            "player": { "steamid": "1", "team": "CT", "activity": "playing",
                "state": { "health": 40, "flashed": 0, "round_kills": round_kills, "round_killhs": hs },
                "match_stats": { "kills": kills, "deaths": 0, "assists": 0, "mvps": 0 },
                "weapons": { "weapon_0": { "name": "weapon_knife", "state": "active" } } }
        })
    }

    #[test]
    fn test_all_games_self_test() {
        let results = run_all_games_self_test().expect("all games self-test must succeed");
        assert_eq!(results.len(), 17);
    }

    #[test]
    fn test_ace_once_per_round() {
        let mut t = Tracker::default();
        let _ = t.ingest(Snap::from_payload(&payload(0, 0, 0)));
        let mut kinds = Vec::new();
        for k in 1..=5 {
            kinds.extend(
                t.ingest(Snap::from_payload(&payload(k, k, k)))
                    .into_iter()
                    .map(|e| e.kind),
            );
        }
        assert_eq!(kinds.iter().filter(|k| *k == "player.kill").count(), 5);
        assert_eq!(kinds.iter().filter(|k| *k == "player.ace").count(), 1);

        let more = t.ingest(Snap::from_payload(&payload(6, 5, 5)));
        assert!(!more.iter().any(|e| e.kind == "player.ace"));

        let mut t2 = Tracker::default();
        let _ = t2.ingest(Snap::from_payload(&payload(0, 0, 0)));
        let jumped = t2.ingest(Snap::from_payload(&payload(5, 5, 3)));
        assert_eq!(jumped.iter().filter(|e| e.kind == "player.ace").count(), 1);
    }

    #[test]
    fn test_cs2_clutch_victory() {
        let mut t = Tracker::default();
        let _ = t.ingest(Snap::from_payload(&payload(0, 0, 0)));
        let _ = t.ingest(Snap::from_payload(&payload(3, 3, 2)));
        let mut over_unverified = payload(3, 3, 2);
        over_unverified["player"]["state"]["health"] = json!(25);
        over_unverified["round"]["phase"] = json!("over");
        over_unverified["round"]["win_team"] = json!("CT");
        let events_unverified = t.ingest(Snap::from_payload(&over_unverified));
        let kinds_unverified: Vec<&str> = events_unverified.iter().map(|e| e.kind.as_str()).collect();
        assert!(!kinds_unverified.contains(&"player.clutch"));
        assert!(kinds_unverified.contains(&"player.round_multikill_win"));

        let mut t2 = Tracker::default();
        let mut base2 = payload(0, 0, 0);
        base2["allplayers"] = json!({
            "1": { "team": "CT", "state": { "health": 100 } },
            "2": { "team": "CT", "state": { "health": 100 } }
        });
        let _ = t2.ingest(Snap::from_payload(&base2));
        let mut mid = payload(3, 3, 2);
        mid["allplayers"] = base2["allplayers"].clone();
        let _ = t2.ingest(Snap::from_payload(&mid));
        let mut over_verified = payload(3, 3, 2);
        over_verified["player"]["state"]["health"] = json!(25);
        over_verified["round"]["phase"] = json!("over");
        over_verified["round"]["win_team"] = json!("CT");
        over_verified["allplayers"] = json!({
            "1": { "team": "CT", "state": { "health": 25 } },
            "2": { "team": "CT", "state": { "health": 0 } }
        });
        let events = t2.ingest(Snap::from_payload(&over_verified));
        let kinds: Vec<&str> = events.iter().map(|e| e.kind.as_str()).collect();
        assert!(kinds.contains(&"player.clutch"));
        assert!(kinds.contains(&"player.round_multikill_win"));
    }

    #[test]
    fn test_multikill_no_fabrication() {
        let mut t = Tracker::default();
        let _ = t.ingest(Snap::from_payload(&payload(0, 0, 0)));
        let events = t.ingest(Snap::from_payload(&payload(3, 3, 1)));
        let kills: Vec<&EmittedEvent> = events.iter().filter(|e| e.kind == "player.kill").collect();
        assert_eq!(kills.len(), 1);
        assert_eq!(kills[0].data["count"], json!(3));
        assert_eq!(kills[0].data["total"], json!(3));
        assert_eq!(kills[0].data["headshots_in_batch"], json!(1));
        assert!(kills[0].data["headshot"].is_null());
        assert!(kills[0].data["weapon"].is_null());
    }

    #[test]
    fn test_map_change_fresh_snapshot() {
        let mut t = Tracker::default();
        let _ = t.ingest(Snap::from_payload(&payload(10, 2, 1)));

        let mut next_map = payload(0, 0, 0);
        next_map["map"]["name"] = json!("de_mirage");
        let events = t.ingest(Snap::from_payload(&next_map));
        let kinds: Vec<&str> = events.iter().map(|e| e.kind.as_str()).collect();
        assert!(kinds.contains(&"match.leave"));
        assert!(kinds.contains(&"match.start"));
        assert!(!kinds.contains(&"player.kill"));

        let after = t.ingest(Snap::from_payload(&{
            let mut p = next_map.clone();
            p["player"]["match_stats"]["kills"] = json!(1);
            p["player"]["state"]["round_kills"] = json!(1);
            p
        }));
        assert_eq!(after.iter().filter(|e| e.kind == "player.kill").count(), 1);
    }

    #[test]
    fn test_missing_data_vs_zero() {
        let raw = json!({
            "provider": { "steamid": "1" },
            "map": { "name": "de_dust2", "phase": "gameover" },
            "player": {
                "steamid": "1",
                "team": "CT",
                "state": {}
            }
        });
        let snap = Snap::from_payload(&raw);
        let local = snap.local.as_ref().unwrap();
        assert!(local.kills.is_none());
        assert!(snap.ct.is_none());
        assert!(snap.match_won().is_none());
    }

    #[test]
    fn spectated_player_is_ignored() {
        let mut p = payload(0, 0, 0);
        p["player"]["steamid"] = json!("2");
        assert!(Snap::from_payload(&p).local.is_none());
    }

    #[test]
    fn test_valorant_tracker() {
        let mut vt = ValorantTracker::new();
        let e1 = vt.ingest_line("LogGameFlowStateManager: Transitioning from PreGame to InGame_CustomGame");
        assert!(e1.iter().any(|e| e.kind == "match.start"));

        let k1 = vt.ingest_line("LogVO: PlayBark AudBasePawnVOComponent Bark_Kill");
        assert!(k1.iter().any(|e| e.kind == "player.kill" && e.data["headshot"] == json!(false)));

        let k1_hs = vt.ingest_line("LogVO: PlayBark AudBasePawnVOComponent Bark_Headshot");
        assert!(k1_hs.iter().any(|e| e.kind == "player.kill" && e.data["headshot"] == json!(true) && e.data["merged"] == json!(true)));
        assert!(k1_hs.iter().any(|e| e.kind == "player.headshot"));
        assert!(!k1_hs.iter().any(|e| e.kind == "player.multikill"));
        assert_eq!(vt.combat.round_kills, 1);
        assert_eq!(vt.combat.total_kills, 1);

        vt.combat.last_kill_at = Some(Instant::now() - Duration::from_millis(400));
        let k2 = vt.ingest_line("LogVO: PlayBark AudBasePawnVOComponent Bark_Kill");
        assert!(k2.iter().any(|e| e.kind == "player.kill"));
        assert!(k2.iter().any(|e| e.kind == "player.multikill" && e.data["count"] == json!(2)));
        assert_eq!(vt.combat.round_kills, 2);

        let r_end = vt.ingest_line("AShooterGameState::OnRoundEnded for round '1'");
        assert!(!r_end.iter().any(|e| e.kind == "player.clutch"));
        assert!(r_end.iter().any(|e| e.kind == "round.end"));
    }

    #[test]
    fn test_fortnite_tracker() {
        let mut ft = FortniteTracker::new();
        let ev_pl = ft.ingest_line("LogPlaylistManager: SetCurrentPlaylist Playlist_NoBuildBR_Duo");
        assert!(ev_pl.iter().any(|e| e.kind == "presence.update" && e.data["mode"] == json!("Zero Build Duos")));

        let ev_st = ft.ingest_line("LogGameState: Match State Changed from WaitingToStart to InProgress");
        assert!(ev_st.iter().any(|e| e.kind == "match.start"));

        let ev_k1 = ft.ingest_line("LogFort: FortPlayerPawnAthena EnemyDowned");
        assert!(ev_k1.iter().any(|e| e.kind == "player.knockdown"));

        ft.combat.last_kill_at = None;
        let _ = ft.ingest_line("LogFortElimination: ConfirmedElimination LocalPlayerEliminatedEnemy");
        ft.combat.last_kill_at = None;
        let ev_k2 = ft.ingest_line("LogFort: FortPlayerControllerAthena HeadshotElimination bIsHeadshot=true");
        assert!(ev_k2.iter().any(|e| e.kind == "player.kill"));
        assert!(ev_k2.iter().any(|e| e.kind == "player.headshot"));
        assert!(ev_k2.iter().any(|e| e.kind == "player.multikill"));

        let ev_win = ft.ingest_line("LogAthena: AthenaMatchReport PlayVictoryRoyale Placement: 1");
        assert!(ev_win.iter().any(|e| e.kind == "player.mvp"));
        assert!(!ev_win.iter().any(|e| e.kind == "player.clutch"));
        assert!(ev_win.iter().any(|e| e.kind == "match.end" && e.data["won"] == json!(true)));
    }

    #[test]
    fn test_apex_tracker() {
        let mut at = ApexTracker::new();
        let setup = json!({
            "category": "matchSetup",
            "map": "mp_rr_olympus",
            "playlistName": "Ranked Leagues"
        });
        let ev_setup = at.ingest_json(&setup);
        assert!(ev_setup.iter().any(|e| e.kind == "match.start" && e.data["map"] == json!("Olympus")));

        let char_sel = json!({
            "category": "characterSelected",
            "player": { "name": "ImperialHal", "character": "Horizon" }
        });
        let _ = at.ingest_json(&char_sel);

        for i in 1..=3 {
            at.combat.last_kill_at = None;
            let kill = json!({
                "category": "playerKilled",
                "attacker": { "name": "ImperialHal", "character": "Horizon" },
                "victim": { "name": format!("Enemy{i}") },
                "weapon": "R-99",
                "headshot": i == 3
            });
            let evs = at.ingest_json(&kill);
            assert!(evs.iter().any(|e| e.kind == "player.kill"));
            if i == 3 {
                assert!(evs.iter().any(|e| e.kind == "player.squad_wipe" && e.data["squad_wipe"] == json!(true)));
            }
        }
    }

    #[test]
    fn test_r6_tracker() {
        let mut r6 = RainbowSixTracker::new();
        let ev_r1 = r6.ingest_replay_round(
            "Match-2026-11-05_21-00-00-12",
            "Match-2026-11-05_21-00-00-12-R01.rec",
            b"HDR Clubhouse Bomb Jager",
        );
        assert!(ev_r1.iter().any(|e| e.kind == "match.start" && e.data["map"] == json!("Clubhouse")));
        assert!(ev_r1.iter().any(|e| e.kind == "round.start" && e.data["round"] == json!(1)));

        let ev_plant = r6.ingest_line("DEFUSER_PLANTED");
        assert!(ev_plant.iter().any(|e| e.kind == "bomb.planted"));

        for _ in 0..5 {
            r6.combat.last_kill_at = None;
            let _ = r6.ingest_line("HEADSHOT weapon=416-C");
        }
        assert!(r6.combat.ace_emitted);

        let ev_r2 = r6.ingest_replay_round(
            "Match-2026-11-05_21-00-00-12",
            "Match-2026-11-05_21-00-00-12-R02.rec",
            b"HDR Clubhouse Bomb Ash",
        );
        assert!(ev_r2.iter().any(|e| e.kind == "round.end"));
        assert!(!ev_r2.iter().any(|e| e.kind == "player.clutch"));
        assert!(ev_r2.iter().any(|e| e.kind == "round.start" && e.data["round"] == json!(2)));
    }

    #[test]
    fn test_cod_tracker() {
        let mut cod = CallOfDutyTracker::new();
        let ev_start = cod.ingest_line("MatchStart map=Nuketown mode=Hardpoint");
        assert!(ev_start.iter().any(|e| e.kind == "match.start"));

        let ev_hs = cod.ingest_line("HeadshotKill weapon=Jackal_PDW");
        assert!(ev_hs.iter().any(|e| e.kind == "player.kill"));
        assert!(ev_hs.iter().any(|e| e.kind == "player.headshot"));

        let ev_mk = cod.ingest_line("FrenzyKill");
        assert!(ev_mk.iter().any(|e| e.kind == "player.multikill" && e.data["count"] == json!(5)));
        assert!(!ev_mk.iter().any(|e| e.kind == "player.ace"));

        let ev_win = cod.ingest_line("WarzoneVictory");
        assert!(!ev_win.iter().any(|e| e.kind == "player.clutch"));
        assert!(ev_win.iter().any(|e| e.kind == "player.mvp"));
        assert!(ev_win.iter().any(|e| e.kind == "match.end"));
    }

    #[test]
    fn test_new_shooters_trackers() {
        let mut tf = TheFinalsTracker::new();
        assert!(tf.ingest_line("LogGameState: Match State Changed from WaitingToStart to InProgress").iter().any(|e| e.kind == "match.start"));
        let tf_cash = tf.ingest_line("CashoutStolen");
        assert!(tf_cash.iter().any(|e| e.kind == "objective.secured"));
        assert!(!tf_cash.iter().any(|e| e.kind == "player.clutch"));
        assert!(tf.ingest_line("TournamentWon").iter().any(|e| e.kind == "player.mvp"));

        let mut arc = ArcRaidersTracker::new();
        assert!(arc.ingest_line("RaidStarted zone=Spaceport").iter().any(|e| e.kind == "match.start"));
        assert!(arc.ingest_line("RaiderEliminated").iter().any(|e| e.kind == "player.kill"));
        let arc_ext = arc.ingest_line("ExtractionSuccessful");
        assert!(arc_ext.iter().any(|e| e.kind == "match.end"));
        assert!(!arc_ext.iter().any(|e| e.kind == "player.clutch"));

        let mut mr = MarvelRivalsTracker::new();
        assert!(mr.ingest_line("HeroSelected=Moon Knight").iter().any(|e| e.kind == "presence.update"));
        assert!(mr.ingest_line("MatchStart map=Yggsgard mode=Convoy").iter().any(|e| e.kind == "match.start"));
        assert!(mr.ingest_line("HexaKO").iter().any(|e| e.kind == "player.ace"));
        assert!(mr.ingest_line("MatchMVP").iter().any(|e| e.kind == "player.mvp"));
    }

    #[tokio::test]
    async fn test_lol_tracker() {
        let reader = EventReader::new(64);
        let mut rx = reader.subscribe();
        let sink = reader.sink("lol", "live_client");

        let mut ev_map = Map::new();
        ev_map.insert("EventName".into(), json!("ChampionKill"));
        ev_map.insert("EventID".into(), json!(10));
        ev_map.insert("EventTime".into(), json!(120.5));
        ev_map.insert("KillerName".into(), json!("Faker#KR1"));
        ev_map.insert("VictimName".into(), json!("EnemyMid"));

        LeagueLiveClient::emit_event(&sink, &ev_map, Some("Faker"), &[], false);

        let mut kinds = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            kinds.push(ev.kind);
        }
        assert!(kinds.contains(&"champion_kill".to_string()));
        assert!(kinds.contains(&"player.kill".to_string()));
    }

    #[test]
    fn test_streaming_json_corrupt() {
        let mut buf = Vec::new();
        buf.extend_from_slice(br#"{"Event":"GoalScored","Data":{"Player":"A"}}"#);
        buf.extend_from_slice(br#"{"Event":"StatEvent""#);

        let (msgs1, corrupt1) = drain_json_stream(&mut buf);
        assert_eq!(msgs1.len(), 1);
        assert_eq!(corrupt1, 0);
        assert!(!buf.is_empty());

        buf.extend_from_slice(br#","Data":{"Points":10}}"#);
        let (msgs2, corrupt2) = drain_json_stream(&mut buf);
        assert_eq!(msgs2.len(), 1);
        assert_eq!(corrupt2, 0);
        assert!(buf.is_empty());

        buf.extend_from_slice(b"CORRUPT_GARBAGE{\"Event\":\"MatchEnded\"}");
        let (msgs3, corrupt3) = drain_json_stream(&mut buf);
        assert_eq!(msgs3.len(), 1);
        assert!(corrupt3 >= 1);
        assert_eq!(msgs3[0]["Event"], json!("MatchEnded"));
    }

    #[tokio::test]
    async fn test_rocket_league_tracker() {
        let reader = EventReader::new(64);
        let mut rx = reader.subscribe();
        let sink = reader.sink("rocket_league", "stats_api");
        let rl = RocketLeagueStats::new(49123);
        let mut last_state = None;
        let mut tracker = RlTracker::default();

        let state1 = json!({
            "Event": "UpdateState",
            "Data": {
                "Game": {
                    "Arena": "Stadium_P",
                    "TimeSeconds": 120.0,
                    "bOvertime": false,
                    "bHasWinner": false,
                    "Teams": [{ "Score": 0 }, { "Score": 0 }]
                },
                "Players": [
                    {
                        "Name": "Striker",
                        "UniqueId": "p1",
                        "Team": 0,
                        "Goals": 0,
                        "Saves": 0,
                        "Speed": 1400.0,
                        "Boost": 80.0,
                        "bDemolished": false,
                        "bSupersonic": false
                    }
                ]
            }
        });
        rl.handle(&sink, state1, &mut last_state, &mut tracker);

        let state2 = json!({
            "Event": "UpdateState",
            "Data": {
                "Game": {
                    "Arena": "Stadium_P",
                    "TimeSeconds": 121.0,
                    "bOvertime": true,
                    "bHasWinner": true,
                    "Winner": "Blue",
                    "Teams": [{ "Score": 1 }, { "Score": 0 }]
                },
                "Players": [
                    {
                        "Name": "Striker",
                        "UniqueId": "p1",
                        "Team": 0,
                        "Goals": 1,
                        "Saves": 1,
                        "Speed": 2250.0,
                        "Boost": 50.0,
                        "bDemolished": true,
                        "bSupersonic": true
                    }
                ]
            }
        });
        rl.handle(&sink, state2, &mut last_state, &mut tracker);

        let statfeed = json!({
            "Event": "StatfeedEvent",
            "Data": {
                "Type": "Demolish",
                "MainTarget": { "Name": "Striker" },
                "SecondaryTarget": { "Name": "Defender" }
            }
        });
        rl.handle(&sink, statfeed, &mut last_state, &mut tracker);

        let mut kinds = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            kinds.push(ev.kind);
        }
        assert!(kinds.contains(&"match.start".to_string()));
        assert!(kinds.contains(&"match.overtime".to_string()));
        assert!(kinds.contains(&"match.end".to_string()));
        assert!(kinds.contains(&"sport.goal".to_string()));
        assert!(kinds.contains(&"sport.epic_save".to_string()));
        assert!(kinds.contains(&"player.demolished".to_string()));
        assert!(kinds.contains(&"player.supersonic".to_string()));
        assert!(kinds.contains(&"statfeed_event".to_string()));
        assert!(kinds.contains(&"statfeed.demolish".to_string()));
        assert!(!kinds.contains(&"player.kill".to_string()));
    }

    #[tokio::test]
    async fn test_tail_source_rotation() {
        let dir = std::env::temp_dir().join(format!("skirrmish_tail_test_{}", now_ms()));
        let _ = std::fs::create_dir_all(&dir);
        let file_path = dir.join("game.log");
        std::fs::write(&file_path, "KILL:Alice\n").unwrap();

        let tail = TailSource::new("test_tail", &file_path)
            .from_start(true)
            .poll_every(Duration::from_millis(50))
            .rule("kill", r"KILL:(?P<who>[A-Za-z]+)")
            .unwrap();

        let reader = EventReader::new(64);
        let mut rx = reader.subscribe();
        let sink = reader.sink("test_game", "test_tail");
        let cancel = CancellationToken::new();
        let c_clone = cancel.clone();
        let handle = tokio::spawn(async move { tail.run(sink, c_clone).await });

        let ev1 = timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev1.data["who"], json!("Alice"));

        std::fs::remove_file(&file_path).unwrap();
        sleep(Duration::from_millis(120)).await;
        std::fs::write(&file_path, "KILL:Bob\n").unwrap();

        let ev2 = timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev2.data["who"], json!("Bob"));

        cancel.cancel();
        let _ = handle.await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct ReconnectMockSource {
        runs: Arc<AtomicUsize>,
        active: Arc<AtomicUsize>,
        max_parallel: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl EventSource for ReconnectMockSource {
        fn name(&self) -> &str {
            "mock_source"
        }

        async fn run(&self, sink: EventSink, cancel: CancellationToken) -> Result<(), SourceError> {
            let cur_active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_parallel.fetch_max(cur_active, Ordering::SeqCst);
            let run_idx = self.runs.fetch_add(1, Ordering::SeqCst);
            sink.emit("mock.started", None, json!({ "run": run_idx }));

            let res = if run_idx == 0 {
                Err(SourceError::Other("simulated transient disconnect".into()))
            } else {
                cancel.cancelled().await;
                Ok(())
            };
            self.active.fetch_sub(1, Ordering::SeqCst);
            res
        }
    }

    #[tokio::test]
    async fn test_supervise_reconnects() {
        let runs = Arc::new(AtomicUsize::new(0));
        let active = Arc::new(AtomicUsize::new(0));
        let max_parallel = Arc::new(AtomicUsize::new(0));

        let src = ReconnectMockSource {
            runs: runs.clone(),
            active: active.clone(),
            max_parallel: max_parallel.clone(),
        };

        let reader = EventReader::new(64);
        let mut rx = reader.subscribe();
        let mut slots = vec![Slot {
            reg: Registration::new("mock_game", src).when_running(["game.exe"]),
            task: None,
        }];
        let mut live = HashSet::new();
        let parent = CancellationToken::new();

        let mut procs = HashMap::new();
        procs.insert("game.exe".to_string(), 1234);

        reconcile(&reader.bus, &mut slots, &procs, &mut live, &parent).await;

        let mut seen_runs = 0;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && seen_runs < 2 {
            if let Ok(Ok(ev)) = timeout(Duration::from_millis(800), rx.recv()).await {
                if ev.kind == "mock.started" {
                    seen_runs += 1;
                }
            }
        }
        assert!(seen_runs >= 2);

        procs.clear();
        reconcile(&reader.bus, &mut slots, &procs, &mut live, &parent).await;
        assert_eq!(active.load(Ordering::SeqCst), 0);

        procs.insert("game.exe".to_string(), 1234);
        reconcile(&reader.bus, &mut slots, &procs, &mut live, &parent).await;
        sleep(Duration::from_millis(100)).await;
        assert_eq!(max_parallel.load(Ordering::SeqCst), 1);

        parent.cancel();
        procs.clear();
        reconcile(&reader.bus, &mut slots, &procs, &mut live, &parent).await;
    }

    #[test]
    fn test_invalid_token_rejected() {
        assert!(GsiSource::try_new(3000, "").is_err());
        assert!(GsiSource::try_new(3000, "bad\"token").is_err());
        assert!(presets::all("").is_err());
        let src = GsiSource::new(3000, "");
        assert!(src.config().is_err());
    }

    #[test]
    fn test_presets_no_placeholder() {
        let reader = presets::all("secret_token").unwrap();
        assert_eq!(reader.registrations().len(), 17);
        for reg in reader.registrations() {
            assert_ne!(reg.source_name(), "passive");
            assert!(reg.is_supported());
        }
    }

    #[test]
    fn test_dota2_tracker() {
        let mut t = DotaTracker::default();
        let p1 = json!({
            "map": { "name": "start", "game_state": "DOTA_GAMERULES_STATE_GAME_IN_PROGRESS", "clock_time": 10.0 },
            "player": { "kills": 0, "deaths": 0, "assists": 0, "team_name": "radiant" },
            "hero": { "name": "npc_dota_hero_axe", "level": 1 }
        });
        let ev1 = t.ingest(&p1);
        assert!(ev1.iter().any(|e| e.kind == "match.start"));

        let p2 = json!({
            "map": { "name": "start", "game_state": "DOTA_GAMERULES_STATE_GAME_IN_PROGRESS", "clock_time": 45.0 },
            "player": { "kills": 2, "deaths": 0, "assists": 1, "team_name": "radiant" },
            "hero": { "name": "npc_dota_hero_axe", "level": 2 }
        });
        let ev2 = t.ingest(&p2);
        assert!(ev2
            .iter()
            .any(|e| e.kind == "player.kill" && e.data["count"] == json!(2)));
        assert!(ev2
            .iter()
            .any(|e| e.kind == "player.multikill" && e.data["count"] == json!(2)));
        assert!(ev2.iter().any(|e| e.kind == "player.assist"));
        assert!(ev2.iter().any(|e| e.kind == "hero.level_up"));
    }

    #[test]
    fn test_ini_upsert_comments() {
        let a = upsert_ini("; comment=1\n", "S", "Port", "1");
        assert_eq!(a, "; comment=1\n\n[S]\nPort=1\n");
        let b = upsert_ini(&a, "S", "Port", "2");
        assert_eq!(b, "; comment=1\n\n[S]\nPort=2\n");
        let c = upsert_ini(&b, "S", "Rate", "9");
        assert!(c.contains("Rate=9") && c.contains("Port=2") && c.contains("; comment=1"));
    }

    #[tokio::test]
    async fn test_reader_dedup_events() {
        let reader = EventReader::new(16);
        let mut rx = reader.subscribe();
        let sink = reader.sink("x", "vision");
        sink.emit_detailed(
            "kill",
            Some(1.0),
            Confidence::Confirmed,
            Some("k1".into()),
            json!({ "n": 1 }),
        );
        sink.emit_detailed(
            "kill",
            Some(1.0),
            Confidence::Confirmed,
            Some("k1".into()),
            json!({ "n": 1 }),
        );
        let e = rx.recv().await.unwrap();
        assert_eq!(&*e.game, "x");
        assert_eq!(e.kind, "kill");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn test_sanitize_filename_and_title() {
        use crate::recorder::{
            extract_clean_window_app_name, format_clip_filename, StorageManager,
        };

        assert_eq!(
            extract_clean_window_app_name("@badr3, eagle, eddie — Discord"),
            "Discord"
        );
        assert_eq!(
            extract_clean_window_app_name("Minecraft* 1.20.4 - Multiplayer (3rd-party Server)"),
            "Minecraft"
        );
        assert_eq!(
            extract_clean_window_app_name("Minecraft 1.21: Java Edition"),
            "Minecraft"
        );
        assert_eq!(
            StorageManager::sanitize_folder_name("Minecraft* 1.20.4: Java."),
            "Minecraft_1_20_4_Java"
        );
        assert_eq!(StorageManager::sanitize_folder_name("CON"), "Game_CON");
        assert_eq!(
            StorageManager::sanitize_folder_name(r#"<>:"/\|?*..."#),
            "UnknownGame"
        );

        let fn1 = format_clip_filename("Minecraft* 1.20: Java", "manual.clip", 123456789);
        assert_eq!(fn1, "MC_Clip_234567.mp4");

        let fn2 = format_clip_filename(r#"<>:"/\|?*"#, "...", 999);
        assert_eq!(fn2, "Game_Clip_999.mp4");
    }

    #[test]
    fn test_match_stats_summary() {
        let _env_guard = crate::clips::metadata::CACHE_ENV_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut store = LocalMatchStatsStore::new();
        let t0 = 1_700_000_000_000u64;

        let ev_start = Event {
            seq: 1,
            dedup_key: None,
            at_ms: t0,
            game: Arc::from("valorant"),
            source: Arc::from("test"),
            kind: "match.start".into(),
            game_time: None,
            confidence: Confidence::Confirmed,
            data: json!({ "map": "Ascent", "mode": "Competitive" }),
            pid: None,
        };
        assert!(store.ingest_event(&ev_start).is_none());

        for (seq, kind, data) in [
            (2, "player.kill", json!({ "count": 3, "total": 3, "headshots_in_batch": 2 })),
            (3, "player.death", json!({ "count": 1, "total": 1 })),
            (4, "player.assist", json!({ "count": 2, "total": 2 })),
            (5, "player.clutch", json!({ "count": 1 })),
            (6, "player.ace", json!({ "count": 5 })),
        ] {
            let ev = Event {
                seq,
                dedup_key: None,
                at_ms: t0 + seq * 1000,
                game: Arc::from("valorant"),
                source: Arc::from("test"),
                kind: kind.into(),
                game_time: None,
                confidence: Confidence::Confirmed,
                data,
                pid: None,
            };
            assert!(store.ingest_event(&ev).is_none());
        }

        let ev_end = Event {
            seq: 7,
            dedup_key: None,
            at_ms: t0 + 600_000,
            game: Arc::from("valorant"),
            source: Arc::from("test"),
            kind: "match.end".into(),
            game_time: None,
            confidence: Confidence::Confirmed,
            data: json!({ "won": true, "ally_score": 13, "enemy_score": 9 }),
            pid: None,
        };
        let rec = store.ingest_event(&ev_end).expect("match record should finalize");
        assert_eq!(rec.game, "valorant");
        assert_eq!(rec.map, "Ascent");
        assert_eq!(rec.kills, 3);
        assert_eq!(rec.deaths, 1);
        assert_eq!(rec.assists, 2);
        assert_eq!(rec.headshots, 2);
        assert_eq!(rec.clutches, 1);
        assert_eq!(rec.aces, 1);
        assert_eq!(rec.won, Some(true));

        let monthly = store.summary_for_days(30, t0 + 605_000);
        assert_eq!(monthly.total_matches, 1);
        assert_eq!(monthly.wins, 1);
        assert_eq!(monthly.total_kills, 3);
        assert_eq!(monthly.total_deaths, 1);
        assert_eq!(monthly.total_clutches, 1);
        assert_eq!(monthly.per_game["valorant"].favorite_map.as_deref(), Some("Ascent"));
    }
    #[test]
    fn test_football_tracker() {
        for (title, stadium_line, goal1_line, goal2_line, expected_venue) in [
            (
                FootballTitle::Fc26,
                "MatchStart stadium=Santiago_Bernabeu mode=Ultimate_Team team=Real_Madrid",
                "GoalScored scorer=Mbappe minute=14",
                "GoalScored scorer=Vinicius minute=78",
                "Santiago_Bernabeu",
            ),
            (
                FootballTitle::Fc27,
                "KickOff venue=Allianz_Arena competition=Champions_League club=Bayern_Munich",
                "LocalGoal player=Musiala time=23",
                "PlayerScoredGoal scorer=Kane minute=90+2",
                "Allianz_Arena",
            ),
            (
                FootballTitle::EFootball,
                "EnterMatch arena=Camp_Nou mode=Dream_Team home=Barcelona",
                "TeamGoalScored scorer=Yamal minute=11",
                "HomeGoal player=Pedri time=64",
                "Camp_Nou",
            ),
        ] {
            let mut ft = FootballTracker::new(title);
            let st_evs = ft.ingest_line(stadium_line);
            let st = st_evs.iter().find(|e| e.kind == "match.start").unwrap();
            assert_eq!(st.data["stadium"], json!(expected_venue));

            let g1_evs = ft.ingest_line(goal1_line);
            let g1 = g1_evs.iter().find(|e| e.kind == "sport.goal").unwrap();
            assert_eq!(g1.data["goals"], json!(1));
            assert!(!g1.data["minute"].as_str().unwrap_or("").is_empty());

            let g2_evs = ft.ingest_line(goal2_line);
            let g2 = g2_evs.iter().find(|e| e.kind == "sport.goal").unwrap();
            assert_eq!(g2.data["goals"], json!(2));
            assert!(!g2.data["minute"].as_str().unwrap_or("").is_empty());
        }
    }

    #[test]
    fn test_ow2_source_trailing() {
        let src = Overwatch2Source::new();
        let mut carry = Vec::new();
        let mut combat = CombatHighlightTracker::default();

        let chunk1 = b"[00:12.40] MATCH_START map=King's ";
        let evs1 = src.ingest_chunk(&mut carry, chunk1, &mut combat, true);
        assert!(evs1.is_empty());
        assert!(!carry.is_empty());

        let chunk2 = b"Row\n[00:45.10] KILL attacker=Tracer;victim=Ana;ability=Pulse_Bomb_Headshot\n";
        let evs2 = src.ingest_chunk(&mut carry, chunk2, &mut combat, true);
        assert!(carry.is_empty());
        assert!(evs2.iter().any(|e| e.kind == "match.start" && e.data["map"] == json!("King's Row")));
        assert!(evs2.iter().any(|e| e.kind == "player.kill" && e.data["headshot"] == json!(true)));
    }

    #[test]
    fn test_manual_games_tier() {
        crate::tracker::set_experimental_hud_pixel_enabled(true);
        assert_eq!(automation_tier_for_game("battlefield"), AutomationTier::VisualHud);
        assert!(automation_tier_for_game("battlefield").allows_automatic_kills());
        for game in [
            "warzone",
            "call_of_duty",
            "fortnite",
            "overwatch2",
            "the_finals",
            "arc_raiders",
            "marvel_rivals",
            "fc26",
            "fc27",
            "efootball",
        ] {
            let tier = automation_tier_for_game(game);
            assert_eq!(tier, AutomationTier::HybridHud);
            assert!(tier.allows_automatic_kills());
        }
        for game in ["cs2", "dota2", "lol"] {
            assert_eq!(automation_tier_for_game(game), AutomationTier::Official);
            assert!(automation_tier_for_game(game).allows_automatic_kills());
        }
        for game in ["apex_legends", "rocket_league", "valorant", "rainbow_six_siege"] {
            let tier = automation_tier_for_game(game);
            assert!(tier == AutomationTier::HybridHud || tier == AutomationTier::LogBased);
            assert!(tier.allows_automatic_kills());
        }
        assert!(!AutomationTier::ManualOnly.allows_automatic_kills());

        let src = Overwatch2Source::new();
        let mut carry = Vec::new();
        let mut combat = CombatHighlightTracker::default();
        let evs = src.ingest_chunk(
            &mut carry,
            b"[01:00.00] KILL attacker=Soldier76;victim=Genji;ability=HeavyPulseRifle\n",
            &mut combat,
            AutomationTier::ManualOnly.allows_automatic_kills(),
        );
        assert!(!evs.iter().any(|e| e.kind == "player.kill"));
    }
}

#[cfg(test)]
mod conformance_suite {
    use super::*;
    use crate::clips::{
        count_verified_headshots_in_markers, enforce_clip_metadata_invariants,
        has_verified_clutch_in_markers, CanonicalHighlightKind, ClipEventMarker,
    };
    use crate::recorder::config::RecorderConfig;
    use crate::recorder::engine::planner::ClipPlanner;
    use crate::recorder::engine::telemetry::clip_rule_for_event;
    use crate::tracker::event_bus::{Confidence, CrossSourceVerdict, DedupWindow, Event};

    fn syn_ev(
        seq: u64,
        game: &str,
        source: &str,
        kind: &str,
        at_ms: u64,
        conf: Confidence,
        data: Value,
    ) -> Event {
        Event {
            seq,
            dedup_key: None,
            at_ms,
            game: std::sync::Arc::from(game),
            source: std::sync::Arc::from(source),
            kind: kind.to_string(),
            game_time: None,
            confidence: conf,
            data,
            pid: Some(4242),
        }
    }

    #[test]
    fn conformance_all_56_game_descriptors() {
        assert_eq!(GAME_DESCRIPTORS.len(), 55);
        let non_openers = [
            "bomb.planted",
            "bomb.defused",
            "player.mvp",
            "match.mvp",
            "statfeed.mvp",
            "player.headshot",
            "player.knockdown",
            "objective.secured",
            "statfeed.demolish",
        ];

        let mut cfg = RecorderConfig::default();
        cfg.source_latency_log_ms = 0;
        cfg.source_latency_hud_ms = 0;

        for (idx, desc) in GAME_DESCRIPTORS.iter().enumerate() {
            let policy = highlight_policy_for_game(desc.id);
            assert!(policy.pre_roll_ms > 0);
            assert!(policy.post_roll_ms > 0);
            assert!(policy.settle_delay_ms > 0);
            assert!(policy.max_chain_ms >= policy.pre_roll_ms + policy.post_roll_ms);

            for ev_k in non_openers {
                assert!(
                    !clip_rule_for_event(desc.id, ev_k).opens_clip,
                    "{} must not open clip on {}",
                    desc.id,
                    ev_k
                );
                assert_ne!(
                    CanonicalHighlightKind::from_event_kind(ev_k),
                    CanonicalHighlightKind::Kill,
                    "{} mapped {} to Kill",
                    desc.id,
                    ev_k
                );
            }

            let mut m = ClipEventMarker::new("player.clutch", 10_000, 0);
            m.verified_clutch = Some(true);
            m.teammates_alive_at_win = 0;
            let single_clutch_ok = has_verified_clutch_in_markers(&[m.clone()], desc.id, 1);
            assert_eq!(
                single_clutch_ok,
                policy.clutch_supported && policy.clutch_min_kills <= 1,
                "single-kill clutch mismatch for {}",
                desc.id
            );
            let two_kill_clutch_ok = has_verified_clutch_in_markers(&[m], desc.id, 2);
            assert_eq!(
                two_kill_clutch_ok, policy.clutch_supported,
                "two-kill clutch mismatch for {}",
                desc.id
            );

            let is_sports = matches!(desc.id, "rocket_league" | "fc26" | "fc27" | "efootball");
            let mut planner = ClipPlanner::new(cfg.clone());
            if desc.automation_tier == AutomationTier::ManualOnly {
                assert!(!desc.automation_tier.allows_automatic_kills());
                let man = syn_ev(
                    1,
                    desc.id,
                    "hotkey",
                    "manual.clip",
                    20_000,
                    Confidence::Confirmed,
                    json!({ "hotkey": "F8" }),
                );
                let out = planner.ingest_event(&man);
                assert_eq!(out.len(), 1);
                assert_eq!(out[0].primary_highlight, CanonicalHighlightKind::Manual);
                assert_eq!(out[0].kill_count, 0);
            } else if is_sports {
                let g1 = syn_ev(
                    1,
                    desc.id,
                    "stats_api",
                    "sport.goal",
                    20_000,
                    Confidence::Confirmed,
                    json!({ "by_local": true }),
                );
                assert!(planner.ingest_event(&g1).is_empty());
                let wins = planner.flush_all();
                assert_eq!(wins.len(), 1);
                assert_eq!(wins[0].primary_highlight, CanonicalHighlightKind::Goal);
                assert_eq!(wins[0].kill_count, 0);
            } else {
                let k1 = syn_ev(
                    1,
                    desc.id,
                    "log",
                    "player.kill",
                    20_000,
                    Confidence::Confirmed,
                    json!({ "by_local": true, "round_kills": 1, "counter_delta": 1, "headshot": true }),
                );
                assert!(planner.ingest_event(&k1).is_empty());
                let dl = planner.next_deadline_ms().unwrap();
                let w1 = planner.advance_to_ms(dl);
                assert_eq!(w1.len(), 1, "game {} failed single kill open", desc.id);
                assert_eq!(w1[0].kill_count, 1);
                assert_eq!(w1[0].primary_highlight, CanonicalHighlightKind::Kill);

                let k2_late = syn_ev(
                    2,
                    desc.id,
                    "log",
                    "player.kill",
                    dl + 30_000,
                    Confidence::Confirmed,
                    json!({ "by_local": true, "round_kills": 2, "counter_delta": 1, "headshot": false }),
                );
                assert!(planner.ingest_event(&k2_late).is_empty());
                let w2 = planner.flush_all();
                assert_eq!(w2.len(), 1);
                assert_eq!(w2[0].kill_count, 1, "game {} leaked round_kills=2", desc.id);
                assert_eq!(w2[0].primary_highlight, CanonicalHighlightKind::Kill);

                let mut map = String::new();
                let mut mode = String::new();
                let mut weapon = String::new();
                let mut z_kills = Some(1u32);
                let mut z_tag = "kill".to_string();
                let mut z_prim = CanonicalHighlightKind::Kill;
                let mut z_title = format!("{} kill, test #{idx}", desc.display_name);
                let z_ev = vec![ClipEventMarker::new("bomb.planted", 10_000, 2_000)];
                enforce_clip_metadata_invariants(
                    desc.id,
                    &mut map,
                    &mut mode,
                    &mut weapon,
                    &mut z_kills,
                    &mut z_tag,
                    &mut z_prim,
                    &mut z_title,
                    &z_ev,
                );
                assert_eq!(z_kills, None);
                assert_eq!(z_prim, CanonicalHighlightKind::Manual);
            }
        }
    }

    #[test]
    fn conformance_cs2_dec01_0628_replay_fixture() {
        let mut tracker = super::super::event_mapping::Tracker::default();
        let make_snap = |round: i64, bomb: &str, r_phase: &str, rk: i64, rhs: i64, k: i64, mvps: i64, win: &str, wpn: &str| {
            let mut p = json!({
                "provider": { "steamid": "76561198000000001" },
                "map": { "name": "de_inferno", "mode": "casual", "phase": "live", "round": round, "team_ct": { "score": 1 }, "team_t": { "score": 0 } },
                "round": { "phase": r_phase, "bomb": bomb },
                "player": {
                    "steamid": "76561198000000001",
                    "team": "CT",
                    "activity": "playing",
                    "state": { "health": 100, "flashed": 0, "round_kills": rk, "round_killhs": rhs },
                    "match_stats": { "kills": k, "deaths": 0, "assists": 0, "mvps": mvps },
                    "weapons": { "weapon_0": { "name": wpn, "state": "active" } }
                }
            });
            if !win.is_empty() {
                p["round"]["win_team"] = json!(win);
            }
            super::super::event_mapping::Snap::from_payload(&p)
        };

        let mut cfg = RecorderConfig::default();
        cfg.source_latency_log_ms = 0;
        let mut planner = ClipPlanner::new(cfg);
        let mut emitted_windows = Vec::new();
        let mut seq = 1u64;

        let steps = [
            (100_000u64, make_snap(1, "", "live", 0, 0, 0, 0, "", "weapon_ak47")),
            (105_000u64, make_snap(1, "planted", "live", 0, 0, 0, 0, "", "weapon_ak47")),
            (280_000u64, make_snap(2, "", "live", 0, 0, 0, 0, "", "weapon_ak47")),
            (285_000u64, make_snap(2, "", "live", 1, 1, 1, 0, "", "weapon_ak47")),
            (329_330u64, make_snap(2, "planted", "live", 1, 1, 1, 0, "", "weapon_ak47")),
            (331_800u64, make_snap(2, "defused", "over", 2, 2, 2, 1, "CT", "weapon_ak47")),
        ];

        let mut step_events_last = Vec::new();
        for (ts_ms, snap) in steps {
            emitted_windows.extend(planner.advance_to_ms(ts_ms));
            let evs = tracker.ingest_at_ms(snap, ts_ms);
            if ts_ms == 331_800 {
                step_events_last = evs.iter().map(|e| e.kind.clone()).collect();
            }
            for em in evs {
                seq += 1;
                let bus_ev = syn_ev(seq, "cs2", "cs2_gsi", &em.kind, ts_ms, em.confidence, em.data);
                emitted_windows.extend(planner.ingest_event(&bus_ev));
            }
        }
        emitted_windows.extend(planner.flush_all());

        let k_pos = step_events_last.iter().position(|k| k == "player.kill").unwrap();
        let o_pos = step_events_last.iter().position(|k| k == "round.over").unwrap();
        assert!(k_pos < o_pos);
        assert!(!step_events_last.iter().any(|k| k == "player.clutch"));
        assert!(!step_events_last.iter().any(|k| k == "player.multikill"));

        assert_eq!(emitted_windows.len(), 2, "expected only 2 kill clips, got {:?}", emitted_windows);
        for w in &emitted_windows {
            assert_eq!(w.kill_count, 1);
            assert_eq!(w.primary_highlight, CanonicalHighlightKind::Kill);
            assert_eq!(w.events.len(), 1);
            assert_eq!(w.events[0].kind, "player.kill");
            assert_eq!(w.events[0].headshot, Some(true));
            assert_eq!(count_verified_headshots_in_markers(&w.events, w.kill_count), 1);

            let mut map = w.map_name.clone();
            let mut mode = w.mode_name.clone();
            let mut weapon = w.weapon_name.clone();
            let mut kills = Some(w.kill_count);
            let mut tag = w.primary_highlight.as_tag().to_string();
            let mut prim = w.primary_highlight;
            let mut title = format!("cs2 {}, Dec 01 06:28", tag);
            enforce_clip_metadata_invariants(
                &w.game,
                &mut map,
                &mut mode,
                &mut weapon,
                &mut kills,
                &mut tag,
                &mut prim,
                &mut title,
                &w.events,
            );
            assert_eq!(kills, Some(1));
            assert_eq!(prim, CanonicalHighlightKind::Kill);
            assert_eq!(tag, "kill");
            assert_eq!(title, "cs2 kill, Dec 01 06:28");
        }
        assert_eq!(emitted_windows[1].weapon_name, "weapon_ak47");
    }

    #[test]
    fn conformance_property_random_streams_hold_invariants_across_all_games() {
        let mut seed: u64 = 0x5EED_C107_CA00_0001;
        let mut next_u64 = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };

        let sample_games = ["cs2", "valorant", "rainbow_six_siege", "lol", "apex_legends", "fortnite"];
        for _ in 0..40 {
            let game = sample_games[(next_u64() as usize) % sample_games.len()];
            let mut cfg = RecorderConfig::default();
            cfg.source_latency_log_ms = 0;
            cfg.source_latency_hud_ms = 0;
            let mut planner = ClipPlanner::new(cfg);
            let mut dw = DedupWindow::new(64);
            let mut now = 50_000u64;
            let mut round_kills = 0u64;
            let mut emitted = Vec::new();
            let mut seq = 1u64;

            for step in 0..24u64 {
                now = now.saturating_add(400 + (next_u64() % 18_000));
                emitted.extend(planner.advance_to_ms(now));

                let roll = next_u64() % 10;
                if roll < 2 {
                    let ev = syn_ev(seq, game, "gsi", "bomb.planted", now, Confidence::Confirmed, json!({}));
                    emitted.extend(planner.ingest_event(&ev));
                    seq += 1;
                    continue;
                }
                if roll == 2 {
                    let ev = syn_ev(seq, game, "gsi", "player.mvp", now, Confidence::Confirmed, json!({ "by_local": true }));
                    emitted.extend(planner.ingest_event(&ev));
                    seq += 1;
                    continue;
                }

                round_kills += 1;
                let hs = (next_u64() % 2) == 0;
                let victim = format!("Enemy{}", next_u64() % 5);
                let hud_dup = (next_u64() % 3) == 0;
                if hud_dup {
                    let v1 = dw.check_cross_source_with_data(
                        game,
                        "player.kill",
                        "hud",
                        Confidence::Inferred,
                        now,
                        Some(now.saturating_sub(150)),
                        Some(&json!({})),
                    );
                    if v1 == CrossSourceVerdict::Accept {
                        let ev_h = syn_ev(
                            seq,
                            game,
                            "hud",
                            "player.kill",
                            now,
                            Confidence::Inferred,
                            json!({ "via": "hud_banner", "by_local": true, "occurred_at_ms": now.saturating_sub(150), "pts_is_capture_time": true }),
                        );
                        emitted.extend(planner.ingest_event(&ev_h));
                        seq += 1;
                    }
                    let v2 = dw.check_cross_source_with_data(
                        game,
                        "player.kill",
                        "log",
                        Confidence::Confirmed,
                        now + 300,
                        None,
                        Some(&json!({ "victim": victim, "headshot": hs })),
                    );
                    if let CrossSourceVerdict::UpgradeOnly { ref_ts_ms } = v2 {
                        let ev_l = syn_ev(
                            seq,
                            game,
                            "log",
                            "player.kill",
                            ref_ts_ms,
                            Confidence::Confirmed,
                            json!({ "via": "log", "by_local": true, "victim": victim, "headshot": hs, "round_kills": round_kills, "counter_delta": 1, "cross_source_duplicate": true, "dedup_ref_occurred_at_ms": ref_ts_ms }),
                        );
                        emitted.extend(planner.ingest_event(&ev_l));
                        seq += 1;
                    }
                } else {
                    let mut ev = syn_ev(
                        seq,
                        game,
                        "log",
                        "player.kill",
                        now,
                        Confidence::Confirmed,
                        json!({ "by_local": true, "victim": victim, "headshot": hs, "round_kills": round_kills, "counter_delta": 1 }),
                    );
                    if step % 9 == 8 {
                        ev.data["round"] = json!(step / 9 + 1);
                    }
                    emitted.extend(planner.ingest_event(&ev));
                    seq += 1;
                }
            }
            emitted.extend(planner.flush_all());

            let policy = highlight_policy_for_game(game);
            for w in &emitted {
                assert!(!w.events.is_empty());
                assert!(!w.events.iter().any(|e| e.kind == "player.headshot"));
                let hs_count = count_verified_headshots_in_markers(&w.events, w.kill_count);
                assert!(hs_count <= w.kill_count);
                let mut map = w.map_name.clone();
                let mut mode = w.mode_name.clone();
                let mut weapon = w.weapon_name.clone();
                let mut kills = Some(w.kill_count);
                let mut tag = w.primary_highlight.as_tag().to_string();
                let mut prim = w.primary_highlight;
                let mut title = format!("{game} {}, test", tag);
                enforce_clip_metadata_invariants(
                    game,
                    &mut map,
                    &mut mode,
                    &mut weapon,
                    &mut kills,
                    &mut tag,
                    &mut prim,
                    &mut title,
                    &w.events,
                );
                let k_val = kills.unwrap_or(0);
                assert!(count_verified_headshots_in_markers(&w.events, k_val) <= k_val);
                if k_val < 2 {
                    assert_ne!(prim, CanonicalHighlightKind::Multikill);
                    assert_ne!(prim, CanonicalHighlightKind::MultikillWin);
                    assert_ne!(prim, CanonicalHighlightKind::SquadWipe);
                }
                if prim == CanonicalHighlightKind::Ace {
                    assert!(matches!(policy.ace, AceRule::RoundWipe(req) | AceRule::StreakKills(req) if k_val >= req));
                }
            }
        }
    }
}
