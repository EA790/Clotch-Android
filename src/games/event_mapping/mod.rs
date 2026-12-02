#![allow(dead_code, unused_imports)]
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::tracker::event_bus::{now_ms, Confidence, Event, EventSink, SourceError};
use crate::games::definitions::*;

pub(crate) fn scalar(s: &str) -> serde_json::Value {
    serde_json::Value::String(s.to_string())
}

pub(crate) fn compile_re(pat: &str) -> Regex {
    match Regex::new(pat) {
        Ok(r) => r,
        Err(_) => match Regex::new("a^") {
            Ok(f) => f,
            Err(_) => unreachable!(),
        },
    }
}


pub mod combat;
pub mod official_trackers;
pub mod fps_trackers;
pub mod sports_trackers;

pub use combat::*;
pub use official_trackers::*;
pub use fps_trackers::*;
pub use sports_trackers::*;

#[cfg(test)]
mod regex_fallback_chain_tests {
    use super::*;

    #[test]
    fn test_fallback_chain_tier_a_b_c_golden_samples() {
        let hit_a = match_combat_fallback_chain("valorant", "LogShooter: Kill", true, false)
            .expect("tier A hit");
        assert_eq!(hit_a.tier, FallbackMatchTier::TierA);
        assert_eq!(hit_a.kind, FallbackCombatKind::Kill);

        let hit_b = match_combat_fallback_chain(
            "call_of_duty",
            "victim=Enemy01 actor=LocalPlayer eliminated",
            false,
            false,
        )
        .expect("tier B hit");
        assert_eq!(hit_b.tier, FallbackMatchTier::TierB);
        assert_eq!(hit_b.kind, FallbackCombatKind::Kill);

        let hit_c = match_combat_fallback_chain(
            "fortnite",
            "event=frag weapon=vandal player_4821 by_local=true",
            false,
            false,
        )
        .expect("tier C hit");
        assert_eq!(hit_c.tier, FallbackMatchTier::TierC);
        assert_eq!(hit_c.kind, FallbackCombatKind::Kill);
    }

    #[test]
    fn test_fallback_chain_rejects_non_local_and_requires_explicit_local_attribution() {
        assert!(match_combat_fallback_chain(
            "valorant",
            "Teammate killed Enemy",
            false,
            false,
        )
        .is_none());
        assert!(match_combat_fallback_chain(
            "valorant",
            "Player killed by Enemy",
            false,
            false,
        )
        .is_none());
        assert!(match_combat_fallback_chain(
            "fortnite",
            "LogKillFeed: PlayerA eliminated PlayerB",
            false,
            false,
        )
        .is_none());
        assert!(match_combat_fallback_chain(
            "valorant",
            "PlayerA killed PlayerB",
            false,
            false,
        )
        .is_none());

        let local_kill = match_combat_fallback_chain(
            "valorant",
            "LogKillFeed: LocalPlayer eliminated Enemy01",
            false,
            false,
        )
        .expect("explicit local kill");
        assert_eq!(local_kill.tier, FallbackMatchTier::TierB);
        assert_eq!(local_kill.kind, FallbackCombatKind::Kill);

        let local_death = match_combat_fallback_chain(
            "valorant",
            "LocalPlayer killed by Enemy01",
            false,
            false,
        )
        .expect("explicit local death");
        assert_eq!(local_death.tier, FallbackMatchTier::TierB);
        assert_eq!(local_death.kind, FallbackCombatKind::Death);
    }

    #[test]
    fn test_valorant_tracker_tracks_death_without_blocking_subsequent_kills() {
        let mut tracker = ValorantTracker::new();
        assert!(tracker.combat.current_mode.is_empty());
        let death_evs = tracker.ingest_line("LogShooterCharacter: LocalPlayerDied");
        assert!(death_evs.iter().any(|e| e.kind == "player.death"));
        assert!(tracker.combat.died_in_round);

        let kill_evs = tracker.ingest_line("LogShooterCharacter: ConfirmKill");
        assert!(kill_evs.iter().any(|e| e.kind == "player.kill"));

        let hs_evs = tracker.ingest_line("LogShooterCharacter: Headshot");
        assert!(hs_evs.iter().any(|e| e.kind == "player.kill"));
    }

    #[test]
    fn test_all_log_trackers_golden_and_mutated_samples() {
        let mut cod = CallOfDutyTracker::new();
        assert!(cod.ingest_line("PlayerKill weapon=MP5").iter().any(|e| e.kind == "player.kill"));
        assert!(cod.ingest_line("actor=Self1 eliminated victim=Hostile1").iter().any(|e| e.kind == "player.kill"));

        let mut fn_t = FortniteTracker::new();
        assert!(fn_t.ingest_line("LogFortElimination: ConfirmedElimination").iter().any(|e| e.kind == "player.kill"));
        assert!(fn_t.ingest_line("target=Bot99 actor=Local1 fragged").iter().any(|e| e.kind == "player.kill"));

        let mut apex = ApexTracker::new();
        assert!(apex.ingest_line("PlayerKilled weapon=R301").iter().any(|e| e.kind == "player.kill"));
        assert!(apex.ingest_line("victim=Squad2 attacker=Me1 eliminated").iter().any(|e| e.kind == "player.kill"));

        let mut r6 = RainbowSixTracker::new();
        assert!(r6.ingest_line("EnemyKilled weapon=MP5").iter().any(|e| e.kind == "player.kill"));
        assert!(r6.ingest_line("player_901 fragged with mp5 by_local=true").iter().any(|e| e.kind == "player.kill"));

        let mut finals = TheFinalsTracker::new();
        assert!(finals.ingest_line("EnemyEliminated").iter().any(|e| e.kind == "player.kill"));
        assert!(finals.ingest_line("actor=Self2 victim=Op3 takedown").iter().any(|e| e.kind == "player.kill"));

        let mut arc = ArcRaidersTracker::new();
        assert!(arc.ingest_line("RaiderEliminated").iter().any(|e| e.kind == "player.kill"));
        assert!(arc.ingest_line("uid:raider42 rifle frag actor=local").iter().any(|e| e.kind == "player.kill"));

        let mut mr = MarvelRivalsTracker::new();
        assert!(mr.ingest_line("FinalHit hero=IronMan").iter().any(|e| e.kind == "player.kill"));
        assert!(mr.ingest_line("attacker=me victim=Foe2 ko").iter().any(|e| e.kind == "player.kill"));
    }
}

#[cfg(test)]
mod problem3_classification_tests {
    use super::*;

    #[test]
    fn test_t31_clutch_requires_zero_teammates_alive() {
        let mut tracker = CombatHighlightTracker::for_game("cs2");
        tracker.record_kill_at_epoch(false, "log", 10_000);
        tracker.record_kill_at_epoch(false, "log", 12_000);
        let suppressed_unknown = tracker.record_round_end_with_teammates(Some("1"), Some(true), u8::MAX);
        assert!(!suppressed_unknown.iter().any(|e| e.kind == "player.clutch"));

        let mut tracker2 = CombatHighlightTracker::for_game("cs2");
        tracker2.record_kill_at_epoch(false, "log", 10_000);
        tracker2.record_kill_at_epoch(false, "log", 12_000);
        let suppressed_alive = tracker2.record_round_end_with_teammates(Some("1"), Some(true), 2);
        assert!(!suppressed_alive.iter().any(|e| e.kind == "player.clutch"));

        let mut tracker3 = CombatHighlightTracker::for_game("cs2");
        tracker3.record_kill_at_epoch(false, "log", 10_000);
        tracker3.record_kill_at_epoch(false, "log", 12_000);
        let valid_clutch = tracker3.record_round_end_with_teammates(Some("1"), Some(true), 0);
        assert!(valid_clutch.iter().any(|e| e.kind == "player.clutch"));
    }

    #[test]
    fn test_t32_round_safety_timer_resets_after_round_max_ms() {
        let mut tracker = CombatHighlightTracker::for_game("valorant");
        tracker.set_round_max_ms(125_000);
        tracker.record_kill_at_epoch(false, "log", 10_000);
        tracker.record_kill_at_epoch(false, "log", 20_000);
        assert_eq!(tracker.round_kills, 2);

        let evs = tracker.record_kill_at_epoch(false, "log", 150_000);
        assert_eq!(tracker.round_kills, 1);
        assert!(!evs.iter().any(|e| e.kind == "player.ace"));
    }

    #[test]
    fn test_t35_ace_guard_requires_same_round_id_and_threshold() {
        let mut tracker = CombatHighlightTracker::for_game("cs2");
        tracker.current_round = 3;
        tracker.reset_round();
        for i in 0..4u64 {
            let evs = tracker.record_kill_at_epoch(false, "log", 10_000 + i * 2_000);
            assert!(!evs.iter().any(|e| e.kind == "player.ace"));
        }
        tracker.current_round = 4;
        assert!(!tracker.can_emit_ace(4));
        let evs_wrong_round = tracker.record_kill_at_epoch(false, "log", 20_000);
        assert!(!evs_wrong_round.iter().any(|e| e.kind == "player.ace"));

        tracker.reset_round();
        for i in 0..5u64 {
            let evs = tracker.record_kill_at_epoch(false, "log", 50_000 + i * 2_000);
            if i == 4 {
                assert!(evs.iter().any(|e| e.kind == "player.ace"));
            }
        }
    }

    #[test]
    fn test_integration_battlefield_combat_timing_and_no_ace() {
        let mut tracker = CombatHighlightTracker::for_game("battlefield");
        assert_eq!(tracker.round_max_ms, 25_000);

        for i in 0..5u64 {
            let evs = tracker.record_kill_at_epoch(false, "hud_detector", 10_000 + i * 2_000);
            assert!(!evs.iter().any(|e| e.kind == "player.ace"));
            assert!(evs.iter().all(|e| e.data.get("by_local").and_then(|v| v.as_bool()) == Some(true)));
        }
        assert_eq!(tracker.round_kills, 5);

        let reset_evs = tracker.record_kill_at_epoch(false, "hud_detector", 40_000);
        assert_eq!(tracker.round_kills, 1);
        assert!(!reset_evs.iter().any(|e| e.kind == "player.ace"));
    }

    #[test]
    fn test_valorant_presence_idempotent_recovery_and_corroborated_log_end() {
        let mut tracker = ValorantTracker::new();
        let t0 = Instant::now();
        assert_eq!(
            tracker.sync_presence_state("INGAME", "competitive", "Matchmaking", t0),
            (true, false)
        );
        assert!(tracker.combat.in_match);
        assert!(tracker.presence_match_active);

        let _ = tracker.ingest_line("LogMapLoadModel: Map Name: Ascent");
        let _ = tracker.ingest_line("LogShooterCharacter: ConfirmKill");
        assert_eq!(tracker.combat.total_kills, 1);

        let bogus_end = tracker.ingest_line("LogGameFlowStateManager: Transitioning from InGame to Menus");
        assert!(!bogus_end.iter().any(|e| e.kind == "match.end"));
        assert!(tracker.combat.in_match);
        assert_eq!(tracker.combat.current_map, "Ascent");

        let bogus_map_menu = tracker.ingest_line("LogMapLoadModel: Map Name: MainMenu");
        assert!(!bogus_map_menu.iter().any(|e| e.kind == "match.end"));
        assert!(tracker.combat.in_match);

        tracker.combat.in_match = false;
        assert_eq!(
            tracker.sync_presence_state("INGAME", "competitive", "Matchmaking", t0 + std::time::Duration::from_secs(2)),
            (false, false)
        );
        assert!(tracker.combat.in_match);
        assert_eq!(tracker.combat.total_kills, 1);

        assert_eq!(
            tracker.sync_presence_state("MENUS", "competitive", "Matchmaking", t0 + std::time::Duration::from_secs(4)),
            (false, true)
        );
        assert!(!tracker.combat.in_match);
        assert!(!tracker.presence_match_active);

        let _ = tracker.ingest_line("LogMapLoadModel: Map Name: Bind");
        assert!(tracker.combat.in_match);
        let offline_end = tracker.ingest_line("LogGameFlowStateManager: Transitioning from InGame to MainMenu");
        assert!(offline_end.iter().any(|e| e.kind == "match.end"));
        assert!(!tracker.combat.in_match);
    }

    #[test]
    fn test_replay_valorant_s11912_fixture_eliminates_match_end_lockout_and_suppressions() {
        let ndjson_raw = include_str!("../../../tests/fixtures/valorant_s11912_replay.ndjson");
        let diag_raw = include_str!("../../../tests/fixtures/clotch_diag_suppression_sample.log");
        assert!(diag_raw.contains("reason=presence_not_in_match"));
        assert!(diag_raw.contains("reason=hud_suppressed"));

        let mut tracker = ValorantTracker::new();
        let base_t = Instant::now();
        let mut saw_kill_in_fixture = false;
        let mut seen_presence_ingame = false;

        for (i, line) in ndjson_raw.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let val: serde_json::Value = serde_json::from_str(trimmed).expect("valid fixture json");
            let kind = val.get("kind").and_then(|v| v.as_str()).unwrap_or("");
            let now_t = base_t + std::time::Duration::from_millis((i as u64) * 10);
            match kind {
                "presence.update" => {
                    let loop_state = val["payload"]["session_loop_state"].as_str().unwrap_or("");
                    let q = val["payload"]["queue_id"].as_str().unwrap_or("");
                    let pf = val["payload"]["provisioning_flow"].as_str().unwrap_or("");
                    let _ = tracker.sync_presence_state(loop_state, q, pf, now_t);
                    if loop_state.eq_ignore_ascii_case("INGAME") {
                        seen_presence_ingame = true;
                    }
                }
                "match.end" if tracker.presence_match_active => {
                    let bogus = tracker.ingest_line("LogGameFlowStateManager: Transitioning from InGame to Menus");
                    assert!(!bogus.iter().any(|e| e.kind == "match.end"));
                    assert!(tracker.combat.in_match);
                }
                "round.end" => {
                    let _ = tracker.ingest_line("AShooterGameState::OnRoundEnded for round '4'");
                    assert!(tracker.combat.in_match);
                    assert_eq!(
                        crate::games::adapters::hud_sampler::valorant_hud_confirm_ticks(
                            tracker.combat.in_match,
                            false,
                            false,
                            tracker.combat.in_soft_quiet_window(Instant::now() + std::time::Duration::from_secs(4)),
                            true,
                        ),
                        3
                    );
                }
                "player.kill" => {
                    saw_kill_in_fixture = true;
                    let evs = tracker.combat.record_kill(false, "hud_banner", now_t);
                    assert!(evs.iter().any(|e| e.kind == "player.kill"));
                }
                _ => {}
            }
        }
        assert!(seen_presence_ingame);
        assert!(saw_kill_in_fixture);
        assert!(tracker.combat.total_kills >= 1);
    }
}
